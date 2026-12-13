//! Lightweight, WASM-safe DTOs for external messaging channels (Telegram, Discord, Slack, Feishu).
//!
//! Raw credentials/tokens are NEVER represented in these types; `ChannelAccountSummary`
//! exposes only redacted hints (`token_hint`, `app_token_hint`, `app_secret_hint`) and non-secret IDs.

use serde::{Deserialize, Serialize};

/// Default bounded ambient room message buffer size for unmentioned group chatter.
pub const DEFAULT_AMBIENT_BUFFER_LIMIT: usize = 20;
/// Default maximum consecutive bot-to-bot hops before dropping to prevent loops.
pub const DEFAULT_MAX_BOT_HOPS: u8 = 2;
/// Default throttle interval (milliseconds) for streaming `editMessageText` previews.
pub const DEFAULT_STREAM_EDIT_INTERVAL_MS: u64 = 1_200;

fn default_true() -> bool {
    true
}

fn default_ambient_buffer_limit() -> usize {
    DEFAULT_AMBIENT_BUFFER_LIMIT
}

fn default_max_bot_hops() -> u8 {
    DEFAULT_MAX_BOT_HOPS
}

fn default_stream_edit_interval_ms() -> u64 {
    DEFAULT_STREAM_EDIT_INTERVAL_MS
}

/// Supported external messaging platforms.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ChannelPlatform {
    #[default]
    Telegram,
    Discord,
    Slack,
    Feishu,
}

impl ChannelPlatform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Telegram => "telegram",
            Self::Discord => "discord",
            Self::Slack => "slack",
            Self::Feishu => "feishu",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "telegram" | "tg" => Self::Telegram,
            "discord" | "dc" => Self::Discord,
            "slack" | "sl" => Self::Slack,
            "feishu" | "lark" | "fs" => Self::Feishu,
            _ => Self::Telegram,
        }
    }

    pub fn short_code(self) -> &'static str {
        match self {
            Self::Telegram => "TG",
            Self::Discord => "DC",
            Self::Slack => "SL",
            Self::Feishu => "FS",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Telegram => "Telegram",
            Self::Discord => "Discord",
            Self::Slack => "Slack",
            Self::Feishu => "Feishu",
        }
    }
}

/// Runtime connection status of a configured channel account.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ChannelAccountStatus {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    AuthError,
    RateLimited,
}

impl ChannelAccountStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::AuthError => "auth_error",
            Self::RateLimited => "rate_limited",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "connecting" => Self::Connecting,
            "connected" => Self::Connected,
            "auth_error" => Self::AuthError,
            "rate_limited" => Self::RateLimited,
            _ => Self::Disconnected,
        }
    }
}

/// Access-control policy for inbound direct messages from non-owner peers.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum DmPolicy {
    #[default]
    Pairing,
    Allowlist,
    Open,
    Disabled,
}

impl DmPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pairing => "pairing",
            Self::Allowlist => "allowlist",
            Self::Open => "open",
            Self::Disabled => "disabled",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "allowlist" => Self::Allowlist,
            "open" => Self::Open,
            "disabled" => Self::Disabled,
            _ => Self::Pairing,
        }
    }
}

/// Thread-scoping strategy for Owner direct messages.
/// Note: non-Owner DMs and groups ALWAYS use isolated per-peer/per-chat threads.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum DmScope {
    #[default]
    UnifiedMain,
    PerPeer,
}

impl DmScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnifiedMain => "unified_main",
            Self::PerPeer => "per_peer",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "per_peer" | "isolated" => Self::PerPeer,
            _ => Self::UnifiedMain,
        }
    }
}

/// Access-control policy for inbound group chats.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum GroupPolicy {
    #[default]
    Allowlist,
    Open,
}

impl GroupPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allowlist => "allowlist",
            Self::Open => "open",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Self::Open,
            _ => Self::Allowlist,
        }
    }
}

/// Sender authorization policy inside allowed group chats.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum GroupSenderPolicy {
    #[default]
    OwnerOnly,
    Allowlist,
    EveryoneUntrusted,
}

impl GroupSenderPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OwnerOnly => "owner_only",
            Self::Allowlist => "allowlist",
            Self::EveryoneUntrusted => "everyone_untrusted",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "allowlist" => Self::Allowlist,
            "everyone_untrusted" => Self::EveryoneUntrusted,
            _ => Self::OwnerOnly,
        }
    }
}

/// Trigger rule for dispatching bot replies in group chats.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum GroupTrigger {
    #[default]
    MentionOnly,
    Always,
}

impl GroupTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MentionOnly => "mention_only",
            Self::Always => "always",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "always" => Self::Always,
            _ => Self::MentionOnly,
        }
    }
}

/// Policy configuration applied at the channel account level or overridden per binding.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelPolicyConfig {
    #[serde(default)]
    pub dm_policy: DmPolicy,
    #[serde(default)]
    pub dm_scope: DmScope,
    #[serde(default)]
    pub group_policy: GroupPolicy,
    #[serde(default)]
    pub group_sender_policy: GroupSenderPolicy,
    #[serde(default)]
    pub group_trigger: GroupTrigger,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owner_user_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowlisted_user_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowlisted_group_ids: Vec<String>,
    #[serde(default = "default_ambient_buffer_limit")]
    pub ambient_buffer_limit: usize,
    #[serde(default = "default_max_bot_hops")]
    pub max_bot_hops: u8,
    #[serde(default = "default_stream_edit_interval_ms")]
    pub stream_edit_interval_ms: u64,
}

impl Default for ChannelPolicyConfig {
    fn default() -> Self {
        Self {
            dm_policy: DmPolicy::default(),
            dm_scope: DmScope::default(),
            group_policy: GroupPolicy::default(),
            group_sender_policy: GroupSenderPolicy::default(),
            group_trigger: GroupTrigger::default(),
            owner_user_ids: Vec::new(),
            allowlisted_user_ids: Vec::new(),
            allowlisted_group_ids: Vec::new(),
            ambient_buffer_limit: DEFAULT_AMBIENT_BUFFER_LIMIT,
            max_bot_hops: DEFAULT_MAX_BOT_HOPS,
            stream_edit_interval_ms: DEFAULT_STREAM_EDIT_INTERVAL_MS,
        }
    }
}

/// Bounded projection of a configured channel account (never exposes raw credentials).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelAccountSummary {
    pub id: String,
    #[serde(default)]
    pub platform: ChannelPlatform,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_token_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_secret_hint: Option<String>,
    pub default_bot_id: String,
    #[serde(default)]
    pub policy: ChannelPolicyConfig,
    #[serde(default)]
    pub status: ChannelAccountStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub created_at: u64,
    pub updated_at: u64,
}

/// Specificity tier of a [`ChannelBinding`].
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ChannelBindingKind {
    #[default]
    Account,
    Direct,
    Group,
    Topic,
}

impl ChannelBindingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::Direct => "direct",
            Self::Group => "group",
            Self::Topic => "topic",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "direct" | "dm" => Self::Direct,
            "group" => Self::Group,
            "topic" => Self::Topic,
            _ => Self::Account,
        }
    }

    /// Higher rank wins during most-specific-wins binding resolution (`Topic > Group > Direct > Account`).
    pub fn specificity(self) -> u8 {
        match self {
            Self::Account => 1,
            Self::Direct => 2,
            Self::Group => 3,
            Self::Topic => 4,
        }
    }
}

/// Mapping from an external channel scope (account, direct chat, group, or forum topic) to a Canban Bot.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelBinding {
    pub id: String,
    pub account_id: String,
    pub bot_id: String,
    #[serde(default)]
    pub kind: ChannelBindingKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_override: Option<ChannelPolicyConfig>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub created_at: u64,
    pub updated_at: u64,
}

/// Lifecycle state of an external DM pairing request.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum PairingStatus {
    #[default]
    Pending,
    Approved,
    Rejected,
    Expired,
}

impl PairingStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "approved" => Self::Approved,
            "rejected" => Self::Rejected,
            "expired" => Self::Expired,
            _ => Self::Pending,
        }
    }
}

/// Pending or resolved DM pairing challenge for an external peer.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairingRequest {
    pub id: String,
    pub account_id: String,
    #[serde(default)]
    pub platform: ChannelPlatform,
    pub peer_user_id: String,
    pub peer_chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_display_name: Option<String>,
    pub code: String,
    #[serde(default)]
    pub status: PairingStatus,
    pub expires_at: u64,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<u64>,
}
