//! Feishu / Lark Long-Connection WebSocket + Open API transport for Canban Bots.

use crate::{
    ChannelBotIdentity, ChannelTransport, ChannelTransportError, InboundEvent, OutboundEdit,
    OutboundMessageReceipt, OutboundSend,
};
use anyhow::{Context, Result, anyhow};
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

/// Maximum characters per Feishu text message chunk (safe margin below Feishu's 4000-char limit).
pub const FEISHU_MAX_CHARS: usize = 3500;

/// Proto3 `pbbp2.Frame.method` value for control frames (ping / pong).
pub const FRAME_METHOD_CONTROL: i32 = 0;

/// Proto3 `pbbp2.Frame.method` value for data frames (events / ACKs).
pub const FRAME_METHOD_DATA: i32 = 1;

const DEFAULT_FEISHU_API_BASE: &str = "https://open.feishu.cn";
const MAX_FEISHU_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const TOKEN_REFRESH_LEAD_SECS: u64 = 120;
const DEFAULT_TOKEN_EXPIRE_SECS: u64 = 7200;
const DEFAULT_PING_INTERVAL_SECS: u64 = 120;
const WS_READ_SLICE_MS: u64 = 250;

/// Feishu Long-Connection `pbbp2.Frame` proto3 message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FeishuWsFrame {
    pub seq_id: u64,
    pub log_id: u64,
    pub service: i32,
    pub method: i32,
    pub headers: Vec<(String, String)>,
    pub payload_encoding: String,
    pub payload_type: String,
    pub payload: Vec<u8>,
    pub log_id_new: String,
}

impl FeishuWsFrame {
    fn header(&self, key: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

struct CachedTenantToken {
    token: String,
    refresh_at: Instant,
}

struct FeishuWsState {
    socket: WebSocket<MaybeTlsStream<TcpStream>>,
    service_id: i32,
    ping_interval: Duration,
    last_ping_at: Instant,
    ping_seq_id: u64,
}

/// Production Feishu / Lark Open API + Long-Connection WebSocket transport.
pub struct FeishuTransport {
    account_id: String,
    app_id: String,
    app_secret: String,
    api_base: String,
    bot_user_id: Option<String>,
    bot_username: Option<String>,
    agent: ureq::Agent,
    cached_token: Mutex<Option<CachedTenantToken>>,
    ws_state: Mutex<Option<FeishuWsState>>,
    next_update_id: Mutex<i64>,
}

impl fmt::Debug for FeishuTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FeishuTransport")
            .field("account_id", &self.account_id)
            .field("app_id", &self.app_id)
            .field("app_secret", &"[REDACTED]")
            .field("api_base", &self.api_base)
            .field("bot_user_id", &self.bot_user_id)
            .field("bot_username", &self.bot_username)
            .finish_non_exhaustive()
    }
}

impl FeishuTransport {
    pub fn new(
        account_id: impl Into<String>,
        app_id: impl Into<String>,
        app_secret: impl Into<String>,
    ) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(45)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        Self {
            account_id: account_id.into(),
            app_id: app_id.into(),
            app_secret: app_secret.into(),
            api_base: DEFAULT_FEISHU_API_BASE.to_owned(),
            bot_user_id: None,
            bot_username: None,
            agent,
            cached_token: Mutex::new(None),
            ws_state: Mutex::new(None),
            next_update_id: Mutex::new(1),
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

    fn redact(&self, text: &str, active_token: Option<&str>) -> String {
        let mut out = text.to_owned();
        if !self.app_secret.is_empty() {
            out = out.replace(&self.app_secret, "[REDACTED]");
        }
        if let Some(tok) = active_token
            && !tok.is_empty()
        {
            out = out.replace(tok, "[REDACTED]");
        }
        if let Ok(guard) = self.cached_token.try_lock()
            && let Some(cached) = guard.as_ref()
            && !cached.token.is_empty()
        {
            out = out.replace(&cached.token, "[REDACTED]");
        }
        out
    }

    fn invalidate_cached_token(&self) {
        if let Ok(mut guard) = self.cached_token.lock() {
            *guard = None;
        }
    }

    fn map_feishu_error(
        &self,
        status: u16,
        code: Option<i64>,
        msg: &str,
        active_token: Option<&str>,
    ) -> ChannelTransportError {
        let clean_msg = self.redact(msg, active_token);
        if matches!(status, 401 | 403)
            || matches!(
                code,
                Some(
                    10002
                        | 10003
                        | 10014
                        | 20001
                        | 99991661
                        | 99991663
                        | 99991664
                        | 99991665
                        | 99991668
                        | 99991671
                        | 99991672
                )
            )
        {
            return ChannelTransportError::AuthError(clean_msg);
        }
        if status == 429 || matches!(code, Some(99991400 | 99991403)) {
            return ChannelTransportError::RateLimited {
                retry_after_secs: 5,
                description: clean_msg,
            };
        }
        if status == 400 {
            return ChannelTransportError::BadRequest(clean_msg);
        }
        let prefix = match code {
            Some(c) => format!("Feishu error {c} (HTTP {status})"),
            None => format!("HTTP {status}"),
        };
        ChannelTransportError::Transient(format!("{prefix}: {clean_msg}"))
    }

    fn read_json_response(
        &self,
        mut response: ureq::http::Response<ureq::Body>,
        active_token: Option<&str>,
    ) -> Result<Value> {
        let status = response.status().as_u16();
        let mut raw = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(MAX_FEISHU_RESPONSE_BYTES + 1)
            .read_to_end(&mut raw)
            .map_err(|err| {
                ChannelTransportError::Transient(self.redact(
                    &format!("failed to read Feishu API response: {err}"),
                    active_token,
                ))
            })?;

        let parsed: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| {
            json!({
                "code": i64::from(status),
                "msg": String::from_utf8_lossy(&raw).into_owned(),
            })
        });

        let code = parsed.get("code").and_then(Value::as_i64);
        if (200..300).contains(&status) && code == Some(0) {
            return Ok(parsed);
        }

        if matches!(status, 401) || matches!(code, Some(99991661 | 99991663 | 99991668)) {
            self.invalidate_cached_token();
        }

        let msg = parsed
            .get("msg")
            .and_then(Value::as_str)
            .or_else(|| parsed.get("message").and_then(Value::as_str))
            .unwrap_or("unknown Feishu API error");
        Err(self
            .map_feishu_error(status, code, msg, active_token)
            .into())
    }

    fn tenant_access_token(&self) -> Result<String> {
        let now = Instant::now();
        {
            let guard = self
                .cached_token
                .lock()
                .map_err(|_| anyhow!("Feishu token cache lock poisoned"))?;
            if let Some(cached) = guard.as_ref()
                && now < cached.refresh_at
            {
                return Ok(cached.token.clone());
            }
        }

        let url = format!(
            "{}/open-apis/auth/v3/tenant_access_token/internal",
            self.api_base
        );
        let body = json!({
            "app_id": self.app_id,
            "app_secret": self.app_secret,
        });
        let response =
            self.agent.post(&url).send_json(&body).map_err(|err| {
                ChannelTransportError::Transient(self.redact(&err.to_string(), None))
            })?;
        let parsed = self.read_json_response(response, None)?;

        let token = parsed
            .get("tenant_access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ChannelTransportError::AuthError(
                    "Feishu tenant_access_token response missing token".to_owned(),
                )
            })?
            .to_owned();
        let expire_secs = parsed
            .get("expire")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TOKEN_EXPIRE_SECS);
        let valid_secs = expire_secs.saturating_sub(TOKEN_REFRESH_LEAD_SECS);
        let refresh_at = Instant::now() + Duration::from_secs(valid_secs);

        let mut guard = self
            .cached_token
            .lock()
            .map_err(|_| anyhow!("Feishu token cache lock poisoned"))?;
        *guard = Some(CachedTenantToken {
            token: token.clone(),
            refresh_at,
        });
        Ok(token)
    }

    fn call_get(&self, path: &str) -> Result<Value> {
        let token = self.tenant_access_token()?;
        let url = format!("{}{path}", self.api_base);
        let auth_header = format!("Bearer {token}");
        let response = self
            .agent
            .get(&url)
            .header("Authorization", &auth_header)
            .call()
            .map_err(|err| {
                ChannelTransportError::Transient(self.redact(&err.to_string(), Some(&token)))
            })?;
        self.read_json_response(response, Some(&token))
    }

    fn call_post(&self, path: &str, body: &Value) -> Result<Value> {
        let token = self.tenant_access_token()?;
        let url = format!("{}{path}", self.api_base);
        let auth_header = format!("Bearer {token}");
        let response = self
            .agent
            .post(&url)
            .header("Authorization", &auth_header)
            .send_json(body)
            .map_err(|err| {
                ChannelTransportError::Transient(self.redact(&err.to_string(), Some(&token)))
            })?;
        self.read_json_response(response, Some(&token))
    }

    fn call_patch(&self, path: &str, body: &Value) -> Result<Value> {
        let token = self.tenant_access_token()?;
        let url = format!("{}{path}", self.api_base);
        let auth_header = format!("Bearer {token}");
        let response = self
            .agent
            .patch(&url)
            .header("Authorization", &auth_header)
            .send_json(body)
            .map_err(|err| {
                ChannelTransportError::Transient(self.redact(&err.to_string(), Some(&token)))
            })?;
        self.read_json_response(response, Some(&token))
    }

    fn connect_ws(&self) -> Result<FeishuWsState> {
        let url = format!("{}/callback/ws/endpoint", self.api_base);
        let body = json!({
            "AppID": self.app_id,
            "AppSecret": self.app_secret,
        });
        let response = self
            .agent
            .post(&url)
            .header("locale", "zh")
            .send_json(&body)
            .map_err(|err| ChannelTransportError::Transient(self.redact(&err.to_string(), None)))?;
        let parsed = self.read_json_response(response, None)?;

        let data = parsed.get("data").ok_or_else(|| {
            ChannelTransportError::Transient("Feishu ws/endpoint missing data".to_owned())
        })?;
        let ws_url = data
            .get("URL")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ChannelTransportError::Transient("Feishu ws/endpoint missing data.URL".to_owned())
            })?;

        let ping_interval_secs = data
            .pointer("/ClientConfig/PingInterval")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_PING_INTERVAL_SECS)
            .max(5);

        let parsed_url = url::Url::parse(ws_url).map_err(|err| {
            ChannelTransportError::Transient(
                self.redact(&format!("invalid Feishu WebSocket URL: {err}"), None),
            )
        })?;
        let service_id = parsed_url
            .query_pairs()
            .find(|(k, _)| k == "service_id")
            .and_then(|(_, v)| v.parse::<i32>().ok())
            .unwrap_or(0);

        let (socket, _resp) = tungstenite::connect(ws_url).map_err(|err| {
            ChannelTransportError::Transient(
                self.redact(&format!("failed to connect Feishu WebSocket: {err}"), None),
            )
        })?;

        Ok(FeishuWsState {
            socket,
            service_id,
            ping_interval: Duration::from_secs(ping_interval_secs),
            last_ping_at: Instant::now(),
            ping_seq_id: 0,
        })
    }

    fn allocate_update_id(&self, min_offset: Option<i64>) -> Result<i64> {
        let mut guard = self
            .next_update_id
            .lock()
            .map_err(|_| anyhow!("Feishu update_id lock poisoned"))?;
        if let Some(off) = min_offset
            && *guard < off
        {
            *guard = off;
        }
        let id = *guard;
        *guard = guard.saturating_add(1);
        Ok(id)
    }
}

fn set_ws_read_timeout(
    socket: &WebSocket<MaybeTlsStream<TcpStream>>,
    timeout: Duration,
) -> std::io::Result<()> {
    match socket.get_ref() {
        MaybeTlsStream::Plain(stream) => stream.set_read_timeout(Some(timeout)),
        MaybeTlsStream::Rustls(stream) => stream.get_ref().set_read_timeout(Some(timeout)),
        _ => Ok(()),
    }
}

impl ChannelTransport for FeishuTransport {
    fn get_me(&self) -> Result<ChannelBotIdentity> {
        let parsed = self.call_get("/open-apis/bot/v3/info")?;
        let bot = parsed
            .get("bot")
            .or_else(|| parsed.pointer("/data/bot"))
            .context("Feishu bot/v3/info missing bot object")?;
        let user_id = bot
            .get("open_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .context("Feishu bot/v3/info missing bot.open_id")?
            .to_owned();
        let display_name = bot
            .get("app_name")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.app_id)
            .to_owned();
        Ok(ChannelBotIdentity {
            user_id,
            username: Some(self.app_id.clone()),
            display_name,
        })
    }

    fn poll_updates(&self, offset: Option<i64>, timeout_secs: u64) -> Result<Vec<InboundEvent>> {
        if let Some(off) = offset {
            let mut id_guard = self
                .next_update_id
                .lock()
                .map_err(|_| anyhow!("Feishu update_id lock poisoned"))?;
            if *id_guard < off {
                *id_guard = off;
            }
        }

        let mut ws_guard = self
            .ws_state
            .lock()
            .map_err(|_| anyhow!("Feishu WebSocket lock poisoned"))?;
        if ws_guard.is_none() {
            *ws_guard = Some(self.connect_ws()?);
        }

        let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
        let mut events = Vec::new();

        while let Some(state) = ws_guard.as_mut() {
            if state.last_ping_at.elapsed() >= state.ping_interval {
                state.ping_seq_id = state.ping_seq_id.wrapping_add(1);
                let ping_frame = FeishuWsFrame {
                    seq_id: state.ping_seq_id,
                    log_id: 0,
                    service: state.service_id,
                    method: FRAME_METHOD_CONTROL,
                    headers: vec![("type".to_owned(), "ping".to_owned())],
                    payload_encoding: String::new(),
                    payload_type: String::new(),
                    payload: Vec::new(),
                    log_id_new: String::new(),
                };
                let encoded = encode_pbbp2_frame(&ping_frame);
                if let Err(err) = state.socket.send(Message::Binary(encoded.into())) {
                    *ws_guard = None;
                    if !events.is_empty() {
                        return Ok(events);
                    }
                    return Err(ChannelTransportError::Transient(
                        self.redact(&format!("Feishu WebSocket ping failed: {err}"), None),
                    )
                    .into());
                }
                state.last_ping_at = Instant::now();
            }

            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            let slice = remaining.min(Duration::from_millis(WS_READ_SLICE_MS));
            let _ = set_ws_read_timeout(&state.socket, slice);

            match state.socket.read() {
                Ok(Message::Binary(bytes)) => {
                    let Ok(frame) = decode_pbbp2_frame(&bytes) else {
                        continue;
                    };
                    if frame.method == FRAME_METHOD_CONTROL {
                        if frame.header("type") == Some("ping") {
                            let mut pong_headers = frame
                                .headers
                                .iter()
                                .filter(|(k, _)| k != "type")
                                .cloned()
                                .collect::<Vec<_>>();
                            pong_headers.push(("type".to_owned(), "pong".to_owned()));
                            let pong_frame = FeishuWsFrame {
                                seq_id: frame.seq_id,
                                log_id: frame.log_id,
                                service: frame.service,
                                method: FRAME_METHOD_CONTROL,
                                headers: pong_headers,
                                payload_encoding: frame.payload_encoding,
                                payload_type: frame.payload_type,
                                payload: Vec::new(),
                                log_id_new: frame.log_id_new,
                            };
                            let encoded = encode_pbbp2_frame(&pong_frame);
                            if let Err(err) = state.socket.send(Message::Binary(encoded.into())) {
                                *ws_guard = None;
                                if !events.is_empty() {
                                    return Ok(events);
                                }
                                return Err(ChannelTransportError::Transient(self.redact(
                                    &format!("Feishu WebSocket pong failed: {err}"),
                                    None,
                                ))
                                .into());
                            }
                        }
                    } else if frame.method == FRAME_METHOD_DATA {
                        let ack_frame = FeishuWsFrame {
                            seq_id: frame.seq_id,
                            log_id: frame.log_id,
                            service: frame.service,
                            method: FRAME_METHOD_DATA,
                            headers: frame.headers.clone(),
                            payload_encoding: frame.payload_encoding.clone(),
                            payload_type: frame.payload_type.clone(),
                            payload: br#"{"code":200}"#.to_vec(),
                            log_id_new: frame.log_id_new.clone(),
                        };
                        let encoded = encode_pbbp2_frame(&ack_frame);
                        if let Err(err) = state.socket.send(Message::Binary(encoded.into())) {
                            *ws_guard = None;
                            if !events.is_empty() {
                                return Ok(events);
                            }
                            return Err(ChannelTransportError::Transient(
                                self.redact(&format!("Feishu WebSocket ACK failed: {err}"), None),
                            )
                            .into());
                        }

                        if frame.header("type") == Some("event")
                            && let Ok(payload_json) =
                                serde_json::from_slice::<Value>(&frame.payload)
                        {
                            let update_id = self.allocate_update_id(offset)?;
                            if let Some(ev) = parse_feishu_event_payload(
                                &self.account_id,
                                self.bot_user_id.as_deref(),
                                update_id,
                                &payload_json,
                            ) {
                                events.push(ev);
                                break;
                            }
                        }
                    }
                }
                Ok(Message::Ping(data)) => {
                    if let Err(err) = state.socket.send(Message::Pong(data)) {
                        *ws_guard = None;
                        if !events.is_empty() {
                            return Ok(events);
                        }
                        return Err(ChannelTransportError::Transient(
                            self.redact(&format!("Feishu WebSocket WS pong failed: {err}"), None),
                        )
                        .into());
                    }
                }
                Ok(Message::Pong(_) | Message::Text(_) | Message::Frame(_)) => {}
                Ok(Message::Close(_)) => {
                    *ws_guard = None;
                    if !events.is_empty() {
                        return Ok(events);
                    }
                    return Err(ChannelTransportError::Transient(
                        "Feishu WebSocket closed by server".to_owned(),
                    )
                    .into());
                }
                Err(tungstenite::Error::Io(ref io_err))
                    if matches!(io_err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    if !events.is_empty() || Instant::now() >= deadline {
                        break;
                    }
                }
                Err(err) => {
                    *ws_guard = None;
                    if !events.is_empty() {
                        return Ok(events);
                    }
                    return Err(ChannelTransportError::Transient(
                        self.redact(&format!("Feishu WebSocket read error: {err}"), None),
                    )
                    .into());
                }
            }
        }

        Ok(events)
    }

    fn send_message(&self, req: &OutboundSend) -> Result<OutboundMessageReceipt> {
        let chunks = chunk_by_chars(&req.text, FEISHU_MAX_CHARS);
        let reply_to = req
            .reply_to_message_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut last_message_id = String::new();
        for (idx, chunk) in chunks.iter().enumerate() {
            let content = json!({ "text": chunk }).to_string();
            let parsed = if idx == 0
                && let Some(mid) = reply_to
            {
                let path = format!("/open-apis/im/v1/messages/{mid}/reply");
                let body = json!({
                    "msg_type": "text",
                    "content": content,
                });
                self.call_post(&path, &body)?
            } else {
                let path = "/open-apis/im/v1/messages?receive_id_type=chat_id";
                let body = json!({
                    "receive_id": req.chat_id,
                    "msg_type": "text",
                    "content": content,
                });
                self.call_post(path, &body)?
            };

            if let Some(mid) = parsed
                .pointer("/data/message_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                last_message_id = mid.to_owned();
            }
        }

        Ok(OutboundMessageReceipt {
            message_id: last_message_id,
            chat_id: req.chat_id.clone(),
            used_plain_fallback: false,
        })
    }

    fn edit_message(&self, req: &OutboundEdit) -> Result<OutboundMessageReceipt> {
        let chunk = chunk_by_chars(&req.text, FEISHU_MAX_CHARS)
            .into_iter()
            .next()
            .unwrap_or("");
        let path = format!("/open-apis/im/v1/messages/{}", req.message_id);
        let body = json!({
            "msg_type": "text",
            "content": json!({ "text": chunk }).to_string(),
        });
        let _ = self.call_patch(&path, &body)?;
        Ok(OutboundMessageReceipt {
            message_id: req.message_id.clone(),
            chat_id: req.chat_id.clone(),
            used_plain_fallback: false,
        })
    }

    fn send_typing(&self, _chat_id: &str, _topic_id: Option<&str>) -> Result<()> {
        Ok(())
    }
}

pub fn chunk_by_chars(text: &str, max_chars: usize) -> Vec<&str> {
    if text.is_empty() || max_chars == 0 {
        return vec![""];
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut count = 0;
    for (byte_idx, _) in text.char_indices() {
        if count == max_chars {
            chunks.push(&text[start..byte_idx]);
            start = byte_idx;
            count = 0;
        }
        count += 1;
    }
    if start < text.len() {
        chunks.push(&text[start..]);
    }
    chunks
}

fn encode_varint(buf: &mut Vec<u8>, mut value: u64) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        buf.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn encode_tag(buf: &mut Vec<u8>, field_number: u64, wire_type: u64) {
    encode_varint(buf, (field_number << 3) | wire_type);
}

fn encode_len_delimited(buf: &mut Vec<u8>, field_number: u64, data: &[u8]) {
    encode_tag(buf, field_number, 2);
    encode_varint(buf, data.len() as u64);
    buf.extend_from_slice(data);
}

/// Encode a [`FeishuWsFrame`] into proto3 wire bytes (`pbbp2.Frame`).
pub fn encode_pbbp2_frame(frame: &FeishuWsFrame) -> Vec<u8> {
    let mut out = Vec::new();
    if frame.seq_id != 0 {
        encode_tag(&mut out, 1, 0);
        encode_varint(&mut out, frame.seq_id);
    }
    if frame.log_id != 0 {
        encode_tag(&mut out, 2, 0);
        encode_varint(&mut out, frame.log_id);
    }
    if frame.service != 0 {
        encode_tag(&mut out, 3, 0);
        encode_varint(&mut out, i64::from(frame.service) as u64);
    }
    if frame.method != 0 {
        encode_tag(&mut out, 4, 0);
        encode_varint(&mut out, i64::from(frame.method) as u64);
    }
    for (key, value) in &frame.headers {
        let mut hdr = Vec::new();
        if !key.is_empty() {
            encode_len_delimited(&mut hdr, 1, key.as_bytes());
        }
        if !value.is_empty() {
            encode_len_delimited(&mut hdr, 2, value.as_bytes());
        }
        encode_len_delimited(&mut out, 5, &hdr);
    }
    if !frame.payload_encoding.is_empty() {
        encode_len_delimited(&mut out, 6, frame.payload_encoding.as_bytes());
    }
    if !frame.payload_type.is_empty() {
        encode_len_delimited(&mut out, 7, frame.payload_type.as_bytes());
    }
    if !frame.payload.is_empty() {
        encode_len_delimited(&mut out, 8, &frame.payload);
    }
    if !frame.log_id_new.is_empty() {
        encode_len_delimited(&mut out, 9, frame.log_id_new.as_bytes());
    }
    out
}

fn read_varint(bytes: &[u8], pos: &mut usize) -> Result<u64> {
    let mut result: u64 = 0;
    let mut shift: u32 = 0;
    for _ in 0..10 {
        let byte = *bytes
            .get(*pos)
            .ok_or_else(|| anyhow!("truncated protobuf varint"))?;
        *pos += 1;
        if shift == 63 && (byte & 0x7E) != 0 {
            return Err(anyhow!("protobuf varint overflow"));
        }
        result |= u64::from(byte & 0x7F) << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
    }
    Err(anyhow!("protobuf varint exceeded 10 bytes"))
}

fn read_len_delimited<'a>(bytes: &'a [u8], pos: &mut usize) -> Result<&'a [u8]> {
    let raw_len = read_varint(bytes, pos)?;
    let len = usize::try_from(raw_len).map_err(|_| anyhow!("protobuf length overflow"))?;
    let end = pos
        .checked_add(len)
        .ok_or_else(|| anyhow!("protobuf length overflow"))?;
    let slice = bytes
        .get(*pos..end)
        .ok_or_else(|| anyhow!("truncated protobuf length-delimited field"))?;
    *pos = end;
    Ok(slice)
}

fn skip_field(bytes: &[u8], pos: &mut usize, wire_type: u64) -> Result<()> {
    match wire_type {
        0 => {
            let _ = read_varint(bytes, pos)?;
            Ok(())
        }
        1 => {
            let end = pos
                .checked_add(8)
                .ok_or_else(|| anyhow!("protobuf 64-bit skip overflow"))?;
            if end > bytes.len() {
                return Err(anyhow!("truncated protobuf 64-bit field"));
            }
            *pos = end;
            Ok(())
        }
        2 => {
            let _ = read_len_delimited(bytes, pos)?;
            Ok(())
        }
        5 => {
            let end = pos
                .checked_add(4)
                .ok_or_else(|| anyhow!("protobuf 32-bit skip overflow"))?;
            if end > bytes.len() {
                return Err(anyhow!("truncated protobuf 32-bit field"));
            }
            *pos = end;
            Ok(())
        }
        _ => Err(anyhow!("unsupported protobuf wire type {wire_type}")),
    }
}

fn decode_header(bytes: &[u8]) -> Result<(String, String)> {
    let mut pos = 0;
    let mut key = String::new();
    let mut value = String::new();
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field_number = tag >> 3;
        let wire_type = tag & 0x07;
        if field_number == 0 {
            return Err(anyhow!("invalid protobuf header field number 0"));
        }
        match (field_number, wire_type) {
            (1, 2) => {
                let raw = read_len_delimited(bytes, &mut pos)?;
                key = std::str::from_utf8(raw)
                    .context("invalid UTF-8 in pbbp2 header key")?
                    .to_owned();
            }
            (2, 2) => {
                let raw = read_len_delimited(bytes, &mut pos)?;
                value = std::str::from_utf8(raw)
                    .context("invalid UTF-8 in pbbp2 header value")?
                    .to_owned();
            }
            (_, wt) => skip_field(bytes, &mut pos, wt)?,
        }
    }
    Ok((key, value))
}

/// Decode proto3 wire bytes into a [`FeishuWsFrame`] (`pbbp2.Frame`).
///
/// Unknown fields with standard proto3 wire types (0, 1, 2, 5) are skipped cleanly.
pub fn decode_pbbp2_frame(bytes: &[u8]) -> Result<FeishuWsFrame> {
    let mut pos = 0;
    let mut frame = FeishuWsFrame::default();
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field_number = tag >> 3;
        let wire_type = tag & 0x07;
        if field_number == 0 {
            return Err(anyhow!("invalid protobuf frame field number 0"));
        }
        match (field_number, wire_type) {
            (1, 0) => frame.seq_id = read_varint(bytes, &mut pos)?,
            (2, 0) => frame.log_id = read_varint(bytes, &mut pos)?,
            (3, 0) => frame.service = read_varint(bytes, &mut pos)? as i32,
            (4, 0) => frame.method = read_varint(bytes, &mut pos)? as i32,
            (5, 2) => {
                let raw = read_len_delimited(bytes, &mut pos)?;
                frame.headers.push(decode_header(raw)?);
            }
            (6, 2) => {
                let raw = read_len_delimited(bytes, &mut pos)?;
                frame.payload_encoding = std::str::from_utf8(raw)
                    .context("invalid UTF-8 in pbbp2 payload_encoding")?
                    .to_owned();
            }
            (7, 2) => {
                let raw = read_len_delimited(bytes, &mut pos)?;
                frame.payload_type = std::str::from_utf8(raw)
                    .context("invalid UTF-8 in pbbp2 payload_type")?
                    .to_owned();
            }
            (8, 2) => {
                let raw = read_len_delimited(bytes, &mut pos)?;
                frame.payload = raw.to_vec();
            }
            (9, 2) => {
                let raw = read_len_delimited(bytes, &mut pos)?;
                frame.log_id_new = std::str::from_utf8(raw)
                    .context("invalid UTF-8 in pbbp2 log_id_new")?
                    .to_owned();
            }
            (_, wt) => skip_field(bytes, &mut pos, wt)?,
        }
    }
    Ok(frame)
}

fn non_empty_str<'a>(val: &'a Value, key: &str) -> Option<&'a str> {
    val.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn parse_timestamp_ms(val: Option<&Value>) -> Option<u64> {
    let v = val?;
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

/// Pure, deterministic parser mapping a Feishu v2 event JSON payload (`im.message.receive_v1`)
/// into a normalized [`InboundEvent`].
pub fn parse_feishu_event_payload(
    account_id: &str,
    bot_user_id: Option<&str>,
    update_id: i64,
    payload: &Value,
) -> Option<InboundEvent> {
    let header = payload.get("header")?;
    let event_type = header.get("event_type").and_then(Value::as_str)?;
    if event_type != "im.message.receive_v1" {
        return None;
    }

    let event = payload.get("event")?;
    let sender = event.get("sender")?;
    let sender_type = sender
        .get("sender_type")
        .and_then(Value::as_str)
        .unwrap_or("user");
    if sender_type == "app" {
        return None;
    }

    let message = event.get("message")?;
    let chat_id = non_empty_str(message, "chat_id")?.to_owned();
    let message_id = non_empty_str(message, "message_id")?.to_owned();
    let topic_id = non_empty_str(message, "root_id")
        .or_else(|| non_empty_str(message, "thread_id"))
        .map(str::to_owned);
    let is_group = message
        .get("chat_type")
        .and_then(Value::as_str)
        .is_some_and(|t| t == "group");

    let sender_id_obj = sender.get("sender_id")?;
    let sender_user_id = non_empty_str(sender_id_obj, "open_id")
        .or_else(|| non_empty_str(sender_id_obj, "user_id"))
        .or_else(|| non_empty_str(sender_id_obj, "union_id"))?
        .to_owned();

    let raw_content = message.get("content").and_then(Value::as_str)?;
    let text = serde_json::from_str::<Value>(raw_content)
        .ok()
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| raw_content.to_owned());

    let bot_id_clean = bot_user_id.map(str::trim).filter(|s| !s.is_empty());
    let mentions_bot = message
        .get("mentions")
        .and_then(Value::as_array)
        .is_some_and(|mentions| {
            mentions.iter().any(|mention| {
                let Some(bid) = bot_id_clean else {
                    return false;
                };
                let id_matches = mention.get("id").is_some_and(|id_obj| {
                    non_empty_str(id_obj, "open_id") == Some(bid)
                        || non_empty_str(id_obj, "user_id") == Some(bid)
                        || non_empty_str(id_obj, "union_id") == Some(bid)
                });
                if !id_matches {
                    return false;
                }
                match non_empty_str(mention, "key") {
                    Some(key) if text.contains("@_user_") => text.contains(key),
                    _ => true,
                }
            })
        });

    let sender_is_bot = sender_type == "bot";
    let received_at_ms = parse_timestamp_ms(message.get("create_time"))
        .or_else(|| parse_timestamp_ms(header.get("create_time")))
        .unwrap_or(0);

    Some(InboundEvent {
        update_id,
        account_id: account_id.to_owned(),
        platform: ChannelPlatform::Feishu,
        chat_id,
        topic_id,
        chat_title: None,
        is_group,
        message_id,
        sender_user_id: sender_user_id.clone(),
        sender_username: None,
        sender_display_name: sender_user_id,
        sender_is_bot,
        bot_hop_count: u8::from(sender_is_bot),
        mentions_bot,
        reply_to_bot: false,
        text,
        received_at_ms,
    })
}
