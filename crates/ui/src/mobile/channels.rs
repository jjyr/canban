//! Mobile Channels management (`MobileRoute::Channels` pushed from Settings)
//! and 1-step `BindChannel` bottom sheet (`MobileSheet::BindChannel`).
use super::{
    MobileSheet, MobileState,
    bots::{account_status_color, channel_platform_icon},
    chrome::{
        MOBILE_BODY, MOBILE_SUBHEAD, confirm_destructive, empty_state, hairline_divider,
        hairline_list_inset, ios_header_reconnect_item, is_ios, mobile_button, mobile_footnote,
        mobile_header_reconnect_indicator, mobile_inline_button, mobile_segmented_control,
        mobile_title, section_header, trigger_haptic,
    },
};
use crate::InFlightMutationKind;
use crate::chats::channel_state::channel_docs_url;
use crate::presenter::Ui;
use canban_types::{
    ChannelAccountStatus, ChannelAccountSummary, ChannelPlatform, ChannelPolicyConfig, DmPolicy,
    DmScope, GroupPolicy, GroupSenderPolicy, GroupTrigger, MAIN_BOT_ID, PairingRequest,
    PairingStatus,
};
use canban_ui_kit::{tokens::*, *};
use nsh_base::nav_page;
use nsh_core::{Haptic, element::header::HeaderItem, prelude::*};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

fn status_label(status: ChannelAccountStatus) -> &'static str {
    match status {
        ChannelAccountStatus::Connected => "Connected",
        ChannelAccountStatus::Connecting => "Connecting",
        ChannelAccountStatus::Disconnected => "Disconnected",
        ChannelAccountStatus::AuthError => "Auth error",
        ChannelAccountStatus::RateLimited => "Rate limited",
    }
}

fn resolve_target_host(ui: Ui, entity_id: Option<&str>) -> String {
    let hosts = ui.hosts.get_untracked();
    ui.snapshot.with_untracked(|s| {
        if let Some(eid) = entity_id.map(str::trim).filter(|s| !s.is_empty()) {
            let direct = s.host_of(eid);
            if direct != "local" || s.entity_hosts.contains_key(eid) {
                return direct.to_owned();
            }
            if let Some((host, _)) = canban_types::split_qualified_host_id(eid)
                && !host.is_empty()
            {
                return host.to_owned();
            }
            if let Some(b) = s.channel_bindings.iter().find(|b| b.id == eid) {
                let bh = s.host_of(&b.bot_id);
                if bh != "local" {
                    return bh.to_owned();
                }
                let ah = s.host_of(&b.account_id);
                if ah != "local" {
                    return ah.to_owned();
                }
            }
            if let Some(acc) = s.channel_accounts.iter().find(|a| a.id == eid) {
                let bh = s.host_of(&acc.default_bot_id);
                if bh != "local" {
                    return bh.to_owned();
                }
            }
            if let Some(p) = s.channel_pairings.iter().find(|p| p.id == eid) {
                let ah = s.host_of(&p.account_id);
                if ah != "local" {
                    return ah.to_owned();
                }
            }
        }
        let op = crate::chats::state::operating_host_id(&hosts, s);
        if op.is_empty() {
            "local".to_owned()
        } else {
            op
        }
    })
}

#[derive(Clone, Copy)]
struct ChannelCredSignals {
    bot_token: Signal<String>,
    bot_token_revealed: Signal<bool>,
    app_id: Signal<String>,
    app_token: Signal<String>,
    app_token_revealed: Signal<bool>,
    app_secret: Signal<String>,
    app_secret_revealed: Signal<bool>,
}

impl ChannelCredSignals {
    fn new() -> Self {
        Self {
            bot_token: signal(String::new()),
            bot_token_revealed: signal(false),
            app_id: signal(String::new()),
            app_token: signal(String::new()),
            app_token_revealed: signal(false),
            app_secret: signal(String::new()),
            app_secret_revealed: signal(false),
        }
    }

    fn scrub(self) {
        let _ = self.bot_token.try_set(String::new());
        let _ = self.bot_token_revealed.try_set(false);
        let _ = self.app_id.try_set(String::new());
        let _ = self.app_token.try_set(String::new());
        let _ = self.app_token_revealed.try_set(false);
        let _ = self.app_secret.try_set(String::new());
        let _ = self.app_secret_revealed.try_set(false);
    }

    fn build_required_params(
        self,
        platform: ChannelPlatform,
    ) -> Result<Map<String, Value>, &'static str> {
        let mut map = Map::new();
        map.insert("platform".to_owned(), json!(platform.as_str()));
        match platform {
            ChannelPlatform::Telegram | ChannelPlatform::Discord => {
                let tok = self.bot_token.get_untracked().trim().to_owned();
                if tok.is_empty() {
                    return Err("Bot token is required");
                }
                map.insert("bot_token".to_owned(), json!(tok));
            }
            ChannelPlatform::Slack => {
                let tok = self.bot_token.get_untracked().trim().to_owned();
                let app_tok = self.app_token.get_untracked().trim().to_owned();
                if tok.is_empty() {
                    return Err("Slack bot token (xoxb-…) is required");
                }
                if app_tok.is_empty() {
                    return Err("Slack app token (xapp-…) is required");
                }
                map.insert("bot_token".to_owned(), json!(tok));
                map.insert("app_token".to_owned(), json!(app_tok));
            }
            ChannelPlatform::Feishu => {
                let aid = self.app_id.get_untracked().trim().to_owned();
                let sec = self.app_secret.get_untracked().trim().to_owned();
                if aid.is_empty() {
                    return Err("Feishu App ID (cli_…) is required");
                }
                if sec.is_empty() {
                    return Err("Feishu App Secret is required");
                }
                map.insert("app_id".to_owned(), json!(aid));
                map.insert("app_secret".to_owned(), json!(sec));
            }
        }
        Ok(map)
    }

    fn build_update_params(
        self,
        account_id: &str,
        platform: ChannelPlatform,
    ) -> Result<Map<String, Value>, &'static str> {
        let mut map = Map::new();
        map.insert("account_id".to_owned(), json!(account_id));
        map.insert("platform".to_owned(), json!(platform.as_str()));
        let mut any = false;
        match platform {
            ChannelPlatform::Telegram | ChannelPlatform::Discord => {
                let tok = self.bot_token.get_untracked().trim().to_owned();
                if !tok.is_empty() {
                    map.insert("bot_token".to_owned(), json!(tok));
                    any = true;
                }
            }
            ChannelPlatform::Slack => {
                let tok = self.bot_token.get_untracked().trim().to_owned();
                if !tok.is_empty() {
                    map.insert("bot_token".to_owned(), json!(tok));
                    any = true;
                }
                let app_tok = self.app_token.get_untracked().trim().to_owned();
                if !app_tok.is_empty() {
                    map.insert("app_token".to_owned(), json!(app_tok));
                    any = true;
                }
            }
            ChannelPlatform::Feishu => {
                let aid = self.app_id.get_untracked().trim().to_owned();
                if !aid.is_empty() {
                    map.insert("app_id".to_owned(), json!(aid));
                    any = true;
                }
                let sec = self.app_secret.get_untracked().trim().to_owned();
                if !sec.is_empty() {
                    map.insert("app_secret".to_owned(), json!(sec));
                    any = true;
                }
            }
        }
        if !any {
            return Err("Enter at least one credential field to update");
        }
        Ok(map)
    }
}

fn cred_label(label_text: &'static str) -> Text {
    text(label_text)
        .text_size(px(12.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(MUTED)
}

fn masked_secret_row(
    value: Signal<String>,
    revealed: Signal<bool>,
    placeholder: &'static str,
    a11y_toggle: &'static str,
) -> View {
    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(
            nsh_base::input()
                .value(move || value.get())
                .on_change(move |v: &str| value.set(v.to_owned()))
                .masked(move || !revealed.get())
                .placeholder(placeholder)
                .flex_1()
                .min_w(px(0.))
                .min_h(px(46.))
                .px_3p5()
                .py_0()
                .rounded(px(12.))
                .bg(INSET)
                .border_1()
                .border_color(BORDER)
                .font_family(MONO_FONT)
                .text_size(px(MOBILE_BODY))
                .text_color(TEXT)
                .focus(|s| s.border_color(ACCENT)),
        )
        .child(
            press_target()
                .w(px(44.))
                .h(px(44.))
                .min_w(px(44.))
                .min_h(px(44.))
                .rounded(px(10.))
                .bg(INSET)
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .active(|s| s.opacity(0.72))
                .accessibility_label(Some(SharedString::from(a11y_toggle)))
                .child(dynamic(move || {
                    let color = if revealed.get() { ACCENT } else { MUTED };
                    icon_tinted(Icon::Eye, color).w(px(18.)).h(px(18.))
                }))
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    revealed.update(|r| *r = !*r);
                }),
        )
}

fn plain_cred_row(value: Signal<String>, placeholder: &'static str) -> View {
    view().w_full().min_w(px(0.)).overflow_hidden().child(
        nsh_base::input()
            .value(move || value.get())
            .on_change(move |v: &str| value.set(v.to_owned()))
            .placeholder(placeholder)
            .w_full()
            .min_w(px(0.))
            .min_h(px(46.))
            .px_3p5()
            .py_0()
            .rounded(px(12.))
            .bg(INSET)
            .border_1()
            .border_color(BORDER)
            .font_family(MONO_FONT)
            .text_size(px(MOBILE_BODY))
            .text_color(TEXT)
            .focus(|s| s.border_color(ACCENT)),
    )
}

fn platform_selector(
    platform: Signal<ChannelPlatform>,
    on_switch: impl Fn() + Copy + 'static,
) -> View {
    const PLATFORMS: [ChannelPlatform; 4] = [
        ChannelPlatform::Telegram,
        ChannelPlatform::Discord,
        ChannelPlatform::Slack,
        ChannelPlatform::Feishu,
    ];
    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(48.))
        .p_0p5()
        .rounded(px(10.))
        .bg(INSET)
        .flex_row()
        .items_center()
        .gap_0p5()
        .children(PLATFORMS.into_iter().map(move |plat| {
            let active = move || platform.get() == plat;
            press_target()
                .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                .flex_1()
                .min_w(px(44.))
                .min_h(px(44.))
                .h_full()
                .rounded(px(8.))
                .items_center()
                .justify_center()
                .accessibility_label(Some(SharedString::from(plat.display_name())))
                .bg(move || {
                    if active() {
                        ACCENT_FILL.resolve()
                    } else {
                        CLEAR.resolve()
                    }
                })
                .active(|s| s.opacity(0.72).scale(0.97))
                .child(dynamic(move || {
                    let color = if active() { ON_ACCENT } else { MUTED };
                    icon_tinted(channel_platform_icon(plat), color)
                        .w(px(20.))
                        .h(px(20.))
                }))
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    if platform.get_untracked() != plat {
                        platform.set(plat);
                        on_switch();
                    }
                })
        }))
}

fn platform_cred_fields(
    platform: Signal<ChannelPlatform>,
    creds: ChannelCredSignals,
) -> impl IntoElement {
    dynamic(move || match platform.get() {
        ChannelPlatform::Telegram => view()
            .w_full()
            .min_w(px(0.))
            .gap_1p5()
            .child(cred_label("Bot Token"))
            .child(masked_secret_row(
                creds.bot_token,
                creds.bot_token_revealed,
                "Bot token…",
                "Toggle bot token visibility",
            ))
            .into_element(),
        ChannelPlatform::Discord => view()
            .w_full()
            .min_w(px(0.))
            .gap_1p5()
            .child(cred_label("Bot Token"))
            .child(masked_secret_row(
                creds.bot_token,
                creds.bot_token_revealed,
                "Discord bot token…",
                "Toggle bot token visibility",
            ))
            .into_element(),
        ChannelPlatform::Slack => view()
            .w_full()
            .min_w(px(0.))
            .gap_2()
            .child(
                view()
                    .w_full()
                    .min_w(px(0.))
                    .gap_1p5()
                    .child(cred_label("Bot Token"))
                    .child(masked_secret_row(
                        creds.bot_token,
                        creds.bot_token_revealed,
                        "xoxb-…",
                        "Toggle bot token visibility",
                    )),
            )
            .child(
                view()
                    .w_full()
                    .min_w(px(0.))
                    .gap_1p5()
                    .child(cred_label("App Token"))
                    .child(masked_secret_row(
                        creds.app_token,
                        creds.app_token_revealed,
                        "xapp-…",
                        "Toggle app token visibility",
                    )),
            )
            .into_element(),
        ChannelPlatform::Feishu => view()
            .w_full()
            .min_w(px(0.))
            .gap_2()
            .child(
                view()
                    .w_full()
                    .min_w(px(0.))
                    .gap_1p5()
                    .child(cred_label("App ID"))
                    .child(plain_cred_row(creds.app_id, "cli_…")),
            )
            .child(
                view()
                    .w_full()
                    .min_w(px(0.))
                    .gap_1p5()
                    .child(cred_label("App Secret"))
                    .child(masked_secret_row(
                        creds.app_secret,
                        creds.app_secret_revealed,
                        "App secret…",
                        "Toggle app secret visibility",
                    )),
            )
            .into_element(),
    })
}

fn policy_chip_row<T: Copy + PartialEq + 'static>(
    label_text: &'static str,
    options: &'static [(&'static str, T)],
    selected: Signal<T>,
) -> View {
    view()
        .w_full()
        .min_w(px(0.))
        .gap_1p5()
        .child(
            text(label_text)
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(MUTED),
        )
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .flex_wrap()
                .gap_1p5()
                .children(options.iter().map(move |(title, val)| {
                    let v = *val;
                    let active = move || selected.get() == v;
                    press_target()
                        .min_h(px(44.))
                        .min_w(px(44.))
                        .px_3()
                        .rounded(px(10.))
                        .bg(move || {
                            if active() {
                                ACCENT_FILL.resolve()
                            } else {
                                INSET.resolve()
                            }
                        })
                        .items_center()
                        .justify_center()
                        .active(|s| s.opacity(0.72))
                        .child(
                            text(*title)
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(move || {
                                    if active() {
                                        ON_ACCENT.resolve()
                                    } else {
                                        TEXT.resolve()
                                    }
                                }),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            selected.set(v);
                        })
                })),
        )
}

// ---------------------------------------------------------------------------
// Sheet: Bind Channel (`MobileSheet::BindChannel(bot_id)`)
// ---------------------------------------------------------------------------

pub(crate) fn bind_channel_sheet_body(
    ui: Ui,
    state: MobileState,
    bot_id: String,
) -> impl IntoElement {
    let bot_host = resolve_target_host(ui, Some(&bot_id));
    let initial_accounts = ui
        .snapshot
        .with_untracked(|s| crate::chats::channel_state::channel_accounts_for_host(s, &bot_host));
    let default_tab = if initial_accounts.is_empty() { 1 } else { 0 };
    let initial_selected = initial_accounts
        .first()
        .map(|a| a.id.clone())
        .unwrap_or_default();

    let source_tab = signal(default_tab);
    let selected_account_id = signal(initial_selected);
    let platform = signal(ChannelPlatform::Telegram);
    let creds = ChannelCredSignals::new();
    let verifying = signal(false);
    let verified_handle: Signal<Option<String>> = signal(None);
    let verified_name: Signal<Option<String>> = signal(None);
    let verify_error = signal(String::new());

    let dm_scope = signal(DmScope::UnifiedMain);
    let dm_policy = signal(DmPolicy::Pairing);
    let group_policy = signal(GroupPolicy::Allowlist);
    let group_trigger = signal(GroupTrigger::MentionOnly);
    let group_sender = signal(GroupSenderPolicy::OwnerOnly);

    let submitting = signal(false);
    let submit_error = signal(String::new());

    let bot_host_accounts = bot_host.clone();
    let accounts_memo = computed(move || {
        ui.snapshot
            .with(|s| crate::chats::channel_state::channel_accounts_for_host(s, &bot_host_accounts))
    });
    let bot_host_meta = bot_host.clone();
    let host_badge_memo = computed(move || {
        let hosts = ui.hosts.get();
        ui.snapshot.with(|s| {
            let is_multi = crate::chats::state::is_multi_host_workspace(s, &hosts);
            let name = crate::chats::state::resolve_host_display_name(s, &hosts, &bot_host_meta);
            let offline = crate::chats::state::is_host_offline(s, &hosts, &bot_host_meta);
            (is_multi, name, offline)
        })
    });

    let bot_host_verify = bot_host.clone();
    let on_verify = move |_: &()| {
        if verifying.get_untracked() {
            return;
        }
        let plat = platform.get_untracked();
        let mut params_map = match creds.build_required_params(plat) {
            Ok(m) => m,
            Err(msg) => {
                verify_error.set(msg.to_owned());
                return;
            }
        };
        let target_host = bot_host_verify.clone();
        if !target_host.is_empty() {
            params_map.insert("host_id".to_owned(), json!(&target_host));
        }
        verifying.set(true);
        verify_error.set(String::new());
        verified_handle.set(None);
        verified_name.set(None);

        ui.spawn(async move {
            let route_host = (!target_host.is_empty()).then_some(target_host.as_str());
            let res = ui
                .call_routed_async(
                    "channel.account.verify",
                    Value::Object(params_map),
                    route_host,
                )
                .await;
            let _ = verifying.try_set(false);
            match res {
                Ok(val) => {
                    let handle = val["bot_username"]
                        .as_str()
                        .map(|s| s.trim_start_matches('@').to_owned())
                        .filter(|s| !s.is_empty());
                    let display = val["display_name"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let _ = verified_handle.try_set(handle.or_else(|| display.clone()));
                    let _ = verified_name.try_set(display);
                }
                Err(err) => {
                    let _ = verify_error.try_set(err.to_string());
                }
            }
        });
    };

    let bid_submit = bot_id.clone();
    let bot_host_bind = bot_host;
    let on_bind = move |_: &()| {
        if submitting.get_untracked() {
            return;
        }
        let policy = ChannelPolicyConfig {
            dm_scope: dm_scope.get_untracked(),
            dm_policy: dm_policy.get_untracked(),
            group_policy: group_policy.get_untracked(),
            group_trigger: group_trigger.get_untracked(),
            group_sender_policy: group_sender.get_untracked(),
            ..ChannelPolicyConfig::default()
        };
        let policy_json = serde_json::to_value(&policy).unwrap_or_default();
        let tab = source_tab.get_untracked();
        let target_bot_id = bid_submit.clone();
        let target_host = bot_host_bind.clone();

        if tab == 0 {
            let account_id = selected_account_id.get_untracked().trim().to_owned();
            if account_id.is_empty() {
                submit_error.set("Select a channel account".to_owned());
                return;
            }
            submitting.set(true);
            submit_error.set(String::new());
            let mut params = json!({
                "account_id": account_id,
                "bot_id": target_bot_id,
                "kind": "account",
                "policy_override": policy_json,
            });
            if !target_host.is_empty() {
                params["host_id"] = json!(&target_host);
            }
            ui.spawn(async move {
                let route_host = (!target_host.is_empty()).then_some(target_host.as_str());
                let res = ui
                    .call_routed_async("channel.binding.upsert", params, route_host)
                    .await;
                let _ = submitting.try_set(false);
                match res {
                    Ok(val) => {
                        ui.record_committed_write("channel.binding.upsert", &val, &target_host);
                        crate::presenter::refresh(ui);
                        state.open_sheet(MobileSheet::BotSettings(target_bot_id));
                    }
                    Err(err) => {
                        let msg = format!("{err:#}");
                        let _ = submit_error.try_set(msg.clone());
                        ui.notify_error(format!("Failed to bind channel: {msg}"));
                    }
                }
            });
        } else {
            let plat = platform.get_untracked();
            let mut create_map = match creds.build_required_params(plat) {
                Ok(m) => m,
                Err(msg) => {
                    submit_error.set(msg.to_owned());
                    return;
                }
            };
            let account_name = verified_handle
                .get_untracked()
                .map(|h| format!("@{}", h.trim_start_matches('@')))
                .or_else(|| verified_name.get_untracked())
                .unwrap_or_else(|| plat.display_name().to_owned());
            create_map.insert("name".to_owned(), json!(account_name));
            create_map.insert("default_bot_id".to_owned(), json!(target_bot_id));
            create_map.insert("policy".to_owned(), policy_json.clone());
            create_map.insert("verify".to_owned(), json!(true));
            if !target_host.is_empty() {
                create_map.insert("host_id".to_owned(), json!(&target_host));
            }

            // Scrub secret inputs immediately on submit.
            creds.scrub();
            submitting.set(true);
            submit_error.set(String::new());
            ui.spawn(async move {
                let route_host = (!target_host.is_empty()).then_some(target_host.as_str());
                let create_res = ui
                    .call_routed_async(
                        "channel.account.create",
                        Value::Object(create_map),
                        route_host,
                    )
                    .await;
                match create_res {
                    Ok(val) => {
                        ui.record_committed_write("channel.account.create", &val, &target_host);
                        let Some(account_id) = val["account"]["id"].as_str().map(str::to_owned)
                        else {
                            let _ = submitting.try_set(false);
                            let _ = submit_error.try_set("Account created without ID".to_owned());
                            crate::presenter::refresh(ui);
                            ui.notify_error("Account created without ID");
                            return;
                        };
                        let mut bind_params = json!({
                            "account_id": account_id,
                            "bot_id": target_bot_id,
                            "kind": "account",
                            "policy_override": policy_json,
                        });
                        if !target_host.is_empty() {
                            bind_params["host_id"] = json!(&target_host);
                        }
                        let bind_res = ui
                            .call_routed_async("channel.binding.upsert", bind_params, route_host)
                            .await;
                        let _ = submitting.try_set(false);
                        match bind_res {
                            Ok(bind_val) => {
                                ui.record_committed_write(
                                    "channel.binding.upsert",
                                    &bind_val,
                                    &target_host,
                                );
                                crate::presenter::refresh(ui);
                                state.open_sheet(MobileSheet::BotSettings(target_bot_id));
                            }
                            Err(err) => {
                                crate::presenter::refresh(ui);
                                let msg = format!("{err:#}");
                                let _ = submit_error.try_set(msg.clone());
                                ui.notify_error(format!("Failed to bind channel: {msg}"));
                            }
                        }
                    }
                    Err(err) => {
                        let msg = format!("{err:#}");
                        let _ = submitting.try_set(false);
                        let _ = submit_error.try_set(msg.clone());
                        ui.notify_error(format!("Failed to create channel account: {msg}"));
                    }
                }
            });
        }
    };

    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .gap_3p5()
        .child(dynamic(move || {
            let (is_multi, host_name, offline) = host_badge_memo.get();
            if !is_multi {
                return view().into_element();
            }
            view()
                .w_full()
                .min_w(px(0.))
                .py_0p5()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(cred_label("Machine"))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .min_w(px(0.))
                        .child(
                            view()
                                .w(px(6.))
                                .h(px(6.))
                                .rounded_full()
                                .bg(if offline { MUTED } else { SUCCESS })
                                .flex_shrink_0(),
                        )
                        .child(
                            text(host_name)
                                .text_size(px(13.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if offline { MUTED } else { TEXT })
                                .truncate(),
                        ),
                )
                .into_element()
        }))
        .child(mobile_segmented_control(
            &["Existing", "New Account"],
            move || source_tab.get(),
            move |idx| {
                if source_tab.get_untracked() != idx {
                    creds.scrub();
                    verified_handle.set(None);
                    verified_name.set(None);
                    verify_error.set(String::new());
                }
                source_tab.set(idx);
                submit_error.set(String::new());
            },
        ))
        .child(dynamic(move || {
            if source_tab.get() == 0 {
                let accounts = accounts_memo.get();
                if accounts.is_empty() {
                    return view()
                        .w_full()
                        .py_3()
                        .gap_2()
                        .child(mobile_footnote("No accounts configured"))
                        .child(
                            view().flex_row().child(
                                mobile_inline_button("Setup docs ↗", Variant::Quiet, move |_| {
                                    crate::links::open(ui, channel_docs_url(None));
                                })
                                .min_h(px(44.))
                                .min_w(px(44.)),
                            ),
                        )
                        .into_element();
                }
                let cur = selected_account_id.get();
                let mut list = view().w_full().min_w(px(0.));
                let total = accounts.len();
                for (idx, acc) in accounts.into_iter().enumerate() {
                    let is_sel = acc.id == cur;
                    let aid = acc.id.clone();
                    let label = acc
                        .bot_username
                        .as_deref()
                        .map(|u| format!("@{}", u.trim_start_matches('@')))
                        .unwrap_or_else(|| acc.name.clone());
                    let platform_icon = channel_platform_icon(acc.platform);
                    let row = press_target()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(48.))
                        .py_2()
                        .px_2()
                        .rounded(px(8.))
                        .bg(if is_sel { INSET } else { CLEAR })
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .active(|s| s.opacity(0.72))
                        .child(
                            view()
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    view()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .rounded_full()
                                        .bg(account_status_color(acc.status))
                                        .flex_shrink_0(),
                                )
                                .child(
                                    icon_tinted(platform_icon, TEXT)
                                        .w(px(16.))
                                        .h(px(16.))
                                        .flex_shrink_0(),
                                )
                                .child(
                                    text(label)
                                        .text_size(px(MOBILE_SUBHEAD))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(TEXT)
                                        .truncate()
                                        .min_w(px(0.)),
                                ),
                        )
                        .children(is_sel.then(|| {
                            icon_tinted(Icon::Check, ACCENT)
                                .w(px(16.))
                                .h(px(16.))
                                .flex_shrink_0()
                        }))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            selected_account_id.set(aid.clone());
                        });
                    list = list.child(row);
                    if idx + 1 < total {
                        list = list.child(hairline_divider());
                    }
                }
                list = list.child(
                    view().pt_1().flex_row().justify_end().child(
                        mobile_inline_button("Setup docs ↗", Variant::Quiet, move |_| {
                            crate::links::open(ui, channel_docs_url(None));
                        })
                        .min_h(px(44.))
                        .min_w(px(44.)),
                    ),
                );
                list.into_element()
            } else {
                let verify_cb = on_verify.clone();
                view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .gap_2p5()
                    .child(platform_selector(platform, move || {
                        creds.scrub();
                        verified_handle.set(None);
                        verified_name.set(None);
                        verify_error.set(String::new());
                        submit_error.set(String::new());
                    }))
                    .child(platform_cred_fields(platform, creds))
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                mobile_inline_button(
                                    move || {
                                        if verifying.get() {
                                            "Verifying…"
                                        } else {
                                            "Verify"
                                        }
                                    },
                                    Variant::Secondary,
                                    verify_cb,
                                )
                                .min_h(px(44.))
                                .min_w(px(44.))
                                .disabled(move || verifying.get()),
                            )
                            .child(
                                mobile_inline_button(
                                    move || format!("{} docs ↗", platform.get().display_name()),
                                    Variant::Quiet,
                                    move |_| {
                                        crate::links::open(
                                            ui,
                                            channel_docs_url(Some(platform.get_untracked())),
                                        );
                                    },
                                )
                                .min_h(px(44.))
                                .min_w(px(44.)),
                            )
                            .child(dynamic(move || {
                                if let Some(handle) = verified_handle.get() {
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .min_w(px(0.))
                                        .child(
                                            view()
                                                .w(px(6.))
                                                .h(px(6.))
                                                .rounded_full()
                                                .bg(SUCCESS)
                                                .flex_shrink_0(),
                                        )
                                        .child(
                                            text(format!(
                                                "@{} · Verified",
                                                handle.trim_start_matches('@')
                                            ))
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(SUCCESS)
                                            .truncate()
                                            .min_w(px(0.)),
                                        )
                                        .into_element()
                                } else {
                                    view().into_element()
                                }
                            })),
                    )
                    .child(when(
                        move || !verify_error.with(|e| e.is_empty()),
                        move || {
                            text(move || verify_error.get())
                                .text_size(px(12.5))
                                .text_color(DANGER)
                        },
                    ))
                    .into_element()
            }
        }))
        .child(hairline_divider())
        .child(policy_chip_row(
            "DM Scope",
            &[
                ("Unified", DmScope::UnifiedMain),
                ("Isolated", DmScope::PerPeer),
            ],
            dm_scope,
        ))
        .child(policy_chip_row(
            "DM Policy",
            &[
                ("Pairing", DmPolicy::Pairing),
                ("Allowlist", DmPolicy::Allowlist),
                ("Open", DmPolicy::Open),
            ],
            dm_policy,
        ))
        .child(policy_chip_row(
            "Group",
            &[
                ("Allowlist", GroupPolicy::Allowlist),
                ("Open", GroupPolicy::Open),
            ],
            group_policy,
        ))
        .child(policy_chip_row(
            "Trigger",
            &[
                ("Mention only", GroupTrigger::MentionOnly),
                ("Always", GroupTrigger::Always),
            ],
            group_trigger,
        ))
        .child(policy_chip_row(
            "Sender",
            &[
                ("Owner", GroupSenderPolicy::OwnerOnly),
                ("Allowlist", GroupSenderPolicy::Allowlist),
                ("Approval", GroupSenderPolicy::EveryoneUntrusted),
            ],
            group_sender,
        ))
        .child(when(
            move || !submit_error.with(|e| e.is_empty()),
            move || {
                text(move || submit_error.get())
                    .text_size(px(13.))
                    .text_color(DANGER)
            },
        ))
        .child(
            mobile_button(
                move || {
                    if submitting.get() {
                        "Binding…"
                    } else {
                        "Bind"
                    }
                },
                Variant::Primary,
                on_bind,
            )
            .min_h(px(44.))
            .disabled(move || submitting.get()),
        )
}

// ---------------------------------------------------------------------------
// Screen: Channels (`MobileRoute::Channels` pushed from Settings -> Channels)
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq)]
struct ChannelsScreenModel {
    is_multi_host: bool,
    accounts: Vec<(ChannelAccountSummary, String)>,
    pending_pairings: Vec<(PairingRequest, Option<String>, String)>,
}

fn build_channels_screen_model(ui: Ui) -> ChannelsScreenModel {
    let hosts = ui.hosts.get();
    ui.snapshot.with(|s| {
        let is_multi_host = crate::chats::state::is_multi_host_workspace(s, &hosts);
        let mut raw_accounts = s.channel_accounts.clone();
        raw_accounts.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let accounts: Vec<(ChannelAccountSummary, String)> = raw_accounts
            .into_iter()
            .map(|a| {
                let host_id = s.host_of(&a.id);
                let host_name = crate::chats::state::resolve_host_display_name(s, &hosts, host_id);
                (a, host_name)
            })
            .collect();
        let pending_pairings = s
            .channel_pairings
            .iter()
            .filter(|p| p.status == PairingStatus::Pending)
            .map(|p| {
                let p_host = s.host_of(&p.id);
                let host_name = crate::chats::state::resolve_host_display_name(s, &hosts, p_host);
                let handle = s
                    .channel_accounts
                    .iter()
                    .find(|a| {
                        crate::chats::state::channel_account_belongs_to_host(s, a, p_host)
                            && (a.id == p.account_id
                                || crate::chats::state::strip_host_prefix(&a.id)
                                    == crate::chats::state::strip_host_prefix(&p.account_id))
                    })
                    .and_then(|a| a.bot_username.clone());
                (p.clone(), handle, host_name)
            })
            .collect();
        ChannelsScreenModel {
            is_multi_host,
            accounts,
            pending_pairings,
        }
    })
}

pub(crate) fn screen(ui: Ui, state: MobileState) -> impl IntoElement {
    let model = computed(move || build_channels_screen_model(ui));
    let add_open = signal(false);
    let add_host = signal(resolve_target_host(ui, None));
    let add_platform = signal(ChannelPlatform::Telegram);
    let add_creds = ChannelCredSignals::new();
    let verifying = signal(false);
    let verified_handle: Signal<Option<String>> = signal(None);
    let verified_name: Signal<Option<String>> = signal(None);
    let add_busy = signal(false);
    let add_error = signal(String::new());

    let target_hosts_memo = computed(move || {
        let hosts = ui.hosts.get();
        ui.snapshot.with(|s| {
            let is_multi = crate::chats::state::is_multi_host_workspace(s, &hosts);
            let ordered = if is_multi {
                crate::chats::state::ordered_target_hosts(s, &hosts)
                    .into_iter()
                    .map(|h| {
                        let offline = crate::chats::state::is_host_offline(s, &hosts, &h.id);
                        let label =
                            crate::chats::state::resolve_host_display_name(s, &hosts, &h.id);
                        (h.id, label, offline)
                    })
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            (is_multi, ordered)
        })
    });

    let editing_account_id: Signal<Option<String>> = signal(None);
    let edit_platform = signal(ChannelPlatform::Telegram);
    let edit_creds = ChannelCredSignals::new();
    let edit_busy = signal(false);
    let edit_error = signal(String::new());

    let busy_ids: Signal<BTreeSet<String>> = signal(BTreeSet::new());
    let action_error = signal(String::new());

    let on_verify = move |_: &()| {
        if verifying.get_untracked() {
            return;
        }
        let plat = add_platform.get_untracked();
        let mut params_map = match add_creds.build_required_params(plat) {
            Ok(m) => m,
            Err(msg) => {
                add_error.set(msg.to_owned());
                return;
            }
        };
        let target_host = add_host.get_untracked().trim().to_owned();
        if !target_host.is_empty() {
            params_map.insert("host_id".to_owned(), json!(&target_host));
        }
        verifying.set(true);
        add_error.set(String::new());
        verified_handle.set(None);
        verified_name.set(None);
        ui.spawn(async move {
            let route_host = (!target_host.is_empty()).then_some(target_host.as_str());
            let res = ui
                .call_routed_async(
                    "channel.account.verify",
                    Value::Object(params_map),
                    route_host,
                )
                .await;
            let _ = verifying.try_set(false);
            match res {
                Ok(val) => {
                    let handle = val["bot_username"]
                        .as_str()
                        .map(|s| s.trim_start_matches('@').to_owned())
                        .filter(|s| !s.is_empty());
                    let display = val["display_name"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let _ = verified_handle.try_set(handle.or_else(|| display.clone()));
                    let _ = verified_name.try_set(display);
                }
                Err(err) => {
                    let _ = add_error.try_set(err.to_string());
                }
            }
        });
    };

    let on_add_account = move |_: &()| {
        if add_busy.get_untracked() {
            return;
        }
        let plat = add_platform.get_untracked();
        let mut create_map = match add_creds.build_required_params(plat) {
            Ok(m) => m,
            Err(msg) => {
                add_error.set(msg.to_owned());
                return;
            }
        };
        let target_host = add_host.get_untracked().trim().to_owned();
        let hosts = ui.hosts.get_untracked();
        let offline = ui.snapshot.with_untracked(|s| {
            !target_host.is_empty() && crate::chats::state::is_host_offline(s, &hosts, &target_host)
        });
        if offline {
            add_error.set("Selected machine is offline".to_owned());
            return;
        }
        let account_name = verified_handle
            .get_untracked()
            .map(|h| format!("@{}", h.trim_start_matches('@')))
            .or_else(|| verified_name.get_untracked())
            .unwrap_or_else(|| plat.display_name().to_owned());
        create_map.insert("name".to_owned(), json!(account_name));
        create_map.insert("default_bot_id".to_owned(), json!(MAIN_BOT_ID));
        create_map.insert("verify".to_owned(), json!(true));
        if !target_host.is_empty() {
            create_map.insert("host_id".to_owned(), json!(&target_host));
        }

        // Scrub secret inputs immediately on submit.
        add_creds.scrub();
        add_busy.set(true);
        add_error.set(String::new());
        ui.spawn(async move {
            let route_host = (!target_host.is_empty()).then_some(target_host.as_str());
            let res = ui
                .call_routed_async(
                    "channel.account.create",
                    Value::Object(create_map),
                    route_host,
                )
                .await;
            let _ = add_busy.try_set(false);
            match res {
                Ok(val) => {
                    ui.record_committed_write("channel.account.create", &val, &target_host);
                    let _ = verified_handle.try_set(None);
                    let _ = verified_name.try_set(None);
                    let _ = add_open.try_set(false);
                    crate::presenter::refresh(ui);
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    let _ = add_error.try_set(msg.clone());
                    ui.notify_error(format!("Failed to add channel account: {msg}"));
                }
            }
        });
    };

    let on_save_edit = move |_: &()| {
        if edit_busy.get_untracked() {
            return;
        }
        let Some(aid) = editing_account_id.get_untracked() else {
            return;
        };
        let plat = edit_platform.get_untracked();
        let mut update_map = match edit_creds.build_update_params(&aid, plat) {
            Ok(m) => m,
            Err(msg) => {
                edit_error.set(msg.to_owned());
                return;
            }
        };
        // Scrub secret inputs immediately on submit.
        edit_creds.scrub();
        edit_busy.set(true);
        edit_error.set(String::new());
        let target_host = resolve_target_host(ui, Some(&aid));
        if !target_host.is_empty() {
            update_map.insert("host_id".to_owned(), json!(&target_host));
        }
        ui.spawn(async move {
            let route_host = (!target_host.is_empty()).then_some(target_host.as_str());
            let res = ui
                .call_routed_async(
                    "channel.account.update",
                    Value::Object(update_map),
                    route_host,
                )
                .await;
            let _ = edit_busy.try_set(false);
            match res {
                Ok(val) => {
                    ui.record_committed_write("channel.account.update", &val, &target_host);
                    let _ = editing_account_id.try_set(None);
                    crate::presenter::refresh(ui);
                    ui.notify("Channel credentials updated");
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    let _ = edit_error.try_set(msg.clone());
                    ui.notify_error(format!("Failed to update channel account: {msg}"));
                }
            }
        });
    };

    let body = view()
        .size_full()
        .flex_col()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(
            scroll().flex_1().min_h(px(0.)).child(
                view()
                    .w_full()
                    .min_w(px(0.))
                    .pt_2()
                    .pb(move || px(safe_area().bottom.0.max(40.)))
                    .gap_5()
                    .child(when(
                        move || add_open.get(),
                        move || {
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .px_4()
                                .py_3()
                                .gap_2p5()
                                .border_b_1()
                                .border_color(BORDER)
                                .child(
                                    view()
                                        .w_full()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .child(mobile_title("Add Channel"))
                                        .child(
                                            press_target()
                                                .w(px(44.))
                                                .h(px(44.))
                                                .min_w(px(44.))
                                                .min_h(px(44.))
                                                .items_center()
                                                .justify_center()
                                                .active(|s| s.opacity(0.65))
                                                .accessibility_label(Some(SharedString::from(
                                                    "Close Add Channel",
                                                )))
                                                .child(
                                                    icon_tinted(Icon::Close, MUTED)
                                                        .w(px(16.))
                                                        .h(px(16.)),
                                                )
                                                .on_press(move |_: &()| {
                                                    add_creds.scrub();
                                                    verified_handle.set(None);
                                                    verified_name.set(None);
                                                    add_error.set(String::new());
                                                    add_open.set(false);
                                                }),
                                        ),
                                )
                                .child(dynamic(move || {
                                    let (is_multi, hosts) = target_hosts_memo.get();
                                    if !is_multi || hosts.is_empty() {
                                        return view().into_element();
                                    }
                                    let cur = add_host.get();
                                    let mut chips = view()
                                        .w_full()
                                        .min_w(px(0.))
                                        .flex_row()
                                        .flex_wrap()
                                        .gap_1p5();
                                    for (hid, label, offline) in hosts {
                                        let active = hid == cur;
                                        let hid_click = hid.clone();
                                        let mut chip = press_target()
                                            .min_h(px(44.))
                                            .min_w(px(44.))
                                            .px_3()
                                            .rounded(px(10.))
                                            .bg(if active { ACCENT_FILL } else { INSET })
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .active(|s| s.opacity(0.72))
                                            .child(
                                                view()
                                                    .w(px(6.))
                                                    .h(px(6.))
                                                    .rounded_full()
                                                    .bg(if offline {
                                                        MUTED
                                                    } else if active {
                                                        ON_ACCENT
                                                    } else {
                                                        SUCCESS
                                                    })
                                                    .flex_shrink_0(),
                                            )
                                            .child(
                                                text(label)
                                                    .text_size(px(13.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(if active {
                                                        ON_ACCENT
                                                    } else if offline {
                                                        MUTED
                                                    } else {
                                                        TEXT
                                                    }),
                                            );
                                        if offline {
                                            chip = chip.opacity(0.55);
                                        } else {
                                            chip = chip.on_press(move |_: &()| {
                                                trigger_haptic(Haptic::Selection);
                                                add_host.set(hid_click.clone());
                                                add_error.set(String::new());
                                            });
                                        }
                                        chips = chips.child(chip);
                                    }
                                    view()
                                        .w_full()
                                        .min_w(px(0.))
                                        .gap_1p5()
                                        .child(cred_label("Machine"))
                                        .child(chips)
                                        .into_element()
                                }))
                                .child(platform_selector(add_platform, move || {
                                    add_creds.scrub();
                                    verified_handle.set(None);
                                    verified_name.set(None);
                                    add_error.set(String::new());
                                }))
                                .child(platform_cred_fields(add_platform, add_creds))
                                .child(
                                    view()
                                        .w_full()
                                        .min_w(px(0.))
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            mobile_inline_button(
                                                move || {
                                                    if verifying.get() {
                                                        "Verifying…"
                                                    } else {
                                                        "Verify"
                                                    }
                                                },
                                                Variant::Secondary,
                                                on_verify,
                                            )
                                            .min_h(px(44.))
                                            .min_w(px(44.))
                                            .disabled(move || verifying.get()),
                                        )
                                        .child(
                                            mobile_inline_button(
                                                move || {
                                                    if add_busy.get() {
                                                        "Adding…"
                                                    } else {
                                                        "Add"
                                                    }
                                                },
                                                Variant::Primary,
                                                on_add_account,
                                            )
                                            .min_h(px(44.))
                                            .min_w(px(44.))
                                            .disabled(move || add_busy.get()),
                                        )
                                        .child(
                                            mobile_inline_button(
                                                move || {
                                                    format!(
                                                        "{} docs ↗",
                                                        add_platform.get().display_name()
                                                    )
                                                },
                                                Variant::Quiet,
                                                move |_| {
                                                    crate::links::open(
                                                        ui,
                                                        channel_docs_url(Some(
                                                            add_platform.get_untracked(),
                                                        )),
                                                    );
                                                },
                                            )
                                            .min_h(px(44.))
                                            .min_w(px(44.)),
                                        )
                                        .child(dynamic(move || {
                                            if let Some(handle) = verified_handle.get() {
                                                view()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .min_w(px(0.))
                                                    .child(
                                                        view()
                                                            .w(px(6.))
                                                            .h(px(6.))
                                                            .rounded_full()
                                                            .bg(SUCCESS)
                                                            .flex_shrink_0(),
                                                    )
                                                    .child(
                                                        text(format!(
                                                            "@{} · Verified",
                                                            handle.trim_start_matches('@')
                                                        ))
                                                        .text_size(px(13.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(SUCCESS)
                                                        .truncate()
                                                        .min_w(px(0.)),
                                                    )
                                                    .into_element()
                                            } else {
                                                view().into_element()
                                            }
                                        })),
                                )
                                .child(when(
                                    move || !add_error.with(|e| e.is_empty()),
                                    move || {
                                        text(move || add_error.get())
                                            .text_size(px(12.5))
                                            .text_color(DANGER)
                                    },
                                ))
                        },
                    ))
                    .child(when(
                        move || editing_account_id.with(Option::is_some),
                        move || {
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .px_4()
                                .py_3()
                                .gap_2p5()
                                .border_b_1()
                                .border_color(BORDER)
                                .child(
                                    view()
                                        .w_full()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .child(dynamic(move || {
                                            let p = edit_platform.get();
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .gap_2()
                                                .min_w(px(0.))
                                                .child(
                                                    icon_tinted(channel_platform_icon(p), TEXT)
                                                        .w(px(18.))
                                                        .h(px(18.))
                                                        .flex_shrink_0(),
                                                )
                                                .child(
                                                    mobile_title("Update Credentials")
                                                        .truncate()
                                                        .min_w(px(0.)),
                                                )
                                        }))
                                        .child(
                                            press_target()
                                                .w(px(44.))
                                                .h(px(44.))
                                                .min_w(px(44.))
                                                .min_h(px(44.))
                                                .items_center()
                                                .justify_center()
                                                .active(|s| s.opacity(0.65))
                                                .accessibility_label(Some(SharedString::from(
                                                    "Cancel credential update",
                                                )))
                                                .child(
                                                    icon_tinted(Icon::Close, MUTED)
                                                        .w(px(16.))
                                                        .h(px(16.)),
                                                )
                                                .on_press(move |_: &()| {
                                                    edit_creds.scrub();
                                                    edit_error.set(String::new());
                                                    editing_account_id.set(None);
                                                }),
                                        ),
                                )
                                .child(platform_cred_fields(edit_platform, edit_creds))
                                .child(when(
                                    move || !edit_error.with(|e| e.is_empty()),
                                    move || {
                                        text(move || edit_error.get())
                                            .text_size(px(12.5))
                                            .text_color(DANGER)
                                    },
                                ))
                                .child(
                                    view()
                                        .w_full()
                                        .min_w(px(0.))
                                        .flex_row()
                                        .flex_wrap()
                                        .gap_2()
                                        .child(
                                            mobile_inline_button(
                                                "Cancel",
                                                Variant::Secondary,
                                                move |_| {
                                                    edit_creds.scrub();
                                                    edit_error.set(String::new());
                                                    editing_account_id.set(None);
                                                },
                                            )
                                            .min_h(px(44.))
                                            .min_w(px(44.)),
                                        )
                                        .child(
                                            mobile_inline_button(
                                                move || {
                                                    if edit_busy.get() {
                                                        "Saving…"
                                                    } else {
                                                        "Save"
                                                    }
                                                },
                                                Variant::Primary,
                                                on_save_edit,
                                            )
                                            .min_h(px(44.))
                                            .min_w(px(44.))
                                            .disabled(move || edit_busy.get()),
                                        ),
                                )
                        },
                    ))
                    .child(when(
                        move || !action_error.with(|e| e.is_empty()),
                        move || {
                            view().px_4().child(
                                text(move || action_error.get())
                                    .text_size(px(13.))
                                    .text_color(DANGER),
                            )
                        },
                    ))
                    .child(dynamic(move || {
                        let m = model.get();
                        let is_multi_host = m.is_multi_host;
                        let accounts_trailing = view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                mobile_inline_button("Docs ↗", Variant::Quiet, move |_| {
                                    crate::links::open(ui, channel_docs_url(None));
                                })
                                .min_h(px(44.))
                                .min_w(px(44.)),
                            )
                            .child(
                                mobile_inline_button(
                                    "+ Add Channel",
                                    Variant::Quiet,
                                    move |_| add_open.set(true),
                                )
                                .min_h(px(44.))
                                .min_w(px(44.)),
                            )
                            .into_element();

                        let accounts_section = if m.accounts.is_empty() {
                            view()
                                .w_full()
                                .child(
                                    view()
                                        .px_4()
                                        .child(section_header("ACCOUNTS", Some(accounts_trailing))),
                                )
                                .child(hairline_divider())
                                .child(empty_state(
                                    Icon::Inbox,
                                    Tone::Neutral,
                                    "No Channels",
                                    "",
                                    Some(
                                        mobile_inline_button(
                                            "+ Add Channel",
                                            Variant::Primary,
                                            move |_| add_open.set(true),
                                        )
                                        .min_h(px(44.))
                                        .min_w(px(44.))
                                        .into_element(),
                                    ),
                                ))
                        } else {
                            let rows: Vec<AnyElement> = m
                                .accounts
                                .into_iter()
                                .map(|(acc, host_name)| {
                                    let acc_platform = acc.platform;
                                    let platform_icon = channel_platform_icon(acc_platform);
                                    let acc_app_id = acc.app_id.clone().unwrap_or_default();
                                    let handle = acc
                                        .bot_username
                                        .as_deref()
                                        .map(|u| format!("@{}", u.trim_start_matches('@')))
                                        .unwrap_or_else(|| acc.name.clone());
                                    let st_label = status_label(acc.status);
                                    let st_color = account_status_color(acc.status);
                                    let aid_edit = acc.id.clone();
                                    let aid_test = acc.id.clone();
                                    let aid_del = acc.id.clone();
                                    let aid_busy_t = acc.id.clone();
                                    let aid_busy_d = acc.id.clone();
                                    let handle_del = handle.clone();
                                    let host_tag = (is_multi_host && !host_name.trim().is_empty())
                                        .then(|| format!("· {host_name}"));

                                    view()
                                        .w_full()
                                        .min_w(px(0.))
                                        .min_h(px(56.))
                                        .px_4()
                                        .py_2p5()
                                        .gap_2()
                                        .child(
                                            view()
                                                .w_full()
                                                .min_w(px(0.))
                                                .flex_row()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(
                                                    view()
                                                        .flex_1()
                                                        .min_w(px(0.))
                                                        .overflow_hidden()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap_2()
                                                        .child(
                                                            view()
                                                                .w(px(7.))
                                                                .h(px(7.))
                                                                .rounded_full()
                                                                .bg(st_color)
                                                                .flex_shrink_0(),
                                                        )
                                                        .child(
                                                            icon_tinted(platform_icon, TEXT)
                                                                .w(px(16.))
                                                                .h(px(16.))
                                                                .flex_shrink_0(),
                                                        )
                                                        .child(
                                                            text(handle)
                                                                .text_size(px(15.))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .text_color(TEXT)
                                                                .truncate()
                                                                .flex_shrink(1.0)
                                                                .min_w(px(0.))
                                                                .overflow_hidden(),
                                                        )
                                                        .children(host_tag.map(|tag| {
                                                            text(tag)
                                                                .text_size(px(12.5))
                                                                .text_color(MUTED)
                                                                .truncate()
                                                                .flex_shrink(0.5)
                                                                .min_w(px(0.))
                                                                .max_w(px(120.))
                                                                .overflow_hidden()
                                                        })),
                                                )
                                                .child(
                                                    text(st_label)
                                                        .text_size(px(12.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(st_color)
                                                        .flex_shrink_0(),
                                                ),
                                        )
                                        .children(acc.last_error.map(|err| {
                                            text(err)
                                                .text_size(px(12.))
                                                .text_color(DANGER)
                                                .truncate()
                                                .min_w(px(0.))
                                        }))
                                        .child(
                                            view()
                                                .w_full()
                                                .min_w(px(0.))
                                                .flex_row()
                                                .flex_wrap()
                                                .gap_2()
                                                .child(
                                                    mobile_inline_button(
                                                        "Edit",
                                                        Variant::Secondary,
                                                        move |_| {
                                                            edit_creds.scrub();
                                                            if !acc_app_id.is_empty() {
                                                                edit_creds
                                                                    .app_id
                                                                    .set(acc_app_id.clone());
                                                            }
                                                            edit_platform.set(acc_platform);
                                                            edit_error.set(String::new());
                                                            editing_account_id
                                                                .set(Some(aid_edit.clone()));
                                                        },
                                                    )
                                                    .min_h(px(44.))
                                                    .min_w(px(44.)),
                                                )
                                                .child(
                                                    mobile_inline_button(
                                                        "Test",
                                                        Variant::Secondary,
                                                        move |_| {
                                                            let id = aid_test.clone();
                                                            let target_host =
                                                                resolve_target_host(ui, Some(&id));
                                                            action_error.set(String::new());
                                                            busy_ids.update(|s| {
                                                                s.insert(id.clone());
                                                            });
                                                            let mut params =
                                                                json!({ "account_id": id });
                                                            if !target_host.is_empty() {
                                                                params["host_id"] =
                                                                    json!(&target_host);
                                                            }
                                                            ui.spawn(async move {
                                                                let route_host =
                                                                    (!target_host.is_empty())
                                                                        .then_some(
                                                                            target_host.as_str(),
                                                                        );
                                                                let res = ui
                                                                    .call_routed_async(
                                                                        "channel.account.test",
                                                                        params,
                                                                        route_host,
                                                                    )
                                                                    .await;
                                                                if let Some(mut s) =
                                                                    busy_ids.try_get()
                                                                {
                                                                    s.remove(&id);
                                                                    let _ = busy_ids.try_set(s);
                                                                }
                                                                match res {
                                                                    Ok(val) => {
                                                                        ui.record_committed_write(
                                                                            "channel.account.test",
                                                                            &val,
                                                                            &target_host,
                                                                        );
                                                                        crate::presenter::refresh(
                                                                            ui,
                                                                        );
                                                                        if val["ok"]
                                                                            .as_bool()
                                                                            .unwrap_or(false)
                                                                        {
                                                                            ui.notify("Channel connection verified");
                                                                        } else {
                                                                            let msg = val["account"]
                                                                                ["last_error"]
                                                                                .as_str()
                                                                                .unwrap_or("Channel test failed");
                                                                            let _ = action_error
                                                                                .try_set(msg.to_owned());
                                                                            ui.notify_error(msg.to_owned());
                                                                        }
                                                                    }
                                                                    Err(err) => {
                                                                        let msg = format!("{err:#}");
                                                                        let _ = action_error
                                                                            .try_set(msg.clone());
                                                                        ui.notify_error(format!(
                                                                            "Failed to test channel: {msg}"
                                                                        ));
                                                                    }
                                                                }
                                                            });
                                                        },
                                                    )
                                                    .min_h(px(44.))
                                                    .min_w(px(44.))
                                                    .disabled(move || {
                                                        busy_ids.with(|s| s.contains(&aid_busy_t))
                                                    }),
                                                )
                                                .child(
                                                    mobile_inline_button(
                                                        "Delete",
                                                        Variant::Danger,
                                                        move |_| {
                                                            let id = aid_del.clone();
                                                            confirm_destructive(
                                                                ui,
                                                                format!("Delete {handle_del}"),
                                                                "Removes this channel account and its bindings.",
                                                                "Delete",
                                                                move || {
                                                                    let id_req = id.clone();
                                                                    if ui.is_entity_pending_untracked(&id_req) {
                                                                        return;
                                                                    }
                                                                    action_error.set(String::new());
                                                                    busy_ids.update(|s| {
                                                                        s.insert(id_req.clone());
                                                                    });
                                                                    let op_id = ui.begin_in_flight(
                                                                        id_req.clone(),
                                                                        InFlightMutationKind::ChannelAccountDelete,
                                                                    );
                                                                    let target_host = resolve_target_host(
                                                                        ui,
                                                                        Some(&id_req),
                                                                    );
                                                                    let mut params = json!({ "account_id": id_req });
                                                                    if !target_host.is_empty() {
                                                                        params["host_id"] =
                                                                            json!(&target_host);
                                                                    }
                                                                    ui.spawn(async move {
                                                                        let route_host = (!target_host.is_empty())
                                                                            .then_some(target_host.as_str());
                                                                        let res = ui
                                                                            .call_routed_async(
                                                                                "channel.account.delete",
                                                                                params,
                                                                                route_host,
                                                                            )
                                                                            .await;
                                                                        if let Some(mut s) =
                                                                            busy_ids.try_get()
                                                                        {
                                                                            s.remove(&id_req);
                                                                            let _ =
                                                                                busy_ids.try_set(s);
                                                                        }
                                                                        match res {
                                                                            Ok(val) => {
                                                                                ui.record_committed_write(
                                                                                    "channel.account.delete",
                                                                                    &val,
                                                                                    &target_host,
                                                                                );
                                                                                ui.finish_in_flight(
                                                                                    op_id, true, None,
                                                                                );
                                                                                crate::presenter::refresh(
                                                                                    ui,
                                                                                )
                                                                            }
                                                                            Err(err) => {
                                                                                let msg = format!("{err:#}");
                                                                                let _ = action_error
                                                                                    .try_set(msg.clone());
                                                                                ui.finish_in_flight(
                                                                                    op_id,
                                                                                    false,
                                                                                    Some(format!(
                                                                                        "Failed to delete channel account: {msg}"
                                                                                    )),
                                                                                );
                                                                            }
                                                                        }
                                                                    });
                                                                },
                                                            );
                                                        },
                                                    )
                                                    .min_h(px(44.))
                                                    .min_w(px(44.))
                                                    .disabled(move || {
                                                        busy_ids.with(|s| s.contains(&aid_busy_d))
                                                    }),
                                                ),
                                        )
                                        .into_element()
                                })
                                .collect();
                            view()
                                .w_full()
                                .child(
                                    view()
                                        .px_4()
                                        .child(section_header("ACCOUNTS", Some(accounts_trailing))),
                                )
                                .child(hairline_list_inset(rows, 16.0))
                        };

                        let pairings_section = {
                            let pairing_rows: Vec<AnyElement> = m
                                .pending_pairings
                                .into_iter()
                                .map(|(p, acc_handle, host_name)| {
                                    let platform_icon = channel_platform_icon(p.platform);
                                    let peer = p
                                        .peer_username
                                        .as_deref()
                                        .map(|u| format!("@{}", u.trim_start_matches('@')))
                                        .or_else(|| p.peer_display_name.clone())
                                        .unwrap_or_else(|| p.peer_user_id.clone());
                                    let acc_tag = acc_handle
                                        .as_deref()
                                        .map(|h| format!(" · @{}", h.trim_start_matches('@')))
                                        .unwrap_or_default();
                                    let host_tag = if is_multi_host && !host_name.trim().is_empty()
                                    {
                                        format!(" · {host_name}")
                                    } else {
                                        String::new()
                                    };
                                    let pid_app = p.id.clone();
                                    let pid_rej = p.id.clone();
                                    let pid_busy_a = p.id.clone();
                                    let pid_busy_r = p.id.clone();

                                    view()
                                        .w_full()
                                        .min_w(px(0.))
                                        .px_4()
                                        .py_2p5()
                                        .gap_2()
                                        .child(
                                            view()
                                                .w_full()
                                                .min_w(px(0.))
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .child(
                                                    icon_tinted(platform_icon, MUTED)
                                                        .w(px(15.))
                                                        .h(px(15.))
                                                        .flex_shrink_0(),
                                                )
                                                .child(
                                                    text(format!(
                                                        "{peer} · {}{acc_tag}{host_tag}",
                                                        p.code
                                                    ))
                                                    .text_size(px(14.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .font_family(MONO_FONT)
                                                    .text_color(TEXT)
                                                    .truncate()
                                                    .flex_1()
                                                    .min_w(px(0.)),
                                                ),
                                        )
                                        .child(
                                            view()
                                                .w_full()
                                                .min_w(px(0.))
                                                .flex_row()
                                                .flex_wrap()
                                                .gap_2()
                                                .child(
                                                    mobile_inline_button(
                                                        "Approve",
                                                        Variant::Primary,
                                                        move |_| {
                                                            let id = pid_app.clone();
                                                            if ui.is_entity_pending_untracked(&id) {
                                                                return;
                                                            }
                                                            action_error.set(String::new());
                                                            busy_ids.update(|s| {
                                                                s.insert(id.clone());
                                                            });
                                                            let op_id = ui.begin_in_flight(
                                                                id.clone(),
                                                                InFlightMutationKind::PairingResolve {
                                                                    approved: true,
                                                                },
                                                            );
                                                            let target_host =
                                                                resolve_target_host(ui, Some(&id));
                                                            let mut params =
                                                                json!({ "pairing_id": id });
                                                            if !target_host.is_empty() {
                                                                params["host_id"] =
                                                                    json!(&target_host);
                                                            }
                                                            ui.spawn(async move {
                                                                let route_host =
                                                                    (!target_host.is_empty())
                                                                        .then_some(
                                                                            target_host.as_str(),
                                                                        );
                                                                let res = ui
                                                                    .call_routed_async(
                                                                        "channel.pairing.approve",
                                                                        params,
                                                                        route_host,
                                                                    )
                                                                    .await;
                                                                if let Some(mut s) =
                                                                    busy_ids.try_get()
                                                                {
                                                                    s.remove(&id);
                                                                    let _ = busy_ids.try_set(s);
                                                                }
                                                                match res {
                                                                    Ok(val) => {
                                                                        ui.record_committed_write(
                                                                            "channel.pairing.approve",
                                                                            &val,
                                                                            &target_host,
                                                                        );
                                                                        ui.finish_in_flight(
                                                                            op_id, true, None,
                                                                        );
                                                                        crate::presenter::refresh(
                                                                            ui,
                                                                        )
                                                                    }
                                                                    Err(err) => {
                                                                        let msg = format!("{err:#}");
                                                                        let _ = action_error
                                                                            .try_set(msg.clone());
                                                                        ui.finish_in_flight(
                                                                            op_id,
                                                                            false,
                                                                            Some(format!(
                                                                                "Failed to approve pairing: {msg}"
                                                                            )),
                                                                        );
                                                                    }
                                                                }
                                                            });
                                                        },
                                                    )
                                                    .min_h(px(44.))
                                                    .min_w(px(44.))
                                                    .flex_1()
                                                    .disabled(move || {
                                                        busy_ids.with(|s| s.contains(&pid_busy_a))
                                                    }),
                                                )
                                                .child(
                                                    mobile_inline_button(
                                                        "Reject",
                                                        Variant::Danger,
                                                        move |_| {
                                                            let id = pid_rej.clone();
                                                            if ui.is_entity_pending_untracked(&id) {
                                                                return;
                                                            }
                                                            action_error.set(String::new());
                                                            busy_ids.update(|s| {
                                                                s.insert(id.clone());
                                                            });
                                                            let op_id = ui.begin_in_flight(
                                                                id.clone(),
                                                                InFlightMutationKind::PairingResolve {
                                                                    approved: false,
                                                                },
                                                            );
                                                            let target_host =
                                                                resolve_target_host(ui, Some(&id));
                                                            let mut params =
                                                                json!({ "pairing_id": id });
                                                            if !target_host.is_empty() {
                                                                params["host_id"] =
                                                                    json!(&target_host);
                                                            }
                                                            ui.spawn(async move {
                                                                let route_host =
                                                                    (!target_host.is_empty())
                                                                        .then_some(
                                                                            target_host.as_str(),
                                                                        );
                                                                let res = ui
                                                                    .call_routed_async(
                                                                        "channel.pairing.reject",
                                                                        params,
                                                                        route_host,
                                                                    )
                                                                    .await;
                                                                if let Some(mut s) =
                                                                    busy_ids.try_get()
                                                                {
                                                                    s.remove(&id);
                                                                    let _ = busy_ids.try_set(s);
                                                                }
                                                                match res {
                                                                    Ok(val) => {
                                                                        ui.record_committed_write(
                                                                            "channel.pairing.reject",
                                                                            &val,
                                                                            &target_host,
                                                                        );
                                                                        ui.finish_in_flight(
                                                                            op_id, true, None,
                                                                        );
                                                                        crate::presenter::refresh(
                                                                            ui,
                                                                        )
                                                                    }
                                                                    Err(err) => {
                                                                        let msg = format!("{err:#}");
                                                                        let _ = action_error
                                                                            .try_set(msg.clone());
                                                                        ui.finish_in_flight(
                                                                            op_id,
                                                                            false,
                                                                            Some(format!(
                                                                                "Failed to reject pairing: {msg}"
                                                                            )),
                                                                        );
                                                                    }
                                                                }
                                                            });
                                                        },
                                                    )
                                                    .min_h(px(44.))
                                                    .min_w(px(44.))
                                                    .flex_1()
                                                    .disabled(move || {
                                                        busy_ids.with(|s| s.contains(&pid_busy_r))
                                                    }),
                                                ),
                                        )
                                        .into_element()
                                })
                                .collect();

                            if pairing_rows.is_empty() {
                                view()
                                    .w_full()
                                    .child(view().px_4().child(section_header("PENDING PAIRINGS", None)))
                                    .child(hairline_divider())
                                    .child(
                                        view()
                                            .w_full()
                                            .px_4()
                                            .py_3()
                                            .child(mobile_footnote("No pending pairings")),
                                    )
                            } else {
                                view()
                                    .w_full()
                                    .child(view().px_4().child(section_header("PENDING PAIRINGS", None)))
                                    .child(hairline_list_inset(pairing_rows, 16.0))
                            }
                        };

                        view()
                            .w_full()
                            .min_w(px(0.))
                            .gap_5()
                            .child(accounts_section)
                            .child(pairings_section)
                    })),
            ),
        );

    let mut page = nav_page()
        .key("channels")
        .header_visible(true)
        .header_large_title(false)
        .header_shadow_visible(false)
        .hides_bottom_bar_when_pushed(true)
        .header_style_with(|s| s.text_color(TEXT).tint_color(ACCENT))
        .title("Channels")
        .on_dismiss(move |_: &()| state.pop())
        .child(body);

    if is_ios() {
        page = page.header_right_items(move || {
            let mut items = vec![
                HeaderItem::symbol("plus")
                    .key("channels-add")
                    .label("Add Channel")
                    .on_press(move || {
                        trigger_haptic(Haptic::Selection);
                        add_open.set(true);
                    }),
            ];
            if let Some(item) = ios_header_reconnect_item(ui, state, None) {
                items.push(item);
            }
            items
        });
    } else {
        page = page.header(
            view()
                .w_full()
                .h(px(52.))
                .px_3()
                .relative()
                .border_b_1()
                .border_color(BORDER)
                .bg(BACKGROUND)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    press_target()
                        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                        .min_h(px(44.))
                        .min_w(px(44.))
                        .px_2()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .active(|s| s.opacity(0.65).scale(0.96))
                        .child(icon_tinted(Icon::Back, ACCENT).w(px(18.)).h(px(18.)))
                        .child(
                            text("Settings")
                                .text_size(px(15.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(ACCENT),
                        )
                        .on_press(move |_: &()| state.pop()),
                )
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .px(px(110.))
                        .items_center()
                        .justify_center()
                        .pointer_events(PointerEvents::None)
                        .child(mobile_title("Channels").truncate()),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink_0()
                        .child(mobile_header_reconnect_indicator(ui, state, None))
                        .child(
                            press_target()
                                .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                                .w(px(44.))
                                .h(px(44.))
                                .min_w(px(44.))
                                .min_h(px(44.))
                                .rounded_full()
                                .items_center()
                                .justify_center()
                                .active(|s| s.opacity(0.65).scale(0.94))
                                .accessibility_label(Some(SharedString::from("Add Channel")))
                                .child(
                                    view()
                                        .w(px(34.))
                                        .h(px(34.))
                                        .rounded_full()
                                        .bg(ACCENT_FILL)
                                        .items_center()
                                        .justify_center()
                                        .pointer_events(PointerEvents::None)
                                        .child(
                                            icon_tinted(Icon::Plus, ON_ACCENT)
                                                .w(px(16.))
                                                .h(px(16.)),
                                        ),
                                )
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    add_open.set(true);
                                }),
                        ),
                ),
        );
    }

    page
}
