//! Production Telegram Bot API HTTP transport over `ureq` and update JSON parser.

use crate::{
    ChannelBotIdentity, ChannelTransport, ChannelTransportError, InboundEvent, OutboundEdit,
    OutboundMessageReceipt, OutboundSend,
};
use anyhow::{Context, Result};
use canban_bots::ChannelPlatform;
use serde_json::{Value, json};
use std::{io::Read, time::Duration};

const DEFAULT_TELEGRAM_API_BASE: &str = "https://api.telegram.org";
const MAX_TELEGRAM_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;

/// Production Telegram Bot API transport backed by `ureq`.
#[derive(Clone)]
pub struct TelegramHttpTransport {
    account_id: String,
    token: String,
    api_base: String,
    bot_user_id: Option<String>,
    bot_username: Option<String>,
    agent: ureq::Agent,
}

impl TelegramHttpTransport {
    pub fn new(account_id: impl Into<String>, token: impl Into<String>) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(45)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        Self {
            account_id: account_id.into(),
            token: token.into(),
            api_base: DEFAULT_TELEGRAM_API_BASE.to_owned(),
            bot_user_id: None,
            bot_username: None,
            agent,
        }
    }

    pub fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = api_base.into().trim_end_matches('/').to_owned();
        self
    }

    pub fn with_bot_identity(
        mut self,
        bot_user_id: Option<String>,
        bot_username: Option<String>,
    ) -> Self {
        self.bot_user_id = bot_user_id;
        self.bot_username = bot_username;
        self
    }

    fn endpoint(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.api_base, self.token)
    }

    fn redact(&self, text: &str) -> String {
        if self.token.is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.token, "[REDACTED]")
        }
    }

    fn call_api(&self, method: &str, body: &Value) -> Result<Value> {
        let url = self.endpoint(method);
        let mut response = self
            .agent
            .post(&url)
            .send_json(body)
            .map_err(|err| ChannelTransportError::Transient(self.redact(&err.to_string())))?;

        let status = response.status().as_u16();
        let mut raw = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(MAX_TELEGRAM_RESPONSE_BYTES + 1)
            .read_to_end(&mut raw)
            .context("failed to read Telegram API response")?;

        let parsed: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| {
            json!({
                "ok": false,
                "error_code": status,
                "description": String::from_utf8_lossy(&raw).into_owned()
            })
        });

        let ok = parsed.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if ok && (200..300).contains(&status) {
            return Ok(parsed.get("result").cloned().unwrap_or(Value::Null));
        }

        let err_code = parsed
            .get("error_code")
            .and_then(Value::as_u64)
            .unwrap_or(u64::from(status));
        let raw_description = parsed
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("unknown Telegram API error");
        let description = self.redact(raw_description);
        let lower = description.to_ascii_lowercase();

        let err = match err_code {
            401 | 403 => ChannelTransportError::AuthError(description),
            429 => {
                let retry_after_secs = parsed
                    .pointer("/parameters/retry_after")
                    .and_then(Value::as_u64)
                    .unwrap_or(5);
                ChannelTransportError::RateLimited {
                    retry_after_secs,
                    description,
                }
            }
            400 if lower.contains("can't parse entities")
                || lower.contains("cant parse entities") =>
            {
                ChannelTransportError::EntityParseError(description)
            }
            400 if lower.contains("message_too_long") || lower.contains("message is too long") => {
                ChannelTransportError::MessageTooLong(description)
            }
            400 => ChannelTransportError::BadRequest(description),
            _ => ChannelTransportError::Transient(format!("HTTP {err_code}: {description}")),
        };
        Err(err.into())
    }

    fn send_message_inner(
        &self,
        req: &OutboundSend,
        parse_mode: Option<&str>,
    ) -> Result<OutboundMessageReceipt> {
        let mut payload = json!({
            "chat_id": req.chat_id,
            "text": req.text,
        });
        if let Some(topic) = req.topic_id.as_deref().filter(|s| !s.trim().is_empty()) {
            if let Ok(topic_num) = topic.parse::<i64>() {
                payload["message_thread_id"] = json!(topic_num);
            } else {
                payload["message_thread_id"] = json!(topic);
            }
        }
        if let Some(reply_id) = req
            .reply_to_message_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            if let Ok(reply_num) = reply_id.parse::<i64>() {
                payload["reply_to_message_id"] = json!(reply_num);
            } else {
                payload["reply_to_message_id"] = json!(reply_id);
            }
        }
        if let Some(pm) = parse_mode {
            payload["parse_mode"] = json!(pm);
        }

        let result = self.call_api("sendMessage", &payload)?;
        let message_id = result
            .get("message_id")
            .and_then(|v| {
                v.as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str().map(str::to_owned))
            })
            .unwrap_or_default();
        Ok(OutboundMessageReceipt {
            message_id,
            chat_id: req.chat_id.clone(),
            used_plain_fallback: false,
        })
    }

    fn edit_message_inner(
        &self,
        req: &OutboundEdit,
        parse_mode: Option<&str>,
    ) -> Result<OutboundMessageReceipt> {
        let mut payload = json!({
            "chat_id": req.chat_id,
            "text": req.text,
        });
        if let Ok(msg_num) = req.message_id.parse::<i64>() {
            payload["message_id"] = json!(msg_num);
        } else {
            payload["message_id"] = json!(req.message_id);
        }
        if let Some(pm) = parse_mode {
            payload["parse_mode"] = json!(pm);
        }

        let _ = self.call_api("editMessageText", &payload)?;
        Ok(OutboundMessageReceipt {
            message_id: req.message_id.clone(),
            chat_id: req.chat_id.clone(),
            used_plain_fallback: false,
        })
    }
}

impl ChannelTransport for TelegramHttpTransport {
    fn get_me(&self) -> Result<ChannelBotIdentity> {
        let result = self.call_api("getMe", &json!({}))?;
        let user_id = result
            .get("id")
            .and_then(|v| {
                v.as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str().map(str::to_owned))
            })
            .context("Telegram getMe missing id")?;
        let username = result
            .get("username")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let first = result
            .get("first_name")
            .and_then(Value::as_str)
            .unwrap_or("Bot");
        let last = result
            .get("last_name")
            .and_then(Value::as_str)
            .unwrap_or("");
        let display_name = if last.is_empty() {
            first.to_owned()
        } else {
            format!("{first} {last}")
        };
        Ok(ChannelBotIdentity {
            user_id,
            username,
            display_name,
        })
    }

    fn poll_updates(&self, offset: Option<i64>, timeout_secs: u64) -> Result<Vec<InboundEvent>> {
        let clamped_timeout = timeout_secs.min(30);
        let mut payload = json!({
            "timeout": clamped_timeout,
            "allowed_updates": ["message"],
        });
        if let Some(off) = offset {
            payload["offset"] = json!(off);
        }
        let result = self.call_api("getUpdates", &payload)?;
        let Some(items) = result.as_array() else {
            return Ok(Vec::new());
        };
        let mut events = Vec::new();
        for update in items {
            if let Some(ev) = parse_telegram_update(
                &self.account_id,
                update,
                self.bot_username.as_deref(),
                self.bot_user_id.as_deref(),
            ) {
                events.push(ev);
            }
        }
        Ok(events)
    }

    fn send_message(&self, req: &OutboundSend) -> Result<OutboundMessageReceipt> {
        match self.send_message_inner(req, req.parse_mode.as_deref()) {
            Ok(receipt) => Ok(receipt),
            Err(err)
                if req.parse_mode.is_some()
                    && matches!(
                        err.downcast_ref::<ChannelTransportError>(),
                        Some(ChannelTransportError::EntityParseError(_))
                    ) =>
            {
                let mut receipt = self.send_message_inner(req, None)?;
                receipt.used_plain_fallback = true;
                Ok(receipt)
            }
            Err(err) => Err(err),
        }
    }

    fn edit_message(&self, req: &OutboundEdit) -> Result<OutboundMessageReceipt> {
        match self.edit_message_inner(req, req.parse_mode.as_deref()) {
            Ok(receipt) => Ok(receipt),
            Err(err)
                if req.parse_mode.is_some()
                    && matches!(
                        err.downcast_ref::<ChannelTransportError>(),
                        Some(ChannelTransportError::EntityParseError(_))
                    ) =>
            {
                let mut receipt = self.edit_message_inner(req, None)?;
                receipt.used_plain_fallback = true;
                Ok(receipt)
            }
            Err(err) => Err(err),
        }
    }

    fn send_typing(&self, chat_id: &str, topic_id: Option<&str>) -> Result<()> {
        let mut payload = json!({
            "chat_id": chat_id,
            "action": "typing",
        });
        if let Some(topic) = topic_id.filter(|s| !s.trim().is_empty()) {
            if let Ok(topic_num) = topic.parse::<i64>() {
                payload["message_thread_id"] = json!(topic_num);
            } else {
                payload["message_thread_id"] = json!(topic);
            }
        }
        let _ = self.call_api("sendChatAction", &payload)?;
        Ok(())
    }
}

fn json_id_to_string(v: &Value) -> Option<String> {
    v.as_i64()
        .map(|n| n.to_string())
        .or_else(|| v.as_u64().map(|n| n.to_string()))
        .or_else(|| v.as_str().map(str::to_owned))
}

fn text_mentions_username(text: &str, bot_username: &str) -> bool {
    let needle = bot_username
        .trim()
        .trim_start_matches('@')
        .to_ascii_lowercase();
    if needle.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if prev_ok {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                if end > start && text[start..end].eq_ignore_ascii_case(&needle) {
                    return true;
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    false
}

/// Pure, deterministic parser mapping a Telegram Bot API `Update` JSON object into an [`InboundEvent`].
///
/// Handles private DMs, groups, supergroups, forum topics (`message_thread_id`),
/// `@bot_username` mentions, replies to the bot (`reply_to_message`), and `from.is_bot`.
pub fn parse_telegram_update(
    account_id: &str,
    update: &Value,
    bot_username: Option<&str>,
    bot_user_id: Option<&str>,
) -> Option<InboundEvent> {
    let update_id = update.get("update_id")?.as_i64()?;
    let msg = update.get("message")?;
    let chat = msg.get("chat")?;
    let chat_id = chat.get("id").and_then(json_id_to_string)?;
    let chat_type = chat
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("private");
    let is_group = matches!(chat_type, "group" | "supergroup");
    let chat_title = chat.get("title").and_then(Value::as_str).map(str::to_owned);
    let topic_id = msg.get("message_thread_id").and_then(json_id_to_string);
    let message_id = msg.get("message_id").and_then(json_id_to_string)?;

    let text = msg
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| msg.get("caption").and_then(Value::as_str))?
        .to_owned();

    let from = msg.get("from")?;
    let sender_user_id = from.get("id").and_then(json_id_to_string)?;
    let sender_username = from
        .get("username")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let first = from.get("first_name").and_then(Value::as_str).unwrap_or("");
    let last = from.get("last_name").and_then(Value::as_str).unwrap_or("");
    let sender_display_name = match (first.trim(), last.trim()) {
        ("", "") => sender_username
            .as_deref()
            .map(|u| format!("@{u}"))
            .unwrap_or_else(|| sender_user_id.clone()),
        (f, "") => f.to_owned(),
        ("", l) => l.to_owned(),
        (f, l) => format!("{f} {l}"),
    };
    let sender_is_bot = from.get("is_bot").and_then(Value::as_bool).unwrap_or(false);

    let mentions_bot = bot_username
        .map(|u| text_mentions_username(&text, u))
        .unwrap_or(false);

    let reply_to_bot = msg
        .get("reply_to_message")
        .and_then(|r| r.get("from"))
        .is_some_and(|reply_from| {
            let id_match = bot_user_id.is_some_and(|bid| {
                reply_from.get("id").and_then(json_id_to_string).as_deref() == Some(bid)
            });
            let user_match = bot_username.is_some_and(|bun| {
                let target = bun.trim().trim_start_matches('@');
                reply_from
                    .get("username")
                    .and_then(Value::as_str)
                    .is_some_and(|u| u.eq_ignore_ascii_case(target))
            });
            id_match || user_match
        });

    let received_at_ms = msg
        .get("date")
        .and_then(Value::as_u64)
        .map(|secs| secs.saturating_mul(1_000))
        .unwrap_or(0);

    Some(InboundEvent {
        update_id,
        account_id: account_id.to_owned(),
        platform: ChannelPlatform::Telegram,
        chat_id,
        topic_id,
        chat_title,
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
