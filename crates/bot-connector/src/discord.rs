//! Discord Bot Gateway WebSocket + REST API transport for Canban Bots.

use crate::{
    ChannelBotIdentity, ChannelTransport, ChannelTransportError, InboundEvent, OutboundEdit,
    OutboundMessageReceipt, OutboundSend,
};
use anyhow::{Context, Result};
use canban_bots::ChannelPlatform;
use serde_json::{Value, json};
use std::{
    fmt,
    io::{ErrorKind, Read},
    net::TcpStream,
    sync::Mutex,
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket, stream::MaybeTlsStream};

/// Discord's server-side message length limit measured in Unicode characters.
pub const DISCORD_MAX_CHARS: usize = 2000;

const DEFAULT_DISCORD_API_BASE: &str = "https://discord.com/api/v10";
const DEFAULT_DISCORD_GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
const DISCORD_USER_AGENT: &str = "DiscordBot (https://canban.dev, 0.1.0)";
const MAX_DISCORD_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
/// GUILDS (1 << 0) | GUILD_MESSAGES (1 << 9) | DIRECT_MESSAGES (1 << 12) | MESSAGE_CONTENT (1 << 15) = 37377.
const DISCORD_GATEWAY_INTENTS: u64 = (1 << 0) | (1 << 9) | (1 << 12) | (1 << 15);
const GATEWAY_READ_SLICE_MS: u64 = 250;
const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

struct DiscordGatewayState {
    socket: Option<WebSocket<MaybeTlsStream<TcpStream>>>,
    session_id: Option<String>,
    resume_gateway_url: Option<String>,
    last_seq: Option<u64>,
    heartbeat_interval_ms: Option<u64>,
    last_heartbeat_at: Instant,
    last_heartbeat_acked: bool,
    bot_user_id: Option<String>,
    next_update_id: i64,
}

/// Production Discord Bot transport using the Gateway WebSocket for inbound events
/// and Discord REST API v10 over `ureq` for outbound operations.
pub struct DiscordTransport {
    account_id: String,
    token: String,
    api_base: String,
    gateway_url: String,
    bot_user_id: Option<String>,
    bot_username: Option<String>,
    agent: ureq::Agent,
    gateway: Mutex<Option<DiscordGatewayState>>,
}

impl fmt::Debug for DiscordTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscordTransport")
            .field("account_id", &self.account_id)
            .field("token", &"[REDACTED]")
            .field("api_base", &self.api_base)
            .field("gateway_url", &self.gateway_url)
            .field("bot_user_id", &self.bot_user_id)
            .field("bot_username", &self.bot_username)
            .finish_non_exhaustive()
    }
}

impl DiscordTransport {
    pub fn new(account_id: impl Into<String>, token: impl Into<String>) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        Self {
            account_id: account_id.into(),
            token: token.into(),
            api_base: DEFAULT_DISCORD_API_BASE.to_owned(),
            gateway_url: DEFAULT_DISCORD_GATEWAY_URL.to_owned(),
            bot_user_id: None,
            bot_username: None,
            agent,
            gateway: Mutex::new(None),
        }
    }

    pub fn with_bot_identity(mut self, user_id: Option<String>, username: Option<String>) -> Self {
        self.bot_user_id = user_id;
        self.bot_username = username;
        self
    }

    pub fn with_api_base(mut self, base_url: impl Into<String>) -> Self {
        self.api_base = base_url.into().trim_end_matches('/').to_owned();
        self
    }

    pub fn with_gateway_url(mut self, gateway_url: impl Into<String>) -> Self {
        self.gateway_url = gateway_url.into();
        self
    }

    fn auth_header(&self) -> String {
        format!("Bot {}", self.token)
    }

    fn redact(&self, text: &str) -> String {
        if self.token.is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.token, "[REDACTED]")
        }
    }

    fn map_rest_response(&self, mut response: ureq::http::Response<ureq::Body>) -> Result<Value> {
        let status = response.status().as_u16();
        let retry_after_header = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<f64>().ok());

        let mut raw = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(MAX_DISCORD_RESPONSE_BYTES + 1)
            .read_to_end(&mut raw)
            .map_err(|err| {
                ChannelTransportError::Transient(
                    self.redact(&format!("failed to read Discord API response: {err}")),
                )
            })?;

        if (200..300).contains(&status) {
            if raw.is_empty() || status == 204 {
                return Ok(Value::Null);
            }
            let parsed: Value = serde_json::from_slice(&raw).map_err(|err| {
                ChannelTransportError::Transient(
                    self.redact(&format!("failed to parse Discord API JSON response: {err}")),
                )
            })?;
            return Ok(parsed);
        }

        let parsed: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
        let raw_message = parsed
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if raw.is_empty() {
                    format!("HTTP {status}")
                } else {
                    String::from_utf8_lossy(&raw).into_owned()
                }
            });
        let description = self.redact(&raw_message);

        let err = match status {
            401 | 403 => ChannelTransportError::AuthError(description),
            429 => {
                let retry_after_f64 = parsed
                    .get("retry_after")
                    .and_then(Value::as_f64)
                    .or(retry_after_header)
                    .unwrap_or(5.0);
                let retry_after_secs = retry_after_f64.ceil().max(1.0) as u64;
                ChannelTransportError::RateLimited {
                    retry_after_secs,
                    description,
                }
            }
            400 => ChannelTransportError::BadRequest(description),
            _ => ChannelTransportError::Transient(format!("HTTP {status}: {description}")),
        };
        Err(err.into())
    }

    fn rest_get(&self, path: &str) -> Result<Value> {
        let url = format!("{}{path}", self.api_base);
        let response = self
            .agent
            .get(&url)
            .header("Authorization", &self.auth_header())
            .header("User-Agent", DISCORD_USER_AGENT)
            .call()
            .map_err(|err| ChannelTransportError::Transient(self.redact(&err.to_string())))?;
        self.map_rest_response(response)
    }

    fn rest_post_json(&self, path: &str, body: &Value) -> Result<Value> {
        let url = format!("{}{path}", self.api_base);
        let response = self
            .agent
            .post(&url)
            .header("Authorization", &self.auth_header())
            .header("User-Agent", DISCORD_USER_AGENT)
            .send_json(body)
            .map_err(|err| ChannelTransportError::Transient(self.redact(&err.to_string())))?;
        self.map_rest_response(response)
    }

    fn rest_post_empty(&self, path: &str) -> Result<Value> {
        let url = format!("{}{path}", self.api_base);
        let response = self
            .agent
            .post(&url)
            .header("Authorization", &self.auth_header())
            .header("User-Agent", DISCORD_USER_AGENT)
            .send_empty()
            .map_err(|err| ChannelTransportError::Transient(self.redact(&err.to_string())))?;
        self.map_rest_response(response)
    }

    fn rest_patch_json(&self, path: &str, body: &Value) -> Result<Value> {
        let url = format!("{}{path}", self.api_base);
        let response = self
            .agent
            .patch(&url)
            .header("Authorization", &self.auth_header())
            .header("User-Agent", DISCORD_USER_AGENT)
            .send_json(body)
            .map_err(|err| ChannelTransportError::Transient(self.redact(&err.to_string())))?;
        self.map_rest_response(response)
    }

    fn ensure_gateway_connected(&self, state: &mut DiscordGatewayState) -> Result<()> {
        if state.socket.is_some() {
            return Ok(());
        }
        let target_url = if state.session_id.is_some() && state.last_seq.is_some() {
            state
                .resume_gateway_url
                .as_deref()
                .map(normalize_gateway_url)
                .unwrap_or_else(|| self.gateway_url.clone())
        } else {
            self.gateway_url.clone()
        };

        let (ws, _) = tungstenite::connect(&target_url).map_err(|err| {
            ChannelTransportError::Transient(
                self.redact(&format!("Discord gateway connect failed: {err}")),
            )
        })?;
        state.socket = Some(ws);
        state.heartbeat_interval_ms = None;
        state.last_heartbeat_at = Instant::now();
        state.last_heartbeat_acked = true;
        Ok(())
    }

    fn send_gateway_json(&self, state: &mut DiscordGatewayState, payload: &Value) -> Result<()> {
        let Some(ws) = state.socket.as_mut() else {
            return Err(ChannelTransportError::Transient(
                "Discord gateway socket not connected".to_owned(),
            )
            .into());
        };
        ws.send(Message::Text(payload.to_string().into()))
            .map_err(|err| {
                ChannelTransportError::Transient(
                    self.redact(&format!("Discord gateway send failed: {err}")),
                )
                .into()
            })
    }

    fn send_heartbeat(&self, state: &mut DiscordGatewayState) -> Result<()> {
        let payload = json!({
            "op": 1,
            "d": state.last_seq,
        });
        self.send_gateway_json(state, &payload)?;
        state.last_heartbeat_at = Instant::now();
        state.last_heartbeat_acked = false;
        Ok(())
    }

    fn send_identify_or_resume(&self, state: &mut DiscordGatewayState) -> Result<()> {
        let payload =
            if let (Some(session_id), Some(seq)) = (state.session_id.as_deref(), state.last_seq) {
                json!({
                    "op": 6,
                    "d": {
                        "token": self.token,
                        "session_id": session_id,
                        "seq": seq,
                    }
                })
            } else {
                json!({
                    "op": 2,
                    "d": {
                        "token": self.token,
                        "intents": DISCORD_GATEWAY_INTENTS,
                        "properties": {
                            "os": "linux",
                            "browser": "canban",
                            "device": "canban",
                        }
                    }
                })
            };
        self.send_gateway_json(state, &payload)
    }
}

impl ChannelTransport for DiscordTransport {
    fn get_me(&self) -> Result<ChannelBotIdentity> {
        let result = self.rest_get("/users/@me")?;
        let user_id = result
            .get("id")
            .and_then(json_id_to_string)
            .context("Discord /users/@me missing id")?;
        let username = result
            .get("username")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let display_name = result
            .get("global_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or(username.as_deref())
            .unwrap_or("Bot")
            .to_owned();
        Ok(ChannelBotIdentity {
            user_id,
            username,
            display_name,
        })
    }

    fn poll_updates(&self, offset: Option<i64>, timeout_secs: u64) -> Result<Vec<InboundEvent>> {
        let mut guard = self
            .gateway
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = guard.get_or_insert_with(|| DiscordGatewayState {
            socket: None,
            session_id: None,
            resume_gateway_url: None,
            last_seq: None,
            heartbeat_interval_ms: None,
            last_heartbeat_at: Instant::now(),
            last_heartbeat_acked: true,
            bot_user_id: self.bot_user_id.clone(),
            next_update_id: offset.unwrap_or(0),
        });
        if let Some(off) = offset {
            let floor = off.saturating_sub(1);
            if floor > state.next_update_id {
                state.next_update_id = floor;
            }
        }

        self.ensure_gateway_connected(state)?;

        let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
        let mut events = Vec::new();

        while Instant::now() < deadline {
            if let Some(interval_ms) = state.heartbeat_interval_ms
                && state.last_heartbeat_at.elapsed() >= Duration::from_millis(interval_ms)
            {
                if !state.last_heartbeat_acked {
                    reset_gateway_socket(state, false);
                    break;
                }
                if let Err(err) = self.send_heartbeat(state) {
                    reset_gateway_socket(state, false);
                    if events.is_empty() {
                        return Err(err);
                    }
                    break;
                }
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let mut slice = remaining.min(Duration::from_millis(GATEWAY_READ_SLICE_MS));
            if let Some(interval_ms) = state.heartbeat_interval_ms {
                let until_hb = Duration::from_millis(interval_ms)
                    .saturating_sub(state.last_heartbeat_at.elapsed());
                if !until_hb.is_zero() {
                    slice = slice.min(until_hb);
                }
            }
            let slice = slice.max(Duration::from_millis(10));

            let read_result = {
                let Some(ws) = state.socket.as_mut() else {
                    break;
                };
                if let Err(err) = set_socket_read_timeout(ws.get_mut(), Some(slice)) {
                    reset_gateway_socket(state, false);
                    if events.is_empty() {
                        return Err(ChannelTransportError::Transient(
                            self.redact(&format!("Discord gateway set_read_timeout failed: {err}")),
                        )
                        .into());
                    }
                    break;
                }
                ws.read()
            };

            match read_result {
                Ok(Message::Text(text)) => {
                    let Ok(payload) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    let op = payload
                        .get("op")
                        .and_then(Value::as_u64)
                        .unwrap_or(u64::MAX);
                    match op {
                        10 => {
                            let interval_ms = payload
                                .pointer("/d/heartbeat_interval")
                                .and_then(Value::as_u64)
                                .unwrap_or(41_250)
                                .max(1_000);
                            state.heartbeat_interval_ms = Some(interval_ms);
                            state.last_heartbeat_at = Instant::now();
                            state.last_heartbeat_acked = true;
                            if let Err(err) = self.send_identify_or_resume(state) {
                                reset_gateway_socket(state, false);
                                if events.is_empty() {
                                    return Err(err);
                                }
                                break;
                            }
                        }
                        1 => {
                            if let Err(err) = self.send_heartbeat(state) {
                                reset_gateway_socket(state, false);
                                if events.is_empty() {
                                    return Err(err);
                                }
                                break;
                            }
                        }
                        11 => {
                            state.last_heartbeat_acked = true;
                        }
                        7 => {
                            reset_gateway_socket(state, false);
                            break;
                        }
                        9 => {
                            let resumable =
                                payload.get("d").and_then(Value::as_bool).unwrap_or(false);
                            reset_gateway_socket(state, !resumable);
                            break;
                        }
                        0 => {
                            if let Some(seq) = payload.get("s").and_then(Value::as_u64) {
                                state.last_seq = Some(seq);
                            }
                            let event_type = payload.get("t").and_then(Value::as_str);
                            match event_type {
                                Some("READY") => {
                                    if let Some(d) = payload.get("d") {
                                        if let Some(sid) =
                                            d.get("session_id").and_then(Value::as_str)
                                        {
                                            state.session_id = Some(sid.to_owned());
                                        }
                                        if let Some(url) =
                                            d.get("resume_gateway_url").and_then(Value::as_str)
                                        {
                                            state.resume_gateway_url = Some(url.to_owned());
                                        }
                                        if let Some(uid) =
                                            d.pointer("/user/id").and_then(json_id_to_string)
                                        {
                                            state.bot_user_id = Some(uid);
                                        }
                                    }
                                }
                                Some("MESSAGE_CREATE") => {
                                    if let Some(d) = payload.get("d") {
                                        let bot_uid = state
                                            .bot_user_id
                                            .as_deref()
                                            .or(self.bot_user_id.as_deref());
                                        let next_id = state.next_update_id.saturating_add(1);
                                        if let Some(ev) = parse_discord_message_create(
                                            &self.account_id,
                                            bot_uid,
                                            next_id,
                                            d,
                                        ) {
                                            state.next_update_id = next_id;
                                            events.push(ev);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Message::Ping(data)) => {
                    if let Some(ws) = state.socket.as_mut() {
                        let _ = ws.send(Message::Pong(data));
                    }
                }
                Ok(Message::Close(frame)) => {
                    let close_code = frame.as_ref().map(|f| u16::from(f.code));
                    let is_auth_close = matches!(close_code, Some(4004 | 4010..=4014));
                    reset_gateway_socket(state, is_auth_close);
                    if is_auth_close && events.is_empty() {
                        let reason = frame
                            .as_ref()
                            .map(|f| f.reason.as_str())
                            .unwrap_or("gateway authentication or intent error");
                        return Err(ChannelTransportError::AuthError(self.redact(&format!(
                            "Discord gateway closed ({}): {reason}",
                            close_code.unwrap_or_default()
                        )))
                        .into());
                    }
                    break;
                }
                Ok(Message::Binary(_) | Message::Pong(_) | Message::Frame(_)) => {}
                Err(tungstenite::Error::Io(io_err))
                    if matches!(io_err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    if !events.is_empty() {
                        break;
                    }
                }
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                    reset_gateway_socket(state, false);
                    break;
                }
                Err(err) => {
                    reset_gateway_socket(state, false);
                    if events.is_empty() {
                        return Err(ChannelTransportError::Transient(
                            self.redact(&format!("Discord gateway read failed: {err}")),
                        )
                        .into());
                    }
                    break;
                }
            }
        }

        Ok(events)
    }

    fn send_message(&self, req: &OutboundSend) -> Result<OutboundMessageReceipt> {
        let chunks = chunk_chars(&req.text, DISCORD_MAX_CHARS);
        let path = format!("/channels/{}/messages", req.chat_id);
        let reply_id = req
            .reply_to_message_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut last_message_id = String::new();
        for (idx, chunk) in chunks.iter().enumerate() {
            let mut payload = json!({
                "content": chunk,
            });
            if idx == 0
                && let Some(ref_id) = reply_id
            {
                payload["message_reference"] = json!({
                    "message_id": ref_id,
                });
            }
            let result = self.rest_post_json(&path, &payload)?;
            if let Some(id) = result.get("id").and_then(json_id_to_string) {
                last_message_id = id;
            }
        }

        Ok(OutboundMessageReceipt {
            message_id: last_message_id,
            chat_id: req.chat_id.clone(),
            used_plain_fallback: false,
        })
    }

    fn edit_message(&self, req: &OutboundEdit) -> Result<OutboundMessageReceipt> {
        let path = format!("/channels/{}/messages/{}", req.chat_id, req.message_id);
        let content = truncate_chars(&req.text, DISCORD_MAX_CHARS);
        let payload = json!({
            "content": content,
        });
        let result = self.rest_patch_json(&path, &payload)?;
        let message_id = result
            .get("id")
            .and_then(json_id_to_string)
            .unwrap_or_else(|| req.message_id.clone());
        Ok(OutboundMessageReceipt {
            message_id,
            chat_id: req.chat_id.clone(),
            used_plain_fallback: false,
        })
    }

    fn send_typing(&self, chat_id: &str, _topic_id: Option<&str>) -> Result<()> {
        let path = format!("/channels/{chat_id}/typing");
        let _ = self.rest_post_empty(&path)?;
        Ok(())
    }
}

fn reset_gateway_socket(state: &mut DiscordGatewayState, clear_session: bool) {
    if let Some(mut ws) = state.socket.take() {
        let _ = ws.close(None);
    }
    state.heartbeat_interval_ms = None;
    state.last_heartbeat_acked = true;
    if clear_session {
        state.session_id = None;
        state.resume_gateway_url = None;
        state.last_seq = None;
    }
}

fn set_socket_read_timeout(
    stream: &mut MaybeTlsStream<TcpStream>,
    timeout: Option<Duration>,
) -> std::io::Result<()> {
    match stream {
        MaybeTlsStream::Plain(tcp) => tcp.set_read_timeout(timeout),
        MaybeTlsStream::Rustls(tls) => tls.get_ref().set_read_timeout(timeout),
        _ => Ok(()),
    }
}

fn normalize_gateway_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.contains('?') {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/?v=10&encoding=json")
    }
}

fn json_id_to_string(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::to_owned)
        .or_else(|| v.as_u64().map(|n| n.to_string()))
        .or_else(|| v.as_i64().map(|n| n.to_string()))
}

fn snowflake_timestamp_ms(id: &str) -> u64 {
    id.parse::<u64>()
        .ok()
        .filter(|&n| n >= (1u64 << 22))
        .map(|n| (n >> 22).saturating_add(DISCORD_EPOCH_MS))
        .unwrap_or(0)
}

pub fn chunk_chars(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 || text.is_empty() {
        return vec![text.to_owned()];
    }
    let mut chunks = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let split_byte = rest
            .char_indices()
            .nth(max_chars)
            .map_or(rest.len(), |(byte_idx, _)| byte_idx);
        chunks.push(rest[..split_byte].to_owned());
        rest = &rest[split_byte..];
    }
    chunks
}

pub fn truncate_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &text[..byte_idx],
        None => text,
    }
}

/// Pure, deterministic parser mapping a Discord Gateway `MESSAGE_CREATE` dispatch payload
/// into a normalized [`InboundEvent`].
pub fn parse_discord_message_create(
    account_id: &str,
    bot_user_id: Option<&str>,
    update_id: i64,
    payload: &Value,
) -> Option<InboundEvent> {
    let chat_id = payload.get("channel_id").and_then(json_id_to_string)?;
    let message_id = payload.get("id").and_then(json_id_to_string)?;
    let is_group = payload.get("guild_id").is_some_and(|v| !v.is_null());

    let author = payload.get("author")?;
    let sender_user_id = author.get("id").and_then(json_id_to_string)?;

    if bot_user_id.is_some_and(|bid| !bid.is_empty() && bid == sender_user_id) {
        return None;
    }

    let sender_username = author
        .get("username")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let sender_display_name = author
        .get("global_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or(sender_username.as_deref())
        .unwrap_or(&sender_user_id)
        .to_owned();
    let sender_is_bot = author.get("bot").and_then(Value::as_bool).unwrap_or(false);

    let text = payload
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let mentions_bot = bot_user_id.is_some_and(|bid| {
        if bid.is_empty() {
            return false;
        }
        let in_mentions = payload
            .get("mentions")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .any(|m| m.get("id").and_then(json_id_to_string).as_deref() == Some(bid))
            });
        let in_content =
            text.contains(&format!("<@{bid}>")) || text.contains(&format!("<@!{bid}>"));
        in_mentions || in_content
    });

    let reply_to_bot = bot_user_id.is_some_and(|bid| {
        !bid.is_empty()
            && payload
                .pointer("/referenced_message/author/id")
                .and_then(json_id_to_string)
                .as_deref()
                == Some(bid)
    });

    let received_at_ms = snowflake_timestamp_ms(&message_id);

    Some(InboundEvent {
        update_id,
        account_id: account_id.to_owned(),
        platform: ChannelPlatform::Discord,
        chat_id,
        topic_id: None,
        chat_title: None,
        is_group,
        message_id,
        sender_user_id,
        sender_username,
        sender_display_name,
        sender_is_bot,
        bot_hop_count: u8::from(sender_is_bot),
        mentions_bot,
        reply_to_bot,
        text,
        received_at_ms,
    })
}
