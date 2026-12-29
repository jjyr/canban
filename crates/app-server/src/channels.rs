//! External channel connector runtime, Vault token storage, RPC handlers,
//! inbound polling/routing, pairing lifecycle, and outbound reply delivery.

use super::*;
use crate::acp_runtime::SessionTurnRequest;
use canban_bot_connector::{
    ChannelBotIdentity, ChannelTransport, ChannelTransportError, DISCORD_MAX_CHARS,
    DiscordTransport, FEISHU_MAX_CHARS, FeishuTransport, InboundEvent, OutboundSend,
    PAIRING_CODE_TTL_MS, RouteOutcome, SLACK_MAX_CHARS, SlackTransport, TELEGRAM_MAX_UTF16_UNITS,
    TelegramHttpTransport, chunk_utf16, evaluate_inbound, generate_pairing_code,
    markdown_to_telegram_html,
};
use canban_bots::{
    ChannelAccountStatus, ChannelAccountSummary, ChannelBinding, ChannelBindingKind,
    ChannelPlatform, ChannelPolicyConfig, ChatContentPart, ChatMessage, ChatMessageStatus,
    ChatSenderKind, ChatThread, ExternalChannelMeta, ExternalSenderMeta, MAIN_BOT_ID,
    PairingRequest, PairingStatus, PendingAction, PendingActionStatus, ResourceRef, SourceTrust,
    ThreadOwner, bot_thread_id,
};
use canban_storage::{ChannelAmbientMessage, vault};
use std::collections::BTreeMap;
use zeroize::Zeroizing;

const VAULT_CHANNEL_NAMESPACE: &str = "channel_account";
const VAULT_BOT_TOKEN_KEY: &str = "bot_token";
const VAULT_APP_TOKEN_KEY: &str = "app_token";
const VAULT_APP_SECRET_KEY: &str = "app_secret";
/// Minimum interval (ms, via injected `Clock`) between repeated pairing code replies to the same peer.
const PAIRING_REPLY_COOLDOWN_MS: u64 = 60_000;

/// Decrypted credentials passed to [`ChannelTransportFactory::build`].
#[derive(Clone, Copy, Default)]
pub struct ChannelTransportCredentials<'a> {
    /// Telegram / Discord bot token, or Slack bot token (`xoxb-...`). Empty for Feishu.
    pub bot_token: &'a str,
    /// Feishu / Lark application ID (`cli_...`).
    pub app_id: Option<&'a str>,
    /// Slack Socket Mode app-level token (`xapp-...`).
    pub app_token: Option<&'a str>,
    /// Feishu / Lark application secret.
    pub app_secret: Option<&'a str>,
}

impl std::fmt::Debug for ChannelTransportCredentials<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelTransportCredentials")
            .field(
                "bot_token",
                if self.bot_token.is_empty() {
                    &""
                } else {
                    &"[REDACTED]"
                },
            )
            .field("app_id", &self.app_id)
            .field("app_token", &self.app_token.map(|_| "[REDACTED]"))
            .field("app_secret", &self.app_secret.map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Factory constructing a [`ChannelTransport`] for an account or verification probe.
/// Defaults to [`ProductionChannelTransportFactory`] in production and can be overridden
/// via [`ServerRuntimeEnv::channel_transport_factory`] in DST.
pub trait ChannelTransportFactory: Send + Sync {
    fn build(
        &self,
        account_id: &str,
        platform: ChannelPlatform,
        credentials: ChannelTransportCredentials<'_>,
        bot_user_id: Option<&str>,
        bot_username: Option<&str>,
    ) -> Result<Arc<dyn ChannelTransport>>;
}

/// Default production factory backed by [`TelegramHttpTransport`], [`DiscordTransport`],
/// [`SlackTransport`], and [`FeishuTransport`].
#[derive(Clone, Debug, Default)]
pub struct ProductionChannelTransportFactory;

impl ChannelTransportFactory for ProductionChannelTransportFactory {
    fn build(
        &self,
        account_id: &str,
        platform: ChannelPlatform,
        credentials: ChannelTransportCredentials<'_>,
        bot_user_id: Option<&str>,
        bot_username: Option<&str>,
    ) -> Result<Arc<dyn ChannelTransport>> {
        let uid = bot_user_id.map(str::to_owned);
        let uname = bot_username.map(str::to_owned);
        match platform {
            ChannelPlatform::Telegram => {
                ensure!(
                    !credentials.bot_token.trim().is_empty(),
                    "Telegram bot token is required"
                );
                Ok(Arc::new(
                    TelegramHttpTransport::new(account_id, credentials.bot_token)
                        .with_bot_identity(uid, uname),
                ))
            }
            ChannelPlatform::Discord => {
                ensure!(
                    !credentials.bot_token.trim().is_empty(),
                    "Discord bot token is required"
                );
                Ok(Arc::new(
                    DiscordTransport::new(account_id, credentials.bot_token)
                        .with_bot_identity(uid, uname),
                ))
            }
            ChannelPlatform::Slack => {
                ensure!(
                    !credentials.bot_token.trim().is_empty(),
                    "Slack bot token (xoxb-...) is required"
                );
                let app_token = credentials
                    .app_token
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("Slack app token (xapp-...) is required")?;
                Ok(Arc::new(
                    SlackTransport::new(account_id, credentials.bot_token, app_token)
                        .with_bot_identity(uid, uname),
                ))
            }
            ChannelPlatform::Feishu => {
                let app_id = credentials
                    .app_id
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("Feishu app_id is required")?;
                let app_secret = credentials
                    .app_secret
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("Feishu app_secret is required")?;
                Ok(Arc::new(
                    FeishuTransport::new(account_id, app_id, app_secret)
                        .with_bot_identity(uid, uname),
                ))
            }
        }
    }
}

struct LoadedChannelSecrets {
    bot_token: Option<Zeroizing<String>>,
    app_token: Option<Zeroizing<String>>,
    app_secret: Option<Zeroizing<String>>,
}

impl LoadedChannelSecrets {
    fn as_credentials<'a>(&'a self, app_id: Option<&'a str>) -> ChannelTransportCredentials<'a> {
        ChannelTransportCredentials {
            bot_token: self.bot_token.as_deref().map(String::as_str).unwrap_or(""),
            app_id,
            app_token: self.app_token.as_deref().map(String::as_str),
            app_secret: self.app_secret.as_deref().map(String::as_str),
        }
    }
}

fn validate_platform_credentials(
    platform: ChannelPlatform,
    creds: ChannelTransportCredentials<'_>,
) -> Result<()> {
    match platform {
        ChannelPlatform::Telegram => {
            ensure!(
                !creds.bot_token.trim().is_empty(),
                "token is required for Telegram"
            );
        }
        ChannelPlatform::Discord => {
            ensure!(
                !creds.bot_token.trim().is_empty(),
                "token is required for Discord"
            );
        }
        ChannelPlatform::Slack => {
            ensure!(
                !creds.bot_token.trim().is_empty(),
                "token (xoxb-...) is required for Slack"
            );
            ensure!(
                creds
                    .app_token
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty()),
                "app_token (xapp-...) is required for Slack"
            );
        }
        ChannelPlatform::Feishu => {
            ensure!(
                creds.app_id.map(str::trim).is_some_and(|s| !s.is_empty()),
                "app_id is required for Feishu"
            );
            ensure!(
                creds
                    .app_secret
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty()),
                "app_secret is required for Feishu"
            );
        }
    }
    Ok(())
}

fn opt_trimmed_str<'a>(p: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = p
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s);
        }
    }
    None
}

/// Target external chat destination for delivering a completed Bot turn reply.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct OutboundReplyTarget {
    pub account_id: String,
    pub chat_id: String,
    pub topic_id: Option<String>,
    pub reply_to_message_id: Option<String>,
}

const MAX_ACKED_DELIVERIES: usize = 1024;
const CHANNEL_OUTBOUND_ACK_PREFIX: &str = "channel_outbound_ack:";
const CHANNEL_OUTBOUND_ACK_FP: &str = "channel_outbound_ack";
const CHANNEL_PENDING_REPLY_PREFIX: &str = "channel_pending_reply:";
const CHANNEL_PENDING_REPLY_FP: &str = "channel_pending_reply";

pub(crate) struct CachedChannelTransport {
    pub platform: ChannelPlatform,
    pub fingerprint: u64,
    pub transport: Arc<dyn ChannelTransport>,
}

fn account_transport_fingerprint(account: &ChannelAccountSummary) -> u64 {
    // Deterministic FNV-1a 64-bit hash over non-secret identity/credential hints so
    // any credential rotation or identity update invalidates the cached WS transport.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    };
    mix(account.platform.as_str().as_bytes());
    mix(account.token_hint.as_deref().unwrap_or("").as_bytes());
    mix(account.app_id.as_deref().unwrap_or("").as_bytes());
    mix(account.app_token_hint.as_deref().unwrap_or("").as_bytes());
    mix(account.app_secret_hint.as_deref().unwrap_or("").as_bytes());
    mix(account.bot_user_id.as_deref().unwrap_or("").as_bytes());
    mix(account.bot_username.as_deref().unwrap_or("").as_bytes());
    hash
}

/// In-memory per-server runtime state for channel rate-limiting, live transports, and outbound reply tracking.
#[derive(Default)]
pub(crate) struct ChannelRuntimeState {
    /// `(account_id, peer_user_id) -> last_sent_ms` for pairing prompt rate-limiting.
    pub pairing_reply_sent_at: BTreeMap<(String, String), u64>,
    /// `assistant_message_id -> OutboundReplyTarget` for exact turn reply delivery (including `UnifiedMain`).
    pub pending_reply_targets: BTreeMap<String, OutboundReplyTarget>,
    /// Bounded FIFO set of `assistant_message_id`s already acked after outbound delivery.
    pub acked_deliveries: std::collections::BTreeSet<String>,
    acked_deliveries_order: std::collections::VecDeque<String>,
    /// Live per-account [`ChannelTransport`] cache preserving persistent WebSockets
    /// (Discord Gateway resume state, Slack Socket Mode, Feishu Long-Connection + token cache).
    pub cached_transports: BTreeMap<String, CachedChannelTransport>,
}

impl ChannelRuntimeState {
    pub(crate) fn record_acked_delivery(&mut self, msg_id: String) {
        if self.acked_deliveries.insert(msg_id.clone()) {
            self.acked_deliveries_order.push_back(msg_id);
            while self.acked_deliveries_order.len() > MAX_ACKED_DELIVERIES {
                if let Some(evicted) = self.acked_deliveries_order.pop_front() {
                    self.acked_deliveries.remove(&evicted);
                }
            }
        }
    }
}

/// Parse `thread:channel:{account_id}:{bot_id}:{chat_id}[:{topic_id}]` into `(account_id, bot_id, chat_id, topic_id)`.
pub(crate) fn parse_channel_thread_id(
    thread_id: &str,
) -> Option<(String, String, String, Option<String>)> {
    let rest = thread_id.strip_prefix("thread:channel:")?;
    let mut parts = rest.splitn(4, ':');
    let account_id = parts.next()?.trim();
    let bot_id = parts.next()?.trim();
    let chat_id = parts.next()?.trim();
    let topic_id = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if account_id.is_empty() || bot_id.is_empty() || chat_id.is_empty() {
        return None;
    }
    Some((
        account_id.to_owned(),
        bot_id.to_owned(),
        chat_id.to_owned(),
        topic_id,
    ))
}

fn format_ambient_preamble(ambient: &[ChannelAmbientMessage], current_text: &str) -> String {
    if ambient.is_empty() {
        return current_text.to_owned();
    }
    let mut out = String::from("[Recent room context]\n");
    for msg in ambient {
        out.push_str(&format!("[{}]: {}\n", msg.sender_label, msg.text));
    }
    out.push_str("\n[Current message]\n");
    out.push_str(current_text);
    out
}

fn extract_message_markdown(msg: &ChatMessage) -> String {
    let mut sections = Vec::new();
    for part in &msg.parts {
        if let ChatContentPart::Text { text } = part
            && !text.trim().is_empty()
        {
            sections.push(text.clone());
        }
    }
    sections.join("\n\n")
}

fn merge_owner_ids(policy: &mut ChannelPolicyConfig, p: &Value) -> Result<()> {
    if let Some(owners_val) = p.get("owner_user_ids").filter(|v| !v.is_null()) {
        let owners: Vec<String> = serde_json::from_value(owners_val.clone())
            .context("owner_user_ids must be an array of strings")?;
        policy.owner_user_ids = owners
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
    }
    Ok(())
}

fn classify_transport_error(err: &anyhow::Error) -> (ChannelAccountStatus, String) {
    if let Some(te) = err.downcast_ref::<ChannelTransportError>() {
        match te {
            ChannelTransportError::AuthError(msg) => (ChannelAccountStatus::AuthError, msg.clone()),
            ChannelTransportError::RateLimited { description, .. } => {
                (ChannelAccountStatus::RateLimited, description.clone())
            }
            other => (ChannelAccountStatus::Disconnected, other.to_string()),
        }
    } else {
        (ChannelAccountStatus::Disconnected, format!("{err:#}"))
    }
}

fn scrub_channel_secrets(text: &str, creds: ChannelTransportCredentials<'_>) -> String {
    let mut scrubbed = text.to_owned();
    for secret in [Some(creds.bot_token), creds.app_token, creds.app_secret]
        .into_iter()
        .flatten()
    {
        if !secret.is_empty() {
            scrubbed = scrubbed.replace(secret, "[REDACTED]");
        }
    }
    scrubbed
}

fn push_unique(list: &mut Vec<String>, value: &str) {
    if !list.iter().any(|existing| existing == value) {
        list.push(value.to_owned());
    }
}

/// Update Markdown code-fence state across `s`, returning the active opening fence
/// header (e.g. `"```rust"`) if a fenced block remains open at the end of `s`.
fn track_open_code_fence(initial: Option<String>, s: &str) -> Option<String> {
    let mut active = initial;
    for line in s.split('\n') {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if active.is_some() {
                active = None;
            } else {
                let lang: String = rest
                    .trim()
                    .chars()
                    .take(32)
                    .take_while(|c| !c.is_whitespace())
                    .collect();
                active = Some(format!("```{lang}"));
            }
        }
    }
    active
}

/// Choose a clean split point within `s[..hard_end]`, preferring paragraph (`\n\n`),
/// line (`\n`), then whitespace boundaries.
fn choose_char_split_point(s: &str, hard_end: usize) -> usize {
    if hard_end >= s.len() {
        return s.len();
    }
    let window = &s[..hard_end];
    let min_preferred = hard_end / 4;

    if let Some(pos) = window.rfind("\n\n")
        && pos >= min_preferred
    {
        return pos + 2;
    }
    if let Some(pos) = window.rfind('\n')
        && pos >= min_preferred
    {
        return pos + 1;
    }
    if let Some(pos) = window.rfind([' ', '\t'])
        && pos >= min_preferred
    {
        return pos + 1;
    }
    hard_end
}

/// Split plain Markdown text into chunks where every chunk has `chars().count() <= max_chars`,
/// preferring paragraph/line/word boundaries and closing/reopening fenced code blocks across
/// split boundaries so every chunk has balanced ```` ``` ```` fences.
fn chunk_markdown_chars(text: &str, max_chars: usize) -> Vec<String> {
    if text.is_empty() || max_chars == 0 {
        return Vec::new();
    }
    if text.chars().count() <= max_chars {
        return vec![text.to_owned()];
    }

    const FENCE_CLOSE: &str = "\n```";
    const FENCE_CLOSE_CHARS: usize = 4;

    let mut chunks = Vec::new();
    let mut remaining = text;
    let mut open_fence: Option<String> = None;

    while !remaining.is_empty() {
        let prefix = match &open_fence {
            Some(fence) => format!("{fence}\n"),
            None => String::new(),
        };
        let prefix_chars = prefix.chars().count();

        if prefix_chars + remaining.chars().count() <= max_chars {
            let mut chunk = prefix;
            chunk.push_str(remaining);
            chunks.push(chunk);
            break;
        }

        let can_manage_fences = max_chars > prefix_chars + FENCE_CLOSE_CHARS + 1;
        let content_budget = if can_manage_fences {
            max_chars - prefix_chars - FENCE_CLOSE_CHARS
        } else {
            max_chars.saturating_sub(prefix_chars).max(1)
        };

        let hard_end = remaining
            .char_indices()
            .nth(content_budget)
            .map_or(remaining.len(), |(idx, _)| idx);
        if hard_end == 0 {
            let ch = remaining.chars().next().unwrap();
            let ch_len = ch.len_utf8();
            chunks.push(remaining[..ch_len].to_owned());
            remaining = &remaining[ch_len..];
            open_fence = None;
            continue;
        }

        let split_at = choose_char_split_point(remaining, hard_end);
        let piece = &remaining[..split_at];
        let next_open_fence = if can_manage_fences {
            track_open_code_fence(open_fence.clone(), piece)
        } else {
            None
        };

        let mut chunk = String::with_capacity(prefix.len() + piece.len() + FENCE_CLOSE.len());
        chunk.push_str(&prefix);
        chunk.push_str(piece);
        if next_open_fence.is_some() {
            if chunk.ends_with('\n') {
                chunk.push_str("```");
            } else {
                chunk.push_str(FENCE_CLOSE);
            }
        }
        chunks.push(chunk);

        remaining = &remaining[split_at..];
        open_fence = next_open_fence;
    }

    chunks
}

fn deterministic_seed_from_id(id: &str, attempt: u64) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in id.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h.wrapping_add(attempt.wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

impl AppServer {
    fn save_channel_secret_in_tx(
        &self,
        conn: &rusqlite::Connection,
        account_id: &str,
        key: &str,
        secret: &str,
        now_ms: u64,
    ) -> Result<String> {
        let fs_sync = self.platform.fs_durability == canban_context::FsDurability::Full;
        let vault_id_gen = self.vault_id_gen();
        vault::put_with_options(
            conn,
            &self.home,
            vault::VaultKey::new(VAULT_CHANNEL_NAMESPACE, account_id, key),
            secret,
            now_ms,
            vault::VaultWriteOptions::new(fs_sync, vault_id_gen),
        )
    }

    fn load_channel_secrets(
        &self,
        conn: &rusqlite::Connection,
        account_id: &str,
    ) -> Result<LoadedChannelSecrets> {
        let bot_token = vault::get(
            conn,
            &self.home,
            VAULT_CHANNEL_NAMESPACE,
            account_id,
            VAULT_BOT_TOKEN_KEY,
        )?;
        let app_token = vault::get(
            conn,
            &self.home,
            VAULT_CHANNEL_NAMESPACE,
            account_id,
            VAULT_APP_TOKEN_KEY,
        )?;
        let app_secret = vault::get(
            conn,
            &self.home,
            VAULT_CHANNEL_NAMESPACE,
            account_id,
            VAULT_APP_SECRET_KEY,
        )?;
        Ok(LoadedChannelSecrets {
            bot_token,
            app_token,
            app_secret,
        })
    }

    fn delete_channel_secrets_in_tx(
        &self,
        conn: &rusqlite::Connection,
        account_id: &str,
    ) -> Result<()> {
        for key in [
            VAULT_BOT_TOKEN_KEY,
            VAULT_APP_TOKEN_KEY,
            VAULT_APP_SECRET_KEY,
        ] {
            vault::delete(conn, VAULT_CHANNEL_NAMESPACE, account_id, key)?;
        }
        Ok(())
    }

    // --- Channel Account RPCs ---

    pub(super) fn channel_account_list_rpc(&self) -> Result<Value> {
        let store = self.store.lock().unwrap();
        let accounts = store.db().list_channel_accounts()?;
        Ok(json!({ "accounts": accounts }))
    }

    pub(super) fn channel_account_verify_rpc(&self, p: Value) -> Result<Value> {
        let platform = p
            .get("platform")
            .and_then(Value::as_str)
            .map(ChannelPlatform::from_str_lossy)
            .unwrap_or(ChannelPlatform::Telegram);
        let bot_token = opt_trimmed_str(&p, &["token", "bot_token"]).unwrap_or("");
        let app_id = opt_trimmed_str(&p, &["app_id"]);
        let app_token = opt_trimmed_str(&p, &["app_token"]);
        let app_secret = opt_trimmed_str(&p, &["app_secret"]);
        let creds = ChannelTransportCredentials {
            bot_token,
            app_id,
            app_token,
            app_secret,
        };
        validate_platform_credentials(platform, creds)?;
        let transport = self
            .channels
            .transport_factory
            .build("verify", platform, creds, None, None)?;
        let identity = transport.get_me()?;
        Ok(json!({
            "ok": true,
            "bot_user_id": identity.user_id,
            "bot_username": identity.username,
            "display_name": identity.display_name,
        }))
    }

    pub(super) fn channel_account_create_rpc(&self, p: Value) -> Result<Value> {
        let platform = p
            .get("platform")
            .and_then(Value::as_str)
            .map(ChannelPlatform::from_str_lossy)
            .unwrap_or(ChannelPlatform::Telegram);
        let name = p
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("name is required")?
            .to_owned();
        let token = opt_trimmed_str(&p, &["token", "bot_token"]).map(str::to_owned);
        let app_id = opt_trimmed_str(&p, &["app_id"]).map(str::to_owned);
        let app_token = opt_trimmed_str(&p, &["app_token"]).map(str::to_owned);
        let app_secret = opt_trimmed_str(&p, &["app_secret"]).map(str::to_owned);
        let creds = ChannelTransportCredentials {
            bot_token: token.as_deref().unwrap_or(""),
            app_id: app_id.as_deref(),
            app_token: app_token.as_deref(),
            app_secret: app_secret.as_deref(),
        };
        validate_platform_credentials(platform, creds)?;
        let default_bot_id = p
            .get("default_bot_id")
            .and_then(Value::as_str)
            .map(crate::bots::canonical_bot_id)
            .filter(|s| !s.is_empty())
            .unwrap_or(MAIN_BOT_ID)
            .to_owned();
        let mut policy: ChannelPolicyConfig = match p.get("policy") {
            Some(v) if !v.is_null() => serde_json::from_value(v.clone())?,
            _ => ChannelPolicyConfig::default(),
        };
        merge_owner_ids(&mut policy, &p)?;
        let enabled = p.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let should_verify = p.get("verify").and_then(Value::as_bool).unwrap_or(true);

        let account_id = format!("ch-{}", self.next_id());
        let now_ms = self.now_ms();

        // Optional non-mutating getMe probe before persisting to populate identity/status.
        let (bot_user_id, bot_username, status, last_error) = if should_verify {
            match self
                .channels
                .transport_factory
                .build(&account_id, platform, creds, None, None)
                .and_then(|t| t.get_me())
            {
                Ok(id) => (
                    Some(id.user_id),
                    id.username,
                    ChannelAccountStatus::Connected,
                    None,
                ),
                Err(err) => {
                    let (st, msg) = classify_transport_error(&err);
                    (None, None, st, Some(scrub_channel_secrets(&msg, creds)))
                }
            }
        } else {
            (None, None, ChannelAccountStatus::Disconnected, None)
        };

        let fs_sync = self.platform.fs_durability == canban_context::FsDurability::Full;
        let vault_id_gen = self.vault_id_gen();
        let _ = vault::load_or_create_master_key_with_sync_and_id_gen(
            &self.home,
            fs_sync,
            vault_id_gen,
        )?;

        let result = self.mutate("channel.account.create", &p, |db| {
            ensure!(
                db.get_bot(&default_bot_id)?.is_some(),
                "Default bot not found: {default_bot_id}"
            );
            let token_hint = match token.as_deref() {
                Some(tok) => Some(self.save_channel_secret_in_tx(
                    db.conn,
                    &account_id,
                    VAULT_BOT_TOKEN_KEY,
                    tok,
                    now_ms,
                )?),
                None => None,
            };
            let app_token_hint = match app_token.as_deref() {
                Some(at) => Some(self.save_channel_secret_in_tx(
                    db.conn,
                    &account_id,
                    VAULT_APP_TOKEN_KEY,
                    at,
                    now_ms,
                )?),
                None => None,
            };
            let app_secret_hint = match app_secret.as_deref() {
                Some(sec) => Some(self.save_channel_secret_in_tx(
                    db.conn,
                    &account_id,
                    VAULT_APP_SECRET_KEY,
                    sec,
                    now_ms,
                )?),
                None => None,
            };
            let account = ChannelAccountSummary {
                id: account_id.clone(),
                platform,
                name: name.clone(),
                bot_username: bot_username.clone(),
                bot_user_id: bot_user_id.clone(),
                token_hint,
                app_id: app_id.clone(),
                app_token_hint,
                app_secret_hint,
                default_bot_id: default_bot_id.clone(),
                policy: policy.clone(),
                status,
                last_error: last_error.clone(),
                enabled,
                created_at: now_ms,
                updated_at: now_ms,
            };
            db.save_channel_account(&account)?;
            Ok(json!({ "account": account }))
        })?;
        self.emit("chat", None);
        self.emit("application", None);
        self.channels.poll_notify.notify_one();
        Ok(result)
    }

    pub(super) fn channel_account_update_rpc(&self, p: Value) -> Result<Value> {
        let account_id = p
            .get("account_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("account_id is required")?
            .to_owned();
        let new_token = opt_trimmed_str(&p, &["token", "bot_token"]).map(str::to_owned);
        let new_app_token = opt_trimmed_str(&p, &["app_token"]).map(str::to_owned);
        let new_app_secret = opt_trimmed_str(&p, &["app_secret"]).map(str::to_owned);
        let now_ms = self.now_ms();

        if new_token.is_some() || new_app_token.is_some() || new_app_secret.is_some() {
            let fs_sync = self.platform.fs_durability == canban_context::FsDurability::Full;
            let vault_id_gen = self.vault_id_gen();
            let _ = vault::load_or_create_master_key_with_sync_and_id_gen(
                &self.home,
                fs_sync,
                vault_id_gen,
            )?;
        }

        let result = self.mutate("channel.account.update", &p, |db| {
            let mut account = db
                .get_channel_account(&account_id)?
                .with_context(|| format!("Channel account not found: {account_id}"))?;
            if let Some(name) = p.get("name").and_then(Value::as_str).map(str::trim) {
                ensure!(!name.is_empty(), "Channel account name cannot be empty");
                account.name = name.to_owned();
            }
            if let Some(default_bot_id) = p
                .get("default_bot_id")
                .and_then(Value::as_str)
                .map(crate::bots::canonical_bot_id)
                .filter(|s| !s.is_empty())
            {
                ensure!(
                    db.get_bot(default_bot_id)?.is_some(),
                    "Default bot not found: {default_bot_id}"
                );
                account.default_bot_id = default_bot_id.to_owned();
            }
            if let Some(policy_val) = p.get("policy").filter(|v| !v.is_null()) {
                account.policy = serde_json::from_value(policy_val.clone())?;
            }
            merge_owner_ids(&mut account.policy, &p)?;
            if let Some(enabled) = p.get("enabled").and_then(Value::as_bool) {
                account.enabled = enabled;
            }
            if let Some(app_id_val) = p.get("app_id") {
                if app_id_val.is_null() {
                    account.app_id = None;
                } else if let Some(s) = app_id_val.as_str() {
                    let trimmed = s.trim();
                    account.app_id = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                    account.last_error = None;
                }
            }
            if let Some(ref token) = new_token {
                let hint = self.save_channel_secret_in_tx(
                    db.conn,
                    &account_id,
                    VAULT_BOT_TOKEN_KEY,
                    token,
                    now_ms,
                )?;
                account.token_hint = Some(hint);
                account.last_error = None;
            }
            if let Some(ref app_token) = new_app_token {
                let hint = self.save_channel_secret_in_tx(
                    db.conn,
                    &account_id,
                    VAULT_APP_TOKEN_KEY,
                    app_token,
                    now_ms,
                )?;
                account.app_token_hint = Some(hint);
                account.last_error = None;
            }
            if let Some(ref app_secret) = new_app_secret {
                let hint = self.save_channel_secret_in_tx(
                    db.conn,
                    &account_id,
                    VAULT_APP_SECRET_KEY,
                    app_secret,
                    now_ms,
                )?;
                account.app_secret_hint = Some(hint);
                account.last_error = None;
            }
            account.updated_at = now_ms;
            db.save_channel_account(&account)?;
            Ok(json!({ "account": account }))
        })?;
        self.invalidate_cached_channel_transport(&account_id);
        self.emit("chat", None);
        self.emit("application", None);
        self.channels.poll_notify.notify_one();
        Ok(result)
    }

    pub(super) fn channel_account_delete_rpc(&self, p: Value) -> Result<Value> {
        let account_id = p
            .get("account_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("account_id is required")?
            .to_owned();
        let result = self.mutate("channel.account.delete", &p, |db| {
            self.delete_channel_secrets_in_tx(db.conn, &account_id)?;
            let deleted = db.delete_channel_account(&account_id)?;
            Ok(json!({
                "deleted": deleted,
                "account_id": account_id,
            }))
        })?;
        self.invalidate_cached_channel_transport(&account_id);
        self.emit("chat", None);
        self.emit("application", None);
        Ok(result)
    }

    pub(super) fn channel_account_test_rpc(&self, p: Value) -> Result<Value> {
        let account_id = p
            .get("account_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("account_id is required")?
            .to_owned();
        let (account, secrets) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let account = db
                .get_channel_account(&account_id)?
                .with_context(|| format!("Channel account not found: {account_id}"))?;
            let secrets = self.load_channel_secrets(db.conn, &account_id)?;
            (account, secrets)
        };
        let creds = secrets.as_credentials(account.app_id.as_deref());
        validate_platform_credentials(account.platform, creds).with_context(|| {
            format!("Channel credentials missing in Vault for account {account_id}")
        })?;

        let probe: Result<ChannelBotIdentity> = self
            .channels
            .transport_factory
            .build(
                &account.id,
                account.platform,
                creds,
                account.bot_user_id.as_deref(),
                account.bot_username.as_deref(),
            )
            .and_then(|t| t.get_me());

        let now_ms = self.now_ms();
        let (ok, identity_val, updated) = self.store.lock().unwrap().write_topic("chat", |db| {
            let mut acc = db
                .get_channel_account(&account_id)?
                .with_context(|| format!("Channel account not found: {account_id}"))?;
            let (ok, identity_val) = match &probe {
                Ok(id) => {
                    acc.bot_user_id = Some(id.user_id.clone());
                    acc.bot_username = id.username.clone();
                    acc.status = ChannelAccountStatus::Connected;
                    acc.last_error = None;
                    (true, serde_json::to_value(id)?)
                }
                Err(err) => {
                    let (st, msg) = classify_transport_error(err);
                    acc.status = st;
                    acc.last_error = Some(scrub_channel_secrets(&msg, creds));
                    (false, Value::Null)
                }
            };
            acc.updated_at = now_ms;
            db.save_channel_account(&acc)?;
            Ok((ok, identity_val, acc))
        })?;
        self.emit("chat", None);
        Ok(json!({
            "ok": ok,
            "account": updated,
            "identity": identity_val,
        }))
    }

    // --- Channel Binding RPCs ---

    pub(super) fn channel_binding_list_rpc(&self, p: Value) -> Result<Value> {
        let account_id = p
            .get("account_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let bot_id = p
            .get("bot_id")
            .and_then(Value::as_str)
            .map(crate::bots::canonical_bot_id)
            .filter(|s| !s.is_empty());
        let store = self.store.lock().unwrap();
        let bindings = store.db().list_channel_bindings(account_id, bot_id)?;
        Ok(json!({ "bindings": bindings }))
    }

    pub(super) fn channel_binding_upsert_rpc(&self, p: Value) -> Result<Value> {
        let account_id = p
            .get("account_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("account_id is required")?
            .to_owned();
        let bot_id = crate::bots::canonical_bot_id(
            p.get("bot_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("bot_id is required")?,
        )
        .to_owned();
        let kind = p
            .get("kind")
            .and_then(Value::as_str)
            .map(ChannelBindingKind::from_str_lossy)
            .unwrap_or(ChannelBindingKind::Account);
        let chat_id = p
            .get("chat_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let topic_id = p
            .get("topic_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let chat_title = p
            .get("chat_title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let policy_override: Option<ChannelPolicyConfig> = match p.get("policy_override") {
            Some(v) if !v.is_null() => Some(serde_json::from_value(v.clone())?),
            _ => None,
        };
        let enabled = p.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let id = p
            .get("id")
            .or_else(|| p.get("binding_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("bind-{}", self.next_id()));
        let now_ms = self.now_ms();

        let result = self.mutate("channel.binding.upsert", &p, |db| {
            ensure!(
                db.get_channel_account(&account_id)?.is_some(),
                "Channel account not found: {account_id}"
            );
            ensure!(db.get_bot(&bot_id)?.is_some(), "Bot not found: {bot_id}");
            let created_at = db
                .get_channel_binding(&id)?
                .map(|b| b.created_at)
                .unwrap_or(now_ms);
            let binding = ChannelBinding {
                id: id.clone(),
                account_id: account_id.clone(),
                bot_id: bot_id.clone(),
                kind,
                chat_id: chat_id.clone(),
                topic_id: topic_id.clone(),
                chat_title: chat_title.clone(),
                policy_override: policy_override.clone(),
                enabled,
                created_at,
                updated_at: now_ms,
            };
            let saved = db.upsert_channel_binding(&binding)?;
            Ok(json!({ "binding": saved }))
        })?;
        self.emit("chat", None);
        self.emit("application", None);
        Ok(result)
    }

    pub(super) fn channel_binding_delete_rpc(&self, p: Value) -> Result<Value> {
        let binding_id = p
            .get("binding_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("binding_id is required")?
            .to_owned();
        let result = self.mutate("channel.binding.delete", &p, |db| {
            let deleted = db.delete_channel_binding(&binding_id)?;
            Ok(json!({
                "deleted": deleted,
                "binding_id": binding_id,
            }))
        })?;
        self.emit("chat", None);
        self.emit("application", None);
        Ok(result)
    }

    // --- Channel Pairing RPCs ---

    pub(super) fn channel_pairing_list_rpc(&self, p: Value) -> Result<Value> {
        let account_id = p
            .get("account_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let status = p
            .get("status")
            .and_then(Value::as_str)
            .map(PairingStatus::from_str_lossy);
        let limit = p.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
        let now_ms = self.now_ms();
        let pairings = self.store.lock().unwrap().write_topic("chat", |db| {
            let _ = db.expire_stale_pairings(now_ms)?;
            db.list_channel_pairings(account_id.as_deref(), status, limit)
        })?;
        Ok(json!({ "pairings": pairings }))
    }

    pub(super) fn channel_pairing_approve_rpc(&self, p: Value) -> Result<Value> {
        let pairing_id = p
            .get("pairing_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let code = p
            .get("code")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let account_id = p
            .get("account_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let as_owner = p.get("as_owner").and_then(Value::as_bool).unwrap_or(false);
        self.resolve_channel_pairing(pairing_id, code, account_id, true, as_owner, true)
    }

    pub(super) fn channel_pairing_reject_rpc(&self, p: Value) -> Result<Value> {
        let pairing_id = p
            .get("pairing_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let code = p
            .get("code")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let account_id = p
            .get("account_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        self.resolve_channel_pairing(pairing_id, code, account_id, false, false, true)
    }

    pub(crate) fn resolve_channel_pairing_from_action(
        &self,
        pairing_id: &str,
        approved: bool,
        as_owner: bool,
    ) -> Result<Value> {
        self.resolve_channel_pairing(Some(pairing_id), None, None, approved, as_owner, false)
    }

    fn resolve_channel_pairing(
        &self,
        pairing_id: Option<&str>,
        code: Option<&str>,
        account_id: Option<&str>,
        approved: bool,
        as_owner: bool,
        sync_pending_action: bool,
    ) -> Result<Value> {
        ensure!(
            pairing_id.is_some() || code.is_some(),
            "pairing_id or code is required"
        );
        let now_ms = self.now_ms();
        let (pairing, account, notify_secrets) =
            self.store.lock().unwrap().write_topic("chat", |db| {
                let _ = db.expire_stale_pairings(now_ms)?;
                let mut pairing = if let Some(pid) = pairing_id {
                    db.get_channel_pairing(pid)?
                        .with_context(|| format!("Pairing request not found: {pid}"))?
                } else {
                    let c = code.expect("checked above");
                    db.find_pending_pairing_by_code(account_id, c)?
                        .with_context(|| format!("Pending pairing not found for code: {c}"))?
                };
                ensure!(
                    pairing.status == PairingStatus::Pending,
                    "Pairing request '{}' is already {:?}",
                    pairing.id,
                    pairing.status
                );
                ensure!(
                    pairing.expires_at > now_ms,
                    "Pairing request '{}' has expired",
                    pairing.id
                );

                pairing.status = if approved {
                    PairingStatus::Approved
                } else {
                    PairingStatus::Rejected
                };
                pairing.resolved_at = Some(now_ms);
                db.save_channel_pairing(&pairing)?;

                let mut account =
                    db.get_channel_account(&pairing.account_id)?
                        .with_context(|| {
                            format!("Channel account not found: {}", pairing.account_id)
                        })?;
                if approved {
                    if as_owner {
                        push_unique(&mut account.policy.owner_user_ids, &pairing.peer_user_id);
                    } else {
                        push_unique(
                            &mut account.policy.allowlisted_user_ids,
                            &pairing.peer_user_id,
                        );
                    }
                    account.updated_at = now_ms;
                    db.save_channel_account(&account)?;
                }

                if sync_pending_action {
                    let open_actions =
                        db.list_pending_actions(Some(PendingActionStatus::Open), 200)?;
                    for act in open_actions {
                        if act.kind == "channel_pairing"
                            && act.payload.get("pairing_id").and_then(Value::as_str)
                                == Some(pairing.id.as_str())
                        {
                            let decision = if approved { "approve" } else { "reject" };
                            let _ = db.resolve_pending_action(
                                &act.id,
                                now_ms,
                                &format!("pairing:{}:{}", pairing.id, decision),
                                "user",
                                &json!({
                                    "approved": approved,
                                    "decision": decision,
                                    "as_owner": as_owner,
                                }),
                            );
                        }
                    }
                }

                let secrets = if approved {
                    Some(self.load_channel_secrets(db.conn, &account.id)?)
                } else {
                    None
                };
                Ok((pairing, account, secrets))
            })?;

        if approved
            && let Some(secrets) = notify_secrets
            && {
                let creds = secrets.as_credentials(account.app_id.as_deref());
                validate_platform_credentials(account.platform, creds).is_ok()
            }
            && let Ok(transport) = self.get_or_build_channel_transport(
                &account,
                secrets.as_credentials(account.app_id.as_deref()),
            )
        {
            let _ = transport.send_message(&OutboundSend {
                chat_id: pairing.peer_chat_id.clone(),
                topic_id: None,
                reply_to_message_id: None,
                text: "Pairing approved. You can message this bot now.".to_owned(),
                parse_mode: None,
            });
        }

        self.emit("chat", None);
        self.emit("application", None);
        Ok(json!({
            "pairing": pairing,
            "account": account,
        }))
    }

    fn invalidate_cached_channel_transport(&self, account_id: &str) {
        self.channels
            .runtime
            .lock()
            .unwrap()
            .cached_transports
            .remove(account_id);
    }

    fn get_or_build_channel_transport(
        &self,
        account: &ChannelAccountSummary,
        creds: ChannelTransportCredentials<'_>,
    ) -> Result<Arc<dyn ChannelTransport>> {
        let fingerprint = account_transport_fingerprint(account);
        {
            let rt = self.channels.runtime.lock().unwrap();
            if let Some(entry) = rt.cached_transports.get(&account.id)
                && entry.platform == account.platform
                && entry.fingerprint == fingerprint
            {
                return Ok(Arc::clone(&entry.transport));
            }
        }
        let transport = self.channels.transport_factory.build(
            &account.id,
            account.platform,
            creds,
            account.bot_user_id.as_deref(),
            account.bot_username.as_deref(),
        )?;
        self.channels
            .runtime
            .lock()
            .unwrap()
            .cached_transports
            .insert(
                account.id.clone(),
                CachedChannelTransport {
                    platform: account.platform,
                    fingerprint,
                    transport: Arc::clone(&transport),
                },
            );
        Ok(transport)
    }

    // --- Inbound Polling & Routing ---

    /// Executes one deterministic poll pass across all enabled channel accounts (timeout = 0).
    /// Used directly by DST scenarios and chaos ops.
    pub fn poll_channels_once(&self) -> Result<usize> {
        self.poll_channels_with_timeout(0)
    }

    pub(crate) fn poll_channels_with_timeout(&self, timeout_secs: u64) -> Result<usize> {
        let _ = self.notify_interrupted_channel_replies();
        let accounts: Vec<ChannelAccountSummary> = {
            let store = self.store.lock().unwrap();
            store
                .db()
                .list_channel_accounts()?
                .into_iter()
                .filter(|a| a.enabled)
                .collect()
        };
        let mut total_processed = 0usize;
        let mut first_err: Option<anyhow::Error> = None;
        for account in accounts {
            match self.poll_single_channel_account(&account, timeout_secs) {
                Ok(n) => total_processed += n,
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(total_processed)
    }

    fn poll_single_channel_account(
        &self,
        account: &ChannelAccountSummary,
        timeout_secs: u64,
    ) -> Result<usize> {
        let (secrets, last_offset) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let secs = self.load_channel_secrets(db.conn, &account.id)?;
            let off = db.get_channel_offset(&account.id)?;
            (secs, off)
        };
        let creds = secrets.as_credentials(account.app_id.as_deref());
        if let Err(err) = validate_platform_credentials(account.platform, creds) {
            let now_ms = self.now_ms();
            let err_msg = scrub_channel_secrets(
                &format!("Channel credentials missing in Vault: {err}"),
                creds,
            );
            let _ = self.store.lock().unwrap().write_topic("chat", |db| {
                if let Some(mut acc) = db.get_channel_account(&account.id)? {
                    acc.status = ChannelAccountStatus::AuthError;
                    acc.last_error = Some(err_msg.clone());
                    acc.updated_at = now_ms;
                    db.save_channel_account(&acc)?;
                }
                Ok(())
            });
            return Ok(0);
        }

        let transport = self.get_or_build_channel_transport(account, creds)?;

        let poll_offset = last_offset.map(|id| id.saturating_add(1));
        let mut events = match transport.poll_updates(poll_offset, timeout_secs) {
            Ok(evs) => evs,
            Err(err) => {
                let (st, msg) = classify_transport_error(&err);
                let msg = scrub_channel_secrets(&msg, creds);
                if st == ChannelAccountStatus::AuthError {
                    self.invalidate_cached_channel_transport(&account.id);
                }
                let now_ms = self.now_ms();
                let _ = self.store.lock().unwrap().write_topic("chat", |db| {
                    if let Some(mut acc) = db.get_channel_account(&account.id)? {
                        acc.status = st;
                        acc.last_error = Some(msg.clone());
                        acc.updated_at = now_ms;
                        db.save_channel_account(&acc)?;
                    }
                    Ok(())
                });
                return Err(err);
            }
        };

        if account.status != ChannelAccountStatus::Connected || account.last_error.is_some() {
            let now_ms = self.now_ms();
            let _ = self.store.lock().unwrap().write_topic("chat", |db| {
                if let Some(mut acc) = db.get_channel_account(&account.id)? {
                    acc.status = ChannelAccountStatus::Connected;
                    acc.last_error = None;
                    acc.updated_at = now_ms;
                    db.save_channel_account(&acc)?;
                }
                Ok(())
            });
        }

        if events.is_empty() {
            return Ok(0);
        }

        events.sort_by_key(|ev| ev.update_id);

        // Dual-write failpoint: crash/error right after polling before committing offsets or messages.
        self.check_failpoint(canban_types::FP_CHANNEL_AFTER_POLL_BEFORE_OFFSET_COMMIT)?;

        let mut processed = 0usize;
        for event in events {
            self.process_inbound_channel_event(&account.id, &transport, &event)?;
            processed += 1;
        }
        Ok(processed)
    }

    fn process_inbound_channel_event(
        &self,
        account_id: &str,
        transport: &Arc<dyn ChannelTransport>,
        event: &InboundEvent,
    ) -> Result<()> {
        let now_ms = self.now_ms();
        enum PostTxAction {
            None,
            SendPairingCode {
                account_id: String,
                peer_user_id: String,
                peer_chat_id: String,
                code: String,
            },
            DispatchTurn {
                bot_id: String,
                thread_id: String,
                source_trust: SourceTrust,
                saved_msg: Box<ChatMessage>,
                prompt_text: String,
                outbound_target: OutboundReplyTarget,
            },
        }

        let post_tx = self.store.lock().unwrap().write_topic("chat", |db| {
            let Some(account) = db.get_channel_account(account_id)? else {
                return Ok(PostTxAction::None);
            };
            let bindings = db.list_channel_bindings(Some(account_id), None)?;
            match evaluate_inbound(&account, &bindings, event) {
                RouteOutcome::Drop { .. } => {
                    db.set_channel_offset(account_id, event.update_id, now_ms)?;
                    Ok(PostTxAction::None)
                }
                RouteOutcome::BufferAmbient {
                    chat_id,
                    topic_id,
                    sender_label,
                    text,
                    limit,
                    ..
                } => {
                    db.set_channel_offset(account_id, event.update_id, now_ms)?;
                    let ts = if event.received_at_ms > 0 {
                        event.received_at_ms
                    } else {
                        now_ms
                    };
                    db.append_channel_ambient_message(
                        &canban_storage::ChannelAmbientMessage {
                            id: 0,
                            account_id: account_id.to_owned(),
                            chat_id,
                            topic_id,
                            update_id: event.update_id,
                            sender_label,
                            text,
                            received_at: ts,
                        },
                        limit,
                    )?;
                    Ok(PostTxAction::None)
                }
                RouteOutcome::RequirePairing {
                    account_id: req_acc,
                    peer_user_id,
                    peer_chat_id,
                } => {
                    db.set_channel_offset(account_id, event.update_id, now_ms)?;
                    let _ = db.expire_stale_pairings(now_ms)?;
                    let pairing = if let Some(existing) =
                        db.find_pending_pairing_by_peer(&req_acc, &peer_user_id)?
                    {
                        existing
                    } else {
                        let pairing_id = format!("pair-{}", self.next_id());
                        let mut code = String::new();
                        for attempt in 0..32u64 {
                            let candidate = generate_pairing_code(deterministic_seed_from_id(
                                &pairing_id,
                                attempt,
                            ));
                            if db
                                .find_pending_pairing_by_code(Some(&req_acc), &candidate)?
                                .is_none()
                            {
                                code = candidate;
                                break;
                            }
                        }
                        if code.is_empty() {
                            code = generate_pairing_code(now_ms);
                        }
                        let created = PairingRequest {
                            id: pairing_id.clone(),
                            account_id: req_acc.clone(),
                            platform: account.platform,
                            peer_user_id: peer_user_id.clone(),
                            peer_chat_id: peer_chat_id.clone(),
                            peer_username: event.sender_username.clone(),
                            peer_display_name: Some(event.sender_display_name.clone()),
                            code: code.clone(),
                            status: PairingStatus::Pending,
                            expires_at: now_ms.saturating_add(PAIRING_CODE_TTL_MS),
                            created_at: now_ms,
                            resolved_at: None,
                        };
                        db.save_channel_pairing(&created)?;

                        let target_bot_id = account.default_bot_id.clone();
                        let target_thread_id = bot_thread_id(&target_bot_id);
                        let peer_label = event
                            .sender_username
                            .as_deref()
                            .map(|u| format!("@{u}"))
                            .unwrap_or_else(|| event.sender_display_name.clone());
                        let formatted_code = if code.len() == 6 {
                            format!("{}-{}", &code[..4], &code[4..])
                        } else {
                            code.clone()
                        };
                        let peer_display = if peer_label.trim().is_empty() {
                            peer_user_id.as_str()
                        } else {
                            peer_label.trim()
                        };
                        let action = PendingAction {
                            id: format!("act-{}", self.next_id()),
                            host_id: "local".to_owned(),
                            kind: "channel_pairing".to_owned(),
                            status: PendingActionStatus::Open,
                            thread_id: target_thread_id,
                            message_id: None,
                            bot_id: Some(target_bot_id),
                            scope_id: None,
                            resource_ref: Some(ResourceRef::new(
                                "channel_pairing",
                                &created.id,
                                None,
                            )),
                            acp_session_id: None,
                            source_trust: SourceTrust::UntrustedExternal,
                            title: format!("{peer_display} · {formatted_code}"),
                            payload: json!({
                                "pairing_id": created.id,
                                "account_id": req_acc,
                                "platform": account.platform.as_str(),
                                "code": created.code,
                                "peer_user_id": peer_user_id,
                                "peer_chat_id": peer_chat_id,
                                "peer_username": event.sender_username,
                                "peer_display_name": event.sender_display_name,
                            }),
                            expires_at: Some(created.expires_at),
                            created_at: now_ms,
                            resolved_at: None,
                            resolved_by: None,
                            resolution_request_key: None,
                            resolution: None,
                            host_offline: false,
                        };
                        db.save_pending_action(&action)?;
                        created
                    };
                    Ok(PostTxAction::SendPairingCode {
                        account_id: req_acc,
                        peer_user_id,
                        peer_chat_id,
                        code: pairing.code,
                    })
                }
                RouteOutcome::Dispatch {
                    bot_id,
                    thread_id,
                    source_trust,
                    is_group,
                    policy,
                } => {
                    db.set_channel_offset(account_id, event.update_id, now_ms)?;
                    let is_bot_main_thread = thread_id == bot_thread_id(&bot_id);
                    if db.get_chat_thread(&thread_id)?.is_none() {
                        let thread = if is_bot_main_thread {
                            let title = db
                                .get_bot(&bot_id)?
                                .map(|b| b.name)
                                .unwrap_or_else(|| bot_id.clone());
                            ChatThread {
                                id: thread_id.clone(),
                                owner: ThreadOwner::Bot {
                                    bot_id: bot_id.clone(),
                                },
                                scope_id: None,
                                bot_id: Some(bot_id.clone()),
                                title,
                                acp_agent: None,
                                acp_model: None,
                                reasoning_effort: None,
                                orchestrator: None,
                                pinned: bot_id == MAIN_BOT_ID,
                                last_message_at: now_ms,
                                last_sequence: 0,
                                archived: false,
                                external_channel: None,
                                selected_worktree_path: None,
                                created_at: now_ms,
                            }
                        } else {
                            let title = event
                                .chat_title
                                .clone()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or_else(|| event.sender_display_name.clone());
                            ChatThread {
                                id: thread_id.clone(),
                                owner: ThreadOwner::Resource(ResourceRef::new(
                                    "channel", &thread_id, None,
                                )),
                                scope_id: None,
                                bot_id: Some(bot_id.clone()),
                                title,
                                acp_agent: None,
                                acp_model: None,
                                reasoning_effort: None,
                                orchestrator: None,
                                pinned: false,
                                last_message_at: now_ms,
                                last_sequence: 0,
                                archived: false,
                                external_channel: Some(ExternalChannelMeta {
                                    platform: account.platform.as_str().to_owned(),
                                    account_handle: account.bot_username.clone(),
                                    chat_title: event.chat_title.clone(),
                                    trigger_mode: policy.group_trigger.as_str().to_owned(),
                                    bound_bot_id: bot_id.clone(),
                                }),
                                selected_worktree_path: None,
                                created_at: now_ms,
                            }
                        };
                        db.save_chat_thread(&thread)?;
                    }

                    let ambient = if is_group {
                        db.drain_channel_ambient_messages(
                            account_id,
                            &event.chat_id,
                            event.topic_id.as_deref(),
                        )?
                    } else {
                        Vec::new()
                    };

                    let sender_kind = if source_trust == SourceTrust::TrustedOwner {
                        ChatSenderKind::User
                    } else {
                        ChatSenderKind::External
                    };
                    let msg = ChatMessage {
                        id: format!("msg-{}", self.next_id()),
                        thread_id: thread_id.clone(),
                        sequence: 0,
                        client_request_key: Some(format!("tg:{account_id}:{}", event.update_id)),
                        sender_kind,
                        sender_id: event.sender_user_id.clone(),
                        profile_id: None,
                        external_sender: Some(ExternalSenderMeta {
                            display_name: event.sender_display_name.clone(),
                            handle: event.sender_username.clone(),
                            platform: account.platform.as_str().to_owned(),
                        }),
                        parts: vec![ChatContentPart::Text {
                            text: event.text.clone(),
                        }],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms,
                        updated_at: now_ms,
                    };
                    let (saved_msg, created) = db.append_chat_message(&msg)?;
                    if !created {
                        return Ok(PostTxAction::None);
                    }

                    let prompt_text = format_ambient_preamble(&ambient, &event.text);
                    Ok(PostTxAction::DispatchTurn {
                        bot_id,
                        thread_id,
                        source_trust,
                        saved_msg: Box::new(saved_msg),
                        prompt_text,
                        outbound_target: OutboundReplyTarget {
                            account_id: account_id.to_owned(),
                            chat_id: event.chat_id.clone(),
                            topic_id: event.topic_id.clone(),
                            reply_to_message_id: Some(event.message_id.clone()),
                        },
                    })
                }
            }
        })?;

        match post_tx {
            PostTxAction::None => {}
            PostTxAction::SendPairingCode {
                account_id,
                peer_user_id,
                peer_chat_id,
                code,
            } => {
                self.emit("chat", None);
                let should_send = {
                    let mut rt = self.channels.runtime.lock().unwrap();
                    let key = (account_id, peer_user_id);
                    let last = rt.pairing_reply_sent_at.get(&key).copied();
                    if last
                        .is_none_or(|prev| now_ms.saturating_sub(prev) >= PAIRING_REPLY_COOLDOWN_MS)
                    {
                        rt.pairing_reply_sent_at.insert(key, now_ms);
                        true
                    } else {
                        false
                    }
                };
                if should_send {
                    let formatted_code = if code.len() == 6 {
                        format!("{}-{}", &code[..4], &code[4..])
                    } else {
                        code
                    };
                    let _ = transport.send_message(&OutboundSend {
                        chat_id: peer_chat_id,
                        topic_id: None,
                        reply_to_message_id: Some(event.message_id.clone()),
                        text: format!(
                            "Pairing required. Approve this code in Canban (Needs You) or run:\ncanban pairing approve {formatted_code}"
                        ),
                        parse_mode: None,
                    });
                }
            }
            PostTxAction::DispatchTurn {
                bot_id,
                thread_id,
                source_trust,
                saved_msg,
                prompt_text,
                outbound_target,
            } => {
                self.emit_chat_delta(&thread_id, &saved_msg);

                // Dual-write failpoint: offset & message committed, before triggering ACP turn.
                self.check_failpoint(canban_types::FP_CHANNEL_OFFSET_AFTER_MSG_BEFORE_DISPATCH)?;

                if let Some(server_arc) = self.self_weak.get().and_then(std::sync::Weak::upgrade) {
                    let _ = server_arc.spawn_session_turn_with_outbound_target(
                        SessionTurnRequest {
                            thread_id: thread_id.clone(),
                            prompt_text,
                            prompt_blocks: Vec::new(),
                            bot_id: Some(bot_id),
                            profile_id: None,
                            cwd: None,
                            source_trust,
                            force_new_context: false,
                            extra_system_prompt: None,
                            workflow_run_id: None,
                            workflow_step_key: None,
                            workflow_visit: None,
                            card_id: None,
                            merge_batch_id: None,
                            trigger_message_id: Some(saved_msg.id.clone()),
                            client_request_key: saved_msg.client_request_key.clone(),
                        },
                        Some(outbound_target),
                    )?;
                }
            }
        }
        Ok(())
    }

    // --- Outbound Reply Delivery & Durable Ack Tracking ---

    pub(crate) fn persist_pending_channel_reply_target(
        &self,
        msg_id: &str,
        target: &OutboundReplyTarget,
    ) {
        let Ok(payload) = serde_json::to_string(target) else {
            return;
        };
        let key = format!("{CHANNEL_PENDING_REPLY_PREFIX}{msg_id}");
        if let Ok(mut store) = self.store.lock() {
            let _ = store.write_silent(|db| {
                db.conn.execute(
                    "INSERT OR REPLACE INTO operations(id, fingerprint, result) VALUES(?1, ?2, ?3)",
                    params![key, CHANNEL_PENDING_REPLY_FP, payload],
                )?;
                Ok(())
            });
        }
    }

    pub(crate) fn clear_pending_channel_reply_target(&self, msg_id: &str) {
        if let Ok(mut rt) = self.channels.runtime.lock() {
            rt.pending_reply_targets.remove(msg_id);
        }
        let key = format!("{CHANNEL_PENDING_REPLY_PREFIX}{msg_id}");
        if let Ok(mut store) = self.store.lock() {
            let _ = store.write_silent(|db| {
                db.conn
                    .execute("DELETE FROM operations WHERE id = ?1", [key])?;
                Ok(())
            });
        }
    }

    /// Migrates any pending external channel reply target from `old_msg` to `new_msg_id`
    /// when a native-steered turn rotates its streaming assistant message. If `old_msg`
    /// finalized as `Completed`, delivers its pre-steer reply so every completed Bot message
    /// on a channel thread is durably delivered and acked; otherwise clears `old_msg`'s target.
    pub(crate) fn migrate_channel_reply_target_on_rotate(
        &self,
        thread_id: &str,
        old_msg: &ChatMessage,
        new_msg_id: &str,
    ) {
        let target = {
            let rt = self.channels.runtime.lock().unwrap();
            rt.pending_reply_targets.get(&old_msg.id).cloned()
        }
        .or_else(|| self.load_persisted_pending_channel_reply_target(&old_msg.id));

        if let Some(target) = target {
            self.persist_pending_channel_reply_target(new_msg_id, &target);
            self.channels
                .runtime
                .lock()
                .unwrap()
                .pending_reply_targets
                .insert(new_msg_id.to_owned(), target);
            if old_msg.status == ChatMessageStatus::Completed {
                self.deliver_channel_outbound_reply(thread_id, old_msg);
            } else {
                self.clear_pending_channel_reply_target(&old_msg.id);
            }
        } else if old_msg.status == ChatMessageStatus::Completed
            && parse_channel_thread_id(thread_id).is_some()
        {
            self.deliver_channel_outbound_reply(thread_id, old_msg);
        }
    }

    fn load_persisted_pending_channel_reply_target(
        &self,
        msg_id: &str,
    ) -> Option<OutboundReplyTarget> {
        let key = format!("{CHANNEL_PENDING_REPLY_PREFIX}{msg_id}");
        let raw: Option<String> = {
            let store = self.store.lock().unwrap();
            store
                .db()
                .conn
                .query_row("SELECT result FROM operations WHERE id = ?1", [&key], |r| {
                    r.get(0)
                })
                .ok()
        };
        raw.and_then(|s| serde_json::from_str::<OutboundReplyTarget>(&s).ok())
    }

    fn is_channel_delivery_acked(&self, msg_id: &str) -> bool {
        {
            let rt = self.channels.runtime.lock().unwrap();
            if rt.acked_deliveries.contains(msg_id) {
                return true;
            }
        }
        let key = format!("{CHANNEL_OUTBOUND_ACK_PREFIX}{msg_id}");
        let persisted = {
            let store = self.store.lock().unwrap();
            store
                .db()
                .conn
                .query_row("SELECT 1 FROM operations WHERE id = ?1", [&key], |_| Ok(()))
                .is_ok()
        };
        if persisted {
            self.channels
                .runtime
                .lock()
                .unwrap()
                .record_acked_delivery(msg_id.to_owned());
        }
        persisted
    }

    fn record_channel_delivery_acked(
        &self,
        msg_id: &str,
        thread_id: &str,
        target: &OutboundReplyTarget,
    ) {
        let ack_key = format!("{CHANNEL_OUTBOUND_ACK_PREFIX}{msg_id}");
        let pending_key = format!("{CHANNEL_PENDING_REPLY_PREFIX}{msg_id}");
        let ack_val = json!({
            "message_id": msg_id,
            "thread_id": thread_id,
            "account_id": target.account_id,
            "chat_id": target.chat_id,
            "acked_at": self.now_ms(),
        })
        .to_string();
        if let Ok(mut store) = self.store.lock() {
            let _ = store.write_silent(|db| {
                db.conn.execute(
                    "INSERT OR IGNORE INTO operations(id, fingerprint, result) VALUES(?1, ?2, ?3)",
                    params![ack_key, CHANNEL_OUTBOUND_ACK_FP, ack_val],
                )?;
                db.conn
                    .execute("DELETE FROM operations WHERE id = ?1", [&pending_key])?;
                db.conn.execute(
                    "DELETE FROM operations \
                     WHERE fingerprint = ?1 \
                       AND id NOT IN (\
                           SELECT id FROM operations \
                           WHERE fingerprint = ?1 \
                           ORDER BY COALESCE(CAST(json_extract(result, '$.acked_at') AS INTEGER), 0) DESC, id DESC \
                           LIMIT ?2\
                       )",
                    params![CHANNEL_OUTBOUND_ACK_FP, MAX_ACKED_DELIVERIES as i64],
                )?;
                Ok(())
            });
        }
        self.channels
            .runtime
            .lock()
            .unwrap()
            .record_acked_delivery(msg_id.to_owned());
    }

    /// Surfaces a one-time interruption notice on the external channel for any inbound-triggered
    /// ACP turn that was interrupted across a server restart while its reply target was pending.
    pub(crate) fn notify_interrupted_channel_replies(&self) -> Result<usize> {
        let pending_rows: Vec<(String, String)> = {
            let store = self.store.lock().unwrap();
            let mut stmt = store.db().conn.prepare(
                "SELECT id, result FROM operations WHERE fingerprint = ?1 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map([CHANNEL_PENDING_REPLY_FP], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut notified = 0usize;
        for (op_key, payload) in pending_rows {
            let Some(msg_id) = op_key.strip_prefix(CHANNEL_PENDING_REPLY_PREFIX) else {
                continue;
            };
            if self.is_channel_delivery_acked(msg_id) {
                self.clear_pending_channel_reply_target(msg_id);
                continue;
            }
            let msg_opt = {
                let store = self.store.lock().unwrap();
                store.db().get_chat_message(msg_id)?
            };
            let Some(msg) = msg_opt else {
                self.clear_pending_channel_reply_target(msg_id);
                continue;
            };
            if msg.status == ChatMessageStatus::Streaming {
                // Still actively streaming in this process; do not disturb.
                continue;
            }
            if msg.status != ChatMessageStatus::Interrupted {
                self.clear_pending_channel_reply_target(msg_id);
                continue;
            }
            let superseded_by_newer_msg = {
                let store = self.store.lock().unwrap();
                store
                    .db()
                    .get_chat_thread(&msg.thread_id)?
                    .is_none_or(|t| msg.sequence < t.last_sequence)
            };
            if superseded_by_newer_msg {
                self.clear_pending_channel_reply_target(msg_id);
                continue;
            }
            let Ok(target) = serde_json::from_str::<OutboundReplyTarget>(&payload) else {
                self.clear_pending_channel_reply_target(msg_id);
                continue;
            };
            let account_and_secrets = {
                let store = self.store.lock().unwrap();
                let db = store.db();
                match db.get_channel_account(&target.account_id)? {
                    Some(acc) if acc.enabled => {
                        let secs = self.load_channel_secrets(db.conn, &acc.id)?;
                        Some((acc, secs))
                    }
                    _ => None,
                }
            };
            let Some((account, secrets)) = account_and_secrets else {
                self.clear_pending_channel_reply_target(msg_id);
                continue;
            };
            let creds = secrets.as_credentials(account.app_id.as_deref());
            if validate_platform_credentials(account.platform, creds).is_err() {
                self.clear_pending_channel_reply_target(msg_id);
                continue;
            }
            let Ok(transport) = self.get_or_build_channel_transport(&account, creds) else {
                continue;
            };
            let send_res = transport.send_message(&OutboundSend {
                chat_id: target.chat_id.clone(),
                topic_id: target.topic_id.clone(),
                reply_to_message_id: target.reply_to_message_id.clone(),
                text: "Request interrupted by a server restart. Resend to continue.".to_owned(),
                parse_mode: None,
            });
            if send_res.is_ok() {
                self.record_channel_delivery_acked(msg_id, &msg.thread_id, &target);
                notified += 1;
            }
        }
        Ok(notified)
    }

    /// Delivers a completed assistant or owner message to its bound external channel target
    /// (formatting via Telegram HTML and UTF-16 boundary-aware chunking).
    pub(crate) fn deliver_channel_outbound_reply(&self, thread_id: &str, msg: &ChatMessage) {
        let _ = self.try_deliver_channel_outbound_reply(thread_id, msg);
    }

    pub(crate) fn try_deliver_channel_outbound_reply(
        &self,
        thread_id: &str,
        msg: &ChatMessage,
    ) -> Result<bool> {
        if self.is_channel_delivery_acked(&msg.id) {
            return Ok(false);
        }

        let target = {
            let mut rt = self.channels.runtime.lock().unwrap();
            rt.pending_reply_targets.remove(&msg.id)
        }
        .or_else(|| self.load_persisted_pending_channel_reply_target(&msg.id))
        .or_else(|| {
            parse_channel_thread_id(thread_id).map(|(account_id, _bot_id, chat_id, topic_id)| {
                OutboundReplyTarget {
                    account_id,
                    chat_id,
                    topic_id,
                    reply_to_message_id: None,
                }
            })
        });

        let Some(target) = target else {
            return Ok(false);
        };

        let raw_text = extract_message_markdown(msg);
        if raw_text.trim().is_empty() {
            self.clear_pending_channel_reply_target(&msg.id);
            return Ok(false);
        }

        let (account, secrets) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let Some(acc) = db.get_channel_account(&target.account_id)? else {
                drop(store);
                self.clear_pending_channel_reply_target(&msg.id);
                return Ok(false);
            };
            if !acc.enabled {
                drop(store);
                self.clear_pending_channel_reply_target(&msg.id);
                return Ok(false);
            }
            let secs = self.load_channel_secrets(db.conn, &acc.id)?;
            (acc, secs)
        };
        let creds = secrets.as_credentials(account.app_id.as_deref());
        if validate_platform_credentials(account.platform, creds).is_err() {
            self.clear_pending_channel_reply_target(&msg.id);
            return Ok(false);
        }

        let transport = self.get_or_build_channel_transport(&account, creds)?;
        let scrubbed_text = scrub_channel_secrets(&raw_text, creds);

        let outbound_parts: Vec<(String, Option<String>)> = match account.platform {
            ChannelPlatform::Telegram => {
                // Chunk Markdown BEFORE HTML conversion so code-fence preservation works cleanly
                // and HTML tags/entities are never split mid-token. If an individual converted HTML
                // chunk exceeds Telegram's 4,096 UTF-16 budget due to heavy escaping, fall back cleanly
                // to plain-text UTF-16 chunking for that piece.
                const MARKDOWN_CHUNK_BUDGET_UTF16: usize = 3_500;
                let md_chunks = chunk_utf16(&scrubbed_text, MARKDOWN_CHUNK_BUDGET_UTF16);
                let mut parts = Vec::with_capacity(md_chunks.len());
                for md_chunk in md_chunks {
                    let html = markdown_to_telegram_html(&md_chunk);
                    if canban_bot_connector::formatting::utf16_len(&html)
                        <= TELEGRAM_MAX_UTF16_UNITS
                    {
                        parts.push((html, Some("HTML".to_owned())));
                    } else {
                        for plain in chunk_utf16(&md_chunk, TELEGRAM_MAX_UTF16_UNITS) {
                            parts.push((plain, None));
                        }
                    }
                }
                parts
            }
            ChannelPlatform::Discord | ChannelPlatform::Slack | ChannelPlatform::Feishu => {
                let max_chars = match account.platform {
                    ChannelPlatform::Discord => DISCORD_MAX_CHARS,
                    ChannelPlatform::Slack => SLACK_MAX_CHARS,
                    ChannelPlatform::Feishu => FEISHU_MAX_CHARS,
                    ChannelPlatform::Telegram => unreachable!(),
                };
                chunk_markdown_chars(&scrubbed_text, max_chars)
                    .into_iter()
                    .map(|chunk| (chunk, None))
                    .collect()
            }
        };
        for (idx, (text, parse_mode)) in outbound_parts.into_iter().enumerate() {
            transport.send_message(&OutboundSend {
                chat_id: target.chat_id.clone(),
                topic_id: target.topic_id.clone(),
                reply_to_message_id: if idx == 0 {
                    target.reply_to_message_id.clone()
                } else {
                    None
                },
                text,
                parse_mode,
            })?;
        }

        // Dual-write failpoint: message sent to external channel, before marking delivery acked.
        self.check_failpoint(canban_types::FP_CHANNEL_AFTER_SEND_BEFORE_ACK)?;

        self.record_channel_delivery_acked(&msg.id, thread_id, &target);
        Ok(true)
    }

    /// Spawns the production background channel polling loop (not used when `inline_workers` is true).
    pub(crate) fn start_channel_poller(self: &Arc<Self>, handle: &tokio::runtime::Handle) {
        if self.platform.inline_workers {
            return;
        }
        let weak = Arc::downgrade(self);
        let notify = self.channels.poll_notify.clone();
        let mut stop_rx = self.stop_receiver();
        handle.spawn(async move {
            loop {
                if *stop_rx.borrow() {
                    break;
                }
                let Some(server) = weak.upgrade() else {
                    break;
                };
                if server.stopped() {
                    break;
                }
                let has_enabled = {
                    let store = server.store.lock().unwrap();
                    store
                        .db()
                        .list_channel_accounts()
                        .map(|list| list.into_iter().any(|a| a.enabled))
                        .unwrap_or(false)
                };
                if !has_enabled {
                    tokio::select! {
                        _ = notify.notified() => {}
                        _ = stop_rx.changed() => {}
                    }
                    continue;
                }
                let poll_res = if server.platform.inline_workers {
                    let res = server.poll_channels_with_timeout(20);
                    tokio::task::yield_now().await;
                    Ok(res)
                } else {
                    let server_for_poll = server.clone();
                    tokio::task::spawn_blocking(move || {
                        server_for_poll.poll_channels_with_timeout(20)
                    })
                    .await
                };
                let backoff_ms = match poll_res {
                    Ok(Ok(_)) => 250,
                    Ok(Err(_)) | Err(_) => 3_000,
                };
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                    _ = notify.notified() => {}
                    _ = stop_rx.changed() => {}
                }
            }
        });
    }
}
