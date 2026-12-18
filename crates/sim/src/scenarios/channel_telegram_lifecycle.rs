//! Dedicated Channel DST Scenario 1: Telegram Offset Crash Durability, DM Scoping,
//! Binding Precedence (`Topic > Group > Direct > Account > DefaultBot`), and Dual-Write Failpoints.
//!
//! Coverage properties:
//! - `channel.offset_crash_recovery_verified`
//! - `channel.dm_scope_isolation_verified`
//! - `channel.binding_precedence_verified`
//! - `channel.dual_write_failpoints_verified`

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use canban_bot_connector::{InboundEvent, channel_thread_id};
use canban_bots::{
    ChannelPlatform, ChatMessage, ChatMessageStatus, ChatSenderKind, MAIN_BOT_ID, MAIN_THREAD_ID,
};
use canban_types::{
    FP_CHANNEL_AFTER_POLL_BEFORE_OFFSET_COMMIT, FP_CHANNEL_AFTER_SEND_BEFORE_ACK,
    FP_CHANNEL_OFFSET_AFTER_MSG_BEFORE_DISPATCH, FailpointAction, unqualified_entity_id,
};
use serde_json::json;

use crate::{
    acp_fake::SimAcpScriptedTurn,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorld, SimWorldConfig, run_with_world},
};

#[allow(clippy::too_many_arguments)]
fn make_event(
    account_id: &str,
    update_id: i64,
    chat_id: &str,
    topic_id: Option<&str>,
    is_group: bool,
    sender_user_id: &str,
    sender_display_name: &str,
    text: &str,
    now_ms: u64,
) -> InboundEvent {
    InboundEvent {
        update_id,
        account_id: account_id.to_owned(),
        platform: ChannelPlatform::Telegram,
        chat_id: chat_id.to_owned(),
        topic_id: topic_id.map(str::to_owned),
        chat_title: if is_group {
            Some(format!("Group {chat_id}"))
        } else {
            None
        },
        is_group,
        message_id: format!("in-msg-{update_id}"),
        sender_user_id: sender_user_id.to_owned(),
        sender_username: Some(sender_user_id.to_owned()),
        sender_display_name: sender_display_name.to_owned(),
        sender_is_bot: false,
        bot_hop_count: 0,
        mentions_bot: is_group,
        reply_to_bot: false,
        text: text.to_owned(),
        received_at_ms: now_ms,
    }
}

const TARGET_HOST: &str = "remote-a";

fn read_channel_offset(world: &SimWorld, account_id: &str) -> Result<Option<i64>> {
    let home = &world.servers[TARGET_HOST].home;
    let conn = rusqlite::Connection::open(home.join("canban.sqlite"))?;
    let mut stmt =
        conn.prepare("SELECT last_update_id FROM channel_offsets WHERE account_id = ?1")?;
    let mut rows = stmt.query([account_id])?;
    if let Some(row) = rows.next()? {
        Ok(Some(row.get(0)?))
    } else {
        Ok(None)
    }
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

fn wait_target_online(world: &mut SimWorld) -> Result<()> {
    world.client_reconnect(Some(TARGET_HOST))?;
    world.wait_until(10_000, |w| {
        Ok(w.client_host_summaries()
            .iter()
            .any(|h| h.id == TARGET_HOST && h.is_connected()))
    })
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "channel_telegram_lifecycle");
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

        let raw_token = "7123456:AAH-sim-secret-token-lifecycle";
        let created_acc = world.client_call(
            "channel.account.create",
            json!({
                "host_id": TARGET_HOST,
                "platform": "telegram",
                "name": "Primary Telegram",
                "token": raw_token,
                "default_bot_id": MAIN_BOT_ID,
                "policy": {
                    "dm_policy": "pairing",
                    "dm_scope": "unified_main",
                    "group_policy": "open",
                    "group_sender_policy": "everyone_untrusted",
                    "group_trigger": "always",
                    "owner_user_ids": ["owner-100"],
                    "allowlisted_user_ids": ["peer-200"],
                    "ambient_buffer_limit": 20,
                    "max_bot_hops": 2,
                },
            }),
            None,
        )?;
        let account_id = unqualified_entity_id(
            created_acc["account"]["id"]
                .as_str()
                .context("channel account id missing")?,
        )
        .to_owned();
        ensure!(
            created_acc["account"]["status"].as_str() == Some("connected"),
            "expected verified account connected, got: {created_acc}"
        );
        let snap_json = serde_json::to_string(&world.server(TARGET_HOST).unwrap().snapshot()?)?;
        ensure!(
            !snap_json.contains(raw_token),
            "raw channel bot token must never appear in Snapshot JSON"
        );

        // =========================================================================
        // Part 1: Offset Durability & Crash Recovery
        // =========================================================================
        let now_ms = world.server(TARGET_HOST).unwrap().now_ms();
        channel.push_inbound(make_event(
            &account_id,
            101,
            "dm-owner",
            None,
            false,
            "owner-100",
            "Owner",
            "First update before crash",
            now_ms,
        ));
        channel.push_inbound(make_event(
            &account_id,
            102,
            "dm-peer-200",
            None,
            false,
            "peer-200",
            "Paired Peer",
            "Second update before crash",
            now_ms + 1,
        ));

        let fps = world.failpoints(TARGET_HOST);
        fps.arm(
            FP_CHANNEL_AFTER_POLL_BEFORE_OFFSET_COMMIT,
            FailpointAction::FailOnce("sim crash after poll before offset commit".to_owned()),
        );

        let poll_err = world
            .server(TARGET_HOST)
            .unwrap()
            .poll_channels_once()
            .expect_err("FP_CHANNEL_AFTER_POLL_BEFORE_OFFSET_COMMIT must abort poll");
        ensure!(
            poll_err
                .to_string()
                .contains(FP_CHANNEL_AFTER_POLL_BEFORE_OFFSET_COMMIT),
            "unexpected poll failpoint error: {poll_err:#}"
        );
        ensure!(
            read_channel_offset(world, &account_id)?.is_none(),
            "offset must remain uncommitted after failpoint crash"
        );
        ensure!(
            channel.recorded_for(&account_id).is_empty(),
            "no outbound Telegram replies may be sent before commit"
        );

        // Crash and restart server; updates 101 and 102 must be redelivered and processed once.
        world.bounce_server(TARGET_HOST)?;
        wait_target_online(world)?;

        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Reply for update 101." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Reply for update 102." }
            })],
            ..SimAcpScriptedTurn::default()
        });

        let processed = world.server(TARGET_HOST).unwrap().poll_channels_once()?;
        ensure!(
            processed == 2,
            "expected updates 101 & 102 redelivered after crash, got {processed}"
        );

        let peer_thread_id = channel_thread_id(&account_id, MAIN_BOT_ID, "dm-peer-200", None);
        wait_for_completed_assistant_count(world, MAIN_THREAD_ID, 1)?;
        wait_for_completed_assistant_count(world, &peer_thread_id, 1)?;
        world.wait_until(5_000, |_| Ok(channel.recorded_for(&account_id).len() >= 2))?;

        ensure!(
            read_channel_offset(world, &account_id)? == Some(102),
            "expected last_update_id == 102 after commit, got {:?}",
            read_channel_offset(world, &account_id)?
        );
        let main_msgs_before_restart = list_thread_messages(world, MAIN_THREAD_ID)?;
        let owner_user_msgs: Vec<&ChatMessage> = main_msgs_before_restart
            .iter()
            .filter(|m| m.sender_kind == ChatSenderKind::User)
            .collect();
        ensure!(
            owner_user_msgs.len() == 1,
            "expected exactly 1 user message in thread:bot:main, got {}",
            owner_user_msgs.len()
        );
        let peer_msgs_before_restart = list_thread_messages(world, &peer_thread_id)?;
        ensure!(
            peer_msgs_before_restart
                .iter()
                .filter(|m| m.sender_kind == ChatSenderKind::External)
                .count()
                == 1,
            "expected exactly 1 external message in peer thread"
        );
        let outbound_before_restart = channel.recorded_for(&account_id).len();
        ensure!(
            outbound_before_restart == 2,
            "expected exactly 2 outbound Telegram replies, got {outbound_before_restart}"
        );

        // Restart again AFTER commit: offset 102 must prevent redelivery & duplicate replies.
        world.bounce_server(TARGET_HOST)?;
        wait_target_online(world)?;
        let post_restart_processed = world.server(TARGET_HOST).unwrap().poll_channels_once()?;
        ensure!(
            post_restart_processed == 0,
            "expected 0 updates after committed offset restart, got {post_restart_processed}"
        );
        ensure!(
            read_channel_offset(world, &account_id)? == Some(102),
            "last_update_id must remain 102 after post-commit restart"
        );
        ensure!(
            list_thread_messages(world, MAIN_THREAD_ID)?
                .iter()
                .filter(|m| m.sender_kind == ChatSenderKind::User)
                .count()
                == 1
                && list_thread_messages(world, &peer_thread_id)?
                    .iter()
                    .filter(|m| m.sender_kind == ChatSenderKind::External)
                    .count()
                    == 1,
            "zero duplicate ChatMessages allowed after restart"
        );
        ensure!(
            channel.recorded_for(&account_id).len() == outbound_before_restart,
            "zero duplicate outbound Telegram replies allowed after restart"
        );
        oracle.check_step_invariants(world)?;
        world.hit("channel.offset_crash_recovery_verified");

        // =========================================================================
        // Part 2: DM Scoping (`UnifiedMain` vs `PerPeer` & Non-Owner Hard Isolation)
        // =========================================================================
        // Non-Owner paired/allowlisted DM MUST land in isolated `thread:channel:...` even under `UnifiedMain`.
        let peer_thread_id = channel_thread_id(&account_id, MAIN_BOT_ID, "dm-peer-200", None);
        let now_ms = world.server(TARGET_HOST).unwrap().now_ms();
        channel.push_inbound(make_event(
            &account_id,
            103,
            "dm-peer-200",
            None,
            false,
            "peer-200",
            "Paired Peer",
            "Hello from non-owner under unified_main",
            now_ms,
        ));
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Isolated reply to peer-200." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let outbound_before_peer = channel.recorded_for(&account_id).len();
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        wait_for_completed_assistant_count(world, &peer_thread_id, 2)?;
        world.wait_until(5_000, |_| {
            Ok(channel.recorded_for(&account_id).len() > outbound_before_peer)
        })?;
        let peer_msgs = list_thread_messages(world, &peer_thread_id)?;
        ensure!(
            peer_msgs
                .iter()
                .any(|m| m.sender_kind == ChatSenderKind::External && m.sender_id == "peer-200"),
            "non-owner DM must land in isolated thread with sender_kind=External"
        );
        ensure!(
            list_thread_messages(world, MAIN_THREAD_ID)?
                .iter()
                .all(|m| m.sender_kind != ChatSenderKind::External),
            "non-owner DM must never leak into thread:bot:main"
        );

        // Switch account policy to `DmScope::PerPeer` and verify Owner DM lands in isolated thread.
        world.client_call(
            "channel.account.update",
            json!({
                "host_id": TARGET_HOST,
                "account_id": account_id,
                "policy": {
                    "dm_policy": "pairing",
                    "dm_scope": "per_peer",
                    "group_policy": "open",
                    "group_sender_policy": "everyone_untrusted",
                    "group_trigger": "always",
                    "owner_user_ids": ["owner-100"],
                    "allowlisted_user_ids": ["peer-200"],
                    "ambient_buffer_limit": 20,
                    "max_bot_hops": 2,
                },
            }),
            None,
        )?;
        let owner_per_peer_thread = channel_thread_id(&account_id, MAIN_BOT_ID, "dm-owner", None);
        let now_ms = world.server(TARGET_HOST).unwrap().now_ms();
        channel.push_inbound(make_event(
            &account_id,
            104,
            "dm-owner",
            None,
            false,
            "owner-100",
            "Owner",
            "Owner DM under per_peer scope",
            now_ms,
        ));
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Owner per-peer reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let outbound_before_per_peer = channel.recorded_for(&account_id).len();
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        wait_for_completed_assistant_count(world, &owner_per_peer_thread, 1)?;
        world.wait_until(5_000, |_| {
            Ok(channel.recorded_for(&account_id).len() > outbound_before_per_peer)
        })?;
        ensure!(
            list_thread_messages(world, MAIN_THREAD_ID)?
                .iter()
                .filter(|m| m.sender_kind == ChatSenderKind::User)
                .count()
                == 1,
            "Owner DM under PerPeer must NOT append to thread:bot:main"
        );
        oracle.check_step_invariants(world)?;
        world.hit("channel.dm_scope_isolation_verified");

        // =========================================================================
        // Part 3: Binding Precedence (`Topic > Group > Direct > Account > DefaultBot`)
        // =========================================================================
        let create_bot = |w: &mut SimWorld, name: &str, slug: &str| -> Result<String> {
            let res = w.client_call(
                "bot.create",
                json!({ "host_id": TARGET_HOST, "name": name, "slug": slug, "scope": "specialist" }),
                None,
            )?;
            ensure!(
                res["bot"]["builtin"].as_bool() == Some(false),
                "custom bot must have builtin=false"
            );
            res["bot"]["id"]
                .as_str()
                .map(|s| unqualified_entity_id(s).to_owned())
                .context("custom bot id missing")
        };
        let bot_account = create_bot(world, "Account Bot", "account-bot")?;
        let bot_direct = create_bot(world, "Direct Bot", "direct-bot")?;
        let bot_group = create_bot(world, "Group Bot", "group-bot")?;
        let bot_topic = create_bot(world, "Topic Bot", "topic-bot")?;

        // 3a. DefaultBot (no bindings yet) -> `MAIN_BOT_ID`
        let default_thread = channel_thread_id(&account_id, MAIN_BOT_ID, "dm-default", None);
        channel.push_inbound(make_event(
            &account_id,
            105,
            "dm-default",
            None,
            false,
            "owner-100",
            "Owner",
            "Route to DefaultBot",
            world.server(TARGET_HOST).unwrap().now_ms(),
        ));
        acp.enqueue_turn(SimAcpScriptedTurn::default());
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        wait_for_completed_assistant_count(world, &default_thread, 1)?;

        // 3b. Account binding beats DefaultBot
        world.client_call(
            "channel.binding.upsert",
            json!({
                "host_id": TARGET_HOST,
                "account_id": account_id,
                "bot_id": bot_account,
                "kind": "account",
            }),
            None,
        )?;
        let acct_thread = channel_thread_id(&account_id, &bot_account, "dm-acct", None);
        channel.push_inbound(make_event(
            &account_id,
            106,
            "dm-acct",
            None,
            false,
            "owner-100",
            "Owner",
            "Route to Account binding",
            world.server(TARGET_HOST).unwrap().now_ms(),
        ));
        acp.enqueue_turn(SimAcpScriptedTurn::default());
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        wait_for_completed_assistant_count(world, &acct_thread, 1)?;

        // 3c. Direct binding beats Account
        world.client_call(
            "channel.binding.upsert",
            json!({
                "host_id": TARGET_HOST,
                "account_id": account_id,
                "bot_id": bot_direct,
                "kind": "direct",
                "chat_id": "dm-direct",
            }),
            None,
        )?;
        let direct_thread = channel_thread_id(&account_id, &bot_direct, "dm-direct", None);
        channel.push_inbound(make_event(
            &account_id,
            107,
            "dm-direct",
            None,
            false,
            "owner-100",
            "Owner",
            "Route to Direct binding",
            world.server(TARGET_HOST).unwrap().now_ms(),
        ));
        acp.enqueue_turn(SimAcpScriptedTurn::default());
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        wait_for_completed_assistant_count(world, &direct_thread, 1)?;

        // 3d. Group binding beats Account
        world.client_call(
            "channel.binding.upsert",
            json!({
                "host_id": TARGET_HOST,
                "account_id": account_id,
                "bot_id": bot_group,
                "kind": "group",
                "chat_id": "grp-prec",
            }),
            None,
        )?;
        let group_thread = channel_thread_id(&account_id, &bot_group, "grp-prec", None);
        channel.push_inbound(make_event(
            &account_id,
            108,
            "grp-prec",
            None,
            true,
            "owner-100",
            "Owner",
            "Route to Group binding",
            world.server(TARGET_HOST).unwrap().now_ms(),
        ));
        acp.enqueue_turn(SimAcpScriptedTurn::default());
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        wait_for_completed_assistant_count(world, &group_thread, 1)?;

        // 3e. Topic binding beats Group and Account, and preserves `topic_id` on outbound reply
        world.client_call(
            "channel.binding.upsert",
            json!({
                "host_id": TARGET_HOST,
                "account_id": account_id,
                "bot_id": bot_topic,
                "kind": "topic",
                "chat_id": "grp-prec",
                "topic_id": "42",
            }),
            None,
        )?;
        let topic_thread = channel_thread_id(&account_id, &bot_topic, "grp-prec", Some("42"));
        let outbound_before_topic = channel.recorded_for(&account_id).len();
        channel.push_inbound(make_event(
            &account_id,
            109,
            "grp-prec",
            Some("42"),
            true,
            "owner-100",
            "Owner",
            "Route to Topic binding",
            world.server(TARGET_HOST).unwrap().now_ms(),
        ));
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Topic bot reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        wait_for_completed_assistant_count(world, &topic_thread, 1)?;
        world.wait_until(5_000, |_| {
            Ok(channel.recorded_for(&account_id).len() > outbound_before_topic)
        })?;
        let topic_outbound = channel.recorded_for(&account_id);
        let last_op = topic_outbound.last().context("topic outbound op missing")?;
        ensure!(
            last_op.chat_id == "grp-prec" && last_op.topic_id.as_deref() == Some("42"),
            "Topic binding outbound reply must preserve chat_id and topic_id=42, got: {last_op:?}"
        );
        oracle.check_step_invariants(world)?;
        world.hit("channel.binding_precedence_verified");

        // =========================================================================
        // Part 4: Outbound `FP_CHANNEL_AFTER_SEND_BEFORE_ACK` &
        //         `FP_CHANNEL_OFFSET_AFTER_MSG_BEFORE_DISPATCH`
        // =========================================================================
        let fps = Arc::clone(&world.failpoints(TARGET_HOST));
        fps.arm(
            FP_CHANNEL_OFFSET_AFTER_MSG_BEFORE_DISPATCH,
            FailpointAction::FailOnce("sim fail after msg before dispatch".to_owned()),
        );
        channel.push_inbound(make_event(
            &account_id,
            110,
            "dm-acct",
            None,
            false,
            "owner-100",
            "Owner",
            "Message committed before dispatch failpoint",
            world.server(TARGET_HOST).unwrap().now_ms(),
        ));
        let dispatch_fp_err = world
            .server(TARGET_HOST)
            .unwrap()
            .poll_channels_once()
            .expect_err("FP_CHANNEL_OFFSET_AFTER_MSG_BEFORE_DISPATCH must fire");
        ensure!(
            dispatch_fp_err
                .to_string()
                .contains(FP_CHANNEL_OFFSET_AFTER_MSG_BEFORE_DISPATCH),
            "unexpected dispatch failpoint error: {dispatch_fp_err:#}"
        );
        ensure!(
            fps.stats_for(FP_CHANNEL_OFFSET_AFTER_MSG_BEFORE_DISPATCH)
                .fired
                >= 1,
            "FP_CHANNEL_OFFSET_AFTER_MSG_BEFORE_DISPATCH must record non-vacuous hit"
        );
        ensure!(
            read_channel_offset(world, &account_id)? == Some(110),
            "offset 110 must already be committed when FP_CHANNEL_OFFSET_AFTER_MSG_BEFORE_DISPATCH fires"
        );

        fps.arm(
            FP_CHANNEL_AFTER_SEND_BEFORE_ACK,
            FailpointAction::FailOnce("sim fail after send before ack".to_owned()),
        );
        let outbound_before_ack_fp = channel.recorded_for(&account_id).len();
        channel.push_inbound(make_event(
            &account_id,
            111,
            "dm-acct",
            None,
            false,
            "owner-100",
            "Owner",
            "Trigger outbound send before ack failpoint",
            world.server(TARGET_HOST).unwrap().now_ms(),
        ));
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Sent before ack failpoint." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        world.wait_until(5_000, |_| {
            Ok(fps.stats_for(FP_CHANNEL_AFTER_SEND_BEFORE_ACK).fired >= 1
                && channel.recorded_for(&account_id).len() > outbound_before_ack_fp)
        })?;
        oracle.check_step_invariants(world)?;
        world.hit("channel.dual_write_failpoints_verified");

        world.heal_and_quiesce(5_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
