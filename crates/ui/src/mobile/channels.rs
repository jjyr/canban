//! Mobile Channels management (`MobileRoute::Channels` pushed from Settings)
//! and 1-step `BindChannel` bottom sheet (`MobileSheet::BindChannel`).
use super::{
    MobileSheet, MobileState,
    bots::{account_status_color, platform_short_code},
    chrome::{
        MOBILE_BODY, MOBILE_SUBHEAD, confirm_destructive, empty_state, hairline_divider,
        hairline_list_inset, is_android, is_ios, mobile_button, mobile_footnote,
        mobile_inline_button, mobile_segmented_control, mobile_title, offline_sync_banner,
        section_header, tab_scroll_bottom_pad, trigger_haptic,
    },
};
use crate::InFlightMutationKind;
use crate::presenter::Ui;
use canban_types::{
    ChannelAccountStatus, ChannelAccountSummary, ChannelPolicyConfig, DmPolicy, DmScope,
    GroupPolicy, GroupSenderPolicy, GroupTrigger, MAIN_BOT_ID, PairingRequest, PairingStatus,
};
use canban_ui_kit::{tokens::*, *};
use nsh_base::nav_page;
use nsh_core::{Haptic, element::header::HeaderItem, prelude::*};
use serde_json::json;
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
        if let Some(eid) = entity_id
            && let Some(h) = s.entity_hosts.get(eid)
            && !h.is_empty()
        {
            return h.clone();
        }
        if let Some(eid) = entity_id
            && let Some((host, _)) = canban_types::split_qualified_host_id(eid)
            && !host.is_empty()
        {
            return host.to_owned();
        }
        let op = crate::chats::state::operating_host_id(&hosts, s);
        if op.is_empty() {
            "local".to_owned()
        } else {
            op
        }
    })
}

fn masked_token_row(token: Signal<String>, revealed: Signal<bool>) -> View {
    view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(
            nsh_base::input()
                .value(move || token.get())
                .on_change(move |v: &str| token.set(v.to_owned()))
                .masked(move || !revealed.get())
                .placeholder("BotFather token…")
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
                .accessibility_label(Some(SharedString::from("Toggle token visibility")))
                .child(icon_tinted(Icon::Eye, MUTED).w(px(18.)).h(px(18.)))
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    revealed.update(|r| *r = !*r);
                }),
        )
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
    let initial_accounts = ui.snapshot.with_untracked(|s| s.channel_accounts.clone());
    let default_tab = if initial_accounts.is_empty() { 1 } else { 0 };
    let initial_selected = initial_accounts
        .first()
        .map(|a| a.id.clone())
        .unwrap_or_default();

    let source_tab = signal(default_tab);
    let selected_account_id = signal(initial_selected);
    let token = signal(String::new());
    let token_revealed = signal(false);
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

    let accounts_memo = computed(move || ui.snapshot.with(|s| s.channel_accounts.clone()));

    let on_verify = move |_: &()| {
        if verifying.get_untracked() {
            return;
        }
        let raw_token = token.get_untracked().trim().to_owned();
        if raw_token.is_empty() {
            verify_error.set("Token is required".to_owned());
            return;
        }
        verifying.set(true);
        verify_error.set(String::new());
        verified_handle.set(None);
        verified_name.set(None);

        ui.spawn(async move {
            let res = crate::backend::call_routed_async(
                "channel.account.verify",
                json!({
                    "platform": "telegram",
                    "token": raw_token,
                }),
                None,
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

        if tab == 0 {
            let account_id = selected_account_id.get_untracked().trim().to_owned();
            if account_id.is_empty() {
                submit_error.set("Select a channel account".to_owned());
                return;
            }
            submitting.set(true);
            submit_error.set(String::new());
            let target_host = resolve_target_host(ui, Some(&account_id));
            ui.spawn(async move {
                let res = crate::backend::call_routed_async(
                    "channel.binding.upsert",
                    json!({
                        "account_id": account_id,
                        "bot_id": target_bot_id,
                        "kind": "account",
                        "policy_override": policy_json,
                    }),
                    None,
                )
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
            let raw_token = token.get_untracked().trim().to_owned();
            if raw_token.is_empty() {
                submit_error.set("BotFather token is required".to_owned());
                return;
            }
            let account_name = verified_handle
                .get_untracked()
                .map(|h| format!("@{}", h.trim_start_matches('@')))
                .or_else(|| verified_name.get_untracked())
                .unwrap_or_else(|| "Telegram".to_owned());

            submitting.set(true);
            submit_error.set(String::new());
            let target_host = resolve_target_host(ui, Some(&target_bot_id));
            ui.spawn(async move {
                let create_res = crate::backend::call_routed_async(
                    "channel.account.create",
                    json!({
                        "platform": "telegram",
                        "name": account_name,
                        "token": raw_token,
                        "default_bot_id": target_bot_id,
                        "policy": policy_json,
                        "verify": true,
                    }),
                    None,
                )
                .await;
                // Scrub token draft immediately after submission.
                let _ = token.try_set(String::new());
                let _ = token_revealed.try_set(false);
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
                        let bind_res = crate::backend::call_routed_async(
                            "channel.binding.upsert",
                            json!({
                                "account_id": account_id,
                                "bot_id": target_bot_id,
                                "kind": "account",
                                "policy_override": policy_json,
                            }),
                            None,
                        )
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
        .gap_3p5()
        .child(mobile_segmented_control(
            &["Existing", "New Telegram"],
            move || source_tab.get(),
            move |idx| {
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
                        .child(mobile_footnote("No accounts configured"))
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
                    let platform_code = platform_short_code(acc.platform);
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
                                    text(format!("{platform_code} · {label}"))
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
                list.into_element()
            } else {
                let verify_cb = on_verify;
                view()
                    .w_full()
                    .min_w(px(0.))
                    .gap_2()
                    .child(masked_token_row(token, token_revealed))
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
    accounts: Vec<ChannelAccountSummary>,
    pending_pairings: Vec<(PairingRequest, Option<String>)>,
}

fn build_channels_screen_model(ui: Ui) -> ChannelsScreenModel {
    ui.snapshot.with(|s| {
        let mut accounts = s.channel_accounts.clone();
        accounts.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let pending_pairings = s
            .channel_pairings
            .iter()
            .filter(|p| p.status == PairingStatus::Pending)
            .map(|p| {
                let handle = s
                    .channel_accounts
                    .iter()
                    .find(|a| a.id == p.account_id)
                    .and_then(|a| a.bot_username.clone());
                (p.clone(), handle)
            })
            .collect();
        ChannelsScreenModel {
            accounts,
            pending_pairings,
        }
    })
}

pub(crate) fn screen(ui: Ui, state: MobileState) -> impl IntoElement {
    let model = computed(move || build_channels_screen_model(ui));
    let add_open = signal(false);
    let token = signal(String::new());
    let token_revealed = signal(false);
    let verifying = signal(false);
    let verified_handle: Signal<Option<String>> = signal(None);
    let verified_name: Signal<Option<String>> = signal(None);
    let add_busy = signal(false);
    let add_error = signal(String::new());
    let busy_ids: Signal<BTreeSet<String>> = signal(BTreeSet::new());
    let action_error = signal(String::new());

    let on_verify = move |_: &()| {
        if verifying.get_untracked() {
            return;
        }
        let raw_token = token.get_untracked().trim().to_owned();
        if raw_token.is_empty() {
            add_error.set("Token is required".to_owned());
            return;
        }
        verifying.set(true);
        add_error.set(String::new());
        verified_handle.set(None);
        verified_name.set(None);
        ui.spawn(async move {
            let res = crate::backend::call_routed_async(
                "channel.account.verify",
                json!({ "platform": "telegram", "token": raw_token }),
                None,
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

    let on_add_telegram = move |_: &()| {
        if add_busy.get_untracked() {
            return;
        }
        let raw_token = token.get_untracked().trim().to_owned();
        if raw_token.is_empty() {
            add_error.set("BotFather token is required".to_owned());
            return;
        }
        let account_name = verified_handle
            .get_untracked()
            .map(|h| format!("@{}", h.trim_start_matches('@')))
            .or_else(|| verified_name.get_untracked())
            .unwrap_or_else(|| "Telegram".to_owned());
        add_busy.set(true);
        add_error.set(String::new());
        let target_host = resolve_target_host(ui, None);
        ui.spawn(async move {
            let res = crate::backend::call_routed_async(
                "channel.account.create",
                json!({
                    "platform": "telegram",
                    "name": account_name,
                    "token": raw_token,
                    "default_bot_id": MAIN_BOT_ID,
                    "verify": true,
                }),
                None,
            )
            .await;
            let _ = token.try_set(String::new());
            let _ = token_revealed.try_set(false);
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

    let body = view()
        .size_full()
        .flex_col()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(offline_sync_banner(ui, state, None))
        .child(
            scroll().flex_1().min_h(px(0.)).child(
                view()
                    .w_full()
                    .min_w(px(0.))
                    .pt_2()
                    .pb(px(tab_scroll_bottom_pad()))
                    .gap_5()
                    .child(when(
                        move || add_open.get(),
                        move || {
                            view()
                                .w_full()
                                .min_w(px(0.))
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
                                        .child(mobile_title("Add Telegram"))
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
                                                    "Close Add Telegram",
                                                )))
                                                .child(
                                                    icon_tinted(Icon::Close, MUTED)
                                                        .w(px(16.))
                                                        .h(px(16.)),
                                                )
                                                .on_press(move |_: &()| {
                                                    token.set(String::new());
                                                    token_revealed.set(false);
                                                    add_open.set(false);
                                                }),
                                        ),
                                )
                                .child(masked_token_row(token, token_revealed))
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
                                                on_add_telegram,
                                            )
                                            .min_h(px(44.))
                                            .min_w(px(44.))
                                            .disabled(move || add_busy.get()),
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
                        let add_tg_btn = mobile_inline_button(
                            "+ Add Telegram",
                            Variant::Quiet,
                            move |_| add_open.set(true),
                        )
                        .min_h(px(44.))
                        .min_w(px(44.))
                        .into_element();

                        let accounts_section = if m.accounts.is_empty() {
                            view()
                                .w_full()
                                .child(
                                    view()
                                        .px_4()
                                        .child(section_header("ACCOUNTS", Some(add_tg_btn))),
                                )
                                .child(hairline_divider())
                                .child(empty_state(
                                    Icon::Inbox,
                                    Tone::Neutral,
                                    "No Channels",
                                    "",
                                    Some(
                                        mobile_inline_button(
                                            "+ Add Telegram",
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
                                .map(|acc| {
                                    let platform_code = platform_short_code(acc.platform);
                                    let handle = acc
                                        .bot_username
                                        .as_deref()
                                        .map(|u| format!("@{}", u.trim_start_matches('@')))
                                        .unwrap_or_else(|| acc.name.clone());
                                    let st_label = status_label(acc.status);
                                    let st_color = account_status_color(acc.status);
                                    let aid_test = acc.id.clone();
                                    let aid_del = acc.id.clone();
                                    let aid_busy_t = acc.id.clone();
                                    let aid_busy_d = acc.id.clone();
                                    let handle_del = handle.clone();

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
                                                            text(format!(
                                                                "{platform_code} · {handle}"
                                                            ))
                                                            .text_size(px(15.))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(TEXT)
                                                            .truncate()
                                                            .min_w(px(0.)),
                                                        ),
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
                                                            ui.spawn(async move {
                                                                let res =
                                                                    crate::backend::call_routed_async(
                                                                        "channel.account.test",
                                                                        json!({ "account_id": id }),
                                                                        None,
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
                                                                    ui.spawn(async move {
                                                                        let res = crate::backend::call_routed_async(
                                                                            "channel.account.delete",
                                                                            json!({ "account_id": id_req }),
                                                                            None,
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
                                        .child(section_header("ACCOUNTS", Some(add_tg_btn))),
                                )
                                .child(hairline_list_inset(rows, 16.0))
                        };

                        let pairings_section = {
                            let pairing_rows: Vec<AnyElement> = m
                                .pending_pairings
                                .into_iter()
                                .map(|(p, acc_handle)| {
                                    let platform_code = platform_short_code(p.platform);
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
                                                .justify_between()
                                                .gap_2()
                                                .child(
                                                    text(format!(
                                                        "{platform_code} · {peer} · {}{acc_tag}",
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
                                                            ui.spawn(async move {
                                                                let res =
                                                                    crate::backend::call_routed_async(
                                                                        "channel.pairing.approve",
                                                                        json!({ "pairing_id": id }),
                                                                        None,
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
                                                            ui.spawn(async move {
                                                                let res =
                                                                    crate::backend::call_routed_async(
                                                                        "channel.pairing.reject",
                                                                        json!({ "pairing_id": id }),
                                                                        None,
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
            vec![
                HeaderItem::symbol("plus")
                    .key("channels-add")
                    .label("Add Telegram")
                    .on_press(move || {
                        trigger_haptic(Haptic::Selection);
                        add_open.set(true);
                    }),
            ]
        });
    } else if is_android() {
        page = page.header_right(
            press_target()
                .w(px(44.))
                .h(px(44.))
                .min_w(px(44.))
                .min_h(px(44.))
                .rounded_full()
                .items_center()
                .justify_center()
                .active(|s| s.opacity(0.65))
                .accessibility_label(Some(SharedString::from("Add Telegram")))
                .child(icon_tinted(Icon::Plus, ACCENT).w(px(21.)).h(px(21.)))
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    add_open.set(true);
                }),
        );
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
                        .accessibility_label(Some(SharedString::from("Add Telegram")))
                        .child(
                            view()
                                .w(px(34.))
                                .h(px(34.))
                                .rounded_full()
                                .bg(ACCENT_FILL)
                                .items_center()
                                .justify_center()
                                .pointer_events(PointerEvents::None)
                                .child(icon_tinted(Icon::Plus, ON_ACCENT).w(px(16.)).h(px(16.))),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            add_open.set(true);
                        }),
                ),
        );
    }

    page
}
