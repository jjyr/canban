//! Slack Socket Mode WebSocket + Web API transport for Canban Bots.

use crate::{
    ChannelBotIdentity, ChannelTransport, ChannelTransportError, InboundEvent, OutboundEdit,
    OutboundMessageReceipt, OutboundSend,
};
use anyhow::{Context, Result};
use canban_bots::ChannelPlatform;
use serde_json::{Value, json};
use std::{
    fmt,
    io::{self, Read},
    net::TcpStream,
    sync::{
        Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket, stream::MaybeTlsStream};

/// Safe per-message character limit for Slack `chat.postMessage` (under Slack's 4000-char soft cap).
pub const SLACK_MAX_CHARS: usize = 3900;

const DEFAULT_SLACK_API_BASE: &str = "https://slack.com/api";
const MAX_SLACK_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const SOCKET_READ_SLICE: Duration = Duration::from_millis(250);

struct SlackSocketState {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
}

/// Production Slack Web API + Socket Mode WebSocket transport.
pub struct SlackTransport {
    account_id: String,
    bot_token: String,
    app_token: String,
    api_base: String,
    bot_user_id: Option<String>,
    bot_username: Option<String>,
    agent: ureq::Agent,
    socket: Mutex<Option<SlackSocketState>>,
    next_update_id: AtomicI64,
}

impl fmt::Debug for SlackTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlackTransport")
            .field("account_id", &self.account_id)
            .field("bot_token", &"[REDACTED]")
            .field("app_token", &"[REDACTED]")
            .field("api_base", &self.api_base)
            .field("bot_user_id", &self.bot_user_id)
            .field("bot_username", &self.bot_username)
            .finish()
    }
}

impl SlackTransport {
    pub fn new(
        account_id: impl Into<String>,
        bot_token: impl Into<String>,
        app_token: impl Into<String>,
    ) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(45)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        Self {
            account_id: account_id.into(),
            bot_token: bot_token.into(),
            app_token: app_token.into(),
            api_base: DEFAULT_SLACK_API_BASE.to_owned(),
            bot_user_id: None,
            bot_username: None,
            agent,
            socket: Mutex::new(None),
            next_update_id: AtomicI64::new(1),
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

    fn endpoint(&self, method: &str) -> String {
        format!("{}/{method}", self.api_base)
    }

    fn redact(&self, text: &str) -> String {
        let mut out = text.to_owned();
        if !self.bot_token.is_empty() {
            out = out.replace(&self.bot_token, "[REDACTED]");
        }
        if !self.app_token.is_empty() {
            out = out.replace(&self.app_token, "[REDACTED]");
        }
        out
    }

    fn call_api(&self, method: &str, token: &str, body: &Value) -> Result<Value> {
        let url = self.endpoint(method);
        let mut response = self
            .agent
            .post(&url)
            .header("Authorization", &format!("Bearer {token}"))
            .send_json(body)
            .map_err(|err| ChannelTransportError::Transient(self.redact(&err.to_string())))?;

        let status = response.status().as_u16();
        let retry_after_header = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());

        let mut raw = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(MAX_SLACK_RESPONSE_BYTES + 1)
            .read_to_end(&mut raw)
            .map_err(|err| {
                ChannelTransportError::Transient(
                    self.redact(&format!("failed to read Slack API response: {err}")),
                )
            })?;

        let parsed: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| {
            json!({
                "ok": false,
                "error": String::from_utf8_lossy(&raw).into_owned()
            })
        });

        let ok = parsed.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if ok && (200..300).contains(&status) {
            return Ok(parsed);
        }

        let err_code = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown_slack_error");
        let description = self.redact(err_code);

        if status == 429 || err_code == "ratelimited" {
            return Err(ChannelTransportError::RateLimited {
                retry_after_secs: retry_after_header.unwrap_or(5),
                description,
            }
            .into());
        }

        let err = match err_code {
            "invalid_auth" | "not_authed" | "token_revoked" | "account_inactive"
            | "token_expired" => ChannelTransportError::AuthError(description),
            "msg_too_long" => ChannelTransportError::MessageTooLong(description),
            "internal_error" | "fatal_error" | "service_unavailable" | "request_timeout" => {
                ChannelTransportError::Transient(description)
            }
            _ => match status {
                401 | 403 => ChannelTransportError::AuthError(description),
                400 | 200..=299 => ChannelTransportError::BadRequest(description),
                _ => ChannelTransportError::Transient(format!("HTTP {status}: {description}")),
            },
        };
        Err(err.into())
    }

    fn connect_socket(&self) -> Result<SlackSocketState> {
        if self.app_token.trim().is_empty() {
            return Err(ChannelTransportError::AuthError(
                "Slack App-Level Token (xapp-...) is required for Socket Mode".to_owned(),
            )
            .into());
        }

        let opened = self.call_api("apps.connections.open", &self.app_token, &json!({}))?;
        let ws_url = opened
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ChannelTransportError::Transient(
                    "Slack apps.connections.open response missing url".to_owned(),
                )
            })?;

        let (ws, _resp) = tungstenite::connect(ws_url)
            .map_err(|err| ChannelTransportError::Transient(self.redact(&err.to_string())))?;

        Ok(SlackSocketState { ws })
    }
}

fn set_socket_read_timeout(
    stream: &MaybeTlsStream<TcpStream>,
    timeout: Option<Duration>,
) -> io::Result<()> {
    match stream {
        MaybeTlsStream::Plain(tcp) => tcp.set_read_timeout(timeout),
        MaybeTlsStream::Rustls(tls) => tls.get_ref().set_read_timeout(timeout),
        _ => Ok(()),
    }
}

pub fn chunk_chars(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 || text.chars().count() <= max_chars {
        return vec![text.to_owned()];
    }

    let mut chunks = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let rest = &text[start..];
        let mut end = rest.len();
        let mut last_break = None;

        for (count, (idx, ch)) in rest.char_indices().enumerate() {
            if count == max_chars {
                end = last_break.unwrap_or(idx);
                break;
            }
            if ch == '\n' {
                last_break = Some(idx + ch.len_utf8());
            }
        }

        if end == 0 {
            end = rest
                .char_indices()
                .nth(max_chars)
                .map(|(idx, _)| idx)
                .unwrap_or(rest.len());
        }

        chunks.push(rest[..end].to_owned());
        start += end;
    }

    chunks
}

pub fn truncate_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &text[..byte_idx],
        None => text,
    }
}

pub fn build_edit_message_payload(req: &OutboundEdit) -> Value {
    let text = truncate_chars(&req.text, SLACK_MAX_CHARS);
    json!({
        "channel": req.chat_id,
        "ts": req.message_id,
        "text": text,
    })
}

fn parse_slack_ts_ms(ts: &str) -> u64 {
    let mut parts = ts.split('.');
    let secs = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let frac_ms = parts
        .next()
        .map(|frac| {
            let digits: String = frac.chars().take(3).collect();
            let padded = format!("{digits:0<3}");
            padded.parse::<u64>().unwrap_or(0)
        })
        .unwrap_or(0);
    secs.saturating_mul(1_000).saturating_add(frac_ms)
}

impl ChannelTransport for SlackTransport {
    fn get_me(&self) -> Result<ChannelBotIdentity> {
        let result = self.call_api("auth.test", &self.bot_token, &json!({}))?;
        let user_id = result
            .get("user_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .context("Slack auth.test missing user_id")?;
        let username = result
            .get("user")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let team = result
            .get("team")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let display_name = username.clone().or(team).unwrap_or_else(|| user_id.clone());

        Ok(ChannelBotIdentity {
            user_id,
            username,
            display_name,
        })
    }

    fn poll_updates(&self, offset: Option<i64>, timeout_secs: u64) -> Result<Vec<InboundEvent>> {
        let initial_floor = offset.unwrap_or(0).max(1);
        self.next_update_id
            .fetch_max(initial_floor, Ordering::SeqCst);

        let mut guard = self
            .socket
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if guard.is_none() {
            let state = self.connect_socket()?;
            *guard = Some(state);
        }

        let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
        let mut events = Vec::new();

        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            let slice = remaining.min(SOCKET_READ_SLICE);

            let Some(state) = guard.as_mut() else {
                break;
            };

            if let Err(err) = set_socket_read_timeout(state.ws.get_ref(), Some(slice)) {
                *guard = None;
                if !events.is_empty() {
                    return Ok(events);
                }
                return Err(ChannelTransportError::Transient(self.redact(&err.to_string())).into());
            }

            match state.ws.read() {
                Ok(Message::Text(text)) => {
                    let Ok(envelope) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };

                    if let Some(envelope_id) = envelope
                        .get("envelope_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let ack = json!({ "envelope_id": envelope_id }).to_string();
                        if let Err(err) = state.ws.send(Message::Text(ack.into())) {
                            *guard = None;
                            if !events.is_empty() {
                                return Ok(events);
                            }
                            return Err(ChannelTransportError::Transient(
                                self.redact(&err.to_string()),
                            )
                            .into());
                        }
                    }

                    match envelope.get("type").and_then(Value::as_str) {
                        Some("disconnect") => {
                            let _ = state.ws.close(None);
                            *guard = None;
                            break;
                        }
                        Some("events_api") => {
                            let candidate_id = self.next_update_id.load(Ordering::SeqCst);
                            if let Some(ev) = parse_slack_event_envelope(
                                &self.account_id,
                                self.bot_user_id.as_deref(),
                                candidate_id,
                                &envelope,
                            ) {
                                self.next_update_id
                                    .fetch_max(candidate_id.saturating_add(1), Ordering::SeqCst);
                                events.push(ev);
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Message::Ping(payload)) => {
                    if let Err(err) = state.ws.send(Message::Pong(payload)) {
                        *guard = None;
                        if !events.is_empty() {
                            return Ok(events);
                        }
                        return Err(ChannelTransportError::Transient(
                            self.redact(&err.to_string()),
                        )
                        .into());
                    }
                }
                Ok(Message::Pong(_)) | Ok(Message::Binary(_)) | Ok(Message::Frame(_)) => {}
                Ok(Message::Close(_)) => {
                    *guard = None;
                    break;
                }
                Err(tungstenite::Error::Io(io_err))
                    if matches!(
                        io_err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    if !events.is_empty() {
                        break;
                    }
                }
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                    *guard = None;
                    break;
                }
                Err(err) => {
                    *guard = None;
                    if !events.is_empty() {
                        return Ok(events);
                    }
                    return Err(
                        ChannelTransportError::Transient(self.redact(&err.to_string())).into(),
                    );
                }
            }
        }

        Ok(events)
    }

    fn send_message(&self, req: &OutboundSend) -> Result<OutboundMessageReceipt> {
        let thread_ts = req
            .topic_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                req.reply_to_message_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });

        let chunks = chunk_chars(&req.text, SLACK_MAX_CHARS);
        let mut last_receipt = OutboundMessageReceipt {
            message_id: String::new(),
            chat_id: req.chat_id.clone(),
            used_plain_fallback: false,
        };

        for chunk in chunks {
            let mut payload = json!({
                "channel": req.chat_id,
                "text": chunk,
            });
            if let Some(ts) = thread_ts {
                payload["thread_ts"] = json!(ts);
            }

            let result = self.call_api("chat.postMessage", &self.bot_token, &payload)?;
            let message_id = result
                .get("ts")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let chat_id = result
                .get("channel")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| req.chat_id.clone());

            last_receipt = OutboundMessageReceipt {
                message_id,
                chat_id,
                used_plain_fallback: false,
            };
        }

        Ok(last_receipt)
    }

    fn edit_message(&self, req: &OutboundEdit) -> Result<OutboundMessageReceipt> {
        let payload = build_edit_message_payload(req);
        let result = self.call_api("chat.update", &self.bot_token, &payload)?;
        let message_id = result
            .get("ts")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| req.message_id.clone());
        let chat_id = result
            .get("channel")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| req.chat_id.clone());

        Ok(OutboundMessageReceipt {
            message_id,
            chat_id,
            used_plain_fallback: false,
        })
    }

    fn send_typing(&self, _chat_id: &str, _topic_id: Option<&str>) -> Result<()> {
        Ok(())
    }
}

/// Pure, deterministic parser mapping a Slack Socket Mode `events_api` envelope JSON object
/// into a normalized [`InboundEvent`].
pub fn parse_slack_event_envelope(
    account_id: &str,
    bot_user_id: Option<&str>,
    update_id: i64,
    envelope: &Value,
) -> Option<InboundEvent> {
    let event = envelope.get("payload")?.get("event")?;
    let event_type = event.get("type").and_then(Value::as_str)?;
    if !matches!(event_type, "message" | "app_mention") {
        return None;
    }

    if let Some(subtype) = event
        .get("subtype")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        && !matches!(subtype, "file_share" | "thread_broadcast" | "me_message")
    {
        return None;
    }

    if event
        .get("bot_id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return None;
    }

    let user = event
        .get("user")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    if bot_user_id.is_some_and(|bid| bid == user) {
        return None;
    }

    let chat_id = event
        .get("channel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();

    let ts = event
        .get("ts")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    let topic_id = event
        .get("thread_ts")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ts)
        .map(str::to_owned);

    let text = event.get("text").and_then(Value::as_str)?.to_owned();

    let is_group = match event.get("channel_type").and_then(Value::as_str) {
        Some(ct) => ct != "im",
        None => !chat_id.starts_with('D'),
    };

    let mentions_bot = event_type == "app_mention"
        || bot_user_id
            .filter(|bid| !bid.is_empty())
            .is_some_and(|bid| text.contains(&format!("<@{bid}>")));

    let received_at_ms = parse_slack_ts_ms(ts);

    Some(InboundEvent {
        update_id,
        account_id: account_id.to_owned(),
        platform: ChannelPlatform::Slack,
        chat_id,
        topic_id,
        chat_title: None,
        is_group,
        message_id: ts.to_owned(),
        sender_user_id: user.to_owned(),
        sender_username: None,
        sender_display_name: user.to_owned(),
        sender_is_bot: false,
        bot_hop_count: 0,
        mentions_bot,
        reply_to_bot: false,
        text,
        received_at_ms,
    })
}
