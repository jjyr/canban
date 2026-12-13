//! Deterministic fake [`ChannelTransport`] & [`ChannelTransportFactory`] for DST scenarios
//! and swarm chaos.
//!
//! Models faithful Telegram Bot API semantics without any real network I/O:
//! - Per-account inbound update queues with faithful `getUpdates?offset=` semantics
//!   (discards updates `< offset`, retains updates `>= offset` until confirmed by a higher offset).
//! - Server-side **4,096 UTF-16 code-unit** limit enforcement (`400 MESSAGE_TOO_LONG`).
//! - Scripted fault queues (`400 can't parse entities`, `429 Retry-After`, `502`, `401`)
//!   with faithful plain-text fallback on `EntityParseError` when `parse_mode` is set.
//! - Deterministic recording of every outbound `send_message` / `edit_message` operation.

use anyhow::Result;
use canban_app_server::ChannelTransportFactory;
use canban_bot_connector::{
    ChannelBotIdentity, ChannelTransport, ChannelTransportError, InboundEvent, OutboundEdit,
    OutboundMessageReceipt, OutboundSend, TELEGRAM_MAX_UTF16_UNITS, utf16_len,
};
use canban_bots::ChannelPlatform;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

/// Deterministic record of a single outbound channel message send or edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedChannelOp {
    pub account_id: String,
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

struct SimChannelState {
    inbound: BTreeMap<String, VecDeque<InboundEvent>>,
    next_update_id: i64,
    next_message_id: u64,
    recorded: Vec<RecordedChannelOp>,
    typing_calls: Vec<(String, String, Option<String>)>,
    identities: BTreeMap<String, ChannelBotIdentity>,
    get_me_faults: VecDeque<ChannelTransportError>,
    poll_faults: BTreeMap<String, VecDeque<ChannelTransportError>>,
    global_poll_faults: VecDeque<ChannelTransportError>,
    send_faults: BTreeMap<String, VecDeque<ChannelTransportError>>,
    global_send_faults: VecDeque<ChannelTransportError>,
    entity_parse_fallbacks: usize,
}

impl Default for SimChannelState {
    fn default() -> Self {
        Self {
            inbound: BTreeMap::new(),
            next_update_id: 1,
            next_message_id: 1,
            recorded: Vec::new(),
            typing_calls: Vec::new(),
            identities: BTreeMap::new(),
            get_me_faults: VecDeque::new(),
            poll_faults: BTreeMap::new(),
            global_poll_faults: VecDeque::new(),
            send_faults: BTreeMap::new(),
            global_send_faults: VecDeque::new(),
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

    /// Returns the count of HTML-to-plain-text fallbacks triggered by `EntityParseError`.
    pub fn entity_parse_fallback_count(&self) -> usize {
        self.state.lock().unwrap().entity_parse_fallbacks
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
        _platform: ChannelPlatform,
        token: &str,
        bot_user_id: Option<&str>,
        bot_username: Option<&str>,
    ) -> Result<Arc<dyn ChannelTransport>> {
        Ok(Arc::new(SimAccountChannelTransport {
            account_id: account_id.to_owned(),
            token: token.to_owned(),
            bot_user_id: bot_user_id.map(str::to_owned),
            bot_username: bot_username.map(str::to_owned),
            state: Arc::clone(&self.state),
        }))
    }
}

struct SimAccountChannelTransport {
    account_id: String,
    token: String,
    bot_user_id: Option<String>,
    bot_username: Option<String>,
    state: Arc<Mutex<SimChannelState>>,
}

impl SimAccountChannelTransport {
    fn pop_send_fault(
        state: &mut SimChannelState,
        account_id: &str,
    ) -> Option<ChannelTransportError> {
        state
            .send_faults
            .get_mut(account_id)
            .and_then(VecDeque::pop_front)
            .or_else(|| state.global_send_faults.pop_front())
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
            .or_else(|| guard.identities.get(&self.token))
        {
            return Ok(identity.clone());
        }
        let user_id = self
            .bot_user_id
            .clone()
            .unwrap_or_else(|| format!("tg-bot-{}", self.account_id));
        let username = self
            .bot_username
            .clone()
            .or_else(|| Some("canban_sim_bot".to_owned()));
        Ok(ChannelBotIdentity {
            user_id,
            username,
            display_name: "Canban Sim Bot".to_owned(),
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
        let units = utf16_len(&req.text);
        if units > TELEGRAM_MAX_UTF16_UNITS {
            return Err(
                ChannelTransportError::MessageTooLong("400 MESSAGE_TOO_LONG".to_owned()).into(),
            );
        }

        let mut guard = self.state.lock().unwrap();
        let mut effective_parse_mode = req.parse_mode.clone();
        let mut used_plain_fallback = false;

        if let Some(fault) = Self::pop_send_fault(&mut guard, &self.account_id) {
            match fault {
                ChannelTransportError::EntityParseError(_) if effective_parse_mode.is_some() => {
                    // Faithful mirror of `TelegramHttpTransport::send_message`: retry plain text.
                    guard.entity_parse_fallbacks += 1;
                    effective_parse_mode = None;
                    used_plain_fallback = true;
                }
                other => return Err(other.into()),
            }
        }

        let msg_num = guard.next_message_id;
        guard.next_message_id = msg_num.saturating_add(1);
        let message_id = format!("tg-msg-{msg_num}");

        guard.recorded.push(RecordedChannelOp {
            account_id: self.account_id.clone(),
            message_id: message_id.clone(),
            chat_id: req.chat_id.clone(),
            topic_id: req.topic_id.clone(),
            reply_to_message_id: req.reply_to_message_id.clone(),
            text: req.text.clone(),
            parse_mode: effective_parse_mode,
            utf16_len: units,
            is_edit: false,
            used_plain_fallback,
        });

        Ok(OutboundMessageReceipt {
            message_id,
            chat_id: req.chat_id.clone(),
            used_plain_fallback,
        })
    }

    fn edit_message(&self, req: &OutboundEdit) -> Result<OutboundMessageReceipt> {
        let units = utf16_len(&req.text);
        if units > TELEGRAM_MAX_UTF16_UNITS {
            return Err(
                ChannelTransportError::MessageTooLong("400 MESSAGE_TOO_LONG".to_owned()).into(),
            );
        }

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

        guard.recorded.push(RecordedChannelOp {
            account_id: self.account_id.clone(),
            message_id: req.message_id.clone(),
            chat_id: req.chat_id.clone(),
            topic_id: None,
            reply_to_message_id: None,
            text: req.text.clone(),
            parse_mode: effective_parse_mode,
            utf16_len: units,
            is_edit: true,
            used_plain_fallback,
        });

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
