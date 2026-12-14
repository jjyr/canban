//! Native-only external channel connector for Canban Bots.
//!
//! Provides the [`ChannelTransport`] abstraction (backed by [`telegram::TelegramHttpTransport`]
//! in production and deterministic fakes in `crates/sim`), pure most-specific-wins inbound
//! routing + policy evaluation ([`router`]), and UTF-16-exact Telegram HTML formatting and
//! code-fence-preserving chunking ([`formatting`]).

pub mod discord;
pub mod feishu;
pub mod formatting;
pub mod router;
pub mod slack;
pub mod telegram;

pub use discord::{DISCORD_MAX_CHARS, DiscordTransport, parse_discord_message_create};
pub use feishu::{
    FEISHU_MAX_CHARS, FeishuTransport, FeishuWsFrame, decode_pbbp2_frame, encode_pbbp2_frame,
    parse_feishu_event_payload,
};
pub use formatting::{chunk_utf16, escape_telegram_html, markdown_to_telegram_html, utf16_len};
pub use router::{RouteOutcome, evaluate_inbound, resolve_binding};
pub use slack::{SLACK_MAX_CHARS, SlackTransport, parse_slack_event_envelope};
pub use telegram::{TelegramHttpTransport, parse_telegram_update};

use canban_bots::ChannelPlatform;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Telegram's server-side message length limit measured in UTF-16 code units.
pub const TELEGRAM_MAX_UTF16_UNITS: usize = 4096;

/// Pairing code validity window (1 hour in milliseconds).
pub const PAIRING_CODE_TTL_MS: u64 = 3_600_000;

/// Unambiguous 32-character uppercase alphabet for 6-character pairing codes (omits 0/O/1/I).
pub const PAIRING_CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

/// Deterministic 6-character pairing code derived from a seed or monotonic identifier.
pub fn generate_pairing_code(seed_or_id: u64) -> String {
    // SplitMix64 avalanche for uniform, deterministic distribution across the 32-char alphabet.
    let mut z = seed_or_id.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;

    let mut out = String::with_capacity(6);
    for i in 0..6 {
        let idx = ((z >> (i * 5)) & 0x1F) as usize;
        out.push(PAIRING_CODE_ALPHABET[idx] as char);
    }
    out
}

/// Deterministic isolated thread identifier for external channel conversations
/// (non-Owner DMs, `PerPeer` Owner DMs, groups, and forum topics).
pub fn channel_thread_id(
    account_id: &str,
    bot_id: &str,
    chat_id: &str,
    topic_id: Option<&str>,
) -> String {
    match topic_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(topic) => format!("thread:channel:{account_id}:{bot_id}:{chat_id}:{topic}"),
        None => format!("thread:channel:{account_id}:{bot_id}:{chat_id}"),
    }
}

/// Structured transport-level error returned by [`ChannelTransport`] implementations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelTransportError {
    AuthError(String),
    RateLimited {
        retry_after_secs: u64,
        description: String,
    },
    EntityParseError(String),
    MessageTooLong(String),
    BadRequest(String),
    Transient(String),
}

impl fmt::Display for ChannelTransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AuthError(msg) => write!(f, "channel auth error: {msg}"),
            Self::RateLimited {
                retry_after_secs,
                description,
            } => write!(
                f,
                "channel rate limited (retry after {retry_after_secs}s): {description}"
            ),
            Self::EntityParseError(msg) => write!(f, "channel entity parse error: {msg}"),
            Self::MessageTooLong(msg) => write!(f, "channel message too long: {msg}"),
            Self::BadRequest(msg) => write!(f, "channel bad request: {msg}"),
            Self::Transient(msg) => write!(f, "channel transient error: {msg}"),
        }
    }
}

impl std::error::Error for ChannelTransportError {}

/// Normalized inbound event produced by a [`ChannelTransport`] poll.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboundEvent {
    pub update_id: i64,
    pub account_id: String,
    #[serde(default)]
    pub platform: ChannelPlatform,
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_title: Option<String>,
    #[serde(default)]
    pub is_group: bool,
    pub message_id: String,
    pub sender_user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_username: Option<String>,
    pub sender_display_name: String,
    #[serde(default)]
    pub sender_is_bot: bool,
    #[serde(default)]
    pub bot_hop_count: u8,
    #[serde(default)]
    pub mentions_bot: bool,
    #[serde(default)]
    pub reply_to_bot: bool,
    pub text: String,
    pub received_at_ms: u64,
}

/// Verified identity returned by [`ChannelTransport::get_me`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelBotIdentity {
    pub user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    pub display_name: String,
}

/// Outbound message send request.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutboundSend {
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parse_mode: Option<String>,
}

/// Outbound message edit request (used for throttled streaming previews).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutboundEdit {
    pub chat_id: String,
    pub message_id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parse_mode: Option<String>,
}

/// Delivery receipt returned by [`ChannelTransport::send_message`] and [`ChannelTransport::edit_message`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutboundMessageReceipt {
    pub message_id: String,
    pub chat_id: String,
    #[serde(default)]
    pub used_plain_fallback: bool,
}

/// Simulation-ready external messaging transport boundary.
pub trait ChannelTransport: Send + Sync {
    fn get_me(&self) -> anyhow::Result<ChannelBotIdentity>;
    fn poll_updates(
        &self,
        offset: Option<i64>,
        timeout_secs: u64,
    ) -> anyhow::Result<Vec<InboundEvent>>;
    fn send_message(&self, req: &OutboundSend) -> anyhow::Result<OutboundMessageReceipt>;
    fn edit_message(&self, req: &OutboundEdit) -> anyhow::Result<OutboundMessageReceipt>;
    fn send_typing(&self, chat_id: &str, topic_id: Option<&str>) -> anyhow::Result<()>;
}
