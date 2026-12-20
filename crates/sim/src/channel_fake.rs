//! Deterministic fake [`ChannelTransport`] & [`ChannelTransportFactory`] for DST scenarios
//! and swarm chaos.
//!
//! Models faithful multi-platform channel semantics (`Telegram`, `Discord`, `Slack`, `Feishu`)
//! without any real network I/O:
//! - Per-account inbound update queues with faithful `offset` semantics
//!   (discards updates `< offset`, retains updates `>= offset` until confirmed by a higher offset).
//! - Platform-specific credential validation and build recording (without exposing raw secrets).
//! - Telegram server-side **4,096 UTF-16 code-unit** limit enforcement (`400 MESSAGE_TOO_LONG`).
//! - Scripted fault queues (`400 can't parse entities`, `429 Retry-After`, `502`, `401`)
//!   with faithful plain-text fallback on `EntityParseError` when `parse_mode` is set.
//! - Deterministic recording of every outbound `send_message` / `edit_message` operation.

use anyhow::{Context, Result, ensure};
use canban_app_server::{ChannelTransportCredentials, ChannelTransportFactory};
use canban_bot_connector::{
    ChannelBotIdentity, ChannelTransport, ChannelTransportError, DISCORD_MAX_CHARS,
    FEISHU_MAX_CHARS, InboundEvent, OutboundEdit, OutboundMessageReceipt, OutboundSend,
    SLACK_MAX_CHARS, TELEGRAM_MAX_UTF16_UNITS, utf16_len,
};
use canban_bots::ChannelPlatform;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

/// Deterministic record of a [`ChannelTransportFactory::build`] invocation (secrets redacted).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedChannelBuild {
    pub account_id: String,
    pub platform: ChannelPlatform,
    pub has_bot_token: bool,
    pub app_id: Option<String>,
    pub has_app_token: bool,
    pub has_app_secret: bool,
}

/// Deterministic record of a single outbound channel message send or edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedChannelOp {
    pub account_id: String,
    pub platform: ChannelPlatform,
    pub message_id: String,
    pub chat_id: String,
    pub topic_id: Option<String>,
    pub reply_to_message_id: Option<String>,
    pub text: String,
    pub parse_mode: Option<String>,
    pub utf16_len: usize,
    pub is_edit: bool,
    pub used_plain_fallback: bool,
}

/// Aggregated deterministic outbound channel telemetry across simulated servers/seeds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SimChannelOutboundSummary {
    pub total_ops: u64,
    pub telegram_ops: u64,
    pub discord_ops: u64,
    pub slack_ops: u64,
    pub feishu_ops: u64,
    pub edit_ops: u64,
    pub plain_fallback_ops: u64,
    pub max_utf16_len: usize,
    pub max_char_len: usize,
}

impl SimChannelOutboundSummary {
    pub fn record(&mut self, op: &RecordedChannelOp) {
        self.total_ops = self.total_ops.saturating_add(1);
        match op.platform {
            ChannelPlatform::Telegram => self.telegram_ops = self.telegram_ops.saturating_add(1),
            ChannelPlatform::Discord => self.discord_ops = self.discord_ops.saturating_add(1),
            ChannelPlatform::Slack => self.slack_ops = self.slack_ops.saturating_add(1),
            ChannelPlatform::Feishu => self.feishu_ops = self.feishu_ops.saturating_add(1),
        }
        if op.is_edit {
            self.edit_ops = self.edit_ops.saturating_add(1);
        }
        if op.used_plain_fallback {
            self.plain_fallback_ops = self.plain_fallback_ops.saturating_add(1);
        }
        self.max_utf16_len = self.max_utf16_len.max(op.utf16_len);
        self.max_char_len = self.max_char_len.max(op.text.chars().count());
    }

    pub fn merge(&mut self, other: &Self) {
        self.total_ops = self.total_ops.saturating_add(other.total_ops);
        self.telegram_ops = self.telegram_ops.saturating_add(other.telegram_ops);
        self.discord_ops = self.discord_ops.saturating_add(other.discord_ops);
        self.slack_ops = self.slack_ops.saturating_add(other.slack_ops);
        self.feishu_ops = self.feishu_ops.saturating_add(other.feishu_ops);
        self.edit_ops = self.edit_ops.saturating_add(other.edit_ops);
        self.plain_fallback_ops = self
            .plain_fallback_ops
            .saturating_add(other.plain_fallback_ops);
        self.max_utf16_len = self.max_utf16_len.max(other.max_utf16_len);
        self.max_char_len = self.max_char_len.max(other.max_char_len);
    }
}

struct SimChannelState {
    inbound: BTreeMap<String, VecDeque<InboundEvent>>,
    next_update_id: i64,
    next_message_id: u64,
    builds: Vec<RecordedChannelBuild>,
    recorded: Vec<RecordedChannelOp>,
    configured_secrets: BTreeSet<String>,
    total_telemetry: SimChannelOutboundSummary,
    pending_telemetry: SimChannelOutboundSummary,
    typing_calls: Vec<(String, String, Option<String>)>,
    identities: BTreeMap<String, ChannelBotIdentity>,
    get_me_faults: VecDeque<ChannelTransportError>,
    poll_faults: BTreeMap<String, VecDeque<ChannelTransportError>>,
    global_poll_faults: VecDeque<ChannelTransportError>,
    send_faults: BTreeMap<String, VecDeque<ChannelTransportError>>,
    global_send_faults: VecDeque<ChannelTransportError>,
    fired_send_fault_accounts: std::collections::BTreeSet<String>,
    entity_parse_fallbacks: usize,
}

impl Default for SimChannelState {
    fn default() -> Self {
        Self {
            inbound: BTreeMap::new(),
            next_update_id: 1,
            next_message_id: 1,
            builds: Vec::new(),
            recorded: Vec::new(),
            configured_secrets: BTreeSet::new(),
            total_telemetry: SimChannelOutboundSummary::default(),
            pending_telemetry: SimChannelOutboundSummary::default(),
            typing_calls: Vec::new(),
            identities: BTreeMap::new(),
            get_me_faults: VecDeque::new(),
            poll_faults: BTreeMap::new(),
            global_poll_faults: VecDeque::new(),
            send_faults: BTreeMap::new(),
            global_send_faults: VecDeque::new(),
            fired_send_fault_accounts: std::collections::BTreeSet::new(),
            entity_parse_fallbacks: 0,
        }
    }
}

/// Deterministic in-memory [`ChannelTransportFactory`] injected into every simulated [`AppServer`].
#[derive(Clone, Default)]
pub struct SimChannelTransport {
    state: Arc<Mutex<SimChannelState>>,
}

impl SimChannelTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocates and returns the next monotonically increasing `update_id`.
    pub fn next_update_id(&self) -> i64 {
        let mut guard = self.state.lock().unwrap();
        let id = guard.next_update_id;
        guard.next_update_id = id.saturating_add(1);
        id
    }

    /// Enqueues an [`InboundEvent`] into its `account_id` queue.
    /// If `event.update_id <= 0`, assigns the next monotonic `update_id`.
    pub fn push_inbound(&self, mut event: InboundEvent) -> i64 {
        let mut guard = self.state.lock().unwrap();
        if event.update_id <= 0 {
            event.update_id = guard.next_update_id;
        }
        if event.update_id >= guard.next_update_id {
            guard.next_update_id = event.update_id.saturating_add(1);
        }
        let assigned = event.update_id;
        guard
            .inbound
            .entry(event.account_id.clone())
            .or_default()
            .push_back(event);
        assigned
    }

    /// Registers a deterministic `get_me` identity for `key` (matched by `account_id` or `token`).
    pub fn set_identity(&self, key: impl Into<String>, identity: ChannelBotIdentity) {
        self.state
            .lock()
            .unwrap()
            .identities
            .insert(key.into(), identity);
    }

    /// Queues a scripted fault for the next `get_me` call (FIFO).
    pub fn queue_get_me_fault(&self, err: ChannelTransportError) {
        self.state.lock().unwrap().get_me_faults.push_back(err);
    }

    /// Queues a scripted fault for the next `poll_updates` call on `account_id` (FIFO).
    pub fn queue_poll_fault(&self, account_id: impl Into<String>, err: ChannelTransportError) {
        self.state
            .lock()
            .unwrap()
            .poll_faults
            .entry(account_id.into())
            .or_default()
            .push_back(err);
    }

    /// Queues a global scripted fault for the next `poll_updates` call (FIFO).
    pub fn queue_global_poll_fault(&self, err: ChannelTransportError) {
        self.state.lock().unwrap().global_poll_faults.push_back(err);
    }

    /// Queues a scripted fault for the next `send_message`/`edit_message` on `account_id` (FIFO).
    pub fn queue_send_fault(&self, account_id: impl Into<String>, err: ChannelTransportError) {
        self.state
            .lock()
            .unwrap()
            .send_faults
            .entry(account_id.into())
            .or_default()
            .push_back(err);
    }

    /// Queues a global scripted fault for the next `send_message`/`edit_message` (FIFO).
    pub fn queue_global_send_fault(&self, err: ChannelTransportError) {
        self.state.lock().unwrap().global_send_faults.push_back(err);
    }

    /// Returns whether any simulated send fault fired for `account_id`.
    pub fn had_send_fault(&self, account_id: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .fired_send_fault_accounts
            .contains(account_id)
    }

    /// Returns a snapshot of all recorded transport build calls in deterministic order.
    pub fn recorded_builds(&self) -> Vec<RecordedChannelBuild> {
        self.state.lock().unwrap().builds.clone()
    }

    /// Returns recorded transport build calls for `account_id` in deterministic order.
    pub fn recorded_builds_for(&self, account_id: &str) -> Vec<RecordedChannelBuild> {
        self.state
            .lock()
            .unwrap()
            .builds
            .iter()
            .filter(|b| b.account_id == account_id)
            .cloned()
            .collect()
    }

    /// Returns a snapshot of all recorded outbound send/edit ops in deterministic order.
    pub fn recorded(&self) -> Vec<RecordedChannelOp> {
        self.state.lock().unwrap().recorded.clone()
    }

    /// Returns recorded outbound send/edit ops for `account_id` in deterministic order.
    pub fn recorded_for(&self, account_id: &str) -> Vec<RecordedChannelOp> {
        self.state
            .lock()
            .unwrap()
            .recorded
            .iter()
            .filter(|op| op.account_id == account_id)
            .cloned()
            .collect()
    }

    /// Returns recorded outbound send/edit ops for `platform` in deterministic order.
    pub fn recorded_for_platform(&self, platform: ChannelPlatform) -> Vec<RecordedChannelOp> {
        self.state
            .lock()
            .unwrap()
            .recorded
            .iter()
            .filter(|op| op.platform == platform)
            .cloned()
            .collect()
    }

    /// Returns the count of HTML-to-plain-text fallbacks triggered by `EntityParseError`.
    pub fn entity_parse_fallback_count(&self) -> usize {
        self.state.lock().unwrap().entity_parse_fallbacks
    }

    /// Returns all non-trivial configured secrets passed to `ChannelTransportFactory::build`
    /// (for oracle secret-leakage verification; never exposed to snapshots or logs).
    pub fn configured_secrets(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .configured_secrets
            .iter()
            .cloned()
            .collect()
    }

    /// Returns the cumulative outbound channel telemetry summary recorded on this transport.
    pub fn outbound_telemetry_summary(&self) -> SimChannelOutboundSummary {
        self.state.lock().unwrap().total_telemetry
    }

    /// Drains and returns newly recorded outbound channel telemetry since the last call
    /// (preventing double-counting across repeated `flush_wire_telemetry` calls).
    pub fn take_outbound_telemetry_delta(&self) -> SimChannelOutboundSummary {
        std::mem::take(&mut self.state.lock().unwrap().pending_telemetry)
    }

    /// Returns the number of queued inbound updates currently retained for `account_id`.
    pub fn pending_inbound_count(&self, account_id: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .inbound
            .get(account_id)
            .map_or(0, VecDeque::len)
    }

    /// Clears recorded outbound operations while preserving inbound queues and identities.
    pub fn clear_recorded(&self) {
        self.state.lock().unwrap().recorded.clear();
    }

    /// Resets all queues, scripted faults, identities, and recorded ops.
    pub fn reset(&self) {
        *self.state.lock().unwrap() = SimChannelState::default();
    }
}

impl ChannelTransportFactory for SimChannelTransport {
    fn build(
        &self,
        account_id: &str,
        platform: ChannelPlatform,
        credentials: ChannelTransportCredentials<'_>,
        bot_user_id: Option<&str>,
        bot_username: Option<&str>,
    ) -> Result<Arc<dyn ChannelTransport>> {
        let has_bot_token = !credentials.bot_token.trim().is_empty();
        let app_id = credentials
            .app_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let has_app_token = credentials
            .app_token
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        let has_app_secret = credentials
            .app_secret
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());

        match platform {
            ChannelPlatform::Telegram => {
                ensure!(has_bot_token, "Telegram bot token is required");
            }
            ChannelPlatform::Discord => {
                ensure!(has_bot_token, "Discord bot token is required");
            }
            ChannelPlatform::Slack => {
                ensure!(has_bot_token, "Slack bot token (xoxb-...) is required");
                ensure!(has_app_token, "Slack app token (xapp-...) is required");
            }
            ChannelPlatform::Feishu => {
                let _ = app_id.as_deref().context("Feishu app_id is required")?;
                ensure!(has_app_secret, "Feishu app_secret is required");
            }
        }

        {
            let mut guard = self.state.lock().unwrap();
            for raw in [
                Some(credentials.bot_token),
                credentials.app_token,
                credentials.app_secret,
            ]
            .into_iter()
            .flatten()
            {
                let trimmed = raw.trim();
                if trimmed.len() >= 8 {
                    guard.configured_secrets.insert(trimmed.to_owned());
                }
            }
            guard.builds.push(RecordedChannelBuild {
                account_id: account_id.to_owned(),
                platform,
                has_bot_token,
                app_id: app_id.clone(),
                has_app_token,
                has_app_secret,
            });
        }

        Ok(Arc::new(SimAccountChannelTransport {
            account_id: account_id.to_owned(),
            platform,
            token: credentials.bot_token.to_owned(),
            app_id,
            bot_user_id: bot_user_id.map(str::to_owned),
            bot_username: bot_username.map(str::to_owned),
            state: Arc::clone(&self.state),
        }))
    }
}

struct SimAccountChannelTransport {
    account_id: String,
    platform: ChannelPlatform,
    token: String,
    app_id: Option<String>,
    bot_user_id: Option<String>,
    bot_username: Option<String>,
    state: Arc<Mutex<SimChannelState>>,
}

impl SimAccountChannelTransport {
    fn platform_prefix(&self) -> &'static str {
        match self.platform {
            ChannelPlatform::Telegram => "tg",
            ChannelPlatform::Discord => "dc",
            ChannelPlatform::Slack => "sl",
            ChannelPlatform::Feishu => "fs",
        }
    }

    fn pop_send_fault(
        state: &mut SimChannelState,
        account_id: &str,
    ) -> Option<ChannelTransportError> {
        let err = state
            .send_faults
            .get_mut(account_id)
            .and_then(VecDeque::pop_front)
            .or_else(|| state.global_send_faults.pop_front());
        if err.is_some() {
            state
                .fired_send_fault_accounts
                .insert(account_id.to_owned());
        }
        err
    }
}

impl ChannelTransport for SimAccountChannelTransport {
    fn get_me(&self) -> Result<ChannelBotIdentity> {
        let mut guard = self.state.lock().unwrap();
        if let Some(fault) = guard.get_me_faults.pop_front() {
            return Err(fault.into());
        }
        if let Some(identity) = guard
            .identities
            .get(&self.account_id)
            .or_else(|| {
                (!self.token.is_empty())
                    .then(|| guard.identities.get(&self.token))
                    .flatten()
            })
            .or_else(|| {
                self.app_id
                    .as_deref()
                    .and_then(|aid| guard.identities.get(aid))
            })
        {
            return Ok(identity.clone());
        }
        let prefix = self.platform_prefix();
        let user_id = self
            .bot_user_id
            .clone()
            .unwrap_or_else(|| format!("{prefix}-bot-{}", self.account_id));
        let (default_username, default_display) = match self.platform {
            ChannelPlatform::Telegram => ("canban_sim_bot", "Canban Sim Bot"),
            ChannelPlatform::Discord => ("canban_discord_bot", "Canban Discord Bot"),
            ChannelPlatform::Slack => ("canban_slack_bot", "Canban Slack Bot"),
            ChannelPlatform::Feishu => (
                self.app_id.as_deref().unwrap_or("canban_feishu_bot"),
                "Canban Feishu Bot",
            ),
        };
        let username = self
            .bot_username
            .clone()
            .or_else(|| Some(default_username.to_owned()));
        Ok(ChannelBotIdentity {
            user_id,
            username,
            display_name: default_display.to_owned(),
        })
    }

    fn poll_updates(&self, offset: Option<i64>, _timeout_secs: u64) -> Result<Vec<InboundEvent>> {
        let mut guard = self.state.lock().unwrap();
        if let Some(fault) = guard
            .poll_faults
            .get_mut(&self.account_id)
            .and_then(VecDeque::pop_front)
            .or_else(|| guard.global_poll_faults.pop_front())
        {
            return Err(fault.into());
        }
        let Some(queue) = guard.inbound.get_mut(&self.account_id) else {
            return Ok(Vec::new());
        };
        // Faithful Telegram `offset` semantics: discard updates strictly older than `offset`,
        // and return all updates `>= offset` without popping them until a higher offset arrives.
        if let Some(off) = offset {
            queue.retain(|ev| ev.update_id >= off);
        }
        Ok(queue.iter().cloned().collect())
    }

    fn send_message(&self, req: &OutboundSend) -> Result<OutboundMessageReceipt> {
        // Drive the real production platform chunkers from `canban-bot-connector`:
        // - Telegram: caller (`AppServer`) chunks before calling `send_message`, and Telegram API
        //   rejects payloads exceeding `TELEGRAM_MAX_UTF16_UNITS` (4,096 UTF-16 code units).
        // - Discord/Slack/Feishu: real transports internally chunk via their production chunkers.
        let chunks: Vec<String> = match self.platform {
            ChannelPlatform::Telegram => {
                if utf16_len(&req.text) > TELEGRAM_MAX_UTF16_UNITS {
                    return Err(ChannelTransportError::MessageTooLong(
                        "400 MESSAGE_TOO_LONG".to_owned(),
                    )
                    .into());
                }
                vec![req.text.clone()]
            }
            ChannelPlatform::Discord => {
                canban_bot_connector::discord::chunk_chars(&req.text, DISCORD_MAX_CHARS)
            }
            ChannelPlatform::Slack => {
                canban_bot_connector::slack::chunk_chars(&req.text, SLACK_MAX_CHARS)
            }
            ChannelPlatform::Feishu => {
                canban_bot_connector::feishu::chunk_by_chars(&req.text, FEISHU_MAX_CHARS)
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            }
        };

        let mut guard = self.state.lock().unwrap();
        let mut last_message_id = String::new();
        let mut any_plain_fallback = false;

        for (idx, chunk_text) in chunks.into_iter().enumerate() {
            let units = utf16_len(&chunk_text);
            let mut effective_parse_mode = req.parse_mode.clone();
            let mut used_plain_fallback = false;

            if let Some(fault) = Self::pop_send_fault(&mut guard, &self.account_id) {
                match fault {
                    ChannelTransportError::EntityParseError(_)
                        if effective_parse_mode.is_some() =>
                    {
                        // Faithful mirror of `TelegramHttpTransport::send_message`: retry plain text.
                        guard.entity_parse_fallbacks += 1;
                        effective_parse_mode = None;
                        used_plain_fallback = true;
                        any_plain_fallback = true;
                    }
                    other => return Err(other.into()),
                }
            }

            let msg_num = guard.next_message_id;
            guard.next_message_id = msg_num.saturating_add(1);
            let message_id = format!("{}-msg-{msg_num}", self.platform_prefix());
            last_message_id = message_id.clone();

            let op = RecordedChannelOp {
                account_id: self.account_id.clone(),
                platform: self.platform,
                message_id,
                chat_id: req.chat_id.clone(),
                topic_id: req.topic_id.clone(),
                reply_to_message_id: if idx == 0 {
                    req.reply_to_message_id.clone()
                } else {
                    None
                },
                text: chunk_text,
                parse_mode: effective_parse_mode,
                utf16_len: units,
                is_edit: false,
                used_plain_fallback,
            };
            guard.total_telemetry.record(&op);
            guard.pending_telemetry.record(&op);
            guard.recorded.push(op);
        }

        Ok(OutboundMessageReceipt {
            message_id: last_message_id,
            chat_id: req.chat_id.clone(),
            used_plain_fallback: any_plain_fallback,
        })
    }

    fn edit_message(&self, req: &OutboundEdit) -> Result<OutboundMessageReceipt> {
        let effective_text: String = match self.platform {
            ChannelPlatform::Telegram => {
                if utf16_len(&req.text) > TELEGRAM_MAX_UTF16_UNITS {
                    return Err(ChannelTransportError::MessageTooLong(
                        "400 MESSAGE_TOO_LONG".to_owned(),
                    )
                    .into());
                }
                req.text.clone()
            }
            ChannelPlatform::Discord => {
                canban_bot_connector::discord::truncate_chars(&req.text, DISCORD_MAX_CHARS)
                    .to_owned()
            }
            // Production `SlackTransport::edit_message` sends `req.text` verbatim without truncating.
            ChannelPlatform::Slack => req.text.clone(),
            ChannelPlatform::Feishu => {
                canban_bot_connector::feishu::chunk_by_chars(&req.text, FEISHU_MAX_CHARS)
                    .into_iter()
                    .next()
                    .unwrap_or("")
                    .to_owned()
            }
        };
        let units = utf16_len(&effective_text);

        let mut guard = self.state.lock().unwrap();
        let mut effective_parse_mode = req.parse_mode.clone();
        let mut used_plain_fallback = false;

        if let Some(fault) = Self::pop_send_fault(&mut guard, &self.account_id) {
            match fault {
                ChannelTransportError::EntityParseError(_) if effective_parse_mode.is_some() => {
                    guard.entity_parse_fallbacks += 1;
                    effective_parse_mode = None;
                    used_plain_fallback = true;
                }
                other => return Err(other.into()),
            }
        }

        let op = RecordedChannelOp {
            account_id: self.account_id.clone(),
            platform: self.platform,
            message_id: req.message_id.clone(),
            chat_id: req.chat_id.clone(),
            topic_id: None,
            reply_to_message_id: None,
            text: effective_text,
            parse_mode: effective_parse_mode,
            utf16_len: units,
            is_edit: true,
            used_plain_fallback,
        };
        guard.total_telemetry.record(&op);
        guard.pending_telemetry.record(&op);
        guard.recorded.push(op);

        Ok(OutboundMessageReceipt {
            message_id: req.message_id.clone(),
            chat_id: req.chat_id.clone(),
            used_plain_fallback,
        })
    }

    fn send_typing(&self, chat_id: &str, topic_id: Option<&str>) -> Result<()> {
        self.state.lock().unwrap().typing_calls.push((
            self.account_id.clone(),
            chat_id.to_owned(),
            topic_id.map(str::to_owned),
        ));
        Ok(())
    }
}
