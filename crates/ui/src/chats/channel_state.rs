//! Reactive state and non-blocking async RPC dispatchers for Bots, Channel Accounts,
//! Channel Bindings, and DM Pairings (WASM-safe; uses `canban_types` DTOs only).

use crate::InFlightMutationKind;
use crate::presenter::Ui;
use canban_types::{
    ChannelAccountSummary, ChannelBinding, ChannelPlatform, ChannelPolicyConfig, DmPolicy, DmScope,
    GroupPolicy, GroupSenderPolicy, GroupTrigger, MAIN_BOT_ID, PairingRequest, PermissionMode,
    PermissionPolicy, Snapshot,
};
use nsh_core::prelude::*;
use serde_json::json;
use std::collections::BTreeSet;

/// Overview documentation URL for external Bot Channels on canban.dev.
pub const CHANNEL_DOCS_URL: &str = "https://canban.dev/docs/bots-and-channels/";
/// Pairing and binding policy section anchor URL on canban.dev.
pub const CHANNEL_PAIRING_DOCS_URL: &str =
    "https://canban.dev/docs/bots-and-channels/#pairing-and-policies";

/// Canonical external channel documentation URL, optionally anchored to a specific platform.
pub fn channel_docs_url(platform: Option<ChannelPlatform>) -> &'static str {
    match platform {
        None => CHANNEL_DOCS_URL,
        Some(ChannelPlatform::Telegram) => "https://canban.dev/docs/bots-and-channels/#telegram",
        Some(ChannelPlatform::Discord) => "https://canban.dev/docs/bots-and-channels/#discord",
        Some(ChannelPlatform::Slack) => "https://canban.dev/docs/bots-and-channels/#slack",
        Some(ChannelPlatform::Feishu) => "https://canban.dev/docs/bots-and-channels/#feishu",
    }
}

/// Three-tier unified Mode selector (`Strict | Balanced | Auto`) shown in the Desktop Bot Drawer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BotPermissionTier {
    Strict,
    Balanced,
    #[default]
    Auto,
}

impl BotPermissionTier {
    pub fn from_policy(policy: &PermissionPolicy) -> Self {
        if policy.dispatch == PermissionMode::AutoApprove
            && policy.decision == PermissionMode::AutoApprove
            && policy.config == PermissionMode::AutoApprove
        {
            Self::Auto
        } else if policy.dispatch == PermissionMode::AutoApprove {
            Self::Balanced
        } else {
            Self::Strict
        }
    }

    pub fn to_policy(self) -> PermissionPolicy {
        match self {
            Self::Strict => PermissionPolicy::strict(),
            Self::Balanced => PermissionPolicy {
                read: PermissionMode::AutoApprove,
                memory: PermissionMode::AutoApprove,
                dispatch: PermissionMode::AutoApprove,
                decision: PermissionMode::RequireApproval,
                config: PermissionMode::RequireApproval,
            },
            Self::Auto => PermissionPolicy::auto(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BindSourceTab {
    #[default]
    Existing,
    NewAccount,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ChannelVerifyStatus {
    #[default]
    Idle,
    Verifying,
    Verified {
        bot_user_id: String,
        bot_username: Option<String>,
        display_name: Option<String>,
    },
    Failed(String),
}

impl ChannelVerifyStatus {
    pub fn verified_handle(&self) -> Option<String> {
        match self {
            Self::Verified {
                bot_username,
                display_name,
                bot_user_id,
            } => {
                if let Some(u) = bot_username.as_deref().filter(|s| !s.trim().is_empty()) {
                    Some(format!("@{}", u.trim().trim_start_matches('@')))
                } else if let Some(d) = display_name.as_deref().filter(|s| !s.trim().is_empty()) {
                    Some(d.trim().to_owned())
                } else {
                    Some(bot_user_id.clone())
                }
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChannelBindDraft {
    pub open: bool,
    pub tab: BindSourceTab,
    pub existing_account_id: String,
    pub platform: ChannelPlatform,
    pub token: String,
    pub app_id: String,
    pub app_token: String,
    pub app_secret: String,
    pub account_name: String,
    pub verify: ChannelVerifyStatus,
    pub dm_scope: DmScope,
    pub dm_policy: DmPolicy,
    pub group_policy: GroupPolicy,
    pub group_trigger: GroupTrigger,
    pub group_sender_policy: GroupSenderPolicy,
    pub busy: bool,
    pub error: String,
}

impl ChannelBindDraft {
    pub fn clear_secrets(&mut self) {
        self.token.clear();
        self.app_token.clear();
        self.app_secret.clear();
    }

    pub fn to_policy(&self) -> ChannelPolicyConfig {
        ChannelPolicyConfig {
            dm_policy: self.dm_policy,
            dm_scope: self.dm_scope,
            group_policy: self.group_policy,
            group_sender_policy: self.group_sender_policy,
            group_trigger: self.group_trigger,
            ..ChannelPolicyConfig::default()
        }
    }
}

#[derive(Clone, Copy)]
pub struct ChannelState {
    pub bind_draft: Signal<ChannelBindDraft>,
    pub busy_ids: Signal<BTreeSet<String>>,
    pub settings_add_open: Signal<bool>,
    pub settings_host_id: Signal<String>,
    pub settings_platform: Signal<ChannelPlatform>,
    pub settings_token: Signal<String>,
    pub settings_app_id: Signal<String>,
    pub settings_app_token: Signal<String>,
    pub settings_app_secret: Signal<String>,
    pub settings_name: Signal<String>,
    pub settings_verify: Signal<ChannelVerifyStatus>,
    pub settings_busy: Signal<bool>,
    pub settings_error: Signal<String>,
}

impl ChannelState {
    pub fn new() -> Self {
        Self {
            bind_draft: signal(ChannelBindDraft::default()),
            busy_ids: signal(BTreeSet::new()),
            settings_add_open: signal(false),
            settings_host_id: signal(String::new()),
            settings_platform: signal(ChannelPlatform::Telegram),
            settings_token: signal(String::new()),
            settings_app_id: signal(String::new()),
            settings_app_token: signal(String::new()),
            settings_app_secret: signal(String::new()),
            settings_name: signal(String::new()),
            settings_verify: signal(ChannelVerifyStatus::Idle),
            settings_busy: signal(false),
            settings_error: signal(String::new()),
        }
    }

    pub fn for_pane(self) -> Self {
        Self {
            bind_draft: signal(ChannelBindDraft::default()),
            ..self
        }
    }
}

impl Default for ChannelState {
    fn default() -> Self {
        Self::new()
    }
}

fn mark_busy(ui: Ui, id: &str, active: bool) {
    let key = id.to_owned();
    if let Some(mut set) = ui.chats.channel.busy_ids.try_get() {
        if active {
            set.insert(key);
        } else {
            set.remove(&key);
        }
        let _ = ui.chats.channel.busy_ids.try_set(set);
    }
}

pub fn is_busy(ui: Ui, id: &str) -> bool {
    ui.chats.channel.busy_ids.with(|set| set.contains(id))
}

/// Resolves the active Bot Drawer's owning host ID (`target_host_id` -> `snap.host_of(bot_id)` -> operating host).
pub fn active_drawer_host(ui: Ui) -> String {
    let (target_host, bot_id) = ui.chats.bot_settings.with_untracked(|s| {
        (
            s.target_host_id.trim().to_owned(),
            s.bot_id.trim().to_owned(),
        )
    });
    if !bot_id.is_empty() {
        let from_snap = ui.snapshot.with_untracked(|s| {
            let h = s.host_of(&bot_id);
            if h != "local" || s.entity_hosts.contains_key(&bot_id) {
                Some(h.to_owned())
            } else {
                None
            }
        });
        if let Some(h) = from_snap {
            return h;
        }
    }
    if !target_host.is_empty() {
        return target_host;
    }
    if !bot_id.is_empty() {
        let h = ui
            .snapshot
            .with_untracked(|s| s.host_of(&bot_id).to_owned());
        if !h.is_empty() {
            return h;
        }
    }
    operating_host_fallback(ui)
}

fn operating_host_fallback(ui: Ui) -> String {
    let hosts = ui.hosts.get_untracked();
    let operating = ui
        .snapshot
        .with_untracked(|s| super::state::operating_host_id(&hosts, s));
    if !operating.is_empty() {
        operating
    } else {
        "local".to_owned()
    }
}

fn resolve_target_host(ui: Ui, entity_id: Option<&str>) -> String {
    if let Some(id) = entity_id.map(str::trim).filter(|s| !s.is_empty()) {
        let resolved = ui.snapshot.with_untracked(|s| {
            let direct = s.host_of(id);
            if direct != "local" || s.entity_hosts.contains_key(id) {
                return Some(direct.to_owned());
            }
            if let Some(b) = s.channel_bindings.iter().find(|b| b.id == id) {
                let bh = s.host_of(&b.bot_id);
                if bh != "local" {
                    return Some(bh.to_owned());
                }
                let ah = s.host_of(&b.account_id);
                if ah != "local" {
                    return Some(ah.to_owned());
                }
            }
            if let Some(acc) = s.channel_accounts.iter().find(|a| a.id == id) {
                let bh = s.host_of(&acc.default_bot_id);
                if bh != "local" {
                    return Some(bh.to_owned());
                }
            }
            if let Some(p) = s.channel_pairings.iter().find(|p| p.id == id) {
                let ah = s.host_of(&p.account_id);
                if ah != "local" {
                    return Some(ah.to_owned());
                }
            }
            None
        });
        if let Some(host) = resolved {
            return host;
        }
    }
    operating_host_fallback(ui)
}

/// Host-scoped `ChannelAccountSummary` list for `host_id` (prevents cross-host account mixing in Bot Drawer).
pub fn channel_accounts_for_host(snapshot: &Snapshot, host_id: &str) -> Vec<ChannelAccountSummary> {
    snapshot
        .channel_accounts
        .iter()
        .filter(|a| super::state::channel_account_belongs_to_host(snapshot, a, host_id))
        .cloned()
        .collect()
}

/// Host-scoped `ChannelBinding` list for `(host_id, bot_id)`.
pub fn channel_bindings_for_bot(
    snapshot: &Snapshot,
    host_id: &str,
    bot_id: &str,
) -> Vec<ChannelBinding> {
    let bare = super::state::strip_host_prefix(bot_id);
    snapshot
        .channel_bindings
        .iter()
        .filter(|b| super::state::channel_binding_matches_bot(snapshot, b, host_id, bare))
        .cloned()
        .collect()
}

/// Host-scoped pending `PairingRequest` list for `host_id` (optionally filtered to `account_ids`).
pub fn channel_pairings_for_host(
    snapshot: &Snapshot,
    host_id: &str,
    account_ids: Option<&BTreeSet<String>>,
) -> Vec<PairingRequest> {
    snapshot
        .channel_pairings
        .iter()
        .filter(|p| {
            super::state::channel_pairing_belongs_to_host(snapshot, p, host_id)
                && account_ids.is_none_or(|ids| ids.contains(&p.account_id))
        })
        .cloned()
        .collect()
}

pub fn open_bind_panel(ui: Ui) {
    let host_id = active_drawer_host(ui);
    let default_existing = ui.snapshot.with_untracked(|s| {
        s.channel_accounts
            .iter()
            .find(|a| super::state::channel_account_belongs_to_host(s, a, &host_id))
            .map(|a| a.id.clone())
            .unwrap_or_default()
    });
    let tab = if default_existing.is_empty() {
        BindSourceTab::NewAccount
    } else {
        BindSourceTab::Existing
    };
    ui.chats.channel.bind_draft.set(ChannelBindDraft {
        open: true,
        tab,
        existing_account_id: default_existing,
        ..ChannelBindDraft::default()
    });
}

pub fn close_bind_panel(ui: Ui) {
    ui.chats.channel.bind_draft.update(|d| {
        d.open = false;
        d.clear_secrets();
        d.app_id.clear();
        d.account_name.clear();
        d.verify = ChannelVerifyStatus::Idle;
        d.error.clear();
        d.busy = false;
    });
}

/// Resolves the target host ID for Desktop `Settings -> Channels` (`settings_host_id` or operating host).
pub fn resolved_settings_host(ui: Ui) -> String {
    let explicit = ui
        .chats
        .channel
        .settings_host_id
        .with_untracked(|s| s.trim().to_owned());
    if !explicit.is_empty() {
        explicit
    } else {
        operating_host_fallback(ui)
    }
}

/// Switches the target Machine for Desktop `Settings -> Channels` `+ Add Account`,
/// clearing any stale verification status or error from a previous host.
pub fn set_settings_host(ui: Ui, host_id: String) {
    let _ = ui
        .chats
        .channel
        .settings_host_id
        .try_set(host_id.trim().to_owned());
    let _ = ui
        .chats
        .channel
        .settings_verify
        .try_set(ChannelVerifyStatus::Idle);
    let _ = ui.chats.channel.settings_error.try_set(String::new());
}

pub fn clear_settings_draft(ui: Ui) {
    let _ = ui.chats.channel.settings_token.try_set(String::new());
    let _ = ui.chats.channel.settings_app_id.try_set(String::new());
    let _ = ui.chats.channel.settings_app_token.try_set(String::new());
    let _ = ui.chats.channel.settings_app_secret.try_set(String::new());
    let _ = ui.chats.channel.settings_name.try_set(String::new());
    let _ = ui
        .chats
        .channel
        .settings_verify
        .try_set(ChannelVerifyStatus::Idle);
    let _ = ui.chats.channel.settings_error.try_set(String::new());
}

pub fn scrub_settings_secrets(ui: Ui) {
    let _ = ui.chats.channel.settings_token.try_set(String::new());
    let _ = ui.chats.channel.settings_app_token.try_set(String::new());
    let _ = ui.chats.channel.settings_app_secret.try_set(String::new());
}

pub fn create_bot(
    ui: Ui,
    name: String,
    acp_agent: String,
    model: Option<String>,
    reasoning_effort: Option<String>,
    role_instruction: String,
    permission: BotPermissionTier,
) {
    let trimmed_name = name.trim().to_owned();
    if trimmed_name.is_empty() {
        ui.chats.bot_settings.update(|s| {
            s.error = "Bot name is required".to_owned();
        });
        return;
    }
    let target_host = active_drawer_host(ui);
    if let Some(offline_err) = super::state::offline_remote_host_error(ui, &target_host) {
        ui.chats.bot_settings.update(|s| {
            s.saving = false;
            s.error = offline_err.clone();
        });
        ui.notify_error(offline_err);
        return;
    }
    ui.chats.bot_settings.update(|s| {
        s.saving = true;
        s.error.clear();
    });
    let policy = permission.to_policy();
    let mut params = json!({
        "name": trimmed_name,
        "scope": "global",
        "acp_agent": acp_agent,
        "role_instruction": role_instruction,
        "permission_policy": policy,
    });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
        params["model"] = json!(m);
    }
    if let Some(e) = reasoning_effort.filter(|s| !s.trim().is_empty()) {
        params["reasoning_effort"] = json!(e);
    }
    ui.spawn(async move {
        let res = ui
            .call_routed_async("bot.create", params, Some(&target_host))
            .await;
        match res {
            Ok(val) => {
                let _ = ui
                    .chats
                    .last_created_bot_host
                    .try_set(Some(target_host.clone()));
                let (bot_id, thread_id) =
                    super::state::hydrate_and_record_created_bot(ui, &val, &target_host);
                crate::presenter::refresh(ui);
                if let Some(mut s) = ui.chats.bot_settings.try_get() {
                    s.saving = false;
                    s.dirty = false;
                    s.create_mode = false;
                    s.target_host_id = target_host.clone();
                    s.bot_id = bot_id.clone();
                    s.slug = val["bot"]["slug"].as_str().unwrap_or_default().to_owned();
                    s.builtin = false;
                    s.is_main = false;
                    s.error.clear();
                    let _ = ui.chats.bot_settings.try_set(s);
                }
                ui.chats.orchestration.close();
                let _ = ui
                    .chats
                    .drawer_tab
                    .try_set(super::state::DrawerTab::Channels);
                let _ = ui.chats.drawer_open.try_set(true);
                if !thread_id.is_empty() {
                    let _ = ui.chats.selected_thread.try_set(thread_id.clone());
                    super::state::load_thread_messages(ui, thread_id, false);
                }
                ui.notify("Bot created");
            }
            Err(err) => {
                let msg = format!("{err:#}");
                if let Some(mut s) = ui.chats.bot_settings.try_get() {
                    s.saving = false;
                    s.error = msg.clone();
                    let _ = ui.chats.bot_settings.try_set(s);
                }
                ui.notify_error(format!("Failed to create Bot: {msg}"));
            }
        }
    });
}

pub fn delete_bot(ui: Ui, bot_id: String) {
    let bare = super::state::strip_host_prefix(&bot_id);
    if bare.is_empty() || bare == MAIN_BOT_ID {
        return;
    }
    let is_protected = ui.snapshot.with_untracked(|s| {
        s.bots
            .iter()
            .find(|b| b.id == bot_id)
            .is_some_and(|b| b.builtin || super::state::is_main_bot(b))
    });
    if is_protected || ui.is_entity_pending_untracked(&bot_id) {
        return;
    }
    let target_host = resolve_target_host(ui, Some(&bot_id));
    if let Some(offline_err) = super::state::offline_remote_host_error(ui, &target_host) {
        ui.chats.bot_settings.update(|s| {
            s.saving = false;
            s.confirm_delete = false;
            s.error = offline_err.clone();
        });
        ui.notify_error(offline_err);
        return;
    }
    let op_id = ui.begin_in_flight(bot_id.clone(), InFlightMutationKind::BotDelete);
    ui.chats.bot_settings.update(|s| {
        s.saving = true;
        s.error.clear();
    });
    let _ = ui.chats.drawer_open.try_set(false);
    super::state::open_main(ui);
    ui.spawn(async move {
        let mut params = json!({ "bot_id": bot_id });
        if !target_host.is_empty() {
            params["host_id"] = json!(&target_host);
        }
        let res = ui
            .call_routed_async("bot.delete", params, Some(&target_host))
            .await;
        match res {
            Ok(val) => {
                ui.record_committed_write("bot.delete", &val, &target_host);
                ui.finish_in_flight(op_id, true, None);
                if let Some(mut s) = ui.chats.bot_settings.try_get() {
                    s.saving = false;
                    s.confirm_delete = false;
                    s.error.clear();
                    let _ = ui.chats.bot_settings.try_set(s);
                }
                crate::presenter::refresh(ui);
                ui.notify("Bot deleted");
            }
            Err(err) => {
                let msg = format!("{err:#}");
                if let Some(mut s) = ui.chats.bot_settings.try_get() {
                    s.saving = false;
                    s.error = msg.clone();
                    let _ = ui.chats.bot_settings.try_set(s);
                }
                ui.finish_in_flight(op_id, false, Some(format!("Failed to delete Bot: {msg}")));
            }
        }
    });
}

fn validate_platform_credentials(
    platform: ChannelPlatform,
    bot_token: &str,
    app_id: &str,
    app_token: &str,
    app_secret: &str,
) -> Result<(), &'static str> {
    match platform {
        ChannelPlatform::Telegram => {
            if bot_token.is_empty() {
                return Err("Telegram bot token is required");
            }
        }
        ChannelPlatform::Discord => {
            if bot_token.is_empty() {
                return Err("Discord bot token is required");
            }
        }
        ChannelPlatform::Slack => {
            if bot_token.is_empty() {
                return Err("Slack bot token (xoxb-…) is required");
            }
            if app_token.is_empty() {
                return Err("Slack app token (xapp-…) is required");
            }
        }
        ChannelPlatform::Feishu => {
            if app_id.is_empty() {
                return Err("Feishu App ID (cli_…) is required");
            }
            if app_secret.is_empty() {
                return Err("Feishu App Secret is required");
            }
        }
    }
    Ok(())
}

fn attach_credential_params(
    params: &mut serde_json::Value,
    platform: ChannelPlatform,
    bot_token: &str,
    app_id: &str,
    app_token: &str,
    app_secret: &str,
) {
    params["platform"] = json!(platform.as_str());
    match platform {
        ChannelPlatform::Telegram | ChannelPlatform::Discord => {
            if !bot_token.is_empty() {
                params["bot_token"] = json!(bot_token);
            }
        }
        ChannelPlatform::Slack => {
            if !bot_token.is_empty() {
                params["bot_token"] = json!(bot_token);
            }
            if !app_token.is_empty() {
                params["app_token"] = json!(app_token);
            }
        }
        ChannelPlatform::Feishu => {
            if !app_id.is_empty() {
                params["app_id"] = json!(app_id);
            }
            if !app_secret.is_empty() {
                params["app_secret"] = json!(app_secret);
            }
        }
    }
}

pub fn verify_channel_credentials(ui: Ui, for_settings: bool) {
    let (platform, bot_token, app_id, app_token, app_secret) = if for_settings {
        (
            ui.chats.channel.settings_platform.get_untracked(),
            ui.chats
                .channel
                .settings_token
                .get_untracked()
                .trim()
                .to_owned(),
            ui.chats
                .channel
                .settings_app_id
                .get_untracked()
                .trim()
                .to_owned(),
            ui.chats
                .channel
                .settings_app_token
                .get_untracked()
                .trim()
                .to_owned(),
            ui.chats
                .channel
                .settings_app_secret
                .get_untracked()
                .trim()
                .to_owned(),
        )
    } else {
        let d = ui.chats.channel.bind_draft.get_untracked();
        (
            d.platform,
            d.token.trim().to_owned(),
            d.app_id.trim().to_owned(),
            d.app_token.trim().to_owned(),
            d.app_secret.trim().to_owned(),
        )
    };
    if let Err(msg) =
        validate_platform_credentials(platform, &bot_token, &app_id, &app_token, &app_secret)
    {
        let status = ChannelVerifyStatus::Failed(msg.to_owned());
        if for_settings {
            ui.chats.channel.settings_verify.set(status);
        } else {
            ui.chats.channel.bind_draft.update(|d| d.verify = status);
        }
        return;
    }
    if for_settings {
        ui.chats
            .channel
            .settings_verify
            .set(ChannelVerifyStatus::Verifying);
        ui.chats.channel.settings_error.set(String::new());
    } else {
        ui.chats.channel.bind_draft.update(|d| {
            d.verify = ChannelVerifyStatus::Verifying;
            d.error.clear();
        });
    }
    let target_host = if for_settings {
        resolved_settings_host(ui)
    } else {
        active_drawer_host(ui)
    };
    if let Some(offline_err) = super::state::offline_remote_host_error(ui, &target_host) {
        let status = ChannelVerifyStatus::Failed(offline_err);
        if for_settings {
            ui.chats.channel.settings_verify.set(status);
        } else {
            ui.chats.channel.bind_draft.update(|d| d.verify = status);
        }
        return;
    }
    let mut params = json!({});
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    attach_credential_params(
        &mut params,
        platform,
        &bot_token,
        &app_id,
        &app_token,
        &app_secret,
    );
    ui.spawn(async move {
        let res = ui
            .call_routed_async("channel.account.verify", params, Some(&target_host))
            .await;
        let next = match res {
            Ok(val) => {
                let bot_user_id = val["bot_user_id"].as_str().unwrap_or_default().to_owned();
                let bot_username = val["bot_username"].as_str().map(str::to_owned);
                let display_name = val["display_name"].as_str().map(str::to_owned);
                ChannelVerifyStatus::Verified {
                    bot_user_id,
                    bot_username,
                    display_name,
                }
            }
            Err(err) => ChannelVerifyStatus::Failed(format!("{err:#}")),
        };
        if for_settings {
            let _ = ui.chats.channel.settings_verify.try_set(next);
        } else if let Some(mut d) = ui.chats.channel.bind_draft.try_get() {
            d.verify = next;
            let _ = ui.chats.channel.bind_draft.try_set(d);
        }
    });
}

pub fn create_channel_account_and_bind(ui: Ui, bot_id: String) {
    let draft = ui.chats.channel.bind_draft.get_untracked();
    if draft.busy || bot_id.is_empty() {
        return;
    }
    let platform = draft.platform;
    let bot_token = draft.token.trim().to_owned();
    let app_id = draft.app_id.trim().to_owned();
    let app_token = draft.app_token.trim().to_owned();
    let app_secret = draft.app_secret.trim().to_owned();
    if let Err(msg) =
        validate_platform_credentials(platform, &bot_token, &app_id, &app_token, &app_secret)
    {
        ui.chats.channel.bind_draft.update(|d| {
            d.error = msg.to_owned();
        });
        return;
    }
    let name = if !draft.account_name.trim().is_empty() {
        draft.account_name.trim().to_owned()
    } else if let Some(handle) = draft.verify.verified_handle() {
        handle
    } else {
        platform.display_name().to_owned()
    };
    let target_host = resolve_target_host(ui, Some(&bot_id));
    if let Some(offline_err) = super::state::offline_remote_host_error(ui, &target_host) {
        ui.chats.channel.bind_draft.update(|d| {
            d.error = offline_err.clone();
        });
        ui.notify_error(offline_err);
        return;
    }
    let policy = draft.to_policy();
    // Scrub all secret input fields immediately on submit.
    ui.chats.channel.bind_draft.update(|d| {
        d.busy = true;
        d.clear_secrets();
        d.error.clear();
    });
    let mut create_params = json!({
        "name": name,
        "default_bot_id": bot_id,
        "policy": policy,
        "verify": true,
    });
    if !target_host.is_empty() {
        create_params["host_id"] = json!(&target_host);
    }
    attach_credential_params(
        &mut create_params,
        platform,
        &bot_token,
        &app_id,
        &app_token,
        &app_secret,
    );
    ui.spawn(async move {
        let create_res = ui
            .call_routed_async("channel.account.create", create_params, Some(&target_host))
            .await;
        let account_id = match create_res {
            Ok(val) => {
                ui.record_committed_write("channel.account.create", &val, &target_host);
                val["account"]["id"].as_str().unwrap_or_default().to_owned()
            }
            Err(err) => {
                let msg = format!("{err:#}");
                if let Some(mut d) = ui.chats.channel.bind_draft.try_get() {
                    d.busy = false;
                    d.error = msg.clone();
                    let _ = ui.chats.channel.bind_draft.try_set(d);
                }
                ui.notify_error(format!("Failed to create channel account: {msg}"));
                return;
            }
        };
        if account_id.is_empty() {
            if let Some(mut d) = ui.chats.channel.bind_draft.try_get() {
                d.busy = false;
                d.error = "Channel account created without an ID".to_owned();
                let _ = ui.chats.channel.bind_draft.try_set(d);
            }
            return;
        }
        let mut bind_params = json!({
            "account_id": account_id,
            "bot_id": bot_id,
            "kind": "account",
            "policy_override": policy,
        });
        if !target_host.is_empty() {
            bind_params["host_id"] = json!(&target_host);
        }
        let bind_res = ui
            .call_routed_async("channel.binding.upsert", bind_params, Some(&target_host))
            .await;
        match bind_res {
            Ok(val) => {
                ui.record_committed_write("channel.binding.upsert", &val, &target_host);
                let _ = ui
                    .chats
                    .channel
                    .bind_draft
                    .try_set(ChannelBindDraft::default());
                crate::presenter::refresh(ui);
                ui.notify(format!("{} channel bound", platform.display_name()));
            }
            Err(err) => {
                let msg = format!("{err:#}");
                if let Some(mut d) = ui.chats.channel.bind_draft.try_get() {
                    d.busy = false;
                    d.error = msg.clone();
                    let _ = ui.chats.channel.bind_draft.try_set(d);
                }
                ui.notify_error(format!("Failed to bind channel: {msg}"));
                crate::presenter::refresh(ui);
            }
        }
    });
}

pub fn bind_existing_channel(ui: Ui, bot_id: String) {
    let draft = ui.chats.channel.bind_draft.get_untracked();
    if draft.busy || bot_id.is_empty() {
        return;
    }
    let account_id = draft.existing_account_id.trim().to_owned();
    if account_id.is_empty() {
        ui.chats.channel.bind_draft.update(|d| {
            d.error = "Select a channel account".to_owned();
        });
        return;
    }
    let target_host = resolve_target_host(ui, Some(&bot_id));
    if let Some(offline_err) = super::state::offline_remote_host_error(ui, &target_host) {
        ui.chats.channel.bind_draft.update(|d| {
            d.error = offline_err.clone();
        });
        ui.notify_error(offline_err);
        return;
    }
    let policy = draft.to_policy();
    ui.chats.channel.bind_draft.update(|d| {
        d.busy = true;
        d.clear_secrets();
        d.error.clear();
    });
    let mut bind_params = json!({
        "account_id": account_id,
        "bot_id": bot_id,
        "kind": "account",
        "policy_override": policy,
    });
    if !target_host.is_empty() {
        bind_params["host_id"] = json!(&target_host);
    }
    ui.spawn(async move {
        let res = ui
            .call_routed_async("channel.binding.upsert", bind_params, Some(&target_host))
            .await;
        match res {
            Ok(val) => {
                ui.record_committed_write("channel.binding.upsert", &val, &target_host);
                let _ = ui
                    .chats
                    .channel
                    .bind_draft
                    .try_set(ChannelBindDraft::default());
                crate::presenter::refresh(ui);
                ui.notify("Channel bound");
            }
            Err(err) => {
                let msg = format!("{err:#}");
                if let Some(mut d) = ui.chats.channel.bind_draft.try_get() {
                    d.busy = false;
                    d.error = msg.clone();
                    let _ = ui.chats.channel.bind_draft.try_set(d);
                }
                ui.notify_error(format!("Failed to bind channel: {msg}"));
            }
        }
    });
}

pub fn unbind_channel(ui: Ui, binding_id: String) {
    if binding_id.is_empty() || ui.is_entity_pending_untracked(&binding_id) {
        return;
    }
    let key = format!("unbind:{binding_id}");
    if is_busy(ui, &key) {
        return;
    }
    mark_busy(ui, &key, true);
    let target_host = resolve_target_host(ui, Some(&binding_id));
    let op_id = ui.begin_in_flight(
        binding_id.clone(),
        InFlightMutationKind::ChannelBindingDelete,
    );
    ui.spawn(async move {
        let mut params = json!({ "binding_id": binding_id });
        if !target_host.is_empty() {
            params["host_id"] = json!(&target_host);
        }
        let res = ui
            .call_routed_async("channel.binding.delete", params, Some(&target_host))
            .await;
        mark_busy(ui, &key, false);
        match res {
            Ok(val) => {
                ui.record_committed_write("channel.binding.delete", &val, &target_host);
                ui.finish_in_flight(op_id, true, None);
                crate::presenter::refresh(ui);
                ui.notify("Channel unbound");
            }
            Err(err) => {
                ui.finish_in_flight(
                    op_id,
                    false,
                    Some(format!("Failed to unbind channel: {err:#}")),
                );
            }
        }
    });
}

pub fn create_channel_account_from_settings(ui: Ui) {
    if ui.chats.channel.settings_busy.get_untracked() {
        return;
    }
    let platform = ui.chats.channel.settings_platform.get_untracked();
    let bot_token = ui
        .chats
        .channel
        .settings_token
        .get_untracked()
        .trim()
        .to_owned();
    let app_id = ui
        .chats
        .channel
        .settings_app_id
        .get_untracked()
        .trim()
        .to_owned();
    let app_token = ui
        .chats
        .channel
        .settings_app_token
        .get_untracked()
        .trim()
        .to_owned();
    let app_secret = ui
        .chats
        .channel
        .settings_app_secret
        .get_untracked()
        .trim()
        .to_owned();
    if let Err(msg) =
        validate_platform_credentials(platform, &bot_token, &app_id, &app_token, &app_secret)
    {
        ui.chats.channel.settings_error.set(msg.to_owned());
        return;
    }
    let raw_name = ui.chats.channel.settings_name.get_untracked();
    let verify = ui.chats.channel.settings_verify.get_untracked();
    let name = if !raw_name.trim().is_empty() {
        raw_name.trim().to_owned()
    } else if let Some(handle) = verify.verified_handle() {
        handle
    } else {
        platform.display_name().to_owned()
    };
    let target_host = resolved_settings_host(ui);
    if let Some(offline_err) = super::state::offline_remote_host_error(ui, &target_host) {
        ui.chats.channel.settings_error.set(offline_err.clone());
        ui.notify_error(offline_err);
        return;
    }
    // Scrub all secret input signals immediately on submit.
    scrub_settings_secrets(ui);
    ui.chats.channel.settings_busy.set(true);
    ui.chats.channel.settings_error.set(String::new());
    let mut params = json!({
        "name": name,
        "default_bot_id": MAIN_BOT_ID,
        "verify": true,
    });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    attach_credential_params(
        &mut params,
        platform,
        &bot_token,
        &app_id,
        &app_token,
        &app_secret,
    );
    ui.spawn(async move {
        let res = ui
            .call_routed_async("channel.account.create", params, Some(&target_host))
            .await;
        let _ = ui.chats.channel.settings_busy.try_set(false);
        match res {
            Ok(val) => {
                ui.record_committed_write("channel.account.create", &val, &target_host);
                let _ = ui.chats.channel.settings_add_open.try_set(false);
                clear_settings_draft(ui);
                crate::presenter::refresh(ui);
                ui.notify(format!("{} account added", platform.display_name()));
            }
            Err(err) => {
                let msg = format!("{err:#}");
                let _ = ui.chats.channel.settings_error.try_set(msg.clone());
                ui.notify_error(format!("Failed to add channel account: {msg}"));
            }
        }
    });
}

pub struct ChannelAccountUpdateRequest {
    pub account_id: String,
    pub platform: ChannelPlatform,
    pub name: Option<String>,
    pub bot_token: String,
    pub app_id: String,
    pub app_token: String,
    pub app_secret: String,
}

pub fn update_channel_account_credentials(
    ui: Ui,
    req: ChannelAccountUpdateRequest,
    on_done: impl FnOnce(Result<(), String>) + 'static,
) {
    let ChannelAccountUpdateRequest {
        account_id,
        platform,
        name,
        bot_token,
        app_id,
        app_token,
        app_secret,
    } = req;
    if account_id.is_empty() {
        return;
    }
    let key = format!("upd:{account_id}");
    if is_busy(ui, &key) {
        return;
    }
    let mut params = json!({
        "account_id": account_id,
        "platform": platform.as_str(),
    });
    if let Some(n) = name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        params["name"] = json!(n);
    }
    attach_credential_params(
        &mut params,
        platform,
        bot_token.trim(),
        app_id.trim(),
        app_token.trim(),
        app_secret.trim(),
    );
    let target_host = resolve_target_host(ui, Some(&account_id));
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    mark_busy(ui, &key, true);
    ui.spawn(async move {
        let res = ui
            .call_routed_async("channel.account.update", params, Some(&target_host))
            .await;
        mark_busy(ui, &key, false);
        match res {
            Ok(val) => {
                ui.record_committed_write("channel.account.update", &val, &target_host);
                crate::presenter::refresh(ui);
                ui.notify(format!("{} account updated", platform.display_name()));
                on_done(Ok(()));
            }
            Err(err) => {
                let msg = format!("{err:#}");
                ui.notify_error(format!("Failed to update channel account: {msg}"));
                on_done(Err(msg));
            }
        }
    });
}

pub fn test_channel_account(ui: Ui, account_id: String) {
    if account_id.is_empty() {
        return;
    }
    let key = format!("test:{account_id}");
    if is_busy(ui, &key) {
        return;
    }
    let target_host = resolve_target_host(ui, Some(&account_id));
    mark_busy(ui, &key, true);
    ui.spawn(async move {
        let mut params = json!({ "account_id": account_id });
        if !target_host.is_empty() {
            params["host_id"] = json!(&target_host);
        }
        let res = ui
            .call_routed_async("channel.account.test", params, Some(&target_host))
            .await;
        mark_busy(ui, &key, false);
        match res {
            Ok(val) => {
                ui.record_committed_write("channel.account.test", &val, &target_host);
                crate::presenter::refresh(ui);
                if val["ok"].as_bool().unwrap_or(false) {
                    ui.notify("Channel connection verified");
                } else {
                    let msg = val["account"]["last_error"]
                        .as_str()
                        .unwrap_or("Channel test failed");
                    ui.notify_error(msg.to_owned());
                }
            }
            Err(err) => {
                ui.notify_error(format!("Failed to test channel: {err:#}"));
            }
        }
    });
}

pub fn delete_channel_account(ui: Ui, account_id: String) {
    if account_id.is_empty() || ui.is_entity_pending_untracked(&account_id) {
        return;
    }
    let key = format!("del:{account_id}");
    if is_busy(ui, &key) {
        return;
    }
    let target_host = resolve_target_host(ui, Some(&account_id));
    mark_busy(ui, &key, true);
    let op_id = ui.begin_in_flight(
        account_id.clone(),
        InFlightMutationKind::ChannelAccountDelete,
    );
    ui.spawn(async move {
        let mut params = json!({ "account_id": account_id });
        if !target_host.is_empty() {
            params["host_id"] = json!(&target_host);
        }
        let res = ui
            .call_routed_async("channel.account.delete", params, Some(&target_host))
            .await;
        mark_busy(ui, &key, false);
        match res {
            Ok(val) => {
                ui.record_committed_write("channel.account.delete", &val, &target_host);
                ui.finish_in_flight(op_id, true, None);
                crate::presenter::refresh(ui);
                ui.notify("Channel account deleted");
            }
            Err(err) => {
                ui.finish_in_flight(
                    op_id,
                    false,
                    Some(format!("Failed to delete channel account: {err:#}")),
                );
            }
        }
    });
}

pub fn approve_pairing(ui: Ui, pairing_id: String) {
    if pairing_id.is_empty() || ui.is_entity_pending_untracked(&pairing_id) {
        return;
    }
    let key = format!("pair:{pairing_id}");
    if is_busy(ui, &key) {
        return;
    }
    let target_host = resolve_target_host(ui, Some(&pairing_id));
    mark_busy(ui, &key, true);
    let op_id = ui.begin_in_flight(
        pairing_id.clone(),
        InFlightMutationKind::PairingResolve { approved: true },
    );
    ui.spawn(async move {
        let mut params = json!({ "pairing_id": pairing_id });
        if !target_host.is_empty() {
            params["host_id"] = json!(&target_host);
        }
        let res = ui
            .call_routed_async("channel.pairing.approve", params, Some(&target_host))
            .await;
        mark_busy(ui, &key, false);
        match res {
            Ok(val) => {
                ui.record_committed_write("channel.pairing.approve", &val, &target_host);
                ui.finish_in_flight(op_id, true, None);
                crate::presenter::refresh(ui);
                ui.notify("Pairing approved");
            }
            Err(err) => {
                ui.finish_in_flight(
                    op_id,
                    false,
                    Some(format!("Failed to approve pairing: {err:#}")),
                );
            }
        }
    });
}

pub fn reject_pairing(ui: Ui, pairing_id: String) {
    if pairing_id.is_empty() || ui.is_entity_pending_untracked(&pairing_id) {
        return;
    }
    let key = format!("pair:{pairing_id}");
    if is_busy(ui, &key) {
        return;
    }
    let target_host = resolve_target_host(ui, Some(&pairing_id));
    mark_busy(ui, &key, true);
    let op_id = ui.begin_in_flight(
        pairing_id.clone(),
        InFlightMutationKind::PairingResolve { approved: false },
    );
    ui.spawn(async move {
        let mut params = json!({ "pairing_id": pairing_id });
        if !target_host.is_empty() {
            params["host_id"] = json!(&target_host);
        }
        let res = ui
            .call_routed_async("channel.pairing.reject", params, Some(&target_host))
            .await;
        mark_busy(ui, &key, false);
        match res {
            Ok(val) => {
                ui.record_committed_write("channel.pairing.reject", &val, &target_host);
                ui.finish_in_flight(op_id, true, None);
                crate::presenter::refresh(ui);
                ui.notify("Pairing rejected");
            }
            Err(err) => {
                ui.finish_in_flight(
                    op_id,
                    false,
                    Some(format!("Failed to reject pairing: {err:#}")),
                );
            }
        }
    });
}

pub fn policy_summary(policy: &ChannelPolicyConfig) -> String {
    let scope = match policy.dm_scope {
        DmScope::UnifiedMain => "Unified",
        DmScope::PerPeer => "Isolated",
    };
    let group = match policy.group_policy {
        GroupPolicy::Allowlist => "Allowlist",
        GroupPolicy::Open => "Open",
    };
    let trigger = match policy.group_trigger {
        GroupTrigger::MentionOnly => "Mention only",
        GroupTrigger::Always => "Always",
    };
    format!("{scope} · {group} · {trigger}")
}

pub fn binding_policy<'a>(
    binding: &'a ChannelBinding,
    account_policy: &'a ChannelPolicyConfig,
) -> &'a ChannelPolicyConfig {
    binding.policy_override.as_ref().unwrap_or(account_policy)
}
