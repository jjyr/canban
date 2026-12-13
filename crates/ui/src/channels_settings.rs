//! Settings -> Channels: flat hairline management of external messaging accounts
//! (Telegram) and global pending DM pairing approvals.

use crate::chats::channel_state::{self, ChannelVerifyStatus};
use crate::presenter::Ui;
use canban_types::{ChannelAccountStatus, ChannelAccountSummary, PairingRequest, PairingStatus};
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;

#[derive(Clone, PartialEq, Eq)]
struct ChannelsSettingsModel {
    accounts: Vec<ChannelAccountSummary>,
    pairings: Vec<PairingRequest>,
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
        ui.snapshot.with(|snap| {
            let accounts = snap.channel_accounts.clone();
            let pairings = snap
                .channel_pairings
                .iter()
                .filter(|p| p.status == PairingStatus::Pending)
                .cloned()
                .collect();
            ChannelsSettingsModel { accounts, pairings }
        })
    });

    let add_open = ui.chats.channel.settings_add_open;
    let verify = ui.chats.channel.settings_verify;
    let busy = ui.chats.channel.settings_busy;
    let err = ui.chats.channel.settings_error;

    settings_section("Channels", "")
        .trailing(compact_action(
            move || {
                if add_open.get() {
                    "Cancel"
                } else {
                    "+ Add Telegram"
                }
            },
            Variant::Primary,
            move |_| {
                let next = !add_open.get_untracked();
                add_open.set(next);
                if !next {
                    ui.chats.channel.settings_token.set(String::new());
                    ui.chats.channel.settings_name.set(String::new());
                    verify.set(ChannelVerifyStatus::Idle);
                }
                err.set(String::new());
            },
        ))
        .child(when(
            move || add_open.get(),
            move || {
                let token_revealed = signal(false);
                view()
                    .py_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(BORDER)
                    .child(when(
                        move || !err.with(String::is_empty),
                        move || notice(move || err.get(), Tone::Danger),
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
                                        .placeholder("BotFather token")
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
                                    let tok = ui.chats.channel.settings_token.get_untracked();
                                    channel_state::verify_channel_token(ui, tok, true);
                                })
                                .disabled(move || {
                                    matches!(verify.get(), ChannelVerifyStatus::Verifying)
                                }),
                            ),
                    )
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
                                ui.chats.channel.settings_token.set(String::new());
                                ui.chats.channel.settings_name.set(String::new());
                                verify.set(ChannelVerifyStatus::Idle);
                                err.set(String::new());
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
                let mut col = view().gap_0().min_w(px(0.));
                for acc in accounts {
                    let aid_test = acc.id.clone();
                    let aid_del = acc.id.clone();
                    let aid_arm = acc.id.clone();
                    let confirming = pending_del.as_deref() == Some(acc.id.as_str());
                    let test_key = format!("test:{}", acc.id);
                    let del_key = format!("del:{}", acc.id);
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

                    col = col.child(
                        view()
                            .w_full()
                            .py_2p5()
                            .border_b_1()
                            .border_color(BORDER)
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                view()
                                    .min_w(px(0.))
                                    .flex_1()
                                    .gap_0p5()
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .min_w(px(0.))
                                            .child(status_dot(status_dot_color(acc.status)))
                                            .child(
                                                label(format!("TG · {handle}"))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_size(px(13.))
                                                    .truncate()
                                                    .min_w(px(0.)),
                                            )
                                            .child(status(st_text, st_tone)),
                                    )
                                    .child(
                                        muted(if let Some(ref e) = acc.last_error {
                                            format!("{policy_text} · {e}")
                                        } else {
                                            policy_text
                                        })
                                        .text_size(px(11.5))
                                        .truncate(),
                                    ),
                            )
                            .child(actions),
                    );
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
                    for p in pairings {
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
                                        .child(status("TG", Tone::Info))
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
