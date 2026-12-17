//! Reactive state and non-blocking async RPC dispatchers for Bots, Channel Accounts,
//! Channel Bindings, and DM Pairings (WASM-safe; uses `canban_types` DTOs only).

use crate::InFlightMutationKind;
use crate::presenter::Ui;
use canban_types::{
    ChannelBinding, ChannelPlatform, ChannelPolicyConfig, DmPolicy, DmScope, GroupPolicy,
    GroupSenderPolicy, GroupTrigger, MAIN_BOT_ID, MAIN_THREAD_ID, PermissionMode, PermissionPolicy,
    bot_thread_id,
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

fn resolve_target_host(ui: Ui, entity_id: Option<&str>) -> String {
    if let Some(id) = entity_id.filter(|s| !s.is_empty()) {
        let host = ui.snapshot.with_untracked(|s| s.host_of(id).to_owned());
        if !host.is_empty() {
            return host;
        }
    }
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

pub fn open_bind_panel(ui: Ui) {
    let default_existing = ui.snapshot.with_untracked(|s| {
        s.channel_accounts
            .first()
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
    if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
        params["model"] = json!(m);
    }
    if let Some(e) = reasoning_effort.filter(|s| !s.trim().is_empty()) {
        params["reasoning_effort"] = json!(e);
    }
    let target_host = resolve_target_host(ui, None);
    ui.spawn(async move {
        let res = crate::backend::call_routed_async("bot.create", params, None).await;
        match res {
            Ok(val) => {
                ui.record_committed_write("bot.create", &val, &target_host);
                let bot_id = val["bot"]["id"].as_str().unwrap_or_default().to_owned();
                let thread_id = val["thread"]["id"]
                    .as_str()
                    .map(str::to_owned)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        if bot_id.is_empty() {
                            MAIN_THREAD_ID.to_owned()
                        } else {
                            bot_thread_id(&bot_id)
                        }
                    });
                crate::presenter::refresh(ui);
                if let Some(mut s) = ui.chats.bot_settings.try_get() {
                    s.saving = false;
                    s.dirty = false;
                    s.create_mode = false;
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
            .find(|b| b.id == bot_id || super::state::strip_host_prefix(&b.id) == bare)
            .is_some_and(|b| b.builtin || super::state::is_main_bot(b))
    });
    if is_protected || ui.is_entity_pending_untracked(&bot_id) {
        return;
    }
    let op_id = ui.begin_in_flight(bot_id.clone(), InFlightMutationKind::BotDelete);
    ui.chats.bot_settings.update(|s| {
        s.saving = true;
        s.error.clear();
    });
    let target_host = resolve_target_host(ui, Some(&bot_id));
    let _ = ui.chats.drawer_open.try_set(false);
    super::state::open_thread(ui, MAIN_THREAD_ID.to_owned());
    ui.spawn(async move {
        let res =
            crate::backend::call_routed_async("bot.delete", json!({ "bot_id": bot_id }), None)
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
    let mut params = json!({});
    attach_credential_params(
        &mut params,
        platform,
        &bot_token,
        &app_id,
        &app_token,
        &app_secret,
    );
    ui.spawn(async move {
        let res = crate::backend::call_routed_async("channel.account.verify", params, None).await;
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
    attach_credential_params(
        &mut create_params,
        platform,
        &bot_token,
        &app_id,
        &app_token,
        &app_secret,
    );
    ui.spawn(async move {
        let create_res =
            crate::backend::call_routed_async("channel.account.create", create_params, None).await;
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
        let bind_res = crate::backend::call_routed_async(
            "channel.binding.upsert",
            json!({
                "account_id": account_id,
                "bot_id": bot_id,
                "kind": "account",
                "policy_override": policy,
            }),
            None,
        )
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
    let policy = draft.to_policy();
    ui.chats.channel.bind_draft.update(|d| {
        d.busy = true;
        d.clear_secrets();
        d.error.clear();
    });
    ui.spawn(async move {
        let res = crate::backend::call_routed_async(
            "channel.binding.upsert",
            json!({
                "account_id": account_id,
                "bot_id": bot_id,
                "kind": "account",
                "policy_override": policy,
            }),
            None,
        )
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
        let res = crate::backend::call_routed_async(
            "channel.binding.delete",
            json!({ "binding_id": binding_id }),
            None,
        )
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
    let target_host = resolve_target_host(ui, None);
    // Scrub all secret input signals immediately on submit.
    scrub_settings_secrets(ui);
    ui.chats.channel.settings_busy.set(true);
    ui.chats.channel.settings_error.set(String::new());
    let mut params = json!({
        "name": name,
        "default_bot_id": MAIN_BOT_ID,
        "verify": true,
    });
    attach_credential_params(
        &mut params,
        platform,
        &bot_token,
        &app_id,
        &app_token,
        &app_secret,
    );
    ui.spawn(async move {
        let res = crate::backend::call_routed_async("channel.account.create", params, None).await;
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
    mark_busy(ui, &key, true);
    ui.spawn(async move {
        let res = crate::backend::call_routed_async("channel.account.update", params, None).await;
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
        let res = crate::backend::call_routed_async(
            "channel.account.test",
            json!({ "account_id": account_id }),
            None,
        )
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
        let res = crate::backend::call_routed_async(
            "channel.account.delete",
            json!({ "account_id": account_id }),
            None,
        )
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
        let res = crate::backend::call_routed_async(
            "channel.pairing.approve",
            json!({ "pairing_id": pairing_id }),
            None,
        )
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
        let res = crate::backend::call_routed_async(
            "channel.pairing.reject",
            json!({ "pairing_id": pairing_id }),
            None,
        )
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
