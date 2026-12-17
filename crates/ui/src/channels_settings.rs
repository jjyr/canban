//! Settings -> Channels: flat hairline management of external messaging accounts
//! (Telegram, Discord, Slack, Feishu) and global pending DM pairing approvals.

use crate::chats::bot_drawer::channel_platform_icon_button;
use crate::chats::channel_state::{self, ChannelVerifyStatus};
use crate::chats::state::{self as chat_state, channel_platform_icon};
use crate::presenter::Ui;
use canban_types::{
    ChannelAccountStatus, ChannelAccountSummary, ChannelPlatform, PairingRequest, PairingStatus,
};
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;

#[derive(Clone, PartialEq, Eq)]
struct ChannelAccountRow {
    account: ChannelAccountSummary,
    host_name: Option<String>,
    host_offline: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct ChannelPairingRow {
    pairing: PairingRequest,
    host_name: Option<String>,
    host_offline: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct SettingsMachineOption {
    host_id: String,
    name: String,
    offline: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct ChannelsSettingsModel {
    is_multi_host: bool,
    accounts: Vec<ChannelAccountRow>,
    pairings: Vec<ChannelPairingRow>,
    target_hosts: Vec<SettingsMachineOption>,
}

fn render_host_suffix(host_name: String, host_offline: bool) -> View {
    let mut suffix = view()
        .flex_row()
        .items_center()
        .gap_1()
        .flex_shrink(0.5)
        .min_w(px(0.))
        .max_w(px(120.))
        .overflow_hidden()
        .child(muted("·").text_size(px(11.5)).flex_shrink_0());
    if host_offline {
        suffix = suffix.child(view().flex_shrink_0().child(status_dot(MUTED)));
    }
    suffix.child(
        muted(host_name)
            .text_size(px(11.5))
            .min_w(px(0.))
            .truncate(),
    )
}

fn account_handle(acc: &ChannelAccountSummary) -> String {
    if let Some(u) = acc
        .bot_username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        format!("@{}", u.trim_start_matches('@'))
    } else if !acc.name.trim().is_empty() {
        acc.name.clone()
    } else {
        acc.id.clone()
    }
}

fn status_dot_color(st: ChannelAccountStatus) -> ThemeColor {
    match st {
        ChannelAccountStatus::Connected => SUCCESS,
        ChannelAccountStatus::Connecting | ChannelAccountStatus::RateLimited => ATTENTION,
        ChannelAccountStatus::AuthError => DANGER,
        ChannelAccountStatus::Disconnected => MUTED,
    }
}

fn status_label(st: ChannelAccountStatus) -> (&'static str, Tone) {
    match st {
        ChannelAccountStatus::Connected => ("Connected", Tone::Success),
        ChannelAccountStatus::Connecting => ("Connecting", Tone::Attention),
        ChannelAccountStatus::RateLimited => ("Rate limited", Tone::Attention),
        ChannelAccountStatus::AuthError => ("Auth error", Tone::Danger),
        ChannelAccountStatus::Disconnected => ("Disconnected", Tone::Neutral),
    }
}

pub fn section_view(ui: Ui) -> impl IntoElement {
    let model = computed(move || {
        let hosts = ui.hosts.get();
        ui.snapshot.with(|snap| {
            let is_multi_host = chat_state::is_multi_host_workspace(snap, &hosts);
            let accounts = snap
                .channel_accounts
                .iter()
                .map(|acc| {
                    let direct = snap.host_of(&acc.id);
                    let acc_host = if direct != "local" || snap.entity_hosts.contains_key(&acc.id) {
                        direct
                    } else {
                        snap.host_of(&acc.default_bot_id)
                    };
                    let host_name = is_multi_host
                        .then(|| chat_state::resolve_host_display_name(snap, &hosts, acc_host))
                        .filter(|s| !s.trim().is_empty());
                    let host_offline = chat_state::is_host_offline(snap, &hosts, acc_host);
                    ChannelAccountRow {
                        account: acc.clone(),
                        host_name,
                        host_offline,
                    }
                })
                .collect();
            let pairings = snap
                .channel_pairings
                .iter()
                .filter(|p| p.status == PairingStatus::Pending)
                .map(|p| {
                    let direct = snap.host_of(&p.id);
                    let pair_host = if direct != "local" || snap.entity_hosts.contains_key(&p.id) {
                        direct
                    } else {
                        snap.host_of(&p.account_id)
                    };
                    let host_name = is_multi_host
                        .then(|| chat_state::resolve_host_display_name(snap, &hosts, pair_host))
                        .filter(|s| !s.trim().is_empty());
                    let host_offline = chat_state::is_host_offline(snap, &hosts, pair_host);
                    ChannelPairingRow {
                        pairing: p.clone(),
                        host_name,
                        host_offline,
                    }
                })
                .collect();
            let target_hosts = chat_state::ordered_target_hosts(snap, &hosts)
                .into_iter()
                .map(|h| {
                    let offline = chat_state::is_host_offline(snap, &hosts, &h.id);
                    SettingsMachineOption {
                        host_id: h.id,
                        name: h.name,
                        offline,
                    }
                })
                .collect();
            ChannelsSettingsModel {
                is_multi_host,
                accounts,
                pairings,
                target_hosts,
            }
        })
    });
    let selected_host_id = computed(move || {
        let _explicit = ui.chats.channel.settings_host_id.get();
        let _hosts_connectivity: Vec<(String, bool)> = ui.hosts.with(|hosts| {
            hosts
                .iter()
                .map(|h| (h.id.clone(), h.is_offline()))
                .collect()
        });
        let _snap_hosts = ui.snapshot.with(|s| s.host_summaries.len());
        channel_state::resolved_settings_host(ui)
    });

    let add_open = ui.chats.channel.settings_add_open;
    let verify = ui.chats.channel.settings_verify;
    let busy = ui.chats.channel.settings_busy;
    let err = ui.chats.channel.settings_error;

    settings_section("Channels", "")
        .trailing(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(
                    view()
                        .tooltip(hint_tooltip(channel_state::CHANNEL_DOCS_URL))
                        .child(
                            compact_action("Docs ↗", Variant::Quiet, move |_| {
                                crate::links::open(ui, channel_state::channel_docs_url(None));
                            })
                            .accessibility_label("Open Channels setup docs"),
                        ),
                )
                .child(compact_action(
                    move || {
                        if add_open.get() {
                            "Cancel"
                        } else {
                            "+ Add Account"
                        }
                    },
                    Variant::Primary,
                    move |_| {
                        let next = !add_open.get_untracked();
                        add_open.set(next);
                        if !next {
                            channel_state::clear_settings_draft(ui);
                        } else {
                            let cur_host = channel_state::resolved_settings_host(ui);
                            let cur_offline = ui.hosts.with_untracked(|hosts| {
                                ui.snapshot.with_untracked(|snap| {
                                    chat_state::is_host_offline(snap, hosts, &cur_host)
                                })
                            });
                            if cur_offline {
                                channel_state::set_settings_host(ui, String::new());
                            } else {
                                err.set(String::new());
                            }
                        }
                    },
                )),
        )
        .child(when(
            move || add_open.get(),
            move || {
                let platform = ui.chats.channel.settings_platform;
                let token_revealed = signal(false);
                let secondary_revealed = signal(false);
                let platforms = [
                    ChannelPlatform::Telegram,
                    ChannelPlatform::Discord,
                    ChannelPlatform::Slack,
                    ChannelPlatform::Feishu,
                ];
                let mut plat_row = view().flex_row().flex_wrap().items_center().gap_1p5();
                for p in platforms {
                    plat_row = plat_row.child(channel_platform_icon_button(
                        p,
                        move || platform.get() == p,
                        move |_| {
                            if platform.get_untracked() != p {
                                platform.set(p);
                                channel_state::scrub_settings_secrets(ui);
                                ui.chats.channel.settings_app_id.set(String::new());
                                verify.set(ChannelVerifyStatus::Idle);
                                err.set(String::new());
                                token_revealed.set(false);
                                secondary_revealed.set(false);
                            }
                        },
                    ));
                }
                view()
                    .py_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(BORDER)
                    .child(when(
                        move || !err.with(String::is_empty),
                        move || notice(move || err.get(), Tone::Danger),
                    ))
                    .child(when(
                        move || model.with(|m| m.is_multi_host),
                        move || {
                            dynamic(move || {
                                let hosts_list = model.with(|m| m.target_hosts.clone());
                                let active_host = selected_host_id.get();
                                let mut row =
                                    view().flex_row().flex_wrap().items_center().gap_1p5();
                                for opt in hosts_list {
                                    let is_sel = opt.host_id == active_host;
                                    let hid = opt.host_id.clone();
                                    let offline = opt.offline;
                                    row = row.child(
                                        press_target()
                                            .px_2p5()
                                            .py_1()
                                            .rounded(px(6.))
                                            .bg(if is_sel { SELECTED } else { INSET })
                                            .border_1()
                                            .border_color(if is_sel { ACCENT } else { BORDER })
                                            .hover(|s| s.bg(SELECTED))
                                            .focus(|s| s.border_color(ACCENT))
                                            .disabled_style(|s| s.opacity(0.45))
                                            .disabled(offline)
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .on_press(move || {
                                                if !offline {
                                                    channel_state::set_settings_host(
                                                        ui,
                                                        hid.clone(),
                                                    );
                                                }
                                            })
                                            .child(status_dot(if offline {
                                                MUTED
                                            } else {
                                                SUCCESS
                                            }))
                                            .child(
                                                label(opt.name)
                                                    .text_size(px(12.))
                                                    .text_color(if offline { MUTED } else { TEXT })
                                                    .font_weight(if is_sel {
                                                        FontWeight::SEMIBOLD
                                                    } else {
                                                        FontWeight::MEDIUM
                                                    })
                                                    .max_w(px(140.))
                                                    .truncate(),
                                            )
                                            .children(
                                                offline
                                                    .then(|| muted("Offline").text_size(px(11.))),
                                            ),
                                    );
                                }
                                view()
                                    .gap_1()
                                    .min_w(px(0.))
                                    .child(muted("Machine").text_size(px(11.5)))
                                    .child(row)
                                    .into_element()
                            })
                        },
                    ))
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(plat_row)
                            .child(
                                compact_action(
                                    move || {
                                        format!("{} setup docs ↗", platform.get().display_name())
                                    },
                                    Variant::Quiet,
                                    move |_| {
                                        let url = channel_state::channel_docs_url(Some(
                                            platform.get_untracked(),
                                        ));
                                        crate::links::open(ui, url);
                                    },
                                )
                                .accessibility_label(move || {
                                    Some(
                                        format!(
                                            "Open {} setup docs",
                                            platform.get().display_name()
                                        )
                                        .into(),
                                    )
                                }),
                            ),
                    )
                    .child(dynamic(move || match platform.get() {
                        ChannelPlatform::Telegram | ChannelPlatform::Discord => {
                            let placeholder = if platform.get() == ChannelPlatform::Telegram {
                                "BotFather token"
                            } else {
                                "Discord bot token"
                            };
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    view().flex_1().min_w(px(0.)).child(
                                        nsh_base::input()
                                            .w_full()
                                            .h(px(30.))
                                            .px_2p5()
                                            .rounded(px(6.))
                                            .bg(INSET)
                                            .border_1()
                                            .border_color(BORDER)
                                            .focus(|s| s.border_color(ACCENT))
                                            .text_size(px(12.))
                                            .text_color(TEXT)
                                            .placeholder(placeholder)
                                            .masked(move || !token_revealed.get())
                                            .value(move || ui.chats.channel.settings_token.get())
                                            .on_change(move |v: &str| {
                                                ui.chats.channel.settings_token.set(v.to_owned());
                                                verify.set(ChannelVerifyStatus::Idle);
                                                err.set(String::new());
                                            }),
                                    ),
                                )
                                .child(compact_action(
                                    move || if token_revealed.get() { "Hide" } else { "Show" },
                                    Variant::Quiet,
                                    move |_| token_revealed.update(|v| *v = !*v),
                                ))
                                .child(
                                    compact_action("Verify", Variant::Secondary, move |_| {
                                        channel_state::verify_channel_credentials(ui, true);
                                    })
                                    .disabled(move || {
                                        matches!(verify.get(), ChannelVerifyStatus::Verifying)
                                    }),
                                )
                                .into_element()
                        }
                        ChannelPlatform::Slack => view()
                            .gap_2()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        view().flex_1().min_w(px(0.)).child(
                                            nsh_base::input()
                                                .w_full()
                                                .h(px(30.))
                                                .px_2p5()
                                                .rounded(px(6.))
                                                .bg(INSET)
                                                .border_1()
                                                .border_color(BORDER)
                                                .focus(|s| s.border_color(ACCENT))
                                                .text_size(px(12.))
                                                .text_color(TEXT)
                                                .placeholder("Bot Token (xoxb-…)")
                                                .masked(move || !token_revealed.get())
                                                .value(move || {
                                                    ui.chats.channel.settings_token.get()
                                                })
                                                .on_change(move |v: &str| {
                                                    ui.chats
                                                        .channel
                                                        .settings_token
                                                        .set(v.to_owned());
                                                    verify.set(ChannelVerifyStatus::Idle);
                                                    err.set(String::new());
                                                }),
                                        ),
                                    )
                                    .child(compact_action(
                                        move || if token_revealed.get() { "Hide" } else { "Show" },
                                        Variant::Quiet,
                                        move |_| token_revealed.update(|v| *v = !*v),
                                    )),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        view().flex_1().min_w(px(0.)).child(
                                            nsh_base::input()
                                                .w_full()
                                                .h(px(30.))
                                                .px_2p5()
                                                .rounded(px(6.))
                                                .bg(INSET)
                                                .border_1()
                                                .border_color(BORDER)
                                                .focus(|s| s.border_color(ACCENT))
                                                .text_size(px(12.))
                                                .text_color(TEXT)
                                                .placeholder("App Token (xapp-…)")
                                                .masked(move || !secondary_revealed.get())
                                                .value(move || {
                                                    ui.chats.channel.settings_app_token.get()
                                                })
                                                .on_change(move |v: &str| {
                                                    ui.chats
                                                        .channel
                                                        .settings_app_token
                                                        .set(v.to_owned());
                                                    verify.set(ChannelVerifyStatus::Idle);
                                                    err.set(String::new());
                                                }),
                                        ),
                                    )
                                    .child(compact_action(
                                        move || {
                                            if secondary_revealed.get() {
                                                "Hide"
                                            } else {
                                                "Show"
                                            }
                                        },
                                        Variant::Quiet,
                                        move |_| secondary_revealed.update(|v| *v = !*v),
                                    ))
                                    .child(
                                        compact_action("Verify", Variant::Secondary, move |_| {
                                            channel_state::verify_channel_credentials(ui, true);
                                        })
                                        .disabled(
                                            move || {
                                                matches!(
                                                    verify.get(),
                                                    ChannelVerifyStatus::Verifying
                                                )
                                            },
                                        ),
                                    ),
                            )
                            .into_element(),
                        ChannelPlatform::Feishu => view()
                            .gap_2()
                            .child(
                                nsh_base::input()
                                    .w_full()
                                    .h(px(30.))
                                    .px_2p5()
                                    .rounded(px(6.))
                                    .bg(INSET)
                                    .border_1()
                                    .border_color(BORDER)
                                    .focus(|s| s.border_color(ACCENT))
                                    .text_size(px(12.))
                                    .text_color(TEXT)
                                    .placeholder("App ID (cli_…)")
                                    .value(move || ui.chats.channel.settings_app_id.get())
                                    .on_change(move |v: &str| {
                                        ui.chats.channel.settings_app_id.set(v.to_owned());
                                        verify.set(ChannelVerifyStatus::Idle);
                                        err.set(String::new());
                                    }),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        view().flex_1().min_w(px(0.)).child(
                                            nsh_base::input()
                                                .w_full()
                                                .h(px(30.))
                                                .px_2p5()
                                                .rounded(px(6.))
                                                .bg(INSET)
                                                .border_1()
                                                .border_color(BORDER)
                                                .focus(|s| s.border_color(ACCENT))
                                                .text_size(px(12.))
                                                .text_color(TEXT)
                                                .placeholder("App Secret")
                                                .masked(move || !secondary_revealed.get())
                                                .value(move || {
                                                    ui.chats.channel.settings_app_secret.get()
                                                })
                                                .on_change(move |v: &str| {
                                                    ui.chats
                                                        .channel
                                                        .settings_app_secret
                                                        .set(v.to_owned());
                                                    verify.set(ChannelVerifyStatus::Idle);
                                                    err.set(String::new());
                                                }),
                                        ),
                                    )
                                    .child(compact_action(
                                        move || {
                                            if secondary_revealed.get() {
                                                "Hide"
                                            } else {
                                                "Show"
                                            }
                                        },
                                        Variant::Quiet,
                                        move |_| secondary_revealed.update(|v| *v = !*v),
                                    ))
                                    .child(
                                        compact_action("Verify", Variant::Secondary, move |_| {
                                            channel_state::verify_channel_credentials(ui, true);
                                        })
                                        .disabled(
                                            move || {
                                                matches!(
                                                    verify.get(),
                                                    ChannelVerifyStatus::Verifying
                                                )
                                            },
                                        ),
                                    ),
                            )
                            .into_element(),
                    }))
                    .child(bound_field(
                        move || ui.chats.channel.settings_name.get(),
                        move |v| ui.chats.channel.settings_name.set(v.to_owned()),
                        "Label (optional)",
                    ))
                    .child(dynamic(move || match verify.get() {
                        ChannelVerifyStatus::Idle => view().into_element(),
                        ChannelVerifyStatus::Verifying => {
                            muted("Verifying…").text_size(px(12.)).into_element()
                        }
                        ChannelVerifyStatus::Verified { .. } => {
                            let handle = verify
                                .get()
                                .verified_handle()
                                .unwrap_or_else(|| "Verified".to_owned());
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(status_dot(SUCCESS))
                                .child(
                                    label(format!("{handle} · Verified"))
                                        .text_size(px(12.))
                                        .text_color(SUCCESS),
                                )
                                .into_element()
                        }
                        ChannelVerifyStatus::Failed(msg) => label(msg)
                            .text_size(px(12.))
                            .text_color(DANGER)
                            .into_element(),
                    }))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .child(compact_action("Cancel", Variant::Quiet, move |_| {
                                add_open.set(false);
                                channel_state::clear_settings_draft(ui);
                            }))
                            .child(
                                compact_action("Add Account", Variant::Primary, move |_| {
                                    channel_state::create_channel_account_from_settings(ui);
                                })
                                .disabled(move || busy.get()),
                            ),
                    )
            },
        ))
        .child({
            let confirm_delete = signal(Option::<String>::None);
            let editing_id = signal(Option::<String>::None);
            let edit_name = signal(String::new());
            let edit_token = signal(String::new());
            let edit_app_id = signal(String::new());
            let edit_app_token = signal(String::new());
            let edit_app_secret = signal(String::new());
            let edit_revealed = signal(false);
            let edit_secondary_revealed = signal(false);

            let clear_edit = move || {
                editing_id.set(None);
                edit_name.set(String::new());
                edit_token.set(String::new());
                edit_app_id.set(String::new());
                edit_app_token.set(String::new());
                edit_app_secret.set(String::new());
                edit_revealed.set(false);
                edit_secondary_revealed.set(false);
            };

            dynamic(move || {
                let accounts = model.with(|m| m.accounts.clone());
                if accounts.is_empty() {
                    return view()
                        .py_3()
                        .border_b_1()
                        .border_color(BORDER)
                        .child(muted("No channels configured").text_size(px(12.5)))
                        .into_element();
                }
                let pending_del = confirm_delete.get();
                let current_edit = editing_id.get();
                let mut col = view().gap_0().min_w(px(0.));
                for acc_row in accounts {
                    let ChannelAccountRow {
                        account: acc,
                        host_name,
                        host_offline,
                    } = acc_row;
                    let aid_test = acc.id.clone();
                    let aid_del = acc.id.clone();
                    let aid_arm = acc.id.clone();
                    let aid_edit = acc.id.clone();
                    let aid_save = acc.id.clone();
                    let acc_name_init = acc.name.clone();
                    let acc_app_id_init = acc.app_id.clone().unwrap_or_default();
                    let platform = acc.platform;
                    let confirming = pending_del.as_deref() == Some(acc.id.as_str());
                    let is_editing = current_edit.as_deref() == Some(acc.id.as_str());
                    let test_key = format!("test:{}", acc.id);
                    let del_key = format!("del:{}", acc.id);
                    let upd_key = format!("upd:{}", acc.id);
                    let handle = account_handle(&acc);
                    let (st_text, st_tone) = status_label(acc.status);
                    let policy_text = channel_state::policy_summary(&acc.policy);

                    let mut actions = view().flex_row().items_center().gap_1p5().flex_shrink_0();
                    if confirming {
                        actions = actions
                            .child(compact_action("Cancel", Variant::Quiet, move |_| {
                                confirm_delete.set(None);
                            }))
                            .child(
                                compact_action("Confirm Delete", Variant::Danger, move |_| {
                                    confirm_delete.set(None);
                                    channel_state::delete_channel_account(ui, aid_del.clone());
                                })
                                .disabled(move || channel_state::is_busy(ui, &del_key)),
                            );
                    } else {
                        actions = actions
                            .child(compact_action(
                                if is_editing { "Close" } else { "Edit" },
                                Variant::Quiet,
                                move |_| {
                                    if is_editing {
                                        clear_edit();
                                    } else {
                                        clear_edit();
                                        edit_name.set(acc_name_init.clone());
                                        edit_app_id.set(acc_app_id_init.clone());
                                        editing_id.set(Some(aid_edit.clone()));
                                    }
                                },
                            ))
                            .child(
                                compact_action("Test", Variant::Secondary, move |_| {
                                    channel_state::test_channel_account(ui, aid_test.clone());
                                })
                                .disabled(move || channel_state::is_busy(ui, &test_key)),
                            )
                            .child(
                                compact_action("Delete", Variant::Quiet, move |_| {
                                    confirm_delete.set(Some(aid_arm.clone()));
                                })
                                .disabled(move || channel_state::is_busy(ui, &del_key)),
                            );
                    }

                    let mut row_block = view()
                        .w_full()
                        .py_2p5()
                        .border_b_1()
                        .border_color(BORDER)
                        .gap_2()
                        .child(
                            view()
                                .w_full()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    view()
                                        .min_w(px(0.))
                                        .flex_1()
                                        .overflow_hidden()
                                        .gap_0p5()
                                        .child(
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .gap_2()
                                                .min_w(px(0.))
                                                .overflow_hidden()
                                                .child(status_dot(status_dot_color(acc.status)))
                                                .child(
                                                    icon_tinted(
                                                        channel_platform_icon(platform),
                                                        MUTED,
                                                    )
                                                    .w(px(14.))
                                                    .h(px(14.))
                                                    .flex_shrink_0(),
                                                )
                                                .child({
                                                    let mut title_row = view()
                                                        .flex_1()
                                                        .min_w(px(0.))
                                                        .overflow_hidden()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap_1p5()
                                                        .child(
                                                            label(handle)
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .text_size(px(13.))
                                                                .truncate()
                                                                .min_w(px(0.))
                                                                .flex_shrink(1.0),
                                                        );
                                                    if let Some(hn) = host_name {
                                                        title_row = title_row.child(
                                                            render_host_suffix(hn, host_offline),
                                                        );
                                                    }
                                                    title_row
                                                })
                                                .child(status(st_text, st_tone).flex_shrink_0()),
                                        )
                                        .child(
                                            muted(if let Some(ref e) = acc.last_error {
                                                format!("{policy_text} · {e}")
                                            } else {
                                                policy_text
                                            })
                                            .text_size(px(11.5))
                                            .truncate()
                                            .min_w(px(0.)),
                                        ),
                                )
                                .child(actions),
                        );

                    if is_editing {
                        let mut edit_form = view().pt_1().gap_2().child(bound_field(
                            move || edit_name.get(),
                            move |v| edit_name.set(v.to_owned()),
                            "Label",
                        ));
                        match platform {
                            ChannelPlatform::Telegram | ChannelPlatform::Discord => {
                                let ph = if platform == ChannelPlatform::Telegram {
                                    "New BotFather token (leave blank to keep)"
                                } else {
                                    "New Discord bot token (leave blank to keep)"
                                };
                                edit_form = edit_form.child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            view().flex_1().min_w(px(0.)).child(
                                                nsh_base::input()
                                                    .w_full()
                                                    .h(px(30.))
                                                    .px_2p5()
                                                    .rounded(px(6.))
                                                    .bg(INSET)
                                                    .border_1()
                                                    .border_color(BORDER)
                                                    .focus(|s| s.border_color(ACCENT))
                                                    .text_size(px(12.))
                                                    .text_color(TEXT)
                                                    .placeholder(ph)
                                                    .masked(move || !edit_revealed.get())
                                                    .value(move || edit_token.get())
                                                    .on_change(move |v: &str| {
                                                        edit_token.set(v.to_owned());
                                                    }),
                                            ),
                                        )
                                        .child(compact_action(
                                            move || {
                                                if edit_revealed.get() { "Hide" } else { "Show" }
                                            },
                                            Variant::Quiet,
                                            move |_| edit_revealed.update(|v| *v = !*v),
                                        )),
                                );
                            }
                            ChannelPlatform::Slack => {
                                edit_form = edit_form
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                view().flex_1().min_w(px(0.)).child(
                                                    nsh_base::input()
                                                        .w_full()
                                                        .h(px(30.))
                                                        .px_2p5()
                                                        .rounded(px(6.))
                                                        .bg(INSET)
                                                        .border_1()
                                                        .border_color(BORDER)
                                                        .focus(|s| s.border_color(ACCENT))
                                                        .text_size(px(12.))
                                                        .text_color(TEXT)
                                                        .placeholder("New Bot Token (xoxb-…)")
                                                        .masked(move || !edit_revealed.get())
                                                        .value(move || edit_token.get())
                                                        .on_change(move |v: &str| {
                                                            edit_token.set(v.to_owned());
                                                        }),
                                                ),
                                            )
                                            .child(compact_action(
                                                move || {
                                                    if edit_revealed.get() {
                                                        "Hide"
                                                    } else {
                                                        "Show"
                                                    }
                                                },
                                                Variant::Quiet,
                                                move |_| edit_revealed.update(|v| *v = !*v),
                                            )),
                                    )
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                view().flex_1().min_w(px(0.)).child(
                                                    nsh_base::input()
                                                        .w_full()
                                                        .h(px(30.))
                                                        .px_2p5()
                                                        .rounded(px(6.))
                                                        .bg(INSET)
                                                        .border_1()
                                                        .border_color(BORDER)
                                                        .focus(|s| s.border_color(ACCENT))
                                                        .text_size(px(12.))
                                                        .text_color(TEXT)
                                                        .placeholder("New App Token (xapp-…)")
                                                        .masked(move || {
                                                            !edit_secondary_revealed.get()
                                                        })
                                                        .value(move || edit_app_token.get())
                                                        .on_change(move |v: &str| {
                                                            edit_app_token.set(v.to_owned());
                                                        }),
                                                ),
                                            )
                                            .child(compact_action(
                                                move || {
                                                    if edit_secondary_revealed.get() {
                                                        "Hide"
                                                    } else {
                                                        "Show"
                                                    }
                                                },
                                                Variant::Quiet,
                                                move |_| {
                                                    edit_secondary_revealed.update(|v| *v = !*v);
                                                },
                                            )),
                                    );
                            }
                            ChannelPlatform::Feishu => {
                                edit_form = edit_form
                                    .child(bound_field(
                                        move || edit_app_id.get(),
                                        move |v| edit_app_id.set(v.to_owned()),
                                        "App ID (cli_…)",
                                    ))
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                view().flex_1().min_w(px(0.)).child(
                                                    nsh_base::input()
                                                        .w_full()
                                                        .h(px(30.))
                                                        .px_2p5()
                                                        .rounded(px(6.))
                                                        .bg(INSET)
                                                        .border_1()
                                                        .border_color(BORDER)
                                                        .focus(|s| s.border_color(ACCENT))
                                                        .text_size(px(12.))
                                                        .text_color(TEXT)
                                                        .placeholder("New App Secret")
                                                        .masked(move || {
                                                            !edit_secondary_revealed.get()
                                                        })
                                                        .value(move || edit_app_secret.get())
                                                        .on_change(move |v: &str| {
                                                            edit_app_secret.set(v.to_owned());
                                                        }),
                                                ),
                                            )
                                            .child(compact_action(
                                                move || {
                                                    if edit_secondary_revealed.get() {
                                                        "Hide"
                                                    } else {
                                                        "Show"
                                                    }
                                                },
                                                Variant::Quiet,
                                                move |_| {
                                                    edit_secondary_revealed.update(|v| *v = !*v);
                                                },
                                            )),
                                    );
                            }
                        }
                        edit_form = edit_form.child(
                            view()
                                .flex_row()
                                .items_center()
                                .justify_end()
                                .gap_2()
                                .child(compact_action("Cancel", Variant::Quiet, move |_| {
                                    clear_edit();
                                }))
                                .child(
                                    compact_action("Save", Variant::Primary, move |_| {
                                        let name_val = Some(edit_name.get_untracked());
                                        let tok = edit_token.get_untracked();
                                        let aid = edit_app_id.get_untracked();
                                        let atok = edit_app_token.get_untracked();
                                        let asec = edit_app_secret.get_untracked();
                                        // Scrub secret signals immediately on submit.
                                        edit_token.set(String::new());
                                        edit_app_token.set(String::new());
                                        edit_app_secret.set(String::new());
                                        channel_state::update_channel_account_credentials(
                                            ui,
                                            channel_state::ChannelAccountUpdateRequest {
                                                account_id: aid_save.clone(),
                                                platform,
                                                name: name_val,
                                                bot_token: tok,
                                                app_id: aid,
                                                app_token: atok,
                                                app_secret: asec,
                                            },
                                            move |res| {
                                                if res.is_ok() {
                                                    let _ = editing_id.try_set(None);
                                                    let _ = edit_name.try_set(String::new());
                                                    let _ = edit_app_id.try_set(String::new());
                                                }
                                            },
                                        );
                                    })
                                    .disabled(move || channel_state::is_busy(ui, &upd_key)),
                                ),
                        );
                        row_block = row_block.child(edit_form);
                    }

                    col = col.child(row_block);
                }
                col.into_element()
            })
        })
        .child(
            view()
                .pt_2()
                .gap_1p5()
                .min_w(px(0.))
                .child(
                    label(move || {
                        let count = model.with(|m| m.pairings.len());
                        if count > 0 {
                            format!("Pending Pairings ({count})")
                        } else {
                            "Pending Pairings".to_owned()
                        }
                    })
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(13.)),
                )
                .child(dynamic(move || {
                    let pairings = model.with(|m| m.pairings.clone());
                    if pairings.is_empty() {
                        return view()
                            .py_2p5()
                            .border_t_1()
                            .border_color(BORDER)
                            .child(muted("No pending pairings").text_size(px(12.5)))
                            .into_element();
                    }
                    let mut col = view().border_t_1().border_color(BORDER).gap_0();
                    for pairing_row in pairings {
                        let ChannelPairingRow {
                            pairing: p,
                            host_name,
                            host_offline,
                        } = pairing_row;
                        let pid_ok = p.id.clone();
                        let pid_no = p.id.clone();
                        let busy_key = format!("pair:{}", p.id);
                        let busy_key2 = busy_key.clone();
                        let peer = p
                            .peer_username
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .map(|u| format!("@{}", u.trim_start_matches('@')))
                            .or_else(|| {
                                p.peer_display_name
                                    .as_deref()
                                    .filter(|s| !s.trim().is_empty())
                                    .map(str::to_owned)
                            })
                            .unwrap_or_else(|| p.peer_user_id.clone());

                        col = col.child(
                            view()
                                .py_2()
                                .border_b_1()
                                .border_color(BORDER)
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .min_w(px(0.))
                                        .flex_1()
                                        .child(
                                            icon_tinted(channel_platform_icon(p.platform), ACCENT)
                                                .w(px(13.))
                                                .h(px(13.))
                                                .flex_shrink_0(),
                                        )
                                        .child(
                                            label(peer)
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_size(px(12.5))
                                                .truncate(),
                                        )
                                        .child(
                                            muted(p.code.clone())
                                                .font_family(MONO_FONT)
                                                .text_size(px(11.5))
                                                .flex_shrink_0(),
                                        )
                                        .children(
                                            host_name
                                                .map(|hn| render_host_suffix(hn, host_offline)),
                                        ),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .flex_shrink_0()
                                        .child(
                                            compact_action(
                                                "Approve",
                                                Variant::Primary,
                                                move |_| {
                                                    channel_state::approve_pairing(
                                                        ui,
                                                        pid_ok.clone(),
                                                    );
                                                },
                                            )
                                            .disabled(
                                                move || channel_state::is_busy(ui, &busy_key),
                                            ),
                                        )
                                        .child(
                                            compact_action("Reject", Variant::Quiet, move |_| {
                                                channel_state::reject_pairing(ui, pid_no.clone());
                                            })
                                            .disabled(move || {
                                                channel_state::is_busy(ui, &busy_key2)
                                            }),
                                        ),
                                ),
                        );
                    }
                    col.into_element()
                })),
        )
}
