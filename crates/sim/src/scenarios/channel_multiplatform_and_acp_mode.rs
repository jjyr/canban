//! Dedicated DST Scenario: Multi-Platform Channels (Discord, Slack, Feishu alongside Telegram),
//! Pure Platform Parsers + Feishu Proto3 `pbbp2.Frame` Codec, `SourceTrust::UntrustedExternal`
//! Guardrail under Default `Auto` Bot Mode, and Unified `Mode` (`Strict | Balanced | Auto`) +
//! `reasoning_effort` Persistence & ACP Runtime Propagation.
//!
//! Coverage properties:
//! - `channel.multiplatform_lifecycle_and_vault_verified`
//! - `channel.parsers_and_feishu_proto3_verified`
//! - `channel.untrusted_external_guardrail_under_default_auto_verified`
//! - `acp.mode_and_reasoning_effort_verified`

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use canban_acp::{
    ACP_PROTOCOL_VERSION, AcpAgentCapabilities, AcpBackendKind, AcpExecutionMode, AcpLaunchConfig,
    AcpModeOption, AcpModelOption, AcpStdioClient, AgentTransport, AgySessionMode, BoxFuture,
    CodexApprovalPolicy, JSONRPC_VERSION, StructuredSession, normalize_capabilities_for_backend,
    normalize_reasoning_effort, resolve_backend_mode, resolve_backend_mode_id,
    resolve_backend_model_id, split_model_effort_suffix, supported_efforts_for_model,
};
use canban_bot_connector::{
    ChannelTransportError, DISCORD_MAX_CHARS, FEISHU_MAX_CHARS, FeishuWsFrame, InboundEvent,
    OutboundEdit, SLACK_MAX_CHARS, TELEGRAM_MAX_UTF16_UNITS, channel_thread_id, decode_pbbp2_frame,
    encode_pbbp2_frame, parse_discord_message_create, parse_feishu_event_payload,
    parse_slack_event_envelope, slack::build_edit_message_payload as build_slack_edit_payload,
    utf16_len,
};
use canban_bots::{
    ChannelPlatform, ChatMessage, ChatMessageStatus, ChatSenderKind, MAIN_BOT_ID,
    OrchestratorConfig, PermissionMode, PermissionPreset,
};
use canban_mcp::{JsonRpcId, JsonRpcRequest, JsonRpcResponse, McpSourceTrust};
use canban_types::unqualified_entity_id;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::{
    acp_fake::SimAcpScriptedTurn,
    oracle::{InvariantOracle, validate_telegram_html},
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

fn with_target_host(mut params: Value) -> Value {
    if let Some(obj) = params.as_object_mut() {
        obj.insert("host_id".to_owned(), json!(TARGET_HOST));
    }
    params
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

fn wait_for_completed_message_id(
    world: &mut SimWorld,
    thread_id: &str,
    msg_id: &str,
) -> Result<()> {
    let raw_target = unqualified_entity_id(msg_id);
    let start_ms = world.elapsed_ms();
    loop {
        let msgs = list_thread_messages(world, thread_id)?;
        if msgs.iter().any(|m| {
            unqualified_entity_id(&m.id) == raw_target && m.status == ChatMessageStatus::Completed
        }) {
            return Ok(());
        }
        if world.elapsed_ms().saturating_sub(start_ms) >= 10_000 {
            bail!("timed out waiting for completed message {msg_id} on {thread_id}");
        }
        world.advance(Duration::from_millis(50))?;
    }
}

fn vault_keys_for_account(world: &SimWorld, account_id: &str) -> Result<Vec<String>> {
    let home = &world.servers[TARGET_HOST].home;
    let conn = rusqlite::Connection::open(home.join("canban.sqlite"))?;
    let mut stmt = conn.prepare(
        "SELECT key FROM vault_entries \
         WHERE namespace = 'channel_account' AND scope = ?1 \
         ORDER BY key ASC",
    )?;
    let rows = stmt
        .query_map([account_id], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn verify_pure_parsers_and_feishu_proto3() -> Result<()> {
    // 1. Discord `MESSAGE_CREATE` parser
    let discord_guild_payload = json!({
        "id": "1234567890123456789",
        "channel_id": "9876543210",
        "guild_id": "5555555555",
        "content": "Hey <@111222333> please check status",
        "author": {
            "id": "444555666",
            "username": "alice_dc",
            "global_name": "Alice Discord",
            "bot": false
        },
        "mentions": [{ "id": "111222333" }],
        "referenced_message": {
            "id": "1234567890123456700",
            "author": { "id": "111222333" }
        }
    });
    let dc_ev =
        parse_discord_message_create("acc-dc", Some("111222333"), 10, &discord_guild_payload)
            .context("expected valid Discord guild MESSAGE_CREATE to parse")?;
    ensure!(
        dc_ev.platform == ChannelPlatform::Discord
            && dc_ev.account_id == "acc-dc"
            && dc_ev.chat_id == "9876543210"
            && dc_ev.is_group
            && dc_ev.mentions_bot
            && dc_ev.reply_to_bot
            && !dc_ev.sender_is_bot
            && dc_ev.sender_display_name == "Alice Discord"
            && dc_ev.received_at_ms > 1_420_070_400_000,
        "unexpected parsed Discord guild event: {dc_ev:?}"
    );

    // Discord DM (no guild_id)
    let discord_dm_payload = json!({
        "id": "1234567890123456790",
        "channel_id": "dm-chan-1",
        "content": "Direct ping",
        "author": { "id": "444555666", "username": "alice_dc" }
    });
    let dc_dm = parse_discord_message_create("acc-dc", Some("111222333"), 11, &discord_dm_payload)
        .context("expected valid Discord DM to parse")?;
    ensure!(
        !dc_dm.is_group && !dc_dm.mentions_bot && dc_dm.text == "Direct ping",
        "unexpected Discord DM event: {dc_dm:?}"
    );

    // Discord self-message filtered out
    let discord_self = json!({
        "id": "1234567890123456791",
        "channel_id": "9876543210",
        "content": "My own echo",
        "author": { "id": "111222333", "username": "self_bot", "bot": true }
    });
    ensure!(
        parse_discord_message_create("acc-dc", Some("111222333"), 12, &discord_self).is_none(),
        "Discord self-message must be ignored"
    );

    // Discord other-bot message sets sender_is_bot & bot_hop_count
    let discord_other_bot = json!({
        "id": "1234567890123456792",
        "channel_id": "9876543210",
        "guild_id": "5555555555",
        "content": "<@!111222333> ping",
        "author": { "id": "999888777", "username": "other_bot", "bot": true }
    });
    let dc_bot = parse_discord_message_create("acc-dc", Some("111222333"), 13, &discord_other_bot)
        .context("expected other-bot Discord message to parse")?;
    ensure!(
        dc_bot.sender_is_bot && dc_bot.bot_hop_count == 1 && dc_bot.mentions_bot,
        "expected sender_is_bot=true, bot_hop_count=1, mentions_bot=true: {dc_bot:?}"
    );

    // 2. Slack Socket Mode `events_api` parser
    let slack_channel_env = json!({
        "envelope_id": "env-1",
        "type": "events_api",
        "payload": {
            "event": {
                "type": "app_mention",
                "user": "U12345",
                "channel": "C99999",
                "channel_type": "channel",
                "ts": "1700000123.456789",
                "thread_ts": "1700000100.000100",
                "text": "<@UBOT01> deploy summary"
            }
        }
    });
    let sl_ev = parse_slack_event_envelope("acc-sl", Some("UBOT01"), 20, &slack_channel_env)
        .context("expected valid Slack app_mention envelope to parse")?;
    ensure!(
        sl_ev.platform == ChannelPlatform::Slack
            && sl_ev.chat_id == "C99999"
            && sl_ev.topic_id.as_deref() == Some("1700000100.000100")
            && sl_ev.is_group
            && sl_ev.mentions_bot
            && sl_ev.sender_user_id == "U12345"
            && sl_ev.received_at_ms == 1_700_000_123_456,
        "unexpected parsed Slack channel event: {sl_ev:?}"
    );

    // Slack DM (`channel_type: "im"`)
    let slack_dm_env = json!({
        "type": "events_api",
        "payload": {
            "event": {
                "type": "message",
                "user": "U12345",
                "channel": "D77777",
                "channel_type": "im",
                "ts": "1700000200.000000",
                "text": "hello dm"
            }
        }
    });
    let sl_dm = parse_slack_event_envelope("acc-sl", Some("UBOT01"), 21, &slack_dm_env)
        .context("expected valid Slack DM envelope to parse")?;
    ensure!(
        !sl_dm.is_group && !sl_dm.mentions_bot && sl_dm.topic_id.is_none(),
        "unexpected Slack DM event: {sl_dm:?}"
    );

    // Slack bot_id / subtype / self filtered out
    let slack_bot_msg = json!({
        "type": "events_api",
        "payload": {
            "event": {
                "type": "message",
                "user": "U99999",
                "bot_id": "B99999",
                "channel": "C99999",
                "ts": "1700000201.000000",
                "text": "bot echo"
            }
        }
    });
    ensure!(
        parse_slack_event_envelope("acc-sl", Some("UBOT01"), 22, &slack_bot_msg).is_none(),
        "Slack bot_id message must be ignored"
    );
    let slack_changed_subtype = json!({
        "type": "events_api",
        "payload": {
            "event": {
                "type": "message",
                "subtype": "message_changed",
                "user": "U12345",
                "channel": "C99999",
                "ts": "1700000202.000000",
                "text": "edited"
            }
        }
    });
    ensure!(
        parse_slack_event_envelope("acc-sl", Some("UBOT01"), 23, &slack_changed_subtype).is_none(),
        "Slack message_changed subtype must be ignored"
    );

    // 2b. Slack `edit_message` payload construction MUST truncate oversized multi-byte UTF-8 text to `SLACK_MAX_CHARS`
    let oversized_slack_text: String = "🚀日本語abc".repeat(600); // 7 chars * 600 = 4200 chars > SLACK_MAX_CHARS (3900)
    ensure!(
        oversized_slack_text.chars().count() > SLACK_MAX_CHARS,
        "test Slack edit text must exceed SLACK_MAX_CHARS"
    );
    let slack_edit_payload = build_slack_edit_payload(&OutboundEdit {
        chat_id: "C99999".to_owned(),
        message_id: "1700000123.456789".to_owned(),
        text: oversized_slack_text.clone(),
        parse_mode: None,
    });
    let truncated_slack_text = slack_edit_payload["text"]
        .as_str()
        .context("Slack edit payload missing text field")?;
    ensure!(
        slack_edit_payload["channel"].as_str() == Some("C99999")
            && slack_edit_payload["ts"].as_str() == Some("1700000123.456789")
            && truncated_slack_text.chars().count() <= SLACK_MAX_CHARS
            && truncated_slack_text.chars().count() == SLACK_MAX_CHARS
            && oversized_slack_text.starts_with(truncated_slack_text),
        "Slack edit_message payload must truncate oversized UTF-8 text to SLACK_MAX_CHARS ({SLACK_MAX_CHARS}), got {} chars",
        truncated_slack_text.chars().count()
    );
    let short_slack_text = "Short 🚀 update";
    let short_slack_payload = build_slack_edit_payload(&OutboundEdit {
        chat_id: "C99999".to_owned(),
        message_id: "1700000123.456789".to_owned(),
        text: short_slack_text.to_owned(),
        parse_mode: None,
    });
    ensure!(
        short_slack_payload["text"].as_str() == Some(short_slack_text),
        "Slack edit_message payload must preserve short UTF-8 text verbatim"
    );

    // 3. Feishu v2 `im.message.receive_v1` parser
    let feishu_group_payload = json!({
        "header": {
            "event_type": "im.message.receive_v1",
            "create_time": "1700000300000"
        },
        "event": {
            "sender": {
                "sender_type": "user",
                "sender_id": { "open_id": "ou_sender_1" }
            },
            "message": {
                "chat_id": "oc_group_1",
                "message_id": "om_msg_1",
                "root_id": "om_root_1",
                "chat_type": "group",
                "create_time": "1700000300123",
                "content": "{\"text\":\"@_user_1 summarize release\"}",
                "mentions": [{
                    "key": "@_user_1",
                    "id": { "open_id": "ou_bot_feishu" }
                }]
            }
        }
    });
    let fs_ev =
        parse_feishu_event_payload("acc-fs", Some("ou_bot_feishu"), 30, &feishu_group_payload)
            .context("expected valid Feishu group event to parse")?;
    ensure!(
        fs_ev.platform == ChannelPlatform::Feishu
            && fs_ev.chat_id == "oc_group_1"
            && fs_ev.topic_id.as_deref() == Some("om_root_1")
            && fs_ev.is_group
            && fs_ev.mentions_bot
            && fs_ev.sender_user_id == "ou_sender_1"
            && fs_ev.text == "@_user_1 summarize release"
            && fs_ev.received_at_ms == 1_700_000_300_123,
        "unexpected parsed Feishu event: {fs_ev:?}"
    );

    // Feishu app self-message filtered out
    let feishu_app_sender = json!({
        "header": { "event_type": "im.message.receive_v1" },
        "event": {
            "sender": { "sender_type": "app", "sender_id": { "open_id": "ou_bot_feishu" } },
            "message": {
                "chat_id": "oc_group_1",
                "message_id": "om_msg_2",
                "chat_type": "group",
                "content": "{\"text\":\"echo\"}"
            }
        }
    });
    ensure!(
        parse_feishu_event_payload("acc-fs", Some("ou_bot_feishu"), 31, &feishu_app_sender)
            .is_none(),
        "Feishu sender_type=app must be ignored"
    );

    // 4. Feishu proto3 `pbbp2.Frame` round-trip, unknown field skipping, and malformed error handling
    let original = FeishuWsFrame {
        seq_id: 42_001,
        log_id: 9_876_543_210,
        service: 33554432,
        method: 1,
        headers: vec![
            ("type".to_owned(), "event".to_owned()),
            ("message_id".to_owned(), "om_proto_1".to_owned()),
            ("sum".to_owned(), "1".to_owned()),
        ],
        payload_encoding: "utf-8".to_owned(),
        payload_type: "application/json".to_owned(),
        payload: br#"{"header":{"event_type":"im.message.receive_v1"}}"#.to_vec(),
        log_id_new: "log-new-123".to_owned(),
    };
    let mut wire = encode_pbbp2_frame(&original);
    let decoded = decode_pbbp2_frame(&wire).context("pbbp2 round-trip decode failed")?;
    ensure!(
        decoded == original,
        "Feishu pbbp2 round-trip mismatch: decoded={decoded:?}, original={original:?}"
    );

    // Append unknown fields with valid proto3 wire types (0=varint, 1=64-bit, 2=len-delimited, 5=32-bit).
    // Field 15 wire_type 0 (tag = (15 << 3) | 0 = 0x78), varint = 7
    wire.extend_from_slice(&[0x78, 0x07]);
    // Field 14 wire_type 1 (tag = (14 << 3) | 1 = 0x71), 8 bytes fixed64
    wire.push(0x71);
    wire.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    // Field 13 wire_type 2 (tag = (13 << 3) | 2 = 0x6A), len=3, "abc"
    wire.extend_from_slice(&[0x6A, 0x03, b'a', b'b', b'c']);
    // Field 12 wire_type 5 (tag = (12 << 3) | 5 = 0x65), 4 bytes fixed32
    wire.push(0x65);
    wire.extend_from_slice(&[9, 10, 11, 12]);
    let decoded_with_unknowns =
        decode_pbbp2_frame(&wire).context("pbbp2 decode must skip valid unknown proto3 fields")?;
    ensure!(
        decoded_with_unknowns == original,
        "pbbp2 decode with unknown fields altered frame: {decoded_with_unknowns:?}"
    );

    // Unsupported wire type 3 (start group) -> must error cleanly
    let bad_wire_type = vec![(10 << 3) | 3];
    ensure!(
        decode_pbbp2_frame(&bad_wire_type).is_err(),
        "unsupported proto3 wire type 3 must return Err"
    );
    // Unsupported wire type 6 -> must error cleanly
    let bad_wire_type_6 = vec![(10 << 3) | 6];
    ensure!(
        decode_pbbp2_frame(&bad_wire_type_6).is_err(),
        "unsupported proto3 wire type 6 must return Err"
    );
    // Field number 0 -> must error cleanly
    ensure!(
        decode_pbbp2_frame(&[0x00, 0x01]).is_err(),
        "proto3 field number 0 must return Err"
    );
    // Truncated varint (continuation bit set at EOF) -> must error cleanly
    ensure!(
        decode_pbbp2_frame(&[0x08, 0x80]).is_err(),
        "truncated proto3 varint must return Err"
    );
    // Truncated length-delimited payload (claims 10 bytes, only 2 present) -> must error cleanly
    ensure!(
        decode_pbbp2_frame(&[(8 << 3) | 2, 10, b'h', b'i']).is_err(),
        "truncated proto3 length-delimited field must return Err"
    );

    Ok(())
}

/// Wire-level deterministic ACP transport advertising effort-suffixed `gemini-4-neon-*`,
/// `gemini-4-hydrogen-*`, `gemini-pro-orchestrator*`, and fixed-tier `gpt-oss-120b-medium`
/// for `Agy` (and an unadvertised-effort `pi-default` model for `Pi`), while recording every
/// `AcpLaunchConfig` and `session/set_model` `modelId` received by the fake agent.
#[derive(Clone, Default)]
struct AgyEffortVariantsTransport {
    set_model_calls: Arc<Mutex<Vec<String>>>,
    launched_configs: Arc<Mutex<Vec<AcpLaunchConfig>>>,
}

impl AgyEffortVariantsTransport {
    fn set_model_calls(&self) -> Vec<String> {
        self.set_model_calls.lock().unwrap().clone()
    }

    fn launched_configs(&self) -> Vec<AcpLaunchConfig> {
        self.launched_configs.lock().unwrap().clone()
    }
}

impl AgentTransport for AgyEffortVariantsTransport {
    fn backend_name(&self) -> &str {
        "sim-agy-effort-variants"
    }

    fn connect(
        &self,
        config: &AcpLaunchConfig,
    ) -> BoxFuture<'_, Result<Arc<dyn StructuredSession>>> {
        // [B-INTERNAL] Simulated local ACP child-process stdio pipes for deterministic fake transport.
        let (client_rx, mut agent_tx) = tokio::io::duplex(4096); // [B-INTERNAL]
        let (agent_rx, client_tx) = tokio::io::duplex(4096); // [B-INTERNAL]
        let recorded = Arc::clone(&self.set_model_calls);
        let backend = config.backend;
        self.launched_configs.lock().unwrap().push(config.clone());

        tokio::spawn(async move {
            let mut reader = BufReader::new(agent_rx);
            let mut line = String::new();
            let mut turn_idx: u64 = 0;

            loop {
                line.clear();
                let Ok(n) = reader.read_line(&mut line).await else {
                    break;
                };
                if n == 0 {
                    break;
                }
                let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                let Some(method) = msg.get("method").and_then(Value::as_str) else {
                    continue;
                };
                let id = msg.get("id").cloned();
                let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

                let mut frames: Vec<Value> = Vec::new();
                match method {
                    "initialize" => {
                        if let Some(req_id) = id {
                            frames.push(json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": {
                                    "protocolVersion": ACP_PROTOCOL_VERSION,
                                    "agentCapabilities": {
                                        "loadSession": true,
                                        "promptCapabilities": { "image": true },
                                    },
                                    "agentInfo": {
                                        "name": "sim-agy-effort-variants",
                                        "version": "sim-1.0",
                                    },
                                    "authMethods": [],
                                }
                            }));
                        }
                    }
                    "session/new" => {
                        if let Some(req_id) = id {
                            let models_payload = if backend == AcpBackendKind::Pi {
                                json!({
                                    "currentModelId": "pi-default",
                                    "availableModels": [
                                        { "modelId": "pi-default", "name": "Pi Default" }
                                    ]
                                })
                            } else if backend == AcpBackendKind::Codex {
                                json!({
                                    "currentModelId": "gpt-5.4",
                                    "currentReasoningEffort": "medium",
                                    "availableModels": [
                                        {
                                            "modelId": "gpt-5.4",
                                            "name": "GPT-5.4",
                                            "supportedReasoningEfforts": ["low", "medium", "high", "xhigh"],
                                            "defaultReasoningEffort": "medium"
                                        },
                                        {
                                            "modelId": "o4-mini",
                                            "name": "o4-mini",
                                            "supportedReasoningEfforts": ["low", "high"],
                                            "defaultReasoningEffort": "low"
                                        }
                                    ]
                                })
                            } else {
                                json!({
                                    "currentModelId": "gemini-4-neon-medium",
                                    "availableModels": [
                                        { "modelId": "gemini-4-neon-low", "name": "Gemini 4 Neon (Low)" },
                                        { "modelId": "gemini-4-neon-medium", "name": "Gemini 4 Neon (Medium)" },
                                        { "modelId": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)" },
                                        { "modelId": "gemini-4-neon-xhigh", "name": "Gemini 4 Neon (XHigh)" },
                                        { "modelId": "gemini-4-carbon-medium", "name": "Gemini 4 Carbon (Medium)" },
                                        { "modelId": "gemini-4-carbon-high", "name": "Gemini 4 Carbon (High)" },
                                        { "modelId": "gemini-helium-medium", "name": "Gemini Helium (Medium)" },
                                        { "modelId": "gemini-helium-high", "name": "Gemini Helium (High)" },
                                        { "modelId": "gemini-4-hydrogen-medium", "name": "Gemini 4 Hydrogen (Medium)" },
                                        { "modelId": "gemini-4-hydrogen-high", "name": "Gemini 4 Hydrogen (High)" },
                                        { "modelId": "gemini-4-hydrogen-xhigh", "name": "Gemini 4 Hydrogen (XHigh)" },
                                        { "modelId": "gemini-pro-orchestrator", "name": "Gemini Pro Orchestrator" },
                                        { "modelId": "gemini-pro-orchestrator-neon", "name": "Gemini Pro Orchestrator (Neon)" },
                                        { "modelId": "gpt-oss-120b-medium", "name": "GPT-OSS 120B (Medium)" }
                                    ]
                                })
                            };
                            frames.push(json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": {
                                    "sessionId": format!("sim-{}-effort-sess-1", backend.as_str()),
                                    "models": models_payload,
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "accept-edits", "name": "Accept edits" },
                                            { "id": "auto", "name": "Auto" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    }
                                }
                            }));
                        }
                    }
                    "session/set_model" => {
                        if let Some(model_id) = params.get("modelId").and_then(Value::as_str) {
                            recorded.lock().unwrap().push(model_id.to_owned());
                        }
                        if let Some(req_id) = id {
                            frames.push(json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": {}
                            }));
                        }
                    }
                    "session/set_mode" => {
                        if let Some(req_id) = id {
                            frames.push(json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": {}
                            }));
                        }
                    }
                    "session/prompt" => {
                        turn_idx += 1;
                        let sid = params
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .unwrap_or("sim-agy-effort-sess-1");
                        frames.push(json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": {
                                        "type": "text",
                                        "text": format!("Agy effort-resolved reply #{turn_idx}.")
                                    }
                                }
                            }
                        }));
                        if let Some(req_id) = id {
                            frames.push(json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": { "stopReason": "end_turn" }
                            }));
                        }
                    }
                    _ => {
                        if let Some(req_id) = id {
                            frames.push(json!({
                                "jsonrpc": JSONRPC_VERSION,
                                "id": req_id,
                                "result": {}
                            }));
                        }
                    }
                }

                for frame in frames {
                    let Ok(mut bytes) = serde_json::to_vec(&frame) else {
                        break;
                    };
                    bytes.push(b'\n');
                    if agent_tx.write_all(&bytes).await.is_err() || agent_tx.flush().await.is_err()
                    {
                        return;
                    }
                }
            }
        });

        let client = Arc::new(AcpStdioClient::new(client_rx, client_tx));
        Box::pin(async move { Ok(client as Arc<dyn StructuredSession>) })
    }
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "channel_multiplatform_and_acp_mode");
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

        // =========================================================================
        // Part 1: Pure Platform Parsers & Feishu Proto3 Codec
        // =========================================================================
        verify_pure_parsers_and_feishu_proto3()?;
        world.hit("channel.parsers_and_feishu_proto3_verified");

        // =========================================================================
        // Part 2: Multi-Platform Channel Lifecycle (Discord, Slack, Feishu) + Vault
        // =========================================================================
        // Negative credential validation checks
        ensure!(
            world
                .client_call(
                    "channel.account.verify",
                    json!({ "host_id": TARGET_HOST, "platform": "slack", "token": "xoxb-missing-app-token" }),
                    None,
                )
                .is_err(),
            "Slack verify without app_token must be rejected"
        );
        ensure!(
            world
                .client_call(
                    "channel.account.verify",
                    json!({ "host_id": TARGET_HOST, "platform": "feishu", "app_id": "cli_missing_secret" }),
                    None,
                )
                .is_err(),
            "Feishu verify without app_secret must be rejected"
        );
        ensure!(
            world
                .client_call(
                    "channel.account.create",
                    json!({
                        "host_id": TARGET_HOST,
                        "platform": "discord",
                        "name": "Missing Token Discord",
                        "default_bot_id": MAIN_BOT_ID,
                    }),
                    None,
                )
                .is_err(),
            "Discord create without bot_token must be rejected"
        );

        let multi_bot_res = world.client_call(
            "bot.create",
            json!({
                "host_id": TARGET_HOST,
                "name": "MultiChannel Bot",
                "slug": format!("multichannel-bot-{seed}"),
                "scope": "specialist",
            }),
            None,
        )?;
        let multi_bot_id = unqualified_entity_id(
            multi_bot_res["bot"]["id"]
                .as_str()
                .context("multi_bot id missing")?,
        )
        .to_owned();

        // Exercise Discord, Slack, and Feishu end-to-end: verify -> create -> vault check ->
        // bind -> inbound -> bot turn -> outbound reply -> delete -> vault cleanup check.
        struct PlatformCase {
            platform: ChannelPlatform,
            platform_str: &'static str,
            name: &'static str,
            verify_params: Value,
            create_params: Value,
            raw_secrets: Vec<&'static str>,
            expected_vault_keys: Vec<&'static str>,
            chat_id: &'static str,
            topic_id: Option<&'static str>,
            is_group: bool,
            update_id: i64,
        }

        let cases = vec![
            PlatformCase {
                platform: ChannelPlatform::Discord,
                platform_str: "discord",
                name: "Sim Discord Gateway",
                verify_params: json!({
                    "platform": "discord",
                    "token": "MTIzNDU2Nzg5.secret-discord-token-xyz",
                }),
                create_params: json!({
                    "platform": "discord",
                    "name": "Sim Discord Gateway",
                    "token": "MTIzNDU2Nzg5.secret-discord-token-xyz",
                    "default_bot_id": MAIN_BOT_ID,
                    "policy": {
                        "dm_policy": "pairing",
                        "dm_scope": "per_peer",
                        "group_policy": "open",
                        "group_sender_policy": "everyone_untrusted",
                        "group_trigger": "mention_only",
                        "owner_user_ids": ["dc-owner-1"],
                    },
                }),
                raw_secrets: vec!["MTIzNDU2Nzg5.secret-discord-token-xyz"],
                expected_vault_keys: vec!["bot_token"],
                chat_id: "dc-chan-100",
                topic_id: None,
                is_group: false,
                update_id: 501,
            },
            PlatformCase {
                platform: ChannelPlatform::Slack,
                platform_str: "slack",
                name: "Sim Slack Socket Mode",
                verify_params: json!({
                    "platform": "slack",
                    "bot_token": "xoxb-secret-slack-bot-token-123",
                    "app_token": "xapp-secret-slack-app-token-456",
                }),
                create_params: json!({
                    "platform": "slack",
                    "name": "Sim Slack Socket Mode",
                    "bot_token": "xoxb-secret-slack-bot-token-123",
                    "app_token": "xapp-secret-slack-app-token-456",
                    "default_bot_id": MAIN_BOT_ID,
                    "policy": {
                        "dm_policy": "pairing",
                        "dm_scope": "per_peer",
                        "group_policy": "open",
                        "group_sender_policy": "everyone_untrusted",
                        "group_trigger": "mention_only",
                        "owner_user_ids": ["sl-owner-1"],
                    },
                }),
                raw_secrets: vec![
                    "xoxb-secret-slack-bot-token-123",
                    "xapp-secret-slack-app-token-456",
                ],
                expected_vault_keys: vec!["app_token", "bot_token"],
                chat_id: "C-SL-200",
                topic_id: Some("1700000100.000100"),
                is_group: true,
                update_id: 502,
            },
            PlatformCase {
                platform: ChannelPlatform::Feishu,
                platform_str: "feishu",
                name: "Sim Feishu LongConn",
                verify_params: json!({
                    "platform": "feishu",
                    "app_id": "cli_a1b2c3d4e5",
                    "app_secret": "feishu-super-secret-value-789",
                }),
                create_params: json!({
                    "platform": "feishu",
                    "name": "Sim Feishu LongConn",
                    "app_id": "cli_a1b2c3d4e5",
                    "app_secret": "feishu-super-secret-value-789",
                    "default_bot_id": MAIN_BOT_ID,
                    "policy": {
                        "dm_policy": "pairing",
                        "dm_scope": "per_peer",
                        "group_policy": "open",
                        "group_sender_policy": "everyone_untrusted",
                        "group_trigger": "mention_only",
                        "owner_user_ids": ["fs-owner-1"],
                    },
                }),
                raw_secrets: vec!["feishu-super-secret-value-789"],
                expected_vault_keys: vec!["app_secret"],
                chat_id: "oc_fs_300",
                topic_id: Some("om_root_300"),
                is_group: true,
                update_id: 503,
            },
        ];

        for case in &cases {
            let verify_res = world.client_call(
                "channel.account.verify",
                with_target_host(case.verify_params.clone()),
                None,
            )?;
            ensure!(
                verify_res["ok"].as_bool() == Some(true)
                    && verify_res["bot_user_id"].as_str().is_some(),
                "{} verify failed: {verify_res}",
                case.platform_str
            );

            let created = world.client_call(
                "channel.account.create",
                with_target_host(case.create_params.clone()),
                None,
            )?;
            let acc = &created["account"];
            let account_id = unqualified_entity_id(
                acc["id"]
                    .as_str()
                    .context("created channel account id missing")?,
            )
            .to_owned();
            ensure!(
                acc["platform"].as_str() == Some(case.platform_str)
                    && acc["status"].as_str() == Some("connected")
                    && acc["name"].as_str() == Some(case.name),
                "unexpected {} created account summary: {acc}",
                case.platform_str
            );

            // Check platform-specific hints & zero plaintext secrets in summary/list/snapshot.
            match case.platform {
                ChannelPlatform::Discord => {
                    ensure!(
                        acc["token_hint"].as_str().is_some_and(|h| !h.is_empty())
                            && acc["app_token_hint"].is_null()
                            && acc["app_secret_hint"].is_null(),
                        "unexpected Discord hints: {acc}"
                    );
                }
                ChannelPlatform::Slack => {
                    ensure!(
                        acc["token_hint"].as_str().is_some_and(|h| !h.is_empty())
                            && acc["app_token_hint"]
                                .as_str()
                                .is_some_and(|h| !h.is_empty()),
                        "unexpected Slack hints: {acc}"
                    );
                }
                ChannelPlatform::Feishu => {
                    ensure!(
                        acc["app_id"].as_str() == Some("cli_a1b2c3d4e5")
                            && acc["app_secret_hint"]
                                .as_str()
                                .is_some_and(|h| !h.is_empty())
                            && acc["token_hint"].is_null(),
                        "unexpected Feishu hints: {acc}"
                    );
                }
                ChannelPlatform::Telegram => {}
            }

            let summary_json = serde_json::to_string(acc)?;
            let list_json = serde_json::to_string(&world.client_call(
                "channel.account.list",
                json!({ "host_id": TARGET_HOST }),
                None,
            )?)?;
            let snap_json = serde_json::to_string(&world.server(TARGET_HOST).unwrap().snapshot()?)?;
            for secret in &case.raw_secrets {
                ensure!(
                    !summary_json.contains(secret)
                        && !list_json.contains(secret)
                        && !snap_json.contains(secret),
                    "raw {} secret leaked into ChannelAccountSummary/list/Snapshot!",
                    case.platform_str
                );
            }

            // Verify encrypted vault rows exist for this account.
            let stored_keys = vault_keys_for_account(world, &account_id)?;
            ensure!(
                stored_keys == case.expected_vault_keys,
                "unexpected vault keys for {} ({account_id}): got {stored_keys:?}, expected {:?}",
                case.platform_str,
                case.expected_vault_keys
            );

            // Verify SimChannelTransport recorded credentials passed to factory::build.
            let builds = channel.recorded_builds_for(&account_id);
            ensure!(
                builds.iter().any(|b| b.platform == case.platform),
                "SimChannelTransport did not record build for {} ({account_id})",
                case.platform_str
            );

            // Bind custom bot -> send owner DM -> bot turn -> outbound reply.
            world.client_call(
                "channel.binding.upsert",
                json!({
                    "host_id": TARGET_HOST,
                    "account_id": account_id,
                    "bot_id": multi_bot_id,
                    "kind": "account",
                }),
                None,
            )?;

            let owner_id = match case.platform {
                ChannelPlatform::Discord => "dc-owner-1",
                ChannelPlatform::Slack => "sl-owner-1",
                ChannelPlatform::Feishu => "fs-owner-1",
                ChannelPlatform::Telegram => "tg-owner-1",
            };
            let reply_text = format!("**{}** reply ok", case.platform_str);
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": reply_text }
                })],
                ..SimAcpScriptedTurn::default()
            });

            let outbound_before = channel.recorded_for(&account_id).len();
            let now_ms = world.server(TARGET_HOST).unwrap().now_ms();
            channel.push_inbound(InboundEvent {
                update_id: case.update_id,
                account_id: account_id.clone(),
                platform: case.platform,
                chat_id: case.chat_id.to_owned(),
                topic_id: case.topic_id.map(str::to_owned),
                chat_title: case.is_group.then(|| format!("{} Room", case.platform_str)),
                is_group: case.is_group,
                message_id: format!("in-{}-1", case.platform_str),
                sender_user_id: owner_id.to_owned(),
                sender_username: Some(owner_id.to_owned()),
                sender_display_name: owner_id.to_owned(),
                sender_is_bot: false,
                bot_hop_count: 0,
                mentions_bot: case.is_group,
                reply_to_bot: false,
                text: format!("Ping over {}", case.platform_str),
                received_at_ms: now_ms,
            });

            ensure!(
                world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1,
                "expected 1 inbound update polled for {}",
                case.platform_str
            );
            let target_thread =
                channel_thread_id(&account_id, &multi_bot_id, case.chat_id, case.topic_id);
            wait_for_completed_assistant_count(world, &target_thread, 1)?;
            world.wait_until(5_000, |_| {
                Ok(channel.recorded_for(&account_id).len() > outbound_before)
            })?;

            let ops = channel.recorded_for(&account_id);
            let last_op = ops.last().context("outbound reply missing")?;
            ensure!(
                last_op.platform == case.platform
                    && last_op.chat_id == case.chat_id
                    && last_op.topic_id.as_deref() == case.topic_id
                    && last_op.parse_mode.is_none()
                    && last_op.text.contains(case.platform_str),
                "unexpected {} outbound reply op: {last_op:?}",
                case.platform_str
            );

            // Second poll on the same account must reuse cached live transport (zero extra builds).
            let builds_after_first = channel.recorded_builds_for(&account_id).len();
            ensure!(
                world.server(TARGET_HOST).unwrap().poll_channels_once()? == 0,
                "expected 0 updates on idle second poll for {}",
                case.platform_str
            );
            ensure!(
                channel.recorded_builds_for(&account_id).len() == builds_after_first,
                "cached {} transport must be reused across poll cycles without rebuilding",
                case.platform_str
            );

            // Delete account and verify ALL vault entries are cleaned up.
            world.client_call(
                "channel.account.delete",
                json!({ "host_id": TARGET_HOST, "account_id": account_id }),
                None,
            )?;
            let remaining_keys = vault_keys_for_account(world, &account_id)?;
            ensure!(
                remaining_keys.is_empty(),
                "vault secrets were not cleaned up on {} account delete: {remaining_keys:?}",
                case.platform_str
            );
        }

        oracle.check_step_invariants(world)?;
        world.hit("channel.multiplatform_lifecycle_and_vault_verified");

        // =========================================================================
        // Part 2b: Multi-Platform Long-Reply Protocol Compliance, Inbound Dedup,
        //          and Telegram HTML Parse-Error Fallback (Zero Duplication)
        // =========================================================================
        let mut long_reply = String::from(
            "**Release Summary 🚀** — *verified status* (`x < y && y > 0`) — [Canban Docs](https://canban.dev/docs?a=1&b=2) — 日本語テスト 🦀🔥\n\n",
        );
        for sec in 0..8 {
            long_reply.push_str(&format!(
                "**SECTION_{sec:02}** — *check* <tag_{sec} & ok> 🦀🔥 日本語\n```rust\n"
            ));
            for line in 0..10 {
                long_reply.push_str(&format!(
                    "fn verify_{sec:02}_{line:02}(value: usize) {{ let label = \"section_{sec:02}_line_{line:02}_🦀🔥日本語\"; assert!(value != 0 && !label.is_empty()); }}\n"
                ));
            }
            long_reply.push_str("```\n\n");
        }
        long_reply.push_str(
            "**SECTION_END** — [Final Report](https://canban.dev/report?ok=1&done=true) 🦀\n",
        );
        ensure!(
            long_reply.chars().count() > 4_500 && utf16_len(&long_reply) > 4_500,
            "long reply fixture must exceed 4,500 chars and 4,500 UTF-16 units (chars={}, utf16={})",
            long_reply.chars().count(),
            utf16_len(&long_reply)
        );

        struct ProtocolCase {
            platform: ChannelPlatform,
            platform_str: &'static str,
            create_params: Value,
            chat_id: &'static str,
            topic_id: Option<&'static str>,
            owner_id: &'static str,
            update_id: i64,
            expected_min_chunks: usize,
        }

        let proto_cases = vec![
            ProtocolCase {
                platform: ChannelPlatform::Telegram,
                platform_str: "telegram",
                create_params: json!({
                    "platform": "telegram",
                    "name": "Proto Telegram",
                    "token": "7888888:AAH-proto-tg-token-111",
                    "default_bot_id": multi_bot_id,
                    "policy": {
                        "dm_policy": "pairing",
                        "dm_scope": "per_peer",
                        "owner_user_ids": ["proto-tg-owner"],
                    },
                }),
                chat_id: "proto-tg-chat",
                topic_id: None,
                owner_id: "proto-tg-owner",
                update_id: 551,
                expected_min_chunks: 2,
            },
            ProtocolCase {
                platform: ChannelPlatform::Discord,
                platform_str: "discord",
                create_params: json!({
                    "platform": "discord",
                    "name": "Proto Discord",
                    "token": "MTIz-proto-dc-token-222",
                    "default_bot_id": multi_bot_id,
                    "policy": {
                        "dm_policy": "pairing",
                        "dm_scope": "per_peer",
                        "owner_user_ids": ["proto-dc-owner"],
                    },
                }),
                chat_id: "proto-dc-chat",
                topic_id: None,
                owner_id: "proto-dc-owner",
                update_id: 552,
                expected_min_chunks: 3,
            },
            ProtocolCase {
                platform: ChannelPlatform::Slack,
                platform_str: "slack",
                create_params: json!({
                    "platform": "slack",
                    "name": "Proto Slack",
                    "bot_token": "xoxb-proto-sl-bot-token-333",
                    "app_token": "xapp-proto-sl-app-token-444",
                    "default_bot_id": multi_bot_id,
                    "policy": {
                        "dm_policy": "pairing",
                        "dm_scope": "per_peer",
                        "owner_user_ids": ["proto-sl-owner"],
                    },
                }),
                chat_id: "C-PROTO-SL",
                topic_id: None,
                owner_id: "proto-sl-owner",
                update_id: 553,
                expected_min_chunks: 2,
            },
            ProtocolCase {
                platform: ChannelPlatform::Feishu,
                platform_str: "feishu",
                create_params: json!({
                    "platform": "feishu",
                    "name": "Proto Feishu",
                    "app_id": "cli_proto_feishu_555",
                    "app_secret": "feishu-proto-app-secret-555",
                    "default_bot_id": multi_bot_id,
                    "policy": {
                        "dm_policy": "pairing",
                        "dm_scope": "per_peer",
                        "owner_user_ids": ["proto-fs-owner"],
                    },
                }),
                chat_id: "oc_proto_fs",
                topic_id: None,
                owner_id: "proto-fs-owner",
                update_id: 554,
                expected_min_chunks: 2,
            },
        ];

        let mut proto_account_ids: Vec<(ChannelPlatform, String)> = Vec::new();
        for pcase in &proto_cases {
            let created = world.client_call(
                "channel.account.create",
                with_target_host(pcase.create_params.clone()),
                None,
            )?;
            let account_id = unqualified_entity_id(
                created["account"]["id"]
                    .as_str()
                    .context("proto channel account id missing")?,
            )
            .to_owned();
            proto_account_ids.push((pcase.platform, account_id.clone()));

            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": long_reply }
                })],
                ..SimAcpScriptedTurn::default()
            });

            let inbound_ev = InboundEvent {
                update_id: pcase.update_id,
                account_id: account_id.clone(),
                platform: pcase.platform,
                chat_id: pcase.chat_id.to_owned(),
                topic_id: pcase.topic_id.map(str::to_owned),
                chat_title: None,
                is_group: false,
                message_id: format!("proto-in-{}-1", pcase.platform_str),
                sender_user_id: pcase.owner_id.to_owned(),
                sender_username: Some(pcase.owner_id.to_owned()),
                sender_display_name: pcase.owner_id.to_owned(),
                sender_is_bot: false,
                bot_hop_count: 0,
                mentions_bot: false,
                reply_to_bot: false,
                text: format!("Send long formatted report over {}", pcase.platform_str),
                received_at_ms: world.server(TARGET_HOST).unwrap().now_ms(),
            };

            let before_count = channel.recorded_for(&account_id).len();
            channel.push_inbound(inbound_ev.clone());
            ensure!(
                world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1,
                "expected 1 inbound update polled for {} long-reply test",
                pcase.platform_str
            );

            let thread_id =
                channel_thread_id(&account_id, &multi_bot_id, pcase.chat_id, pcase.topic_id);
            wait_for_completed_assistant_count(world, &thread_id, 1)?;
            world.wait_until(5_000, |_| {
                Ok(channel.recorded_for(&account_id).len()
                    >= before_count + pcase.expected_min_chunks)
            })?;

            let new_ops = &channel.recorded_for(&account_id)[before_count..];
            ensure!(
                new_ops.len() >= pcase.expected_min_chunks,
                "expected >= {} chunks for {} long reply, got {}",
                pcase.expected_min_chunks,
                pcase.platform_str,
                new_ops.len()
            );

            match pcase.platform {
                ChannelPlatform::Telegram => {
                    for op in new_ops {
                        ensure!(
                            op.utf16_len <= TELEGRAM_MAX_UTF16_UNITS
                                && op.parse_mode.as_deref() == Some("HTML")
                                && !op.used_plain_fallback,
                            "Telegram long-reply chunk violated HTML/UTF-16 contract: {op:?}"
                        );
                        validate_telegram_html(&op.text)
                            .map_err(|e| anyhow::anyhow!("invalid Telegram HTML chunk: {e}"))?;
                    }
                    let joined: String = new_ops.iter().map(|op| op.text.as_str()).collect();
                    ensure!(
                        joined.contains("<b>Release Summary 🚀</b>")
                            && joined.contains("<i>verified status</i>")
                            && joined.contains(
                                "<a href=\"https://canban.dev/docs?a=1&amp;b=2\">Canban Docs</a>"
                            )
                            && joined.contains("<pre><code class=\"language-rust\">")
                            && joined.contains("SECTION_00")
                            && joined.contains("SECTION_END")
                            && joined.contains("日本語テスト 🦀🔥"),
                        "Telegram HTML chunks lost expected formatting or content"
                    );
                }
                ChannelPlatform::Discord | ChannelPlatform::Slack | ChannelPlatform::Feishu => {
                    let limit = match pcase.platform {
                        ChannelPlatform::Discord => DISCORD_MAX_CHARS,
                        ChannelPlatform::Slack => SLACK_MAX_CHARS,
                        ChannelPlatform::Feishu => FEISHU_MAX_CHARS,
                        ChannelPlatform::Telegram => unreachable!(),
                    };
                    for op in new_ops {
                        ensure!(
                            op.parse_mode.is_none() && op.text.chars().count() <= limit,
                            "{} chunk violated parse_mode==None or char limit ({limit}): len={}, pm={:?}",
                            pcase.platform_str,
                            op.text.chars().count(),
                            op.parse_mode
                        );
                    }
                    let reconstructed: String = new_ops.iter().map(|op| op.text.as_str()).collect();
                    ensure!(
                        reconstructed == long_reply,
                        "{} chunked reply did not preserve full content verbatim (got {} chars vs expected {} chars)",
                        pcase.platform_str,
                        reconstructed.chars().count(),
                        long_reply.chars().count()
                    );
                }
            }

            // Duplicate inbound `update_id` / message replay + repeated `poll_channels_once`
            // MUST produce ZERO duplicate outbound messages.
            let ops_after_first = channel.recorded_for(&account_id).len();
            channel.push_inbound(inbound_ev);
            ensure!(
                world.server(TARGET_HOST).unwrap().poll_channels_once()? == 0,
                "replayed {} update_id must be ignored on poll #1",
                pcase.platform_str
            );
            ensure!(
                world.server(TARGET_HOST).unwrap().poll_channels_once()? == 0,
                "repeated {} poll #2 must process 0 updates",
                pcase.platform_str
            );
            world.advance(Duration::from_millis(100))?;
            ensure!(
                channel.recorded_for(&account_id).len() == ops_after_first,
                "duplicate inbound replay on {} produced duplicate outbound messages! before={}, after={}",
                pcase.platform_str,
                ops_after_first,
                channel.recorded_for(&account_id).len()
            );
        }

        // Telegram HTML parse error (`400 Bad Request: can't parse entities`) gracefully falls back
        // to plain text (`used_plain_fallback == true`, `parse_mode == None`) without duplication.
        let proto_tg_account_id = proto_account_ids
            .iter()
            .find(|(p, _)| *p == ChannelPlatform::Telegram)
            .map(|(_, id)| id.clone())
            .context("proto Telegram account id missing")?;
        let tg_ops_before_fb = channel.recorded_for(&proto_tg_account_id).len();
        let fallbacks_before = channel.entity_parse_fallback_count();
        channel.queue_send_fault(
            &proto_tg_account_id,
            ChannelTransportError::EntityParseError(
                "400 Bad Request: can't parse entities".to_owned(),
            ),
        );
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "**Plain fallback** 🦀 <entities & ok>" }
            })],
            ..SimAcpScriptedTurn::default()
        });
        channel.push_inbound(InboundEvent {
            update_id: 560,
            account_id: proto_tg_account_id.clone(),
            platform: ChannelPlatform::Telegram,
            chat_id: "proto-tg-chat".to_owned(),
            topic_id: None,
            chat_title: None,
            is_group: false,
            message_id: "proto-in-tg-fallback-1".to_owned(),
            sender_user_id: "proto-tg-owner".to_owned(),
            sender_username: Some("proto-tg-owner".to_owned()),
            sender_display_name: "proto-tg-owner".to_owned(),
            sender_is_bot: false,
            bot_hop_count: 0,
            mentions_bot: false,
            reply_to_bot: false,
            text: "Trigger Telegram HTML entity parse fallback".to_owned(),
            received_at_ms: world.server(TARGET_HOST).unwrap().now_ms(),
        });
        ensure!(
            world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1,
            "expected 1 inbound update for Telegram fallback test"
        );
        let proto_tg_thread =
            channel_thread_id(&proto_tg_account_id, &multi_bot_id, "proto-tg-chat", None);
        wait_for_completed_assistant_count(world, &proto_tg_thread, 2)?;
        world.wait_until(5_000, |_| {
            Ok(channel.recorded_for(&proto_tg_account_id).len() > tg_ops_before_fb)
        })?;
        world.advance(Duration::from_millis(50))?;
        let tg_ops_after_fb = channel.recorded_for(&proto_tg_account_id);
        ensure!(
            tg_ops_after_fb.len() == tg_ops_before_fb + 1,
            "Telegram HTML entity parse fallback must deliver exactly 1 message without duplication (before={}, after={})",
            tg_ops_before_fb,
            tg_ops_after_fb.len()
        );
        let fb_op = tg_ops_after_fb.last().unwrap();
        ensure!(
            fb_op.used_plain_fallback
                && fb_op.parse_mode.is_none()
                && channel.entity_parse_fallback_count() == fallbacks_before + 1,
            "expected used_plain_fallback=true and parse_mode=None on entity parse error, got: {fb_op:?}"
        );

        oracle.check_step_invariants(world)?;
        for (_, acc_id) in &proto_account_ids {
            world.client_call(
                "channel.account.delete",
                json!({ "host_id": TARGET_HOST, "account_id": acc_id }),
                None,
            )?;
        }
        world.hit("channel.protocol_and_dedup_verified");

        // =========================================================================
        // Part 3: `SourceTrust::UntrustedExternal` Hard Guardrail Under Default `Auto` Bot Mode
        // =========================================================================
        let default_auto_bot = world.client_call(
            "bot.create",
            json!({
                "host_id": TARGET_HOST,
                "name": "Default Auto Bot",
                "slug": format!("default-auto-bot-{seed}"),
                "scope": "specialist",
                "enabled_toolsets": ["core", "schedule", "kanban"],
            }),
            None,
        )?;
        let auto_bot_id = unqualified_entity_id(
            default_auto_bot["bot"]["id"]
                .as_str()
                .context("default auto bot id missing")?,
        )
        .to_owned();
        let auto_bot_policy: canban_bots::PermissionPolicy =
            serde_json::from_value(default_auto_bot["bot"]["permission_policy"].clone())?;
        ensure!(
            auto_bot_policy.preset() == PermissionPreset::Auto
                && auto_bot_policy.read == PermissionMode::AutoApprove
                && auto_bot_policy.dispatch == PermissionMode::AutoApprove
                && auto_bot_policy.config == PermissionMode::AutoApprove,
            "bot.create with omitted permission_mode must default to Auto, got: {auto_bot_policy:?}"
        );

        let dc_guard_acc = world.client_call(
            "channel.account.create",
            json!({
                "host_id": TARGET_HOST,
                "platform": "discord",
                "name": "Untrusted Guard Discord",
                "token": "MTIz-guard-discord-token",
                "default_bot_id": auto_bot_id,
                "policy": {
                    "dm_policy": "pairing",
                    "dm_scope": "per_peer",
                    "group_policy": "open",
                    "group_sender_policy": "everyone_untrusted",
                    "group_trigger": "mention_only",
                    "owner_user_ids": ["dc-guard-owner"],
                },
            }),
            None,
        )?;
        let guard_account_id = unqualified_entity_id(
            dc_guard_acc["account"]["id"]
                .as_str()
                .context("guard account id missing")?,
        )
        .to_owned();

        let guard_group_thread =
            channel_thread_id(&guard_account_id, &auto_bot_id, "dc-guild-untrusted", None);
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Handled untrusted Discord mention." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        channel.push_inbound(InboundEvent {
            update_id: 601,
            account_id: guard_account_id.clone(),
            platform: ChannelPlatform::Discord,
            chat_id: "dc-guild-untrusted".to_owned(),
            topic_id: None,
            chat_title: Some("Public Guild".to_owned()),
            is_group: true,
            message_id: "dc-untrusted-1".to_owned(),
            sender_user_id: "ext-stranger-99".to_owned(),
            sender_username: Some("stranger99".to_owned()),
            sender_display_name: "Stranger 99".to_owned(),
            sender_is_bot: false,
            bot_hop_count: 0,
            mentions_bot: true,
            reply_to_bot: false,
            text: "@bot create a schedule for me".to_owned(),
            received_at_ms: world.server(TARGET_HOST).unwrap().now_ms(),
        });
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        wait_for_completed_assistant_count(world, &guard_group_thread, 1)?;
        world.advance(Duration::from_millis(50))?;

        let (untrusted_token, untrusted_mode) = {
            let state = acp.state().lock().unwrap();
            let sess = state
                .sessions
                .values()
                .find(|s| {
                    s.prompt_history
                        .iter()
                        .any(|p| p.contains("@bot create a schedule for me"))
                })
                .context("untrusted Discord ACP session missing")?;
            let token = sess
                .mcp_servers
                .iter()
                .flat_map(|srv| srv.env.iter())
                .find(|env| env.name == "CANBAN_MCP_TOKEN")
                .map(|env| env.value.clone())
                .context("CANBAN_MCP_TOKEN missing in untrusted Discord ACP session")?;
            (token, sess.current_mode.clone())
        };
        ensure!(
            untrusted_mode.as_deref() == Some("default")
                || untrusted_mode.as_deref() == Some("on-request"),
            "UntrustedExternal ACP turn must clamp execution mode to Strict (default/on-request, never plan) even on default Auto bot, got: {untrusted_mode:?}"
        );
        let srv = world.server(TARGET_HOST).unwrap();
        let claims = srv
            .mcp_registry()
            .verify(&untrusted_token)
            .map_err(|e| anyhow::anyhow!("untrusted MCP token verification failed: {e:?}"))?;
        ensure!(
            claims.source_trust == McpSourceTrust::UntrustedExternal,
            "external Discord group sender must receive UntrustedExternal claims even under default Auto bot, got: {:?}",
            claims.source_trust
        );
        // [B-INTERNAL] Server-internal MCP tool invocation verifying UntrustedExternal guardrail.
        let mcp_resp = srv
            .mcp_call_in_process(
                &untrusted_token,
                tool_call_req(
                    701,
                    "canban_bot_schedule_create",
                    json!({
                        "name": "Untrusted Auto Bot Schedule",
                        "cron": "0 7 * * *",
                        "prompt": "Must require approval despite default Auto bot mode",
                    }),
                ),
            )
            .context("expected MCP response for untrusted schedule create")?;
        let mcp_val = parse_tool_json(&mcp_resp)?;
        ensure!(
            mcp_val["status"].as_str() == Some("pending_approval"),
            "SourceTrust::UntrustedExternal hard guardrail MUST force pending_approval even on default Auto bot, got: {mcp_val}"
        );
        oracle.check_step_invariants(world)?;
        world.hit("channel.untrusted_external_guardrail_under_default_auto_verified");

        // =========================================================================
        // Part 4: Unified `Mode` (`Strict | Balanced | Auto`) & `reasoning_effort`
        //         Mapping, Persistence, Thread Override/Clear, and ACP Propagation
        // =========================================================================
        // 4a. Pure `AcpExecutionMode` + `normalize_reasoning_effort` + `resolve_backend_mode_id` checks
        ensure!(
            AcpExecutionMode::default() == AcpExecutionMode::Auto
                && AcpExecutionMode::from_str_lossy("strict") == AcpExecutionMode::Strict
                && AcpExecutionMode::from_str_lossy("on-request") == AcpExecutionMode::Strict
                && AcpExecutionMode::from_str_lossy("balanced") == AcpExecutionMode::Balanced
                && AcpExecutionMode::from_str_lossy("on-failure") == AcpExecutionMode::Balanced
                && AcpExecutionMode::from_str_lossy("auto") == AcpExecutionMode::Auto
                && AcpExecutionMode::from_str_lossy("never") == AcpExecutionMode::Auto,
            "AcpExecutionMode::from_str_lossy mapping mismatch"
        );
        ensure!(
            normalize_reasoning_effort("low") == Some("low")
                && normalize_reasoning_effort("medium") == Some("medium")
                && normalize_reasoning_effort("med") == Some("medium")
                && normalize_reasoning_effort("high") == Some("high")
                && normalize_reasoning_effort("xhigh") == Some("xhigh")
                && normalize_reasoning_effort("max") == Some("xhigh")
                && normalize_reasoning_effort("invalid").is_none(),
            "normalize_reasoning_effort mismatch"
        );
        ensure!(
            resolve_backend_mode_id(AcpBackendKind::Codex, AcpExecutionMode::Strict, &[])
                .as_deref()
                == Some("on-request")
                && resolve_backend_mode_id(AcpBackendKind::Codex, AcpExecutionMode::Balanced, &[])
                    .as_deref()
                    == Some("on-failure")
                && resolve_backend_mode_id(AcpBackendKind::Codex, AcpExecutionMode::Auto, &[])
                    .as_deref()
                    == Some("never"),
            "Codex approvalPolicy mode mapping mismatch"
        );
        let agy_modes = vec![
            AcpModeOption {
                id: "default".to_owned(),
                name: "Default".to_owned(),
                description: Some(
                    "Ask before edits and commands, per your permission settings.".to_owned(),
                ),
            },
            AcpModeOption {
                id: "accept-edits".to_owned(),
                name: "Accept edits".to_owned(),
                description: Some("Approve file edits in the workspace without asking.".to_owned()),
            },
            AcpModeOption {
                id: "auto".to_owned(),
                name: "Auto".to_owned(),
                description: Some(
                    "Approve edits and safe commands; ask before irreversible actions.".to_owned(),
                ),
            },
            AcpModeOption {
                id: "plan".to_owned(),
                name: "Plan".to_owned(),
                description: Some("Plan carefully before executing a task.".to_owned()),
            },
        ];
        ensure!(
            resolve_backend_mode_id(AcpBackendKind::Agy, AcpExecutionMode::Strict, &agy_modes)
                .as_deref()
                == Some("default")
                && resolve_backend_mode_id(
                    AcpBackendKind::Agy,
                    AcpExecutionMode::Balanced,
                    &agy_modes,
                )
                .as_deref()
                    == Some("accept-edits")
                && resolve_backend_mode_id(AcpBackendKind::Agy, AcpExecutionMode::Auto, &agy_modes)
                    .as_deref()
                    == Some("auto")
                && resolve_backend_mode_id(AcpBackendKind::Agy, AcpExecutionMode::Strict, &[])
                    .as_deref()
                    == Some("default")
                && resolve_backend_mode_id(AcpBackendKind::Agy, AcpExecutionMode::Balanced, &[])
                    .as_deref()
                    == Some("accept-edits")
                && resolve_backend_mode_id(AcpBackendKind::Agy, AcpExecutionMode::Auto, &[])
                    .as_deref()
                    == Some("auto")
                && resolve_backend_mode_id(AcpBackendKind::Pi, AcpExecutionMode::Strict, &[])
                    .is_none(),
            "Agy/Pi resolve_backend_mode_id mismatch"
        );
        let pi_plan_only = vec![AcpModeOption {
            id: "plan".to_owned(),
            name: "Plan".to_owned(),
            description: None,
        }];
        let pi_plan_res =
            resolve_backend_mode(AcpBackendKind::Pi, AcpExecutionMode::Strict, &pi_plan_only);
        ensure!(
            pi_plan_res.mode_id.is_none() && pi_plan_res.warning.is_some(),
            "Pi Strict must never match workflow 'plan' mode and must emit a warning, got: {pi_plan_res:?}"
        );
        // Typed enum drift check: when Agy advertises renamed/unknown modes (without accept-edits
        // or auto), resolve_backend_mode must emit a warning and safely fall back to 'default' (or
        // None if 'default' is also absent), never falling into 'plan'.
        ensure!(
            AgySessionMode::from_execution_mode(AcpExecutionMode::Strict).as_str() == "default"
                && AgySessionMode::from_execution_mode(AcpExecutionMode::Balanced).as_str()
                    == "accept-edits"
                && AgySessionMode::from_execution_mode(AcpExecutionMode::Auto).as_str() == "auto"
                && CodexApprovalPolicy::from_execution_mode(AcpExecutionMode::Strict).as_str()
                    == "on-request"
                && CodexApprovalPolicy::from_execution_mode(AcpExecutionMode::Balanced).as_str()
                    == "on-failure"
                && CodexApprovalPolicy::from_execution_mode(AcpExecutionMode::Auto).as_str()
                    == "never",
            "Typed AgySessionMode / CodexApprovalPolicy mapping mismatch"
        );
        let drifted_agy_with_default = vec![
            AcpModeOption {
                id: "default".to_owned(),
                name: "Default".to_owned(),
                description: None,
            },
            AcpModeOption {
                id: "plan".to_owned(),
                name: "Plan".to_owned(),
                description: None,
            },
        ];
        let drifted_fallback = resolve_backend_mode(
            AcpBackendKind::Agy,
            AcpExecutionMode::Auto,
            &drifted_agy_with_default,
        );
        ensure!(
            drifted_fallback.mode_id.as_deref() == Some("default")
                && drifted_fallback
                    .warning
                    .as_deref()
                    .is_some_and(|w| w.contains("auto") && w.contains("default")),
            "Drifted Agy modes with default must warn and fall back to 'default', got: {drifted_fallback:?}"
        );
        let drifted_no_default = vec![AcpModeOption {
            id: "plan".to_owned(),
            name: "Plan".to_owned(),
            description: None,
        }];
        let drifted_skip = resolve_backend_mode(
            AcpBackendKind::Agy,
            AcpExecutionMode::Strict,
            &drifted_no_default,
        );
        ensure!(
            drifted_skip.mode_id.is_none()
                && drifted_skip
                    .warning
                    .as_deref()
                    .is_some_and(|w| w.contains("default") && w.contains("plan")),
            "Drifted Agy modes without 'default' must warn and skip set_mode (never pick 'plan'), got: {drifted_skip:?}"
        );
        let pi_modes = vec![
            AcpModeOption {
                id: "review".to_owned(),
                name: "Review".to_owned(),
                description: None,
            },
            AcpModeOption {
                id: "edit".to_owned(),
                name: "Edit".to_owned(),
                description: None,
            },
            AcpModeOption {
                id: "yolo".to_owned(),
                name: "YOLO".to_owned(),
                description: None,
            },
        ];
        ensure!(
            resolve_backend_mode_id(AcpBackendKind::Pi, AcpExecutionMode::Strict, &pi_modes)
                .as_deref()
                == Some("review")
                && resolve_backend_mode_id(
                    AcpBackendKind::Pi,
                    AcpExecutionMode::Balanced,
                    &pi_modes,
                )
                .as_deref()
                    == Some("edit")
                && resolve_backend_mode_id(AcpBackendKind::Pi, AcpExecutionMode::Auto, &pi_modes)
                    .as_deref()
                    == Some("yolo"),
            "Pi resolve_backend_mode_id keyword matching mismatch"
        );

        // 4a-bis. Pure `split_model_effort_suffix` + `resolve_backend_model_id` checks
        ensure!(
            split_model_effort_suffix("gemini-4-neon-low") == Some(("gemini-4-neon", "low"))
                && split_model_effort_suffix("gemini-4-neon-medium")
                    == Some(("gemini-4-neon", "medium"))
                && split_model_effort_suffix("gemini-4-neon-high")
                    == Some(("gemini-4-neon", "high"))
                && split_model_effort_suffix("gemini-4-neon-xhigh")
                    == Some(("gemini-4-neon", "xhigh"))
                && split_model_effort_suffix("gemini-4-neon-max")
                    == Some(("gemini-4-neon", "xhigh"))
                && split_model_effort_suffix("gpt-5.4/high") == Some(("gpt-5.4", "high"))
                && split_model_effort_suffix("gpt-5.4").is_none(),
            "split_model_effort_suffix mismatch"
        );
        let mk_model_opt = |id: &str, name: &str| AcpModelOption {
            id: id.to_owned(),
            name: name.to_owned(),
            description: None,
            supported_efforts: Vec::new(),
            default_effort: None,
            effort_labels: BTreeMap::new(),
        };
        let agy_effort_models = vec![
            mk_model_opt("gemini-4-neon-low", "Gemini 4 Neon (Low)"),
            mk_model_opt("gemini-4-neon-medium", "Gemini 4 Neon (Medium)"),
            mk_model_opt("gemini-4-neon-high", "Gemini 4 Neon (High)"),
            mk_model_opt("gemini-4-neon-xhigh", "Gemini 4 Neon (XHigh)"),
        ];
        ensure!(
            resolve_backend_model_id(
                AcpBackendKind::Agy,
                Some("gemini-4-neon"),
                Some("high"),
                &agy_effort_models,
            )
            .as_deref()
                == Some("gemini-4-neon-high")
                && resolve_backend_model_id(
                    AcpBackendKind::Agy,
                    Some("gemini-4-neon"),
                    Some("max"),
                    &agy_effort_models,
                )
                .as_deref()
                    == Some("gemini-4-neon-xhigh")
                && resolve_backend_model_id(
                    AcpBackendKind::Agy,
                    Some("gemini-4-neon"),
                    None,
                    &agy_effort_models,
                )
                .as_deref()
                    == Some("gemini-4-neon-medium")
                && resolve_backend_model_id(
                    AcpBackendKind::Agy,
                    Some("gemini-4-neon-low"),
                    Some("high"),
                    &agy_effort_models,
                )
                .as_deref()
                    == Some("gemini-4-neon-high"),
            "Agy resolve_backend_model_id mismatch"
        );
        let codex_base_models = vec![mk_model_opt("gpt-5.4", "GPT-5.4")];
        ensure!(
            resolve_backend_model_id(
                AcpBackendKind::Codex,
                Some("gpt-5.4"),
                Some("high"),
                &codex_base_models,
            )
            .as_deref()
                == Some("gpt-5.4")
                && resolve_backend_model_id(
                    AcpBackendKind::Codex,
                    Some("gpt-5.4-high"),
                    Some("high"),
                    &codex_base_models,
                )
                .as_deref()
                    == Some("gpt-5.4"),
            "Codex resolve_backend_model_id mismatch"
        );

        // 4a-ter. Pure `normalize_capabilities_for_backend` + `supported_efforts_for_model`
        //         checks for Agy, Codex, and Pi.
        let raw_agy_caps = AcpAgentCapabilities {
            models: vec![
                mk_model_opt("gemini-4-neon-low", "Gemini 4 Neon (Low)"),
                mk_model_opt("gemini-4-neon-medium", "Gemini 4 Neon (Medium)"),
                mk_model_opt("gemini-4-neon-high", "Gemini 4 Neon (High)"),
                mk_model_opt("gemini-4-neon-xhigh", "Gemini 4 Neon (XHigh)"),
                mk_model_opt("gemini-pro-orchestrator", "Gemini Pro Orchestrator"),
                mk_model_opt(
                    "gemini-pro-orchestrator-neon",
                    "Gemini Pro Orchestrator (Neon)",
                ),
                mk_model_opt(
                    "gemini-pro-orchestrator-argon",
                    "Gemini Pro Orchestrator (Argon)",
                ),
                mk_model_opt("gpt-oss-120b-medium", "GPT-OSS 120B (Medium)"),
            ],
            current_model_id: Some("gemini-4-neon-high".to_owned()),
            current_effort: None,
            modes: agy_modes.clone(),
            current_mode_id: Some("default".to_owned()),
            supports_image: true,
            supports_load: true,
        };
        let norm_agy = normalize_capabilities_for_backend(AcpBackendKind::Agy, &raw_agy_caps);
        let neon_models: Vec<&AcpModelOption> = norm_agy
            .models
            .iter()
            .filter(|m| m.id == "gemini-4-neon")
            .collect();
        ensure!(
            neon_models.len() == 1,
            "Agy normalization must collapse gemini-4-neon-* into ONE gemini-4-neon, got: {:?}",
            norm_agy.models
        );
        let expected_neon_efforts: Vec<String> = ["low", "medium", "high", "xhigh"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let expected_neon_labels: BTreeMap<String, String> = [
            ("low", "Gemini 4 Neon (Low)"),
            ("medium", "Gemini 4 Neon (Medium)"),
            ("high", "Gemini 4 Neon (High)"),
            ("xhigh", "Gemini 4 Neon (XHigh)"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        ensure!(
            neon_models[0].supported_efforts == expected_neon_efforts
                && neon_models[0].effort_labels == expected_neon_labels,
            "Agy gemini-4-neon supported_efforts/effort_labels mismatch: {:?}",
            neon_models[0]
        );
        let orch_models: Vec<&AcpModelOption> = norm_agy
            .models
            .iter()
            .filter(|m| m.id == "orchestrator")
            .collect();
        ensure!(
            orch_models.len() == 1
                && orch_models[0].supported_efforts.is_empty()
                && !norm_agy
                    .models
                    .iter()
                    .any(|m| m.id.contains("gemini-pro-orchestrator")),
            "Agy normalization must collapse gemini-pro-orchestrator* into ONE orchestrator with empty supported_efforts: {:?}",
            norm_agy.models
        );
        let gpt_oss = norm_agy
            .models
            .iter()
            .find(|m| m.id == "gpt-oss-120b-medium")
            .context("Agy normalization must keep standalone fixed-tier gpt-oss-120b-medium")?;
        ensure!(
            gpt_oss.supported_efforts.is_empty(),
            "Agy fixed-tier gpt-oss-120b-medium must have empty supported_efforts, got: {gpt_oss:?}"
        );
        ensure!(
            norm_agy.current_model_id.as_deref() == Some("gemini-4-neon")
                && norm_agy.current_effort.as_deref() == Some("high"),
            "Agy current_model_id/current_effort must normalize to base model + preserved high effort: model={:?} effort={:?}",
            norm_agy.current_model_id,
            norm_agy.current_effort
        );
        // Agy orchestrator current_model_id must clear current_effort to None.
        let raw_agy_orch_caps = AcpAgentCapabilities {
            current_model_id: Some("gemini-pro-orchestrator-neon".to_owned()),
            current_effort: Some("high".to_owned()),
            ..raw_agy_caps.clone()
        };
        let norm_agy_orch =
            normalize_capabilities_for_backend(AcpBackendKind::Agy, &raw_agy_orch_caps);
        ensure!(
            norm_agy_orch.current_model_id.as_deref() == Some("orchestrator")
                && norm_agy_orch.current_effort.is_none(),
            "Agy orchestrator current_model_id must clear current_effort: {norm_agy_orch:?}"
        );
        ensure!(
            supported_efforts_for_model(
                AcpBackendKind::Agy,
                Some("gemini-4-neon"),
                &raw_agy_caps.models
            ) == expected_neon_efforts
                && supported_efforts_for_model(
                    AcpBackendKind::Agy,
                    Some("orchestrator"),
                    &raw_agy_caps.models
                )
                .is_empty()
                && supported_efforts_for_model(
                    AcpBackendKind::Agy,
                    Some("gpt-oss-120b-medium"),
                    &raw_agy_caps.models
                )
                .is_empty(),
            "Agy supported_efforts_for_model mismatch"
        );

        let raw_codex_caps = AcpAgentCapabilities {
            models: vec![
                AcpModelOption {
                    id: "gpt-5.4".to_owned(),
                    name: "GPT-5.4".to_owned(),
                    description: None,
                    supported_efforts: Vec::new(),
                    default_effort: Some("medium".to_owned()),
                    effort_labels: BTreeMap::new(),
                },
                AcpModelOption {
                    id: "o3-mini".to_owned(),
                    name: "o3-mini".to_owned(),
                    description: None,
                    supported_efforts: vec!["high".to_owned(), "low".to_owned()],
                    default_effort: Some("low".to_owned()),
                    effort_labels: BTreeMap::new(),
                },
            ],
            current_model_id: Some("gpt-5.4".to_owned()),
            current_effort: None,
            modes: vec![
                AcpModeOption {
                    id: "low".to_owned(),
                    name: "Effort: low".to_owned(),
                    description: None,
                },
                AcpModeOption {
                    id: "high".to_owned(),
                    name: "Effort: high".to_owned(),
                    description: None,
                },
                AcpModeOption {
                    id: "default".to_owned(),
                    name: "Default".to_owned(),
                    description: None,
                },
            ],
            current_mode_id: Some("high".to_owned()),
            supports_image: true,
            supports_load: false,
        };
        let norm_codex = normalize_capabilities_for_backend(AcpBackendKind::Codex, &raw_codex_caps);
        ensure!(
            norm_codex.modes.len() == 1
                && norm_codex.modes[0].id == "default"
                && norm_codex.current_mode_id.is_none()
                && norm_codex.current_effort.as_deref() == Some("high"),
            "Codex normalization must strip fake effort modes, clear fake current_mode_id, and capture legacy current_effort='high': {:?}",
            norm_codex
        );
        let raw_codex_default_eff_caps = AcpAgentCapabilities {
            current_mode_id: Some("default".to_owned()),
            ..raw_codex_caps.clone()
        };
        let norm_codex_default =
            normalize_capabilities_for_backend(AcpBackendKind::Codex, &raw_codex_default_eff_caps);
        ensure!(
            norm_codex_default.current_effort.as_deref() == Some("medium"),
            "Codex normalization must fall back current_effort to matched model default_effort='medium': {norm_codex_default:?}"
        );
        let codex_gpt = norm_codex
            .models
            .iter()
            .find(|m| m.id == "gpt-5.4")
            .context("Codex normalized gpt-5.4 missing")?;
        let codex_o3 = norm_codex
            .models
            .iter()
            .find(|m| m.id == "o3-mini")
            .context("Codex normalized o3-mini missing")?;
        ensure!(
            codex_gpt.supported_efforts == expected_neon_efforts
                && codex_gpt.default_effort.as_deref() == Some("medium")
                && codex_o3.supported_efforts == vec!["low".to_owned(), "high".to_owned()]
                && codex_o3.default_effort.as_deref() == Some("low"),
            "Codex per-model supported_efforts/default_effort mismatch: gpt={codex_gpt:?}, o3={codex_o3:?}"
        );

        let raw_pi_caps = AcpAgentCapabilities {
            models: vec![mk_model_opt("pi-default", "Pi Default")],
            current_model_id: Some("pi-default".to_owned()),
            current_effort: None,
            modes: pi_modes.clone(),
            current_mode_id: Some("edit".to_owned()),
            supports_image: false,
            supports_load: false,
        };
        let norm_pi = normalize_capabilities_for_backend(AcpBackendKind::Pi, &raw_pi_caps);
        ensure!(
            norm_pi.models.len() == 1
                && norm_pi.models[0].id == "pi-default"
                && norm_pi.models[0].supported_efforts.is_empty()
                && supported_efforts_for_model(
                    AcpBackendKind::Pi,
                    Some("pi-default"),
                    &raw_pi_caps.models
                )
                .is_empty(),
            "Pi normalization must return empty supported_efforts when unadvertised: {norm_pi:?}"
        );

        // 4a-quater. Real camelCase JSON round-trip (`canban_acp::AcpAgentCapabilities` ->
        //            `canban_ui::chats::state::AcpRuntimeCapabilities`) and concrete Default
        //            model/effort pill & dropdown label resolution.
        let ui_agy_caps: canban_ui::chats::state::AcpRuntimeCapabilities =
            serde_json::from_value(serde_json::to_value(&norm_agy)?)
                .context("camelCase Agy AcpAgentCapabilities -> UI AcpRuntimeCapabilities")?;
        ensure!(
            ui_agy_caps.current_model_id.as_deref() == Some("gemini-4-neon")
                && ui_agy_caps.current_effort.as_deref() == Some("high")
                && ui_agy_caps.current_mode_id.as_deref() == Some("default")
                && ui_agy_caps.supports_image
                && ui_agy_caps.supports_load,
            "UI Agy AcpRuntimeCapabilities camelCase round-trip mismatch: {ui_agy_caps:?}"
        );
        let ui_codex_caps: canban_ui::chats::state::AcpRuntimeCapabilities =
            serde_json::from_value(serde_json::to_value(&norm_codex_default)?)
                .context("camelCase Codex AcpAgentCapabilities -> UI AcpRuntimeCapabilities")?;
        ensure!(
            ui_codex_caps.current_model_id.as_deref() == Some("gpt-5.4")
                && ui_codex_caps.current_effort.as_deref() == Some("medium")
                && ui_codex_caps.supports_image
                && !ui_codex_caps.supports_load
                && ui_codex_caps
                    .models
                    .iter()
                    .any(|m| m.id == "gpt-5.4" && m.default_effort.as_deref() == Some("medium")),
            "UI Codex AcpRuntimeCapabilities camelCase round-trip mismatch: {ui_codex_caps:?}"
        );
        let ui_pi_caps: canban_ui::chats::state::AcpRuntimeCapabilities =
            serde_json::from_value(serde_json::to_value(&norm_pi)?)
                .context("camelCase Pi AcpAgentCapabilities -> UI AcpRuntimeCapabilities")?;
        let ui_runtimes = canban_ui::chats::state::AcpRuntimesState {
            default_acp_agent: "agy".to_owned(),
            runtimes: vec![
                canban_ui::chats::state::AcpRuntimeEntry {
                    id: "agy".to_owned(),
                    name: "Antigravity (agy)".to_owned(),
                    binary: "agy".to_owned(),
                    installed: true,
                    path: Some("/usr/bin/agy".to_owned()),
                    is_default: true,
                    supports_orchestrator: true,
                    orchestration_caps: None,
                    capabilities: Some(ui_agy_caps),
                    default_model: None,
                    default_effort: None,
                    default_orchestrator: None,
                    probe_error: None,
                },
                canban_ui::chats::state::AcpRuntimeEntry {
                    id: "codex".to_owned(),
                    name: "Codex (codex)".to_owned(),
                    binary: "codex".to_owned(),
                    installed: true,
                    path: Some("/usr/bin/codex".to_owned()),
                    is_default: false,
                    supports_orchestrator: false,
                    orchestration_caps: None,
                    capabilities: Some(ui_codex_caps),
                    default_model: None,
                    default_effort: None,
                    default_orchestrator: None,
                    probe_error: None,
                },
                canban_ui::chats::state::AcpRuntimeEntry {
                    id: "pi".to_owned(),
                    name: "Pi (pi)".to_owned(),
                    binary: "pi".to_owned(),
                    installed: true,
                    path: Some("/usr/bin/pi".to_owned()),
                    is_default: false,
                    supports_orchestrator: false,
                    orchestration_caps: None,
                    capabilities: Some(ui_pi_caps),
                    default_model: None,
                    default_effort: None,
                    default_orchestrator: None,
                    probe_error: None,
                },
            ],
            loading: false,
            loaded: true,
            error: String::new(),
        };
        let default_agy_bot = canban_types::Bot {
            id: "bot-default-agy".to_owned(),
            slug: "default-agy".to_owned(),
            name: "Default Agy".to_owned(),
            model: None,
            reasoning_effort: None,
            orchestrator: None,
            ..canban_types::Bot::default_main(0, "agy")
        };
        let default_codex_bot = canban_types::Bot {
            id: "bot-default-codex".to_owned(),
            slug: "default-codex".to_owned(),
            name: "Default Codex".to_owned(),
            model: None,
            reasoning_effort: None,
            orchestrator: None,
            ..canban_types::Bot::default_main(0, "codex")
        };
        let default_thread = canban_types::ChatThreadSummary {
            id: "thread:conv:default-check".to_owned(),
            owner: canban_types::ThreadOwner::conversation(
                "default-check",
                canban_types::GLOBAL_PROJECT_ID,
            ),
            scope_id: Some(canban_types::GLOBAL_PROJECT_ID.to_owned()),
            bot_id: None,
            title: "Default Check".to_owned(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: 0,
            last_sequence: 0,
            last_read_sequence: 0,
            unread_count: 0,
            has_unread_error: false,
            last_error: None,
            last_preview: None,
            active_acp_state: None,
            active_orchestration: None,
            archived: false,
            external_channel: None,
            selected_worktree_path: None,
            created_at: 0,
        };
        // Non-current model on Codex (`o3-mini`) uses its own `default_effort` ("low"), not
        // `gpt-5.4`'s `current_effort` ("medium").
        let o3_thread = canban_types::ChatThreadSummary {
            acp_model: Some("o3-mini".to_owned()),
            ..default_thread.clone()
        };
        ensure!(
            canban_ui::chats::state::thread_acp_pill_label(
                &o3_thread,
                Some(&default_codex_bot),
                &ui_runtimes,
            ) == "codex · o3-mini · Low",
            "Non-current Codex model pill must use model default_effort ('Low'), got: {:?}",
            canban_ui::chats::state::thread_acp_pill_label(
                &o3_thread,
                Some(&default_codex_bot),
                &ui_runtimes,
            )
        );
        ensure!(
            canban_ui::chats::state::bot_acp_pill_label(&default_agy_bot, &ui_runtimes)
                == "agy · gemini-4-neon · High"
                && canban_ui::chats::state::thread_acp_pill_label(
                    &default_thread,
                    Some(&default_agy_bot),
                    &ui_runtimes,
                ) == "agy · gemini-4-neon · High"
                && canban_ui::chats::state::thread_bot_default_model_label(
                    "agy",
                    Some(&default_agy_bot),
                    &ui_runtimes,
                ) == "Default (Gemini 4 Neon)",
            "Default Agy bot/thread pill and dropdown label mismatch: bot={:?} thread={:?} def={:?}",
            canban_ui::chats::state::bot_acp_pill_label(&default_agy_bot, &ui_runtimes),
            canban_ui::chats::state::thread_acp_pill_label(
                &default_thread,
                Some(&default_agy_bot),
                &ui_runtimes,
            ),
            canban_ui::chats::state::thread_bot_default_model_label(
                "agy",
                Some(&default_agy_bot),
                &ui_runtimes,
            )
        );
        ensure!(
            canban_ui::chats::state::bot_acp_pill_label(&default_codex_bot, &ui_runtimes)
                == "codex · gpt-5.4 · Med"
                && canban_ui::chats::state::thread_acp_pill_label(
                    &default_thread,
                    Some(&default_codex_bot),
                    &ui_runtimes,
                ) == "codex · gpt-5.4 · Med"
                && canban_ui::chats::state::thread_bot_default_model_label(
                    "codex",
                    Some(&default_codex_bot),
                    &ui_runtimes,
                ) == "Default (GPT-5.4)",
            "Default Codex bot/thread pill and dropdown label mismatch: bot={:?} thread={:?} def={:?}",
            canban_ui::chats::state::bot_acp_pill_label(&default_codex_bot, &ui_runtimes),
            canban_ui::chats::state::thread_acp_pill_label(
                &default_thread,
                Some(&default_codex_bot),
                &ui_runtimes,
            ),
            canban_ui::chats::state::thread_bot_default_model_label(
                "codex",
                Some(&default_codex_bot),
                &ui_runtimes,
            )
        );
        let oss_thread = canban_types::ChatThreadSummary {
            acp_model: Some("gpt-oss-120b-medium".to_owned()),
            ..default_thread.clone()
        };
        let pi_thread = canban_types::ChatThreadSummary {
            acp_agent: Some("pi".to_owned()),
            acp_model: None,
            ..default_thread.clone()
        };
        let orch_thread = canban_types::ChatThreadSummary {
            acp_model: Some("orchestrator".to_owned()),
            orchestrator: Some(OrchestratorConfig {
                planner_model: Some("gemini-4-neon".to_owned()),
                planner_effort: Some("xhigh".to_owned()),
                worker_model: Some("gemini-4-hydrogen".to_owned()),
                worker_effort: Some("medium".to_owned()),
            }),
            ..default_thread.clone()
        };
        ensure!(
            canban_ui::chats::state::thread_acp_pill_label(
                &oss_thread,
                Some(&default_agy_bot),
                &ui_runtimes,
            ) == "agy · gpt-oss-120b-medium"
                && canban_ui::chats::state::thread_acp_pill_label(
                    &pi_thread,
                    Some(&default_agy_bot),
                    &ui_runtimes,
                ) == "pi · pi-default"
                && canban_ui::chats::state::thread_acp_pill_label(
                    &orch_thread,
                    Some(&default_agy_bot),
                    &ui_runtimes,
                ) == "agy · Orchestrator (Neon XHigh / Hydrogen Med)",
            "Effort-less and Orchestrator pill labels mismatch: oss={:?} pi={:?} orch={:?}",
            canban_ui::chats::state::thread_acp_pill_label(
                &oss_thread,
                Some(&default_agy_bot),
                &ui_runtimes,
            ),
            canban_ui::chats::state::thread_acp_pill_label(
                &pi_thread,
                Some(&default_agy_bot),
                &ui_runtimes,
            ),
            canban_ui::chats::state::thread_acp_pill_label(
                &orch_thread,
                Some(&default_agy_bot),
                &ui_runtimes,
            )
        );
        // Mobile conversation default model/effort formatting + Effort `Default (...)` labels
        // (including legacy suffixed `bot.model` alignment between pill and Effort picker).
        ensure!(
            canban_ui::mobile::chats::format_thread_acp_label(
                "agy",
                None,
                None,
                None,
                &ui_runtimes,
            ) == "agy · Gemini 4 Neon · High"
                && canban_ui::mobile::chats::format_thread_acp_label(
                    "codex",
                    None,
                    None,
                    None,
                    &ui_runtimes,
                ) == "codex · GPT-5.4 · Med"
                && canban_ui::mobile::chats::format_thread_acp_label(
                    "agy",
                    Some("gpt-oss-120b-medium"),
                    None,
                    None,
                    &ui_runtimes,
                ) == "agy · GPT-OSS 120B (Medium)"
                && canban_ui::mobile::chats::format_thread_acp_label(
                    "pi",
                    None,
                    None,
                    None,
                    &ui_runtimes,
                ) == "pi · Pi Default"
                && canban_ui::mobile::chats::format_thread_acp_label(
                    "agy",
                    Some("orchestrator"),
                    None,
                    orch_thread.orchestrator.as_ref(),
                    &ui_runtimes,
                ) == "agy · Orchestrator (Neon XHigh / Hydrogen Med)",
            "Mobile format_thread_acp_label mismatch"
        );
        let agy_rt = ui_runtimes.runtime("agy");
        let codex_rt = ui_runtimes.runtime("codex");
        let legacy_bot = canban_types::Bot {
            model: Some("gemini-4-neon-xhigh".to_owned()),
            reasoning_effort: None,
            ..default_agy_bot.clone()
        };
        let legacy_inherited = canban_ui::chats::state::thread_inherited_bot_effort(
            &default_thread,
            Some(&legacy_bot),
            &ui_runtimes,
        );
        ensure!(
            legacy_inherited.as_deref() == Some("xhigh")
                && canban_ui::chats::state::thread_default_effort_button_label(
                    agy_rt,
                    None,
                    None,
                    &expected_neon_efforts,
                ) == "Default (High)"
                && canban_ui::chats::state::thread_default_effort_button_label(
                    agy_rt,
                    Some("gemini-4-neon-xhigh"),
                    legacy_inherited.as_deref(),
                    &expected_neon_efforts,
                ) == "Default (XHigh)"
                && canban_ui::chats::state::thread_default_effort_button_label(
                    codex_rt,
                    Some("o3-mini"),
                    None,
                    &["low".to_owned(), "high".to_owned()],
                ) == "Default (Low)",
            "Desktop Default (...) effort button label or legacy bot effort inheritance mismatch: legacy={legacy_inherited:?}"
        );
        // Codex disk-cache (`models_cache.json`) `default_reasoning_level` parser check +
        // `normalize_capabilities_for_backend` unsupported `current_effort` validation.
        let disk_models = canban_app_server::parse_codex_cached_models_json(
            &json!({
                "models": [
                    {
                        "slug": "gpt-5.4",
                        "display_name": "GPT-5.4",
                        "supported_reasoning_levels": [
                            {"effort": "low"},
                            {"effort": "medium"},
                            {"effort": "high"}
                        ],
                        "default_reasoning_level": "medium"
                    },
                    {
                        "slug": "o4-mini",
                        "display_name": "o4-mini",
                        "supported_reasoning_levels": [
                            {"effort": "low"},
                            {"effort": "high"}
                        ],
                        "default_reasoning_level": "high"
                    }
                ]
            }),
            &[],
        );
        ensure!(
            disk_models.len() == 2
                && disk_models[0].default_effort.as_deref() == Some("medium")
                && disk_models[1].default_effort.as_deref() == Some("high"),
            "parse_codex_cached_models_json must preserve default_reasoning_level: {disk_models:?}"
        );
        let mismatched_codex_caps = AcpAgentCapabilities {
            current_model_id: Some("o3-mini".to_owned()),
            current_effort: Some("medium".to_owned()),
            current_mode_id: Some("default".to_owned()),
            ..raw_codex_caps.clone()
        };
        let norm_mismatched =
            normalize_capabilities_for_backend(AcpBackendKind::Codex, &mismatched_codex_caps);
        ensure!(
            norm_mismatched.current_effort.as_deref() == Some("low"),
            "normalize_capabilities_for_backend must reject unsupported current_effort='medium' on o3-mini and fall back to default_effort='low': {norm_mismatched:?}"
        );

        // 4b. `bot.create` / `bot.update` / `chat.thread.update` reasoning_effort persistence,
        //     normalization (`max` -> `xhigh`), invalid rejection, and clear (`""` / `null`).
        let codex_bot_res = world.client_call(
            "bot.create",
            json!({
                "host_id": TARGET_HOST,
                "name": "Codex Mode Effort Bot",
                "slug": format!("codex-effort-bot-{seed}"),
                "scope": "specialist",
                "acp_agent": "codex",
                "mode": "strict",
                "reasoning_effort": "max",
            }),
            None,
        )?;
        let codex_bot_id = unqualified_entity_id(
            codex_bot_res["bot"]["id"]
                .as_str()
                .context("codex bot id missing")?,
        )
        .to_owned();
        ensure!(
            codex_bot_res["bot"]["reasoning_effort"].as_str() == Some("xhigh")
                && codex_bot_res["bot"]["mode"].as_str() == Some("strict"),
            "bot.create must normalize 'max' -> 'xhigh' and persist mode, got: {codex_bot_res}"
        );
        ensure!(
            world
                .client_call(
                    "bot.update",
                    json!({ "host_id": TARGET_HOST, "bot_id": codex_bot_id, "reasoning_effort": "turbo" }),
                    None,
                )
                .is_err(),
            "bot.update must reject invalid reasoning_effort"
        );

        for (raw, expected) in [
            ("low", Some("low")),
            ("medium", Some("medium")),
            ("high", Some("high")),
            ("xhigh", Some("xhigh")),
            ("max", Some("xhigh")),
            ("", None),
        ] {
            let upd = world.client_call(
                "bot.update",
                json!({ "host_id": TARGET_HOST, "bot_id": codex_bot_id, "reasoning_effort": raw }),
                None,
            )?;
            ensure!(
                upd["bot"]["reasoning_effort"].as_str() == expected,
                "bot.update reasoning_effort='{raw}' expected {expected:?}, got: {upd}"
            );
        }
        // Set back to "high" and clear via `null`
        world.client_call(
            "bot.update",
            json!({ "host_id": TARGET_HOST, "bot_id": codex_bot_id, "reasoning_effort": "high" }),
            None,
        )?;
        let cleared_null = world.client_call(
            "bot.update",
            json!({ "host_id": TARGET_HOST, "bot_id": codex_bot_id, "reasoning_effort": null }),
            None,
        )?;
        ensure!(
            cleared_null["bot"]["reasoning_effort"].is_null(),
            "bot.update reasoning_effort=null must clear to None: {cleared_null}"
        );

        // Set bot default reasoning_effort = "high", mode = "strict" -> Codex `turn/start`
        // must receive `approvalPolicy: "on-request"` and `effort: "high"`.
        world.client_call(
            "bot.update",
            json!({
                "host_id": TARGET_HOST,
                "bot_id": codex_bot_id,
                "mode": "strict",
                "reasoning_effort": "high",
            }),
            None,
        )?;
        let codex_thread_id = format!("thread:bot:{codex_bot_id}");

        let run_codex_turn = |w: &mut SimWorld, key: &str, text: &str| -> Result<Value> {
            let reqs_before = acp.state().lock().unwrap().received_requests.len();
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("Reply: {text}") }
                })],
                ..SimAcpScriptedTurn::default()
            });
            let send = w.client_call(
                "chat.send",
                json!({
                    "host_id": TARGET_HOST,
                    "thread_id": codex_thread_id,
                    "client_request_key": key,
                    "text": text,
                    "trigger_turn": true,
                }),
                None,
            )?;
            let aid = send["assistant_message_id"]
                .as_str()
                .context("codex assistant_message_id missing")?
                .to_owned();
            wait_for_completed_message_id(w, &codex_thread_id, &aid)?;
            let st = acp.state().lock().unwrap();
            let turn_params = st.received_requests[reqs_before..]
                .iter()
                .find(|(m, _)| m == "turn/start")
                .map(|(_, p)| p.clone())
                .context("expected Codex turn/start request")?;
            Ok(turn_params)
        };

        // Turn 1: Strict + bot default "high"
        let t1 = run_codex_turn(world, &format!("codex-m1-{seed}"), "Strict High turn")?;
        ensure!(
            t1["approvalPolicy"].as_str() == Some("on-request")
                && t1["effort"].as_str() == Some("high"),
            "Codex Turn 1 expected approvalPolicy=on-request & effort=high, got: {t1}"
        );

        // Turn 2: Update bot mode -> "balanced", override thread reasoning_effort -> "low"
        world.client_call(
            "bot.update",
            json!({ "host_id": TARGET_HOST, "bot_id": codex_bot_id, "mode": "balanced" }),
            None,
        )?;
        let thr_upd = world.client_call(
            "chat.thread.update",
            json!({ "host_id": TARGET_HOST, "thread_id": codex_thread_id, "reasoning_effort": "low" }),
            None,
        )?;
        ensure!(
            thr_upd["thread"]["reasoning_effort"].as_str() == Some("low"),
            "chat.thread.update must persist reasoning_effort=low: {thr_upd}"
        );
        let snap_effort = world.server(TARGET_HOST).unwrap().snapshot()?;
        ensure!(
            snap_effort
                .chat_threads
                .iter()
                .any(|t| t.id == codex_thread_id && t.reasoning_effort.as_deref() == Some("low")),
            "Snapshot ChatThreadSummary must reflect thread reasoning_effort=low"
        );
        let t2 = run_codex_turn(world, &format!("codex-m2-{seed}"), "Balanced Low turn")?;
        ensure!(
            t2["approvalPolicy"].as_str() == Some("on-failure")
                && t2["effort"].as_str() == Some("low"),
            "Codex Turn 2 expected approvalPolicy=on-failure & effort=low, got: {t2}"
        );

        // Turn 3: Update bot mode -> "auto", clear thread reasoning_effort via "" -> falls back to bot's "high"
        world.client_call(
            "bot.update",
            json!({ "host_id": TARGET_HOST, "bot_id": codex_bot_id, "mode": "auto" }),
            None,
        )?;
        let thr_clear = world.client_call(
            "chat.thread.update",
            json!({ "host_id": TARGET_HOST, "thread_id": codex_thread_id, "reasoning_effort": "" }),
            None,
        )?;
        ensure!(
            thr_clear["thread"]["reasoning_effort"].is_null(),
            "chat.thread.update reasoning_effort=\"\" must clear to None: {thr_clear}"
        );
        let t3 = run_codex_turn(
            world,
            &format!("codex-m3-{seed}"),
            "Auto High fallback turn",
        )?;
        ensure!(
            t3["approvalPolicy"].as_str() == Some("never") && t3["effort"].as_str() == Some("high"),
            "Codex Turn 3 expected approvalPolicy=never & effort=high fallback, got: {t3}"
        );

        // Turn 4: Clear thread via `null` and bot effort via `null` -> effort omitted
        world.client_call(
            "chat.thread.update",
            json!({ "host_id": TARGET_HOST, "thread_id": codex_thread_id, "reasoning_effort": null }),
            None,
        )?;
        world.client_call(
            "bot.update",
            json!({ "host_id": TARGET_HOST, "bot_id": codex_bot_id, "reasoning_effort": null }),
            None,
        )?;
        let t4 = run_codex_turn(
            world,
            &format!("codex-m4-{seed}"),
            "Auto Default effort turn",
        )?;
        ensure!(
            t4["approvalPolicy"].as_str() == Some("never") && t4.get("effort").is_none(),
            "Codex Turn 4 expected approvalPolicy=never & no effort field, got: {t4}"
        );

        // 4c. Agy ACP backend: verify `Strict` maps to `"default"` (never `"plan"`!) via
        //     `session/set_mode`, `Balanced` permission policy maps to `"accept-edits"`,
        //     and `AcpLaunchConfig.reasoning_effort` receives `"medium"`.
        let agy_bot_res = world.client_call(
            "bot.create",
            json!({
                "host_id": TARGET_HOST,
                "name": "Agy Mode Bot",
                "slug": format!("agy-mode-bot-{seed}"),
                "scope": "specialist",
                "acp_agent": "agy",
                "mode": "strict",
                "reasoning_effort": "medium",
            }),
            None,
        )?;
        let agy_bot_id = unqualified_entity_id(
            agy_bot_res["bot"]["id"]
                .as_str()
                .context("agy bot id missing")?,
        )
        .to_owned();
        let agy_thread_id = format!("thread:bot:{agy_bot_id}");
        let launches_before_agy = acp.state().lock().unwrap().launched_configs.len();
        let reqs_before_agy = acp.state().lock().unwrap().received_requests.len();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Agy strict default reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let agy_send = world.client_call(
            "chat.send",
            json!({
                "host_id": TARGET_HOST,
                "thread_id": agy_thread_id,
                "client_request_key": format!("agy-mode-1-{seed}"),
                "text": "Run agy strict mode",
                "trigger_turn": true,
            }),
            None,
        )?;
        let agy_aid = agy_send["assistant_message_id"]
            .as_str()
            .context("agy assistant_message_id missing")?
            .to_owned();
        wait_for_completed_message_id(world, &agy_thread_id, &agy_aid)?;
        {
            let st = acp.state().lock().unwrap();
            let cfg = st
                .launched_configs
                .get(launches_before_agy)
                .context("expected Agy AcpLaunchConfig")?;
            ensure!(
                cfg.backend == AcpBackendKind::Agy
                    && cfg.reasoning_effort.as_deref() == Some("medium"),
                "expected Agy launch config with reasoning_effort=medium, got: {cfg:?}"
            );
            let set_mode_default = st.received_requests[reqs_before_agy..]
                .iter()
                .any(|(m, p)| {
                    m == "session/set_mode"
                        && p.get("modeId").and_then(Value::as_str) == Some("default")
                });
            let set_mode_plan = st.received_requests[reqs_before_agy..]
                .iter()
                .any(|(m, p)| {
                    m == "session/set_mode"
                        && p.get("modeId").and_then(Value::as_str) == Some("plan")
                });
            ensure!(
                set_mode_default && !set_mode_plan,
                "expected Agy session/set_mode with modeId='default' (never 'plan') for Strict mode, requests: {:?}",
                &st.received_requests[reqs_before_agy..]
            );
        }

        // Clearing explicit `mode` and saving a UI Balanced `permission_policy`
        // (`dispatch=auto_approve`, `decision/config=require_approval`) must live-switch
        // Agy to `accept-edits` rather than collapsing into `Strict` or `plan`.
        world.client_call(
            "bot.update",
            json!({
                "host_id": TARGET_HOST,
                "bot_id": agy_bot_id,
                "mode": null,
                "permission_policy": {
                    "read": "auto_approve",
                    "memory": "auto_approve",
                    "dispatch": "auto_approve",
                    "decision": "require_approval",
                    "config": "require_approval",
                },
            }),
            None,
        )?;
        let reqs_before_balanced = acp.state().lock().unwrap().received_requests.len();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Agy balanced accept-edits reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let agy_bal_send = world.client_call(
            "chat.send",
            json!({
                "host_id": TARGET_HOST,
                "thread_id": agy_thread_id,
                "client_request_key": format!("agy-mode-bal-{seed}"),
                "text": "Run agy balanced permission policy",
                "trigger_turn": true,
            }),
            None,
        )?;
        let agy_bal_aid = agy_bal_send["assistant_message_id"]
            .as_str()
            .context("agy balanced assistant_message_id missing")?
            .to_owned();
        wait_for_completed_message_id(world, &agy_thread_id, &agy_bal_aid)?;
        {
            let st = acp.state().lock().unwrap();
            let set_mode_accept_edits =
                st.received_requests[reqs_before_balanced..]
                    .iter()
                    .any(|(m, p)| {
                        m == "session/set_mode"
                            && p.get("modeId").and_then(Value::as_str) == Some("accept-edits")
                    });
            let set_mode_plan =
                st.received_requests[reqs_before_balanced..]
                    .iter()
                    .any(|(m, p)| {
                        m == "session/set_mode"
                            && p.get("modeId").and_then(Value::as_str) == Some("plan")
                    });
            ensure!(
                set_mode_accept_edits && !set_mode_plan,
                "expected Agy Balanced permission_policy to dispatch session/set_mode('accept-edits') and never 'plan', requests: {:?}",
                &st.received_requests[reqs_before_balanced..]
            );
        }

        // 4d. End-to-end AppServer `acp_runtime` base model + reasoning_effort resolution:
        //     Swap in a wire-level Agy fake advertising `gemini-4-neon-{low,medium,high,xhigh}`
        //     and verify that configuring base `model = "gemini-4-neon"` + `reasoning_effort = "high"`
        //     dispatches `session/set_model("gemini-4-neon-high")` (and warm thread override
        //     `reasoning_effort = "max"` dispatches `session/set_model("gemini-4-neon-xhigh")`).
        let effort_transport = Arc::new(AgyEffortVariantsTransport::default());
        world
            .server(TARGET_HOST)
            .unwrap()
            .set_acp_transport(Arc::clone(&effort_transport) as Arc<dyn AgentTransport>);

        let agy_effort_bot_res = world.client_call(
            "bot.create",
            json!({
                "host_id": TARGET_HOST,
                "name": "Agy Base Model Effort Bot",
                "slug": format!("agy-base-effort-bot-{seed}"),
                "scope": "specialist",
                "acp_agent": "agy",
                "model": "gemini-4-neon",
                "mode": "balanced",
                "reasoning_effort": "high",
            }),
            None,
        )?;
        let agy_effort_bot_id = unqualified_entity_id(
            agy_effort_bot_res["bot"]["id"]
                .as_str()
                .context("agy effort bot id missing")?,
        )
        .to_owned();
        let agy_effort_thread_id = format!("thread:bot:{agy_effort_bot_id}");

        let send_high = world.client_call(
            "chat.send",
            json!({
                "host_id": TARGET_HOST,
                "thread_id": agy_effort_thread_id,
                "client_request_key": format!("agy-effort-high-{seed}"),
                "text": "Resolve base model + high effort",
                "trigger_turn": true,
            }),
            None,
        )?;
        let high_aid = send_high["assistant_message_id"]
            .as_str()
            .context("agy effort high assistant_message_id missing")?
            .to_owned();
        wait_for_completed_message_id(world, &agy_effort_thread_id, &high_aid)?;
        let set_models_after_high = effort_transport.set_model_calls();
        ensure!(
            set_models_after_high
                .iter()
                .any(|m| m == "gemini-4-neon-high"),
            "expected Agy ACP session to receive session/set_model(\"gemini-4-neon-high\"), got: {set_models_after_high:?}"
        );

        // Warm session override: thread reasoning_effort = "max" -> session/set_model("gemini-4-neon-xhigh")
        world.client_call(
            "chat.thread.update",
            json!({
                "host_id": TARGET_HOST,
                "thread_id": agy_effort_thread_id,
                "reasoning_effort": "max",
            }),
            None,
        )?;
        let send_max = world.client_call(
            "chat.send",
            json!({
                "host_id": TARGET_HOST,
                "thread_id": agy_effort_thread_id,
                "client_request_key": format!("agy-effort-max-{seed}"),
                "text": "Resolve base model + max effort on warm session",
                "trigger_turn": true,
            }),
            None,
        )?;
        let max_aid = send_max["assistant_message_id"]
            .as_str()
            .context("agy effort max assistant_message_id missing")?
            .to_owned();
        wait_for_completed_message_id(world, &agy_effort_thread_id, &max_aid)?;
        let set_models_after_max = effort_transport.set_model_calls();
        ensure!(
            set_models_after_max
                .iter()
                .any(|m| m == "gemini-4-neon-xhigh"),
            "expected warm Agy ACP session to receive session/set_model(\"gemini-4-neon-xhigh\"), got: {set_models_after_max:?}"
        );

        // 4e. End-to-end `acp.runtimes.list` normalization + `supports_orchestrator`
        //     and per-model effort clamping (`gpt-oss-120b-medium` on Agy, `pi-default` on Pi).
        // First run a Pi turn on `effort_transport` so `pi`'s unadvertised-effort capabilities
        // are cached on the server alongside `agy` and `codex`.
        let pi_bot_res = world.client_call(
            "bot.create",
            json!({
                "host_id": TARGET_HOST,
                "name": "Pi Effort Clamp Bot",
                "slug": format!("pi-clamp-bot-{seed}"),
                "scope": "specialist",
                "acp_agent": "pi",
                "model": "pi-default",
                "mode": "balanced",
                "reasoning_effort": "high",
            }),
            None,
        )?;
        let pi_bot_id = unqualified_entity_id(
            pi_bot_res["bot"]["id"]
                .as_str()
                .context("pi bot id missing")?,
        )
        .to_owned();
        let pi_thread_id = format!("thread:bot:{pi_bot_id}");
        let pi_send_1 = world.client_call(
            "chat.send",
            json!({
                "host_id": TARGET_HOST,
                "thread_id": pi_thread_id,
                "client_request_key": format!("pi-clamp-1-{seed}"),
                "text": "Populate Pi capabilities cache",
                "trigger_turn": true,
            }),
            None,
        )?;
        let pi_aid_1 = pi_send_1["assistant_message_id"]
            .as_str()
            .context("pi assistant_message_id missing")?
            .to_owned();
        wait_for_completed_message_id(world, &pi_thread_id, &pi_aid_1)?;

        // Verify `acp.runtimes.list` normalized capabilities & `supports_orchestrator`.
        let runtimes_res =
            world.client_call("acp.runtimes.list", json!({ "host_id": TARGET_HOST }), None)?;
        let ui_live_runtimes: canban_ui::chats::state::AcpRuntimesState = serde_json::from_value(
            runtimes_res.clone(),
        )
        .context("live acp.runtimes.list must deserialize cleanly into UI AcpRuntimesState")?;
        let ui_live_agy_caps = ui_live_runtimes
            .runtime("agy")
            .and_then(|r| r.capabilities.as_ref())
            .context("live UI agy capabilities missing")?;
        ensure!(
            ui_live_agy_caps.current_model_id.as_deref() == Some("gemini-4-neon")
                && ui_live_agy_caps.current_effort.as_deref() == Some("medium")
                && ui_live_agy_caps.supports_image
                && ui_live_agy_caps.supports_load,
            "live acp.runtimes.list -> UI AcpRuntimeCapabilities mismatch: {ui_live_agy_caps:?}"
        );
        ensure!(
            canban_ui::chats::state::format_acp_pill_label(
                "agy".to_owned(),
                None,
                None,
                None,
                &ui_live_runtimes,
            ) == "agy · gemini-4-neon · Med",
            "live acp.runtimes.list default Agy pill label mismatch: {:?}",
            canban_ui::chats::state::format_acp_pill_label(
                "agy".to_owned(),
                None,
                None,
                None,
                &ui_live_runtimes,
            )
        );
        let runtimes = runtimes_res["runtimes"]
            .as_array()
            .context("acp.runtimes.list missing runtimes array")?;
        let find_runtime = |id: &str| -> Result<&Value> {
            runtimes
                .iter()
                .find(|r| r["id"].as_str() == Some(id))
                .with_context(|| format!("runtime '{id}' missing from acp.runtimes.list"))
        };

        let rt_agy = find_runtime("agy")?;
        ensure!(
            rt_agy["supports_orchestrator"].as_bool() == Some(true),
            "acp.runtimes.list must set supports_orchestrator=true for agy: {rt_agy}"
        );
        let rt_agy_caps: AcpAgentCapabilities =
            serde_json::from_value(rt_agy["capabilities"].clone())
                .context("agy capabilities missing or malformed in acp.runtimes.list")?;
        let rt_agy_neon: Vec<&AcpModelOption> = rt_agy_caps
            .models
            .iter()
            .filter(|m| m.id == "gemini-4-neon")
            .collect();
        ensure!(
            rt_agy_neon.len() == 1
                && rt_agy_neon[0].supported_efforts == expected_neon_efforts
                && rt_agy_neon[0].effort_labels == expected_neon_labels,
            "acp.runtimes.list agy gemini-4-neon normalization mismatch: {:?}",
            rt_agy_caps.models
        );
        let rt_agy_orch: Vec<&AcpModelOption> = rt_agy_caps
            .models
            .iter()
            .filter(|m| m.id == "orchestrator")
            .collect();
        ensure!(
            rt_agy_orch.len() == 1
                && rt_agy_orch[0].supported_efforts.is_empty()
                && !rt_agy_caps
                    .models
                    .iter()
                    .any(|m| m.id.contains("gemini-pro-orchestrator")),
            "acp.runtimes.list agy orchestrator collapse mismatch: {:?}",
            rt_agy_caps.models
        );
        let rt_agy_oss = rt_agy_caps
            .models
            .iter()
            .find(|m| m.id == "gpt-oss-120b-medium")
            .context("acp.runtimes.list agy must keep fixed-tier gpt-oss-120b-medium")?;
        ensure!(
            rt_agy_oss.supported_efforts.is_empty(),
            "acp.runtimes.list agy gpt-oss-120b-medium must have empty supported_efforts: {rt_agy_oss:?}"
        );

        let rt_codex = find_runtime("codex")?;
        ensure!(
            rt_codex["supports_orchestrator"].as_bool() == Some(false),
            "acp.runtimes.list must set supports_orchestrator=false for codex: {rt_codex}"
        );
        if !rt_codex["capabilities"].is_null() {
            let rt_codex_caps: AcpAgentCapabilities =
                serde_json::from_value(rt_codex["capabilities"].clone())?;
            ensure!(
                !rt_codex_caps.modes.iter().any(|m| {
                    matches!(m.id.as_str(), "low" | "medium" | "high" | "xhigh" | "max")
                        || m.name.to_ascii_lowercase().starts_with("effort:")
                }),
                "acp.runtimes.list codex must not contain fake effort modes: {:?}",
                rt_codex_caps.modes
            );
            for model in &rt_codex_caps.models {
                ensure!(
                    !model.supported_efforts.is_empty(),
                    "acp.runtimes.list codex model must have supported_efforts populated: {model:?}"
                );
            }
        }

        let rt_pi = find_runtime("pi")?;
        ensure!(
            rt_pi["supports_orchestrator"].as_bool() == Some(false),
            "acp.runtimes.list must set supports_orchestrator=false for pi: {rt_pi}"
        );
        let rt_pi_caps: AcpAgentCapabilities =
            serde_json::from_value(rt_pi["capabilities"].clone())
                .context("pi capabilities missing in acp.runtimes.list")?;
        ensure!(
            rt_pi_caps
                .models
                .iter()
                .any(|m| m.id == "pi-default" && m.supported_efforts.is_empty()),
            "acp.runtimes.list pi must return supported_efforts: [] when unadvertised: {:?}",
            rt_pi_caps.models
        );

        // Per-model effort clamping: Agy fixed-tier `gpt-oss-120b-medium` with unsupported
        // `reasoning_effort = "high"` must clamp effort to None and keep modelId = `gpt-oss-120b-medium`.
        let agy_oss_bot_res = world.client_call(
            "bot.create",
            json!({
                "host_id": TARGET_HOST,
                "name": "Agy Fixed Tier Bot",
                "slug": format!("agy-fixed-tier-bot-{seed}"),
                "scope": "specialist",
                "acp_agent": "agy",
                "model": "gpt-oss-120b-medium",
                "mode": "balanced",
                "reasoning_effort": "high",
            }),
            None,
        )?;
        let agy_oss_bot_id = unqualified_entity_id(
            agy_oss_bot_res["bot"]["id"]
                .as_str()
                .context("agy oss bot id missing")?,
        )
        .to_owned();
        let agy_oss_thread_id = format!("thread:bot:{agy_oss_bot_id}");
        let launches_before_oss = effort_transport.launched_configs().len();
        let set_models_before_oss = effort_transport.set_model_calls().len();
        let send_oss = world.client_call(
            "chat.send",
            json!({
                "host_id": TARGET_HOST,
                "thread_id": agy_oss_thread_id,
                "client_request_key": format!("agy-oss-clamp-{seed}"),
                "text": "Run fixed-tier gpt-oss-120b-medium with unsupported high effort",
                "trigger_turn": true,
            }),
            None,
        )?;
        let oss_aid = send_oss["assistant_message_id"]
            .as_str()
            .context("oss assistant_message_id missing")?
            .to_owned();
        wait_for_completed_message_id(world, &agy_oss_thread_id, &oss_aid)?;
        let oss_launches = effort_transport.launched_configs();
        let oss_cfg = oss_launches
            .get(launches_before_oss)
            .context("expected Agy launch config for gpt-oss-120b-medium")?;
        ensure!(
            oss_cfg.reasoning_effort.is_none()
                && oss_cfg.model.as_deref() == Some("gpt-oss-120b-medium"),
            "unsupported effort on gpt-oss-120b-medium must be clamped to None, got: {oss_cfg:?}"
        );
        let oss_set_models = &effort_transport.set_model_calls()[set_models_before_oss..];
        ensure!(
            oss_set_models.iter().any(|m| m == "gpt-oss-120b-medium")
                && !oss_set_models.iter().any(|m| m.ends_with("-high")),
            "gpt-oss-120b-medium must not resolve to an unsupported effort suffix: {oss_set_models:?}"
        );

        // Per-model effort clamping on Pi: now that Pi's unadvertised-effort model is cached,
        // a fresh Pi thread requesting `reasoning_effort = "xhigh"` must clamp effort to None.
        let pi_thread_2_res = world.client_call(
            "chat.thread.create",
            json!({
                "host_id": TARGET_HOST,
                "title": "Pi Clamped Effort Thread",
                "bot_id": pi_bot_id,
                "acp_agent": "pi",
                "acp_model": "pi-default",
                "reasoning_effort": "xhigh",
            }),
            None,
        )?;
        let pi_thread_2_id = unqualified_entity_id(
            pi_thread_2_res["thread"]["id"]
                .as_str()
                .context("pi thread 2 id missing")?,
        )
        .to_owned();
        let launches_before_pi_2 = effort_transport.launched_configs().len();
        let pi_send_2 = world.client_call(
            "chat.send",
            json!({
                "host_id": TARGET_HOST,
                "thread_id": pi_thread_2_id,
                "client_request_key": format!("pi-clamp-2-{seed}"),
                "text": "Verify Pi clamps unsupported xhigh effort",
                "trigger_turn": true,
            }),
            None,
        )?;
        let pi_aid_2 = pi_send_2["assistant_message_id"]
            .as_str()
            .context("pi aid 2 missing")?
            .to_owned();
        wait_for_completed_message_id(world, &pi_thread_2_id, &pi_aid_2)?;
        let pi_launches = effort_transport.launched_configs();
        let pi_cfg_2 = pi_launches
            .get(launches_before_pi_2)
            .context("expected Pi launch config on second thread")?;
        ensure!(
            pi_cfg_2.backend == AcpBackendKind::Pi && pi_cfg_2.reasoning_effort.is_none(),
            "Pi model with supported_efforts: [] must clamp reasoning_effort to None, got: {pi_cfg_2:?}"
        );

        // 4f. Agy `orchestrator` end-to-end: Bot persistence, Conversation inheritance,
        //     `--settings '{"orchestrator":{"planner":...,"executor":...}}'` pre-args emitted
        //     BEFORE `acp --stdio` + wire model resolution, `chat.thread.update` override ->
        //     lazy warm session eviction & respawn, and clean clearing when switching model
        //     away from `orchestrator`.
        let initial_orch = OrchestratorConfig {
            planner_model: Some("gemini-4-neon".to_owned()),
            planner_effort: Some("xhigh".to_owned()),
            worker_model: Some("gemini-4-hydrogen".to_owned()),
            worker_effort: Some("high".to_owned()),
        };
        let orch_bot_res = world.client_call(
            "bot.create",
            json!({
                "host_id": TARGET_HOST,
                "name": "Agy Orchestrator Bot",
                "slug": format!("agy-orch-bot-{seed}"),
                "scope": "specialist",
                "acp_agent": "agy",
                "model": "orchestrator",
                "mode": "balanced",
                "orchestrator": initial_orch,
            }),
            None,
        )?;
        let orch_bot_id = unqualified_entity_id(
            orch_bot_res["bot"]["id"]
                .as_str()
                .context("orch bot id missing")?,
        )
        .to_owned();
        let created_orch: Option<OrchestratorConfig> =
            serde_json::from_value(orch_bot_res["bot"]["orchestrator"].clone())?;
        ensure!(
            created_orch.as_ref() == Some(&initial_orch),
            "bot.create must persist orchestrator config, got: {created_orch:?}"
        );

        // Update Bot's orchestrator via `bot.update`
        let updated_bot_orch = OrchestratorConfig {
            planner_model: Some("gemini-4-neon".to_owned()),
            planner_effort: Some("xhigh".to_owned()),
            worker_model: Some("gemini-4-hydrogen".to_owned()),
            worker_effort: Some("medium".to_owned()),
        };
        let orch_bot_upd = world.client_call(
            "bot.update",
            json!({
                "host_id": TARGET_HOST,
                "bot_id": orch_bot_id,
                "orchestrator": updated_bot_orch,
            }),
            None,
        )?;
        let persisted_bot_orch: Option<OrchestratorConfig> =
            serde_json::from_value(orch_bot_upd["bot"]["orchestrator"].clone())?;
        ensure!(
            persisted_bot_orch.as_ref() == Some(&updated_bot_orch),
            "bot.update must persist updated orchestrator config, got: {persisted_bot_orch:?}"
        );
        let snap_bot_orch = world.server(TARGET_HOST).unwrap().snapshot()?;
        ensure!(
            snap_bot_orch
                .bots
                .iter()
                .any(|b| b.id == orch_bot_id && b.orchestrator.as_ref() == Some(&updated_bot_orch)),
            "Snapshot Bot must reflect updated orchestrator config"
        );

        // Turn 1: Conversation inherits Bot's orchestrator config
        let orch_thread_id = format!("thread:bot:{orch_bot_id}");
        let launches_before_orch_1 = effort_transport.launched_configs().len();
        let set_models_before_orch_1 = effort_transport.set_model_calls().len();
        let orch_send_1 = world.client_call(
            "chat.send",
            json!({
                "host_id": TARGET_HOST,
                "thread_id": orch_thread_id,
                "client_request_key": format!("agy-orch-1-{seed}"),
                "text": "Run orchestrator inheriting bot config",
                "trigger_turn": true,
            }),
            None,
        )?;
        let orch_aid_1 = orch_send_1["assistant_message_id"]
            .as_str()
            .context("orch aid 1 missing")?
            .to_owned();
        wait_for_completed_message_id(world, &orch_thread_id, &orch_aid_1)?;
        let orch_launches_1 = effort_transport.launched_configs();
        ensure!(
            orch_launches_1.len() == launches_before_orch_1 + 1,
            "expected exactly 1 Agy launch for orchestrator Turn 1"
        );
        let orch_cfg_1 = &orch_launches_1[launches_before_orch_1];
        let orch_spec_1 = orch_cfg_1.to_command_spec();
        let orch_settings_1: Value =
            if orch_cfg_1.pre_args.len() == 2 && orch_cfg_1.pre_args[0] == "--settings" {
                serde_json::from_str(&orch_cfg_1.pre_args[1])
                    .context("Turn 1 pre_args --settings must be valid JSON")?
            } else {
                bail!(
                    "Turn 1 Agy orchestrator pre_args must be [\"--settings\", json], got: {:?}",
                    orch_cfg_1.pre_args
                );
            };
        ensure!(
            orch_cfg_1.backend == AcpBackendKind::Agy
                && orch_cfg_1.reasoning_effort.is_none()
                && orch_cfg_1.model.as_deref() == Some("gemini-pro-orchestrator-neon")
                && orch_cfg_1.extra_args.is_empty()
                && orch_settings_1["orchestrator"]["planner"].as_str()
                    == Some("Gemini 4 Neon (XHigh)")
                && orch_settings_1["orchestrator"]["executor"].as_str()
                    == Some("Gemini 4 Hydrogen (Medium)")
                && orch_spec_1.args.len() >= 4
                && orch_spec_1.args[0] == "--settings"
                && orch_spec_1.args[2] == "acp"
                && orch_spec_1.args[3] == "--stdio",
            "Turn 1 Agy orchestrator launch config mismatch: cfg={orch_cfg_1:?} spec_args={:?}",
            orch_spec_1.args
        );
        let orch_set_models_1 = &effort_transport.set_model_calls()[set_models_before_orch_1..];
        ensure!(
            orch_set_models_1
                .iter()
                .any(|m| m == "gemini-pro-orchestrator-neon"),
            "Turn 1 Agy orchestrator must resolve wire model to gemini-pro-orchestrator-neon, got: {orch_set_models_1:?}"
        );

        // Turn 2: `chat.thread.update` overrides `orchestrator` on the Conversation ->
        // warm Agy session MUST be evicted and respawned with updated CLI args!
        let thread_override_orch = OrchestratorConfig {
            planner_model: Some("gemini-4-neon".to_owned()),
            planner_effort: Some("low".to_owned()),
            worker_model: Some("gemini-4-hydrogen".to_owned()),
            worker_effort: Some("xhigh".to_owned()),
        };
        let orch_thr_upd = world.client_call(
            "chat.thread.update",
            json!({
                "host_id": TARGET_HOST,
                "thread_id": orch_thread_id,
                "orchestrator": thread_override_orch,
            }),
            None,
        )?;
        let persisted_thr_orch: Option<OrchestratorConfig> =
            serde_json::from_value(orch_thr_upd["thread"]["orchestrator"].clone())?;
        ensure!(
            persisted_thr_orch.as_ref() == Some(&thread_override_orch),
            "chat.thread.update must persist orchestrator override, got: {persisted_thr_orch:?}"
        );
        let snap_thr_orch = world.server(TARGET_HOST).unwrap().snapshot()?;
        ensure!(
            snap_thr_orch.chat_threads.iter().any(|t| {
                t.id == orch_thread_id && t.orchestrator.as_ref() == Some(&thread_override_orch)
            }),
            "Snapshot ChatThreadSummary must reflect thread orchestrator override"
        );

        let launches_before_orch_2 = effort_transport.launched_configs().len();
        let orch_send_2 = world.client_call(
            "chat.send",
            json!({
                "host_id": TARGET_HOST,
                "thread_id": orch_thread_id,
                "client_request_key": format!("agy-orch-2-{seed}"),
                "text": "Run orchestrator after thread override to trigger warm eviction",
                "trigger_turn": true,
            }),
            None,
        )?;
        let orch_aid_2 = orch_send_2["assistant_message_id"]
            .as_str()
            .context("orch aid 2 missing")?
            .to_owned();
        wait_for_completed_message_id(world, &orch_thread_id, &orch_aid_2)?;
        let orch_launches_2 = effort_transport.launched_configs();
        ensure!(
            orch_launches_2.len() == launches_before_orch_2 + 1,
            "changing thread orchestrator MUST evict and respawn warm Agy session (before={launches_before_orch_2}, after={})",
            orch_launches_2.len()
        );
        let orch_cfg_2 = &orch_launches_2[launches_before_orch_2];
        let orch_spec_2 = orch_cfg_2.to_command_spec();
        let orch_settings_2: Value =
            if orch_cfg_2.pre_args.len() == 2 && orch_cfg_2.pre_args[0] == "--settings" {
                serde_json::from_str(&orch_cfg_2.pre_args[1])
                    .context("Turn 2 pre_args --settings must be valid JSON")?
            } else {
                bail!(
                    "Turn 2 Agy orchestrator pre_args must be [\"--settings\", json], got: {:?}",
                    orch_cfg_2.pre_args
                );
            };
        ensure!(
            orch_cfg_2.backend == AcpBackendKind::Agy
                && orch_cfg_2.reasoning_effort.is_none()
                && orch_cfg_2.model.as_deref() == Some("gemini-pro-orchestrator-neon")
                && orch_cfg_2.extra_args.is_empty()
                && orch_settings_2["orchestrator"]["planner"].as_str()
                    == Some("Gemini 4 Neon (Low)")
                && orch_settings_2["orchestrator"]["executor"].as_str()
                    == Some("Gemini 4 Hydrogen (XHigh)")
                && orch_spec_2.args.len() >= 4
                && orch_spec_2.args[0] == "--settings"
                && orch_spec_2.args[2] == "acp"
                && orch_spec_2.args[3] == "--stdio",
            "Turn 2 respawned Agy orchestrator launch config mismatch: cfg={orch_cfg_2:?} spec_args={:?}",
            orch_spec_2.args
        );

        // Switching model away from `orchestrator` clears `orchestrator` cleanly on both
        // Conversation thread and Bot.
        let thr_switch = world.client_call(
            "chat.thread.update",
            json!({
                "host_id": TARGET_HOST,
                "thread_id": orch_thread_id,
                "acp_model": "gemini-4-neon",
            }),
            None,
        )?;
        ensure!(
            thr_switch["thread"]["orchestrator"].is_null(),
            "switching thread acp_model away from orchestrator must clear thread.orchestrator: {thr_switch}"
        );
        let bot_switch = world.client_call(
            "bot.update",
            json!({
                "host_id": TARGET_HOST,
                "bot_id": orch_bot_id,
                "model": "gemini-4-neon",
            }),
            None,
        )?;
        ensure!(
            bot_switch["bot"]["orchestrator"].is_null(),
            "switching bot model away from orchestrator must clear bot.orchestrator: {bot_switch}"
        );
        let snap_cleared = world.server(TARGET_HOST).unwrap().snapshot()?;
        ensure!(
            snap_cleared
                .chat_threads
                .iter()
                .any(|t| t.id == orch_thread_id && t.orchestrator.is_none())
                && snap_cleared
                    .bots
                    .iter()
                    .any(|b| b.id == orch_bot_id && b.orchestrator.is_none()),
            "Snapshot must reflect cleared orchestrator after switching away from orchestrator model"
        );

        // 4g. Unified Session-Config & Runtime Defaults across Settings -> Runtimes,
        //     New Conversation, New Bot, New Task/Card, Desktop/Mobile UI parity,
        //     warm-session invalidation, single-model effort non-leakage, and `agy` settings.json.
        {
            let rt_orch_v1 = canban_types::OrchestratorConfig {
                planner_model: Some("gemini-4-neon".to_owned()),
                planner_effort: Some("medium".to_owned()),
                worker_model: Some("gemini-helium".to_owned()),
                worker_effort: Some("high".to_owned()),
            };
            let rt_ev_rx = world.server(TARGET_HOST).unwrap().subscribe();
            let _ = world.client_call(
                "config.agents.save",
                json!({
                    "host_id": TARGET_HOST,
                    "op": "set_profile_options",
                    "id": "agy",
                    "model": "orchestrator",
                    "orchestrator": rt_orch_v1,
                }),
                None,
            )?;
            let mut saw_acp_runtimes_on_agents_update = false;
            while let Ok(ev) = rt_ev_rx.try_recv() {
                if matches!(
                    ev,
                    canban_types::AppEvent::Changed {
                        topic: "acp_runtimes",
                        ..
                    }
                ) {
                    saw_acp_runtimes_on_agents_update = true;
                }
            }
            ensure!(
                saw_acp_runtimes_on_agents_update,
                "agents.update changing runtime defaults must emit 'acp_runtimes' event"
            );

            let rt_list_val =
                world.client_call("acp.runtimes.list", json!({ "host_id": TARGET_HOST }), None)?;
            let ui_rt_orch: canban_ui::chats::state::AcpRuntimesState =
                serde_json::from_value(rt_list_val.clone())
                    .context("acp.runtimes.list with runtime defaults must deserialize")?;
            let agy_rt = ui_rt_orch.runtime("agy").context("agy runtime missing")?;
            ensure!(
                agy_rt.default_model.as_deref() == Some("orchestrator")
                    && agy_rt.default_effort.is_none()
                    && agy_rt.default_orchestrator.as_ref() == Some(&rt_orch_v1)
                    && agy_rt
                        .capabilities
                        .as_ref()
                        .and_then(|c| c.current_model_id.as_deref())
                        == Some("gemini-4-neon"),
                "acp.runtimes.list must expose agy runtime defaults overriding handshake current_model_id: {agy_rt:?}"
            );

            // 1) New Conversation (Default model/agent -> inherits Runtime Default Orchestrator).
            let conv_res = world.client_call(
                "chat.thread.create",
                json!({
                    "host_id": TARGET_HOST,
                    "title": format!("Default Runtime Orch Conv {seed}"),
                }),
                None,
            )?;
            let conv_tid = conv_res["thread"]["id"]
                .as_str()
                .context("default runtime conv id missing")?
                .to_owned();
            let snap_conv = world.server(TARGET_HOST).unwrap().snapshot()?;
            let conv_summary = snap_conv
                .chat_threads
                .iter()
                .find(|t| t.id == conv_tid)
                .context("conv thread missing from snapshot")?;
            let main_bot_snap = snap_conv
                .bots
                .iter()
                .find(|b| b.id == canban_types::MAIN_BOT_ID);
            let resolved_conv = canban_ui::chats::state::resolve_ui_session_config(
                Some(conv_summary),
                main_bot_snap,
                &ui_rt_orch,
            );
            let conv_desktop_pill = canban_ui::chats::state::thread_acp_pill_label(
                conv_summary,
                main_bot_snap,
                &ui_rt_orch,
            );
            let conv_mobile_pill = canban_ui::mobile::chats::format_thread_acp_label(
                &resolved_conv.agent,
                resolved_conv.explicit_or_bot_model.as_deref(),
                resolved_conv.configured_effort.as_deref(),
                resolved_conv.effective_orchestrator.as_ref(),
                &ui_rt_orch,
            );
            let conv_default_row = canban_ui::chats::state::thread_bot_default_model_label(
                &resolved_conv.agent,
                main_bot_snap,
                &ui_rt_orch,
            );
            ensure!(
                resolved_conv.is_orchestrator
                    && resolved_conv.effective_orchestrator.as_ref() == Some(&rt_orch_v1)
                    && conv_desktop_pill == "agy · Orchestrator (Neon Med / Helium High)"
                    && conv_mobile_pill == "agy · Orchestrator (Neon Med / Helium High)"
                    && conv_default_row == "Default (Orchestrator)",
                "Default Conversation must show Runtime Default Orchestrator on Desktop & Mobile (not neon high): resolved={resolved_conv:?} desktop={conv_desktop_pill:?} mobile={conv_mobile_pill:?} row={conv_default_row:?}"
            );

            // Live turn on Default Conversation must pass `--settings` + `session/set_model`.
            let launches_before_conv = effort_transport.launched_configs().len();
            let set_models_before_conv = effort_transport.set_model_calls().len();
            let conv_send_1 = world.client_call(
                "chat.send",
                json!({
                    "host_id": TARGET_HOST,
                    "thread_id": conv_tid,
                    "client_request_key": format!("rt-def-conv-1-{seed}"),
                    "text": "Run default conversation under runtime orchestrator default",
                    "trigger_turn": true,
                }),
                None,
            )?;
            let conv_aid_1 = conv_send_1["assistant_message_id"]
                .as_str()
                .context("conv assistant_message_id missing")?
                .to_owned();
            wait_for_completed_message_id(world, &conv_tid, &conv_aid_1)?;
            let conv_launches_1 = effort_transport.launched_configs();
            ensure!(
                conv_launches_1.len() == launches_before_conv + 1,
                "expected 1 launch for default conversation turn"
            );
            let conv_cfg_1 = &conv_launches_1[launches_before_conv];
            ensure!(
                conv_cfg_1.pre_args.len() == 2 && conv_cfg_1.pre_args[0] == "--settings",
                "Default conversation must emit agy orchestrator --settings pre_args, got: {:?}",
                conv_cfg_1.pre_args
            );
            let conv_settings_1: Value = serde_json::from_str(&conv_cfg_1.pre_args[1])?;
            let conv_set_models_1 = &effort_transport.set_model_calls()[set_models_before_conv..];
            ensure!(
                conv_cfg_1.model.as_deref() == Some("gemini-pro-orchestrator-neon")
                    && conv_settings_1["orchestrator"]["planner"].as_str()
                        == Some("Gemini 4 Neon (Medium)")
                    && conv_settings_1["orchestrator"]["executor"].as_str()
                        == Some("Gemini Helium (High)")
                    && conv_set_models_1
                        .iter()
                        .any(|m| m == "gemini-pro-orchestrator-neon"),
                "Default conversation wire config mismatch: cfg={conv_cfg_1:?} settings={conv_settings_1} set_models={conv_set_models_1:?}"
            );

            // Partial thread orchestrator override merges over runtime default.
            let _ = world.client_call(
                "chat.thread.update",
                json!({
                    "host_id": TARGET_HOST,
                    "thread_id": conv_tid,
                    "orchestrator": { "planner_effort": "high" },
                }),
                None,
            )?;
            let snap_partial = world.server(TARGET_HOST).unwrap().snapshot()?;
            let partial_summary = snap_partial
                .chat_threads
                .iter()
                .find(|t| t.id == conv_tid)
                .context("partial override conv missing")?;
            let partial_pill = canban_ui::chats::state::thread_acp_pill_label(
                partial_summary,
                main_bot_snap,
                &ui_rt_orch,
            );
            ensure!(
                partial_pill == "agy · Orchestrator (Neon High / Helium High)",
                "partial thread orchestrator override must merge over runtime default, got: {partial_pill:?}"
            );
            let launches_before_partial = effort_transport.launched_configs().len();
            let conv_send_partial = world.client_call(
                "chat.send",
                json!({
                    "host_id": TARGET_HOST,
                    "thread_id": conv_tid,
                    "client_request_key": format!("rt-def-conv-partial-{seed}"),
                    "text": "Verify merged partial orchestrator override on wire",
                    "trigger_turn": true,
                }),
                None,
            )?;
            let conv_aid_partial = conv_send_partial["assistant_message_id"]
                .as_str()
                .context("conv partial assistant_message_id missing")?
                .to_owned();
            wait_for_completed_message_id(world, &conv_tid, &conv_aid_partial)?;
            let partial_launches = effort_transport.launched_configs();
            ensure!(
                partial_launches.len() == launches_before_partial + 1,
                "partial orchestrator override must respawn warm session"
            );
            let partial_settings: Value =
                serde_json::from_str(&partial_launches[launches_before_partial].pre_args[1])?;
            ensure!(
                partial_settings["orchestrator"]["planner"].as_str()
                    == Some("Gemini 4 Neon (High)")
                    && partial_settings["orchestrator"]["executor"].as_str()
                        == Some("Gemini Helium (High)"),
                "partial override wire settings mismatch: {partial_settings}"
            );

            // Explicit non-orchestrator override suppresses runtime default orchestrator;
            // clearing back to Default restores runtime default orchestrator.
            let _ = world.client_call(
                "chat.thread.update",
                json!({
                    "host_id": TARGET_HOST,
                    "thread_id": conv_tid,
                    "acp_model": "gemini-4-carbon",
                }),
                None,
            )?;
            let snap_non_orch = world.server(TARGET_HOST).unwrap().snapshot()?;
            let non_orch_summary = snap_non_orch
                .chat_threads
                .iter()
                .find(|t| t.id == conv_tid)
                .context("non-orch conv missing")?;
            let resolved_non_orch = canban_ui::chats::state::resolve_ui_session_config(
                Some(non_orch_summary),
                main_bot_snap,
                &ui_rt_orch,
            );
            ensure!(
                !resolved_non_orch.is_orchestrator
                    && resolved_non_orch.effective_orchestrator.is_none()
                    && resolved_non_orch.display_model.as_deref() == Some("gemini-4-carbon"),
                "explicit non-orchestrator thread model must suppress runtime default orchestrator: {resolved_non_orch:?}"
            );
            let _ = world.client_call(
                "chat.thread.update",
                json!({
                    "host_id": TARGET_HOST,
                    "thread_id": conv_tid,
                    "acp_model": Value::Null,
                }),
                None,
            )?;
            let snap_restored = world.server(TARGET_HOST).unwrap().snapshot()?;
            let restored_summary = snap_restored
                .chat_threads
                .iter()
                .find(|t| t.id == conv_tid)
                .context("restored conv missing")?;
            ensure!(
                canban_ui::chats::state::thread_acp_pill_label(
                    restored_summary,
                    main_bot_snap,
                    &ui_rt_orch,
                ) == "agy · Orchestrator (Neon Med / Helium High)",
                "clearing thread model back to Default must restore runtime default orchestrator"
            );

            // Updating runtime default orchestrator via `agents.update` invalidates warm session
            // on the next turn.
            let rt_orch_v2 = canban_types::OrchestratorConfig {
                planner_model: Some("gemini-4-neon".to_owned()),
                planner_effort: Some("medium".to_owned()),
                worker_model: Some("gemini-4-hydrogen".to_owned()),
                worker_effort: Some("xhigh".to_owned()),
            };
            let _ = world.client_call(
                "config.agents.save",
                json!({
                    "host_id": TARGET_HOST,
                    "op": "set_profile_options",
                    "id": "agy",
                    "model": "orchestrator",
                    "orchestrator": rt_orch_v2,
                }),
                None,
            )?;
            let launches_before_v2 = effort_transport.launched_configs().len();
            let conv_send_v2 = world.client_call(
                "chat.send",
                json!({
                    "host_id": TARGET_HOST,
                    "thread_id": conv_tid,
                    "client_request_key": format!("rt-def-conv-v2-{seed}"),
                    "text": "Verify warm session respawns when Settings runtime orchestrator changes",
                    "trigger_turn": true,
                }),
                None,
            )?;
            let conv_aid_v2 = conv_send_v2["assistant_message_id"]
                .as_str()
                .context("conv v2 assistant_message_id missing")?
                .to_owned();
            wait_for_completed_message_id(world, &conv_tid, &conv_aid_v2)?;
            let v2_launches = effort_transport.launched_configs();
            ensure!(
                v2_launches.len() == launches_before_v2 + 1,
                "updating runtime orchestrator must respawn warm session"
            );
            let v2_settings: Value =
                serde_json::from_str(&v2_launches[launches_before_v2].pre_args[1])?;
            ensure!(
                v2_settings["orchestrator"]["executor"].as_str()
                    == Some("Gemini 4 Hydrogen (XHigh)"),
                "respawned warm session must apply updated runtime orchestrator: {v2_settings}"
            );

            let rt_list_v2 =
                world.client_call("acp.runtimes.list", json!({ "host_id": TARGET_HOST }), None)?;
            let ui_rt_v2: canban_ui::chats::state::AcpRuntimesState =
                serde_json::from_value(rt_list_v2)?;

            // 2) New Bot (omitting acp_agent & model -> adopts default_acp_agent + Runtime Default).
            let def_bot_res = world.client_call(
                "bot.create",
                json!({
                    "host_id": TARGET_HOST,
                    "name": "Default Runtime Bot",
                    "slug": format!("def-rt-bot-{seed}"),
                    "scope": "specialist",
                }),
                None,
            )?;
            let def_bot_id = unqualified_entity_id(
                def_bot_res["bot"]["id"]
                    .as_str()
                    .context("def bot id missing")?,
            )
            .to_owned();
            let def_bot_tid = format!("thread:bot:{def_bot_id}");
            let snap_def_bot = world.server(TARGET_HOST).unwrap().snapshot()?;
            let def_bot = snap_def_bot
                .bots
                .iter()
                .find(|b| b.id == def_bot_id)
                .context("def bot missing from snapshot")?;
            let def_bot_thread = snap_def_bot
                .chat_threads
                .iter()
                .find(|t| t.id == def_bot_tid)
                .context("def bot thread missing from snapshot")?;
            ensure!(
                def_bot.acp_agent == "agy"
                    && def_bot.model.is_none()
                    && def_bot.orchestrator.is_none()
                    && canban_ui::chats::state::bot_acp_pill_label(def_bot, &ui_rt_v2)
                        == "agy · Orchestrator (Neon Med / Hydrogen XHigh)"
                    && canban_ui::chats::state::thread_acp_pill_label(
                        def_bot_thread,
                        Some(def_bot),
                        &ui_rt_v2,
                    ) == "agy · Orchestrator (Neon Med / Hydrogen XHigh)",
                "New Bot at Default must adopt default_acp_agent + Runtime Default Orchestrator"
            );
            let launches_before_bot = effort_transport.launched_configs().len();
            let bot_send = world.client_call(
                "chat.send",
                json!({
                    "host_id": TARGET_HOST,
                    "thread_id": def_bot_tid,
                    "client_request_key": format!("rt-def-bot-1-{seed}"),
                    "text": "Run default new bot under runtime orchestrator default",
                    "trigger_turn": true,
                }),
                None,
            )?;
            let bot_aid = bot_send["assistant_message_id"]
                .as_str()
                .context("def bot assistant_message_id missing")?
                .to_owned();
            wait_for_completed_message_id(world, &def_bot_tid, &bot_aid)?;
            let bot_launches = effort_transport.launched_configs();
            let bot_cfg = &bot_launches[launches_before_bot];
            let bot_settings: Value = serde_json::from_str(&bot_cfg.pre_args[1])?;
            ensure!(
                bot_cfg.model.as_deref() == Some("gemini-pro-orchestrator-neon")
                    && bot_settings["orchestrator"]["planner"].as_str()
                        == Some("Gemini 4 Neon (Medium)")
                    && bot_settings["orchestrator"]["executor"].as_str()
                        == Some("Gemini 4 Hydrogen (XHigh)"),
                "New Bot live ACP launch must apply runtime default orchestrator: cfg={bot_cfg:?} settings={bot_settings}"
            );

            // 3) New Task / Card (pre-message UI + live ACP dispatch + switching default runtime to codex).
            let task_proj_dir = world.project_dir(&format!("rt-def-proj-{seed}"))?;
            world
                .exec_runner(TARGET_HOST)
                .unwrap()
                .register_git_repo(&task_proj_dir, crate::exec::SimGitRepo::default());
            let task_proj = world.client_call(
                "project.create",
                json!({
                    "host_id": TARGET_HOST,
                    "name": format!("RT Default Proj {seed}"),
                    "directory": task_proj_dir,
                }),
                None,
            )?;
            let task_proj_id = unqualified_entity_id(
                task_proj["id"]
                    .as_str()
                    .or_else(|| task_proj["project"]["id"].as_str())
                    .context("task project id missing")?,
            )
            .to_owned();
            let card_agy = world.client_call(
                "card.create",
                json!({
                    "host_id": TARGET_HOST,
                    "project_id": task_proj_id,
                    "title": format!("Task Default Agy {seed}"),
                }),
                None,
            )?;
            let card_agy_id = unqualified_entity_id(
                card_agy["id"]
                    .as_str()
                    .or_else(|| card_agy["card"]["id"].as_str())
                    .context("card_agy id missing")?,
            )
            .to_owned();
            let card_agy_tid = format!("thread:card:{card_agy_id}");

            // Pre-message Task session UI (thread=None, bot=None) resolves runtime default!
            let pre_task_resolved =
                canban_ui::chats::state::resolve_ui_session_config(None, None, &ui_rt_v2);
            ensure!(
                pre_task_resolved.agent == "agy"
                    && pre_task_resolved.is_orchestrator
                    && canban_ui::chats::state::format_session_pill_label(
                        &pre_task_resolved,
                        &ui_rt_v2,
                    ) == "agy · Orchestrator (Neon Med / Hydrogen XHigh)"
                    && canban_ui::mobile::chats::format_thread_acp_label(
                        &pre_task_resolved.agent,
                        None,
                        None,
                        None,
                        &ui_rt_v2,
                    ) == "agy · Orchestrator (Neon Med / Hydrogen XHigh)",
                "Pre-message Task thread must display Runtime Default Orchestrator: {pre_task_resolved:?}"
            );

            // Live Task ACP turn (bot_id=None, profile_id=None) uses default_acp_agent + Runtime Default!
            let launches_before_task_agy = effort_transport.launched_configs().len();
            let task_agy_send = world.client_call(
                "chat.send",
                json!({
                    "host_id": TARGET_HOST,
                    "thread_id": card_agy_tid,
                    "client_request_key": format!("rt-def-task-agy-{seed}"),
                    "text": "Run task card under default agy orchestrator",
                    "trigger_turn": true,
                }),
                None,
            )?;
            let task_agy_aid = task_agy_send["assistant_message_id"]
                .as_str()
                .context("task agy assistant_message_id missing")?
                .to_owned();
            wait_for_completed_message_id(world, &card_agy_tid, &task_agy_aid)?;
            let task_agy_launches = effort_transport.launched_configs();
            let task_agy_cfg = &task_agy_launches[launches_before_task_agy];
            let task_agy_settings: Value = serde_json::from_str(&task_agy_cfg.pre_args[1])?;
            ensure!(
                task_agy_cfg.backend == AcpBackendKind::Agy
                    && task_agy_cfg.model.as_deref() == Some("gemini-pro-orchestrator-neon")
                    && task_agy_settings["orchestrator"]["executor"].as_str()
                        == Some("Gemini 4 Hydrogen (XHigh)"),
                "Task card ACP turn must apply agy runtime default orchestrator: {task_agy_cfg:?} {task_agy_settings}"
            );

            // 4) Non-agy runtime (`codex`): configure Runtime Default (`gpt-5.4` + `xhigh`),
            //    switch default runtime via `acp.runtimes.set_default`, verify event + sync +
            //    single-model effort non-leakage + Task dispatch on codex!
            let _ = world.client_call(
                "config.agents.save",
                json!({
                    "host_id": TARGET_HOST,
                    "op": "set_profile_options",
                    "id": "codex",
                    "model": "gpt-5.4",
                    "effort": "xhigh",
                }),
                None,
            )?;
            let set_def_rx = world.server(TARGET_HOST).unwrap().subscribe();
            let set_def_codex = world.client_call(
                "acp.runtimes.set_default",
                json!({ "host_id": TARGET_HOST, "agent": "codex" }),
                None,
            )?;
            ensure!(
                set_def_codex["default_acp_agent"].as_str() == Some("codex"),
                "acp.runtimes.set_default must return codex: {set_def_codex}"
            );
            let mut saw_set_def_event = false;
            while let Ok(ev) = set_def_rx.try_recv() {
                if matches!(
                    ev,
                    canban_types::AppEvent::Changed {
                        topic: "acp_runtimes",
                        ..
                    }
                ) {
                    saw_set_def_event = true;
                }
            }
            ensure!(
                saw_set_def_event,
                "acp.runtimes.set_default must emit 'acp_runtimes' event"
            );
            let cfg_after_codex = world.server(TARGET_HOST).unwrap().config();
            ensure!(
                cfg_after_codex.default_acp_agent.as_deref() == Some("codex"),
                "persist_default_acp_agent must update default_acp_agent: {cfg_after_codex:?}"
            );
            if cfg_after_codex
                .runtimes
                .iter()
                .any(|p| p.id == "codex" && p.enabled && !p.is_identity())
            {
                ensure!(
                    cfg_after_codex.default_agent == "codex",
                    "persist_default_acp_agent must sync default_agent when codex is enabled"
                );
            }

            // Dispatch a second Task card on codex so codex capabilities cache populates and
            // verify live wire launch receives `gpt-5.4` + `xhigh`!
            let card_codex = world.client_call(
                "card.create",
                json!({
                    "host_id": TARGET_HOST,
                    "project_id": task_proj_id,
                    "title": format!("Task Default Codex {seed}"),
                }),
                None,
            )?;
            let card_codex_id = unqualified_entity_id(
                card_codex["id"]
                    .as_str()
                    .or_else(|| card_codex["card"]["id"].as_str())
                    .context("card_codex id missing")?,
            )
            .to_owned();
            let card_codex_tid = format!("thread:card:{card_codex_id}");
            let launches_before_task_codex = effort_transport.launched_configs().len();
            let task_codex_send = world.client_call(
                "chat.send",
                json!({
                    "host_id": TARGET_HOST,
                    "thread_id": card_codex_tid,
                    "client_request_key": format!("rt-def-task-codex-{seed}"),
                    "text": "Run task card under default codex runtime model & effort",
                    "trigger_turn": true,
                }),
                None,
            )?;
            let task_codex_aid = task_codex_send["assistant_message_id"]
                .as_str()
                .context("task codex assistant_message_id missing")?
                .to_owned();
            wait_for_completed_message_id(world, &card_codex_tid, &task_codex_aid)?;
            let task_codex_launches = effort_transport.launched_configs();
            let task_codex_cfg = &task_codex_launches[launches_before_task_codex];
            ensure!(
                task_codex_cfg.backend == AcpBackendKind::Codex
                    && task_codex_cfg.model.as_deref() == Some("gpt-5.4")
                    && task_codex_cfg.reasoning_effort.as_deref() == Some("xhigh"),
                "Task card on codex must apply runtime default gpt-5.4 + xhigh: {task_codex_cfg:?}"
            );

            // Verify Desktop & Mobile UI for codex runtime default + effort non-leakage on o4-mini!
            let rt_list_codex =
                world.client_call("acp.runtimes.list", json!({ "host_id": TARGET_HOST }), None)?;
            let ui_rt_codex: canban_ui::chats::state::AcpRuntimesState =
                serde_json::from_value(rt_list_codex)?;
            let pre_codex_task =
                canban_ui::chats::state::resolve_ui_session_config(None, None, &ui_rt_codex);
            let codex_desktop_pill =
                canban_ui::chats::state::format_session_pill_label(&pre_codex_task, &ui_rt_codex);
            let codex_mobile_pill = canban_ui::mobile::chats::format_thread_acp_label(
                &pre_codex_task.agent,
                None,
                None,
                None,
                &ui_rt_codex,
            );
            ensure!(
                pre_codex_task.agent == "codex"
                    && pre_codex_task.display_model.as_deref() == Some("gpt-5.4")
                    && pre_codex_task.configured_effort.as_deref() == Some("xhigh")
                    && codex_desktop_pill == "codex · gpt-5.4 · XHigh"
                    && codex_mobile_pill == "codex · GPT-5.4 · XHigh",
                "Codex runtime default UI mismatch: resolved={pre_codex_task:?} desktop={codex_desktop_pill:?} mobile={codex_mobile_pill:?}"
            );
            let codex_o4_override = canban_ui::chats::state::resolve_ui_session_config_from_layers(
                canban_types::SessionConfigLayer {
                    agent: Some("codex"),
                    model: Some("o4-mini"),
                    ..Default::default()
                },
                None,
                &ui_rt_codex,
            );
            let codex_o4_pill = canban_ui::chats::state::format_session_pill_label(
                &codex_o4_override,
                &ui_rt_codex,
            );
            ensure!(
                codex_o4_override.configured_effort.is_none()
                    && codex_o4_pill == "codex · o4-mini · Low",
                "Overriding codex model to o4-mini must NOT leak gpt-5.4 runtime default effort 'xhigh': resolved={codex_o4_override:?} pill={codex_o4_pill:?}"
            );

            // 5) Pure `parse_agy_settings_defaults` parser matrix.
            let parsed_orch = canban_runtimes::parse_agy_settings_defaults(
                r#"{
                    "model": "Orchestrator (Neon)",
                    "orchestrator": {
                        "planner": "Gemini Neon (Medium)",
                        "executor": "Gemini Helium (High)"
                    }
                }"#,
                &[],
            );
            ensure!(
                parsed_orch.model.as_deref() == Some("orchestrator")
                    && parsed_orch.effort.is_none()
                    && parsed_orch.orchestrator
                        == Some(canban_types::OrchestratorConfig {
                            planner_model: Some("gemini-4-neon".to_owned()),
                            planner_effort: Some("medium".to_owned()),
                            worker_model: Some("gemini-helium".to_owned()),
                            worker_effort: Some("high".to_owned()),
                        }),
                "parse_agy_settings_defaults orchestrator parse mismatch: {parsed_orch:?}"
            );
            let parsed_legacy_single = canban_runtimes::parse_agy_settings_defaults(
                r#"{
                    "model": "Gemini 4 Neon (Medium)",
                    "orchestrator": {
                        "planner": "Gemini 4 Neon (Medium)"
                    }
                }"#,
                &[],
            );
            ensure!(
                parsed_legacy_single.model.as_deref() == Some("gemini-4-neon")
                    && parsed_legacy_single.effort.as_deref() == Some("medium")
                    && parsed_legacy_single.orchestrator.is_none(),
                "parse_agy_settings_defaults legacy single model must normalize without leaking stale orchestrator: {parsed_legacy_single:?}"
            );
            let parsed_unknown = canban_runtimes::parse_agy_settings_defaults(
                r#"{ "model": "Nonexistent Future Model 999" }"#,
                &[],
            );
            ensure!(
                parsed_unknown.model.is_none()
                    && parsed_unknown.effort.is_none()
                    && parsed_unknown.orchestrator.is_none(),
                "parse_agy_settings_defaults must safely return empty for unknown model: {parsed_unknown:?}"
            );

            // Restore default runtime and clear runtime defaults before final quiesce.
            let _ = world.client_call(
                "acp.runtimes.set_default",
                json!({ "host_id": TARGET_HOST, "agent": "agy" }),
                None,
            )?;
            let _ = world.client_call(
                "config.agents.save",
                json!({
                    "host_id": TARGET_HOST,
                    "op": "set_profile_options",
                    "id": "agy",
                    "model": Value::Null,
                    "effort": Value::Null,
                    "orchestrator": Value::Null,
                }),
                None,
            )?;
            let _ = world.client_call(
                "config.agents.save",
                json!({
                    "host_id": TARGET_HOST,
                    "op": "set_profile_options",
                    "id": "codex",
                    "model": Value::Null,
                    "effort": Value::Null,
                }),
                None,
            )?;
            world.hit("acp.runtime_defaults_unified_session_verified");
        }

        // Restore default SimAcpTransport on target host before final quiesce.
        world.server(TARGET_HOST).unwrap().set_acp_transport(acp);

        oracle.check_step_invariants(world)?;
        world.hit("acp.mode_and_reasoning_effort_verified");

        world.heal_and_quiesce(5_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
