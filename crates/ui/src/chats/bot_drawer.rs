//! Unified 320px right-hand Bot & Channel Bindings drawer (Create + Edit modes).

use super::channel_state::{self, BindSourceTab, BotPermissionTier, ChannelVerifyStatus};
use super::state::{
    self, AcpRuntimesState, DrawerTab, channel_platform_icon, extract_collapsed_model_effort,
};
use super::view::{
    acp_agent_selector_list, acp_effort_selector, acp_model_combobox, acp_orchestrator_sections,
};
use crate::presenter::Ui;
use canban_types::{
    BotSchedule, ChannelAccountStatus, ChannelAccountSummary, ChannelBinding, ChannelPlatform,
    DmPolicy, DmScope, GroupPolicy, GroupSenderPolicy, GroupTrigger, PairingRequest, PairingStatus,
};
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;

pub(crate) fn channel_platform_icon_button(
    platform: ChannelPlatform,
    selected: impl Fn() -> bool + 'static,
    on_press: impl Fn(&()) + 'static,
) -> nsh_base::ButtonElement {
    let selected = computed(selected);
    let a11y_label = platform.display_name();
    press_target()
        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
        .w(px(34.))
        .h(px(30.))
        .rounded(px(RADIUS_MD))
        .flex_row()
        .items_center()
        .justify_center()
        .selected(move || selected.get())
        .bg(move || if selected.get() { SELECTED } else { INSET })
        .border_1()
        .border_color(move || if selected.get() { ACCENT } else { BORDER })
        .hover(|s| s.bg(SELECTED))
        .focus(|s| s.border_color(ACCENT))
        .active(|s| s.opacity(0.75))
        .accessibility_label(move || Some(a11y_label.into()))
        .on_press(on_press)
        .child(
            icon_tinted(channel_platform_icon(platform), move || {
                if selected.get() { ACCENT } else { MUTED }
            })
            .w(px(15.))
            .h(px(15.)),
        )
}

#[derive(Clone, PartialEq, Eq)]
struct BoundChannelRow {
    binding: ChannelBinding,
    account_platform: ChannelPlatform,
    account_handle: String,
    account_status: ChannelAccountStatus,
    policy_text: String,
}

#[derive(Clone, PartialEq, Eq)]
struct TargetMachineOption {
    host_id: String,
    name: String,
    offline: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct DrawerMachineContext {
    is_multi_host: bool,
    selected_host_id: String,
    selected_host_name: String,
    selected_host_offline: bool,
    options: Vec<TargetMachineOption>,
}

#[derive(Clone, PartialEq, Eq)]
struct DrawerChannelData {
    bound: Vec<BoundChannelRow>,
    accounts: Vec<ChannelAccountSummary>,
    pairings: Vec<PairingRequest>,
}

fn account_display_handle(acc: &ChannelAccountSummary) -> String {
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

fn account_status_color(status: ChannelAccountStatus) -> ThemeColor {
    match status {
        ChannelAccountStatus::Connected => SUCCESS,
        ChannelAccountStatus::Connecting | ChannelAccountStatus::RateLimited => ATTENTION,
        ChannelAccountStatus::AuthError => DANGER,
        ChannelAccountStatus::Disconnected => MUTED,
    }
}

pub fn bot_drawer(ui: Ui, presence: canban_ui_kit::motion::Presence) -> impl IntoElement {
    on_key_with(
        "escape",
        KeyOptions {
            when: nsh_core::keymap::When::Always,
            over_focused: nsh_core::keymap::OverFocused::Always,
            ..Default::default()
        },
        move |_| {
            if ui.has_blocking_overlay() || ui.chats.popovers.rename_conv_open.get_untracked() {
                return;
            }
            channel_state::close_bind_panel(ui);
            let _ = ui.chats.drawer_open.try_set(false);
        },
    );
    let saving = computed(move || {
        ui.chats
            .bot_editor
            .draft
            .with(state::BotSettingsDraft::is_saving)
    });
    let create_mode = computed(move || {
        ui.chats
            .bot_editor
            .draft
            .with(state::BotSettingsDraft::is_create_mode)
    });
    let can_delete = computed(move || {
        ui.chats
            .bot_editor
            .draft
            .with(state::BotSettingsDraft::can_delete)
    });
    let confirm_delete = computed(move || {
        ui.chats
            .bot_editor
            .draft
            .with(state::BotSettingsDraft::is_delete_armed)
    });
    let target_host_id = computed(move || {
        let (explicit_host, bot_id) = ui.chats.bot_editor.draft.with(|s| {
            (
                s.target_host_id.trim().to_owned(),
                s.edit_bot_id().unwrap_or_default().trim().to_owned(),
            )
        });
        if !bot_id.is_empty() {
            let snap_host = ui.snapshot.with(|snap| snap.host_of(&bot_id).to_owned());
            if !snap_host.is_empty() && (snap_host != "local" || explicit_host.is_empty()) {
                return snap_host;
            }
        }
        if !explicit_host.is_empty() {
            return explicit_host;
        }
        let hosts = ui.hosts.get();
        ui.snapshot
            .with(|snap| state::operating_host_id(&hosts, snap))
    });
    let machine_ctx = computed(move || {
        let selected_host_id = target_host_id.get();
        let hosts = ui.hosts.get();
        ui.snapshot.with(|snap| {
            let is_multi_host = state::is_multi_host_workspace(snap, &hosts);
            let options = state::ordered_target_hosts(snap, &hosts)
                .into_iter()
                .map(|h| {
                    let offline = state::is_host_offline(snap, &hosts, &h.id);
                    TargetMachineOption {
                        host_id: h.id,
                        name: h.name,
                        offline,
                    }
                })
                .collect();
            let selected_host_name =
                state::resolve_host_display_name(snap, &hosts, &selected_host_id);
            let selected_host_offline = state::is_host_offline(snap, &hosts, &selected_host_id);
            DrawerMachineContext {
                is_multi_host,
                selected_host_id,
                selected_host_name,
                selected_host_offline,
                options,
            }
        })
    });
    let target_host_online_state = computed(move || {
        machine_ctx.with(|m| (m.selected_host_id.clone(), m.selected_host_offline))
    });
    effect(move || {
        let (hid, offline) = target_host_online_state.get();
        if !hid.is_empty() && !offline {
            state::ensure_acp_runtimes_for_host(ui, &hid);
        }
    });
    let channel_data = computed(move || build_drawer_channel_data(ui));

    view()
        .element_ref(&presence.region)
        .bind_opacity(&presence.opacity)
        .w(px(320.))
        .h_full()
        .flex_shrink_0()
        .bg(SURFACE)
        .border_l_1()
        .border_color(BORDER)
        .flex_col()
        .child(
            view()
                .h(px(40.))
                .px_3()
                .flex_shrink_0()
                .border_b_1()
                .border_color(BORDER)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    label(move || {
                        if create_mode.get() {
                            "New Bot"
                        } else {
                            "Bot Settings"
                        }
                    })
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(13.)),
                )
                .child(chrome_button(Icon::Close, "Close", move |_| {
                    channel_state::close_bind_panel(ui);
                    ui.chats.drawer_open.set(false);
                })),
        )
        .child(when(
            move || !create_mode.get() && machine_ctx.with(|m| m.is_multi_host),
            move || edit_machine_row(machine_ctx),
        ))
        .child(when(
            move || !create_mode.get(),
            move || drawer_tab_bar(ui, channel_data),
        ))
        .child(scroll().flex_1().min_h(px(0.)).child(bot_drawer_body(
            ui,
            target_host_id,
            machine_ctx,
            channel_data,
        )))
        .child(
            view()
                .flex_shrink_0()
                .px_3()
                .py_2()
                .border_t_1()
                .border_color(BORDER)
                .bg(SURFACE)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(dynamic(move || {
                    if !can_delete.get() {
                        return view().into_element();
                    }
                    if confirm_delete.get() {
                        return view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                compact_action("Delete", Variant::Danger, move |_| {
                                    if let Some(bid) = ui
                                        .chats
                                        .bot_editor
                                        .draft
                                        .with_untracked(|s| s.edit_bot_id().map(str::to_owned))
                                    {
                                        channel_state::delete_bot(ui, bid);
                                    }
                                })
                                .disabled(move || saving.get()),
                            )
                            .child(compact_action("Cancel", Variant::Quiet, move |_| {
                                ui.chats
                                    .bot_editor
                                    .draft
                                    .update(state::BotSettingsDraft::disarm_delete);
                            }))
                            .into_element();
                    }
                    compact_action("Delete", Variant::Quiet, move |_| {
                        ui.chats
                            .bot_editor
                            .draft
                            .update(state::BotSettingsDraft::arm_delete);
                    })
                    .disabled(move || saving.get())
                    .into_element()
                }))
                .child(
                    compact_action(
                        move || {
                            if create_mode.get() { "Create" } else { "Save" }
                        },
                        Variant::Primary,
                        move |_| {
                            state::save_bot_settings(ui);
                        },
                    )
                    .disabled(move || saving.get()),
                ),
        )
}

fn edit_machine_row(machine_ctx: Memo<DrawerMachineContext>) -> impl IntoElement {
    dynamic(move || {
        let ctx = machine_ctx.get();
        view()
            .px_3()
            .py_1p5()
            .flex_shrink_0()
            .border_b_1()
            .border_color(BORDER)
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(muted("Machine").text_size(px(11.5)).flex_shrink_0())
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .min_w(px(0.))
                    .child(status_dot(if ctx.selected_host_offline {
                        MUTED
                    } else {
                        SUCCESS
                    }))
                    .child(
                        label(ctx.selected_host_name)
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if ctx.selected_host_offline {
                                MUTED
                            } else {
                                TEXT
                            })
                            .truncate()
                            .min_w(px(0.)),
                    )
                    .children(
                        ctx.selected_host_offline
                            .then(|| muted("Offline").text_size(px(11.)).flex_shrink_0()),
                    ),
            )
            .into_element()
    })
}

fn create_machine_selector(ui: Ui, machine_ctx: Memo<DrawerMachineContext>) -> impl IntoElement {
    dynamic(move || {
        let ctx = machine_ctx.get();
        if !ctx.is_multi_host {
            return view().into_element();
        }
        let mut list = view().gap_0().min_w(px(0.));
        for opt in ctx.options {
            let is_sel = opt.host_id == ctx.selected_host_id;
            let hid = opt.host_id.clone();
            let offline = opt.offline;
            list =
                list.child(
                    press_target()
                        .w_full()
                        .px_2()
                        .py_1p5()
                        .border_b_1()
                        .border_color(BORDER)
                        .bg(if is_sel { SELECTED } else { CLEAR })
                        .hover(|s| s.bg(if is_sel { SELECTED } else { INSET }))
                        .focus(|s| s.border_color(ACCENT))
                        .disabled_style(|s| s.opacity(0.45))
                        .disabled(offline)
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_press(move || {
                            if !offline {
                                state::set_create_bot_host(ui, hid.clone());
                            }
                        })
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .min_w(px(0.))
                                .flex_1()
                                .overflow_hidden()
                                .child(status_dot(if offline { MUTED } else { SUCCESS }))
                                .child(
                                    label(opt.name)
                                        .text_size(px(12.5))
                                        .text_color(if offline { MUTED } else { TEXT })
                                        .font_weight(if is_sel {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .flex_1()
                                        .min_w(px(0.))
                                        .truncate(),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .children(offline.then(|| muted("Offline").text_size(px(11.))))
                                .children(is_sel.then(|| {
                                    icon_tinted(Icon::Check, ACCENT).w(px(13.)).h(px(13.))
                                })),
                        ),
                );
        }
        view()
            .gap_1()
            .min_w(px(0.))
            .child(muted("Machine").text_size(px(11.5)))
            .child(list)
            .into_element()
    })
}

fn build_drawer_channel_data(ui: Ui) -> DrawerChannelData {
    let (bot_id, _target_host) = ui
        .chats
        .bot_editor
        .draft
        .with(|s| (s.edit_bot_id().map(str::to_owned), s.target_host_id.clone()));
    let _hosts_connectivity: Vec<(String, bool)> = ui.hosts.with(|hosts| {
        hosts
            .iter()
            .map(|h| (h.id.clone(), h.is_offline()))
            .collect()
    });
    let host_id = channel_state::active_drawer_host(ui);
    ui.snapshot.with(|snap| {
        let accounts = channel_state::channel_accounts_for_host(snap, &host_id);
        let Some(bot_id) = bot_id else {
            return DrawerChannelData {
                bound: Vec::new(),
                accounts,
                pairings: Vec::new(),
            };
        };
        let bare_bot = state::strip_host_prefix(&bot_id);
        let mut bound_account_ids = std::collections::BTreeSet::new();
        let mut bound = Vec::new();
        for b in channel_state::channel_bindings_for_bot(snap, &host_id, &bot_id) {
            bound_account_ids.insert(b.account_id.clone());
            let acc = accounts.iter().find(|a| a.id == b.account_id);
            let platform = acc.map(|a| a.platform).unwrap_or_default();
            let handle = acc
                .map(account_display_handle)
                .unwrap_or_else(|| b.account_id.clone());
            let st = acc
                .map(|a| a.status)
                .unwrap_or(ChannelAccountStatus::Disconnected);
            let default_pol = canban_types::ChannelPolicyConfig::default();
            let pol = acc.map(|a| &a.policy).unwrap_or(&default_pol);
            let policy_text = channel_state::policy_summary(channel_state::binding_policy(&b, pol));
            bound.push(BoundChannelRow {
                binding: b,
                account_platform: platform,
                account_handle: handle,
                account_status: st,
                policy_text,
            });
        }
        for acc in &accounts {
            if state::channel_account_matches_bot(snap, acc, &host_id, bare_bot) {
                bound_account_ids.insert(acc.id.clone());
            }
        }
        let pairings =
            channel_state::channel_pairings_for_host(snap, &host_id, Some(&bound_account_ids))
                .into_iter()
                .filter(|p| p.status == PairingStatus::Pending)
                .collect();
        DrawerChannelData {
            bound,
            accounts,
            pairings,
        }
    })
}

fn drawer_tab_bar(ui: Ui, channel_data: Memo<DrawerChannelData>) -> impl IntoElement {
    let active_tab = ui.chats.drawer_tab;
    let bound_count = computed(move || channel_data.with(|d| d.bound.len()));
    let pending_pairings = computed(move || channel_data.with(|d| d.pairings.len()));

    view()
        .h(px(34.))
        .px_3()
        .flex_shrink_0()
        .border_b_1()
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .gap_4()
        .child(drawer_tab_button(
            "General",
            move || active_tab.get() == DrawerTab::General,
            move || state::switch_drawer_tab(ui, DrawerTab::General),
            view(),
        ))
        .child(drawer_tab_button(
            "Channels",
            move || active_tab.get() == DrawerTab::Channels,
            move || state::switch_drawer_tab(ui, DrawerTab::Channels),
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .child(when(
                    move || bound_count.get() > 0,
                    move || {
                        muted(move || bound_count.get().to_string())
                            .font_family(MONO_FONT)
                            .text_size(px(10.5))
                    },
                ))
                .child(when(
                    move || pending_pairings.get() > 0,
                    move || status_dot(ATTENTION),
                )),
        ))
        .child(drawer_tab_button(
            "Schedules",
            move || active_tab.get() == DrawerTab::Schedules,
            move || state::switch_drawer_tab(ui, DrawerTab::Schedules),
            view(),
        ))
}

fn drawer_tab_button(
    title: &'static str,
    active: impl Fn() -> bool + Copy + 'static,
    on_click: impl Fn() + 'static,
    trailing: impl IntoElement,
) -> impl IntoElement {
    press_target()
        .h_full()
        .flex_row()
        .items_center()
        .gap_1()
        .border_b_1()
        .border_color(move || if active() { ACCENT } else { CLEAR })
        .on_press(on_click)
        .child(
            label(title)
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(move || if active() { TEXT } else { MUTED }),
        )
        .child(trailing)
}

fn bot_drawer_body(
    ui: Ui,
    target_host_id: Memo<String>,
    machine_ctx: Memo<DrawerMachineContext>,
    channel_data: Memo<DrawerChannelData>,
) -> impl IntoElement {
    let err = computed(move || {
        ui.chats
            .bot_editor
            .draft
            .with(|s| s.error_message().to_owned())
    });
    let create_mode = computed(move || {
        ui.chats
            .bot_editor
            .draft
            .with(state::BotSettingsDraft::is_create_mode)
    });
    let active_tab = ui.chats.drawer_tab;
    let tier = computed(move || ui.chats.bot_editor.draft.with(|s| s.permission_tier));
    let new_schedule_open = computed(move || {
        ui.chats
            .bot_editor
            .draft
            .with(state::BotSettingsDraft::is_schedule_open)
    });
    let schedule_busy = computed(move || {
        ui.chats
            .bot_editor
            .draft
            .with(state::BotSettingsDraft::is_schedule_busy)
    });
    let schedule_err = computed(move || {
        ui.chats
            .bot_editor
            .draft
            .with(|s| s.schedule_error().to_owned())
    });

    let active_bot = computed(move || {
        let bot_id = ui
            .chats
            .bot_editor
            .draft
            .with(|s| s.edit_bot_id().map(str::to_owned))?;
        ui.snapshot
            .with(|snap| snap.bots.iter().find(|b| b.id == bot_id).cloned())
    });

    let schedules = computed(move || {
        let Some(bot_id) = ui
            .chats
            .bot_editor
            .draft
            .with(|s| s.edit_bot_id().map(str::to_owned))
        else {
            return Vec::new();
        };
        let target_host = target_host_id.get();
        let bare = state::strip_host_prefix(&bot_id);
        ui.snapshot.with(|snap| {
            snap.bot_schedules
                .iter()
                .filter(|sc| state::bot_schedule_matches_bot(snap, sc, &target_host, bare))
                .cloned()
                .collect::<Vec<BotSchedule>>()
        })
    });

    view().p_3().gap_3().min_w(px(0.)).child(dynamic(move || {
        let effective_tab = if create_mode.get() {
            DrawerTab::General
        } else {
            active_tab.get()
        };
        match effective_tab {
            DrawerTab::General => view()
                .gap_3()
                .min_w(px(0.))
                .child(when(
                    move || !err.get().is_empty(),
                    move || notice(move || err.get(), Tone::Attention),
                ))
                .child(when(
                    move || create_mode.get() && machine_ctx.with(|m| m.is_multi_host),
                    move || create_machine_selector(ui, machine_ctx),
                ))
                .child(
                    view()
                        .gap_1()
                        .child(muted("Name").text_size(px(11.5)))
                        .child(bound_field(
                            move || ui.chats.bot_editor.draft.with(|s| s.name.clone()),
                            move |v| {
                                ui.chats.bot_editor.draft.update(|s| {
                                    s.name = v.to_owned();
                                    s.mark_dirty();
                                });
                            },
                            "Bot name",
                        )),
                )
                .child(acp_agent_selector_list(
                    ui,
                    move || target_host_id.get(),
                    move || {
                        if create_mode.get() {
                            return ui.chats.bot_editor.draft.with(|s| {
                                if s.acp_agent.is_empty() {
                                    "agy".to_owned()
                                } else {
                                    s.acp_agent.clone()
                                }
                            });
                        }
                        let hid = target_host_id.get();
                        let rt = state::acp_runtimes_for_host(ui, &hid);
                        active_bot
                            .get()
                            .map(|b| state::bot_effective_acp_agent(&b, &rt))
                            .unwrap_or_else(|| {
                                if rt.default_acp_agent.trim().is_empty() {
                                    "agy".to_owned()
                                } else {
                                    rt.default_acp_agent.clone()
                                }
                            })
                    },
                    move |agent| {
                        let edit_bot_id = ui
                            .chats
                            .bot_editor
                            .draft
                            .with_untracked(|s| s.edit_bot_id().map(str::to_owned));
                        if let Some(bot_id) = edit_bot_id {
                            state::update_bot_acp_config(ui, bot_id, Some(agent), None, None);
                        } else {
                            let hid = target_host_id.get_untracked();
                            let rt_state = state::acp_runtimes_for_host_untracked(ui, &hid);
                            let eff_rt = if rt_state.loaded || !rt_state.runtimes.is_empty() {
                                rt_state.runtime(&agent).cloned()
                            } else {
                                AcpRuntimesState::fallback_preview()
                                    .runtime(&agent)
                                    .cloned()
                            };
                            let supported = eff_rt
                                .as_ref()
                                .map(|r| state::supported_efforts_for_acp_model(r, None))
                                .unwrap_or_default();
                            ui.chats.bot_editor.draft.update(|s| {
                                s.select_create_acp_agent(agent, &supported);
                            });
                        }
                    },
                ))
                .child(acp_model_combobox(
                    ui,
                    move || target_host_id.get(),
                    move || {
                        if create_mode.get() {
                            return ui.chats.bot_editor.draft.with(|s| {
                                if s.acp_agent.is_empty() {
                                    "agy".to_owned()
                                } else {
                                    s.acp_agent.clone()
                                }
                            });
                        }
                        let hid = target_host_id.get();
                        let rt = state::acp_runtimes_for_host(ui, &hid);
                        active_bot
                            .get()
                            .map(|b| state::bot_effective_acp_agent(&b, &rt))
                            .unwrap_or_else(|| {
                                if rt.default_acp_agent.trim().is_empty() {
                                    "agy".to_owned()
                                } else {
                                    rt.default_acp_agent.clone()
                                }
                            })
                    },
                    move || {
                        if create_mode.get() {
                            ui.chats.bot_editor.draft.with(|s| s.model.clone())
                        } else {
                            active_bot.get().and_then(|b| b.model)
                        }
                    },
                    move |model| {
                        let edit_bot_id = ui
                            .chats
                            .bot_editor
                            .draft
                            .with_untracked(|s| s.edit_bot_id().map(str::to_owned));
                        if let Some(bot_id) = edit_bot_id {
                            state::update_bot_acp_config(ui, bot_id, None, Some(model), None);
                        } else {
                            let agent = ui.chats.bot_editor.draft.with_untracked(|s| {
                                if s.acp_agent.is_empty() {
                                    "agy".to_owned()
                                } else {
                                    s.acp_agent.clone()
                                }
                            });
                            let hid = target_host_id.get_untracked();
                            let rt_state = state::acp_runtimes_for_host_untracked(ui, &hid);
                            let eff_rt = if rt_state.loaded || !rt_state.runtimes.is_empty() {
                                rt_state.runtime(&agent).cloned()
                            } else {
                                AcpRuntimesState::fallback_preview()
                                    .runtime(&agent)
                                    .cloned()
                            };
                            let supported = eff_rt
                                .as_ref()
                                .map(|r| {
                                    state::supported_efforts_for_acp_model(r, model.as_deref())
                                })
                                .unwrap_or_default();
                            ui.chats.bot_editor.draft.update(|s| {
                                if !model
                                    .as_deref()
                                    .is_some_and(state::is_any_orchestrator_model_id)
                                {
                                    s.orchestrator = None;
                                }
                                if !state::is_effort_supported(
                                    &supported,
                                    s.reasoning_effort.as_deref(),
                                ) {
                                    s.reasoning_effort = None;
                                }
                                s.model = model;
                                s.mark_dirty();
                            });
                        }
                    },
                ))
                .child(dynamic(move || {
                    let is_create = create_mode.get();
                    let hid = target_host_id.get();
                    let raw_rt = state::acp_runtimes_for_host(ui, &hid);
                    let rt_state = if raw_rt.loaded || !raw_rt.runtimes.is_empty() {
                        raw_rt
                    } else {
                        AcpRuntimesState::fallback_preview()
                    };
                    let (bot_agent, selected_model, bot_effort, bot_orch) = if is_create {
                        ui.chats.bot_editor.draft.with(|s| {
                            (
                                (!s.acp_agent.trim().is_empty()).then(|| s.acp_agent.clone()),
                                s.model.clone(),
                                s.reasoning_effort.clone(),
                                s.orchestrator.clone(),
                            )
                        })
                    } else {
                        active_bot
                            .get()
                            .map(|b| {
                                let a = b.acp_agent.trim();
                                let agent_opt = if !a.is_empty() {
                                    Some(a.to_owned())
                                } else {
                                    let pid = b.profile_id.trim();
                                    (!pid.is_empty() && rt_state.runtime(pid).is_some())
                                        .then(|| pid.to_owned())
                                };
                                (agent_opt, b.model, b.reasoning_effort, b.orchestrator)
                            })
                            .unwrap_or((None, None, None, None))
                    };
                    let bot_layer = canban_types::SessionConfigLayer {
                        agent: bot_agent.as_deref(),
                        model: selected_model.as_deref(),
                        effort: bot_effort.as_deref(),
                        orchestrator: bot_orch.as_ref(),
                    };
                    let resolved = state::resolve_ui_session_config_from_layers(
                        canban_types::SessionConfigLayer::default(),
                        Some(bot_layer),
                        &rt_state,
                    );
                    let Some(rt_entry) = rt_state.runtime(&resolved.agent).cloned() else {
                        return view().into_element();
                    };
                    if resolved.is_orchestrator {
                        return view()
                            .pt_1()
                            .gap_1p5()
                            .child(muted("Orchestrator").text_size(px(11.5)))
                            .child(acp_orchestrator_sections(
                                ui,
                                rt_entry,
                                move || {
                                    if create_mode.get() {
                                        ui.chats.bot_editor.draft.with(|s| s.orchestrator.clone())
                                    } else {
                                        active_bot.get().and_then(|b| b.orchestrator)
                                    }
                                },
                                move || None,
                                None,
                                move |next_orch| {
                                    let edit_bot_id = ui
                                        .chats
                                        .bot_editor
                                        .draft
                                        .with_untracked(|s| s.edit_bot_id().map(str::to_owned));
                                    if let Some(bot_id) = edit_bot_id {
                                        state::update_bot_orchestrator(ui, bot_id, next_orch);
                                    } else {
                                        ui.chats.bot_editor.draft.update(|s| {
                                            s.orchestrator = next_orch;
                                            s.mark_dirty();
                                        });
                                    }
                                },
                            ))
                            .into_element();
                    }
                    let supported = state::supported_efforts_for_acp_model(
                        &rt_entry,
                        resolved.display_model.as_deref(),
                    );
                    if supported.is_empty() {
                        return view().into_element();
                    }
                    acp_effort_selector(
                        supported,
                        move || {
                            if create_mode.get() {
                                ui.chats
                                    .bot_editor
                                    .draft
                                    .with(|s| s.reasoning_effort.clone())
                            } else if let Some(b) = active_bot.get() {
                                if b.reasoning_effort
                                    .as_deref()
                                    .map(str::trim)
                                    .is_some_and(|s| !s.is_empty())
                                {
                                    b.reasoning_effort
                                } else {
                                    let hid = target_host_id.get();
                                    let rt = state::acp_runtimes_for_host(ui, &hid);
                                    let agent = state::bot_effective_acp_agent(&b, &rt);
                                    let raw_models = rt
                                        .runtime(&agent)
                                        .and_then(|r| r.capabilities.as_ref())
                                        .map(|c| c.models.as_slice())
                                        .unwrap_or(&[]);
                                    b.model.as_deref().and_then(|m| {
                                        extract_collapsed_model_effort(m, raw_models)
                                            .map(|(_, eff)| eff.to_owned())
                                    })
                                }
                            } else {
                                None
                            }
                        },
                        move |effort| {
                            let edit_bot_id = ui
                                .chats
                                .bot_editor
                                .draft
                                .with_untracked(|s| s.edit_bot_id().map(str::to_owned));
                            if let Some(bot_id) = edit_bot_id {
                                ui.chats.bot_editor.draft.update(|s| {
                                    s.reasoning_effort = effort.clone();
                                });
                                state::update_bot_acp_config(ui, bot_id, None, None, Some(effort));
                            } else {
                                ui.chats.bot_editor.draft.update(|s| {
                                    s.reasoning_effort = effort;
                                    s.mark_dirty();
                                });
                            }
                        },
                    )
                    .into_element()
                }))
                .child(
                    view()
                        .gap_1()
                        .child(muted("Instruction").text_size(px(11.5)))
                        .child(
                            nsh_base::input()
                                .multiline(true)
                                .value(move || {
                                    ui.chats
                                        .bot_editor
                                        .draft
                                        .with(|s| s.role_instruction.clone())
                                })
                                .on_change(move |v: &str| {
                                    ui.chats.bot_editor.draft.update(|s| {
                                        s.role_instruction = v.to_owned();
                                        s.mark_dirty();
                                    });
                                })
                                .min_h(px(84.))
                                .px_2p5()
                                .py_2()
                                .bg(BACKGROUND)
                                .border_1()
                                .border_color(BORDER)
                                .rounded(px(RADIUS))
                                .text_size(px(12.5))
                                .text_color(TEXT),
                        ),
                )
                .child(
                    view()
                        .gap_1p5()
                        .pt_2()
                        .border_t_1()
                        .border_color(BORDER)
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            muted("Mode")
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .child(compact_segment(
                                    "Strict",
                                    None,
                                    move || tier.get() == BotPermissionTier::Strict,
                                    move |_| {
                                        ui.chats.bot_editor.draft.update(|s| {
                                            s.permission_tier = BotPermissionTier::Strict;
                                            s.mark_dirty();
                                        });
                                    },
                                ))
                                .child(compact_segment(
                                    "Balanced",
                                    None,
                                    move || tier.get() == BotPermissionTier::Balanced,
                                    move |_| {
                                        ui.chats.bot_editor.draft.update(|s| {
                                            s.permission_tier = BotPermissionTier::Balanced;
                                            s.mark_dirty();
                                        });
                                    },
                                ))
                                .child(compact_segment(
                                    "Auto",
                                    None,
                                    move || tier.get() == BotPermissionTier::Auto,
                                    move |_| {
                                        ui.chats.bot_editor.draft.update(|s| {
                                            s.permission_tier = BotPermissionTier::Auto;
                                            s.mark_dirty();
                                        });
                                    },
                                )),
                        ),
                )
                .into_element(),
            DrawerTab::Channels => view()
                .gap_3()
                .min_w(px(0.))
                .child(channel_bindings_section(ui, channel_data))
                .child(when(
                    move || !channel_data.with(|d| d.pairings.is_empty()),
                    move || pending_pairings_section(ui, channel_data),
                ))
                .into_element(),
            DrawerTab::Schedules => schedules_section(
                ui,
                schedules,
                new_schedule_open,
                schedule_busy,
                schedule_err,
            )
            .into_element(),
        }
    }))
}

fn channel_bindings_section(ui: Ui, channel_data: Memo<DrawerChannelData>) -> impl IntoElement {
    let bind_open = computed(move || ui.chats.channel.bind_draft.with(|d| d.open));

    view()
        .gap_1p5()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    muted("CHANNEL BINDINGS")
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(
                            compact_action("Docs ↗", Variant::Quiet, move |_| {
                                let target_platform =
                                    ui.chats.channel.bind_draft.with_untracked(|d| {
                                        (d.open && d.tab == BindSourceTab::NewAccount)
                                            .then_some(d.platform)
                                    });
                                crate::links::open(
                                    ui,
                                    channel_state::channel_docs_url(target_platform),
                                );
                            })
                            .accessibility_label("Open Channels setup docs"),
                        )
                        .child(compact_action(
                            move || {
                                if bind_open.get() { "Cancel" } else { "+ Bind" }
                            },
                            Variant::Quiet,
                            move |_| {
                                if ui.chats.channel.bind_draft.with_untracked(|d| d.open) {
                                    channel_state::close_bind_panel(ui);
                                } else {
                                    channel_state::open_bind_panel(ui);
                                }
                            },
                        )),
                ),
        )
        .child(dynamic(move || {
            let data = channel_data.get();
            if data.bound.is_empty() {
                return muted("No bound channels").text_size(px(12.)).into_element();
            }
            let mut col = view().gap_0();
            for row in data.bound {
                let bid = row.binding.id.clone();
                let busy_key = format!("unbind:{bid}");
                let title_line = if let Some(ct) = row
                    .binding
                    .chat_title
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    format!("{} · #{ct}", row.account_handle)
                } else {
                    row.account_handle.clone()
                };
                col = col.child(
                    view()
                        .py_1p5()
                        .border_b_1()
                        .border_color(BORDER)
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            view()
                                .min_w(px(0.))
                                .flex_1()
                                .gap_0p5()
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .min_w(px(0.))
                                        .child(status_dot(account_status_color(row.account_status)))
                                        .child(
                                            icon_tinted(
                                                channel_platform_icon(row.account_platform),
                                                MUTED,
                                            )
                                            .w(px(13.))
                                            .h(px(13.))
                                            .flex_shrink_0(),
                                        )
                                        .child(
                                            label(title_line)
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .truncate()
                                                .min_w(px(0.))
                                                .flex_1(),
                                        ),
                                )
                                .child(
                                    muted(row.policy_text)
                                        .text_size(px(11.))
                                        .truncate()
                                        .min_w(px(0.)),
                                ),
                        )
                        .child(
                            compact_action("×", Variant::Quiet, move |_| {
                                channel_state::unbind_channel(ui, bid.clone());
                            })
                            .flex_shrink_0()
                            .accessibility_label(|| Some("Unbind channel".into()))
                            .disabled(move || channel_state::is_busy(ui, &busy_key)),
                        ),
                );
            }
            col.into_element()
        }))
        .child(when(
            move || bind_open.get(),
            move || inline_bind_panel(ui, channel_data),
        ))
}

fn inline_bind_panel(ui: Ui, channel_data: Memo<DrawerChannelData>) -> impl IntoElement {
    let tab = computed(move || ui.chats.channel.bind_draft.with(|d| d.tab));
    let busy = computed(move || ui.chats.channel.bind_draft.with(|d| d.busy));
    let err = computed(move || ui.chats.channel.bind_draft.with(|d| d.error.clone()));
    let verify = computed(move || ui.chats.channel.bind_draft.with(|d| d.verify.clone()));
    let dm_scope = computed(move || ui.chats.channel.bind_draft.with(|d| d.dm_scope));
    let dm_policy = computed(move || ui.chats.channel.bind_draft.with(|d| d.dm_policy));
    let group_policy = computed(move || ui.chats.channel.bind_draft.with(|d| d.group_policy));
    let group_trigger = computed(move || ui.chats.channel.bind_draft.with(|d| d.group_trigger));
    let sender_policy =
        computed(move || ui.chats.channel.bind_draft.with(|d| d.group_sender_policy));

    view()
        .pt_2()
        .pb_2()
        .gap_2()
        .border_b_1()
        .border_color(BORDER)
        .child(when(
            move || !err.get().is_empty(),
            move || notice(move || err.get(), Tone::Danger),
        ))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .child(compact_segment(
                    "Existing",
                    None,
                    move || tab.get() == BindSourceTab::Existing,
                    move |_| {
                        ui.chats.channel.bind_draft.update(|d| {
                            d.tab = BindSourceTab::Existing;
                            d.error.clear();
                        });
                    },
                ))
                .child(compact_segment(
                    "New Account",
                    None,
                    move || tab.get() == BindSourceTab::NewAccount,
                    move |_| {
                        ui.chats.channel.bind_draft.update(|d| {
                            d.tab = BindSourceTab::NewAccount;
                            d.error.clear();
                        });
                    },
                )),
        )
        .child(dynamic(move || match tab.get() {
            BindSourceTab::Existing => {
                let accounts = channel_data.with(|d| d.accounts.clone());
                let selected_id = ui
                    .chats
                    .channel
                    .bind_draft
                    .with(|d| d.existing_account_id.clone());
                if accounts.is_empty() {
                    return muted("No channel accounts")
                        .text_size(px(12.))
                        .into_element();
                }
                let mut col = view().gap_1();
                for acc in accounts {
                    let aid = acc.id.clone();
                    let is_sel = selected_id == aid;
                    let handle = account_display_handle(&acc);
                    col = col.child(
                        press_target()
                            .w_full()
                            .px_2()
                            .py_1()
                            .rounded(px(RADIUS_MD))
                            .bg(if is_sel { INSET } else { CLEAR })
                            .hover(|s| s.bg(INSET))
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .on_press(move |_: &()| {
                                ui.chats.channel.bind_draft.update(|d| {
                                    d.existing_account_id = aid.clone();
                                    d.error.clear();
                                });
                            })
                            .child(status_dot(account_status_color(acc.status)))
                            .child(
                                icon_tinted(
                                    channel_platform_icon(acc.platform),
                                    if is_sel { ACCENT } else { MUTED },
                                )
                                .w(px(13.))
                                .h(px(13.))
                                .flex_shrink_0(),
                            )
                            .child(
                                label(handle)
                                    .text_size(px(12.))
                                    .font_weight(if is_sel {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .truncate()
                                    .min_w(px(0.)),
                            ),
                    );
                }
                col.into_element()
            }
            BindSourceTab::NewAccount => {
                let platform = computed(move || ui.chats.channel.bind_draft.with(|d| d.platform));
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
                            ui.chats.channel.bind_draft.update(|d| {
                                if d.platform != p {
                                    d.platform = p;
                                    d.clear_secrets();
                                    d.app_id.clear();
                                    d.verify = ChannelVerifyStatus::Idle;
                                    d.error.clear();
                                }
                            });
                            token_revealed.set(false);
                            secondary_revealed.set(false);
                        },
                    ));
                }
                view()
                    .gap_1p5()
                    .child(plat_row)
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
                                .gap_1()
                                .child(
                                    view().flex_1().min_w(px(0.)).child(
                                        nsh_base::input()
                                            .w_full()
                                            .h(px(30.))
                                            .px_2p5()
                                            .rounded(px(RADIUS_MD))
                                            .bg(INSET)
                                            .border_1()
                                            .border_color(BORDER)
                                            .focus(|s| s.border_color(ACCENT))
                                            .text_size(px(12.))
                                            .text_color(TEXT)
                                            .placeholder(placeholder)
                                            .masked(move || !token_revealed.get())
                                            .value(move || {
                                                ui.chats
                                                    .channel
                                                    .bind_draft
                                                    .with(|d| d.token.clone())
                                            })
                                            .on_change(move |v: &str| {
                                                ui.chats.channel.bind_draft.update(|d| {
                                                    d.token = v.to_owned();
                                                    d.verify = ChannelVerifyStatus::Idle;
                                                    d.error.clear();
                                                });
                                            }),
                                    ),
                                )
                                .child(compact_action(
                                    move || if token_revealed.get() { "Hide" } else { "Show" },
                                    Variant::Quiet,
                                    move |_| token_revealed.update(|v| *v = !*v),
                                ))
                                .into_element()
                        }
                        ChannelPlatform::Slack => view()
                            .gap_1p5()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        view().flex_1().min_w(px(0.)).child(
                                            nsh_base::input()
                                                .w_full()
                                                .h(px(30.))
                                                .px_2p5()
                                                .rounded(px(RADIUS_MD))
                                                .bg(INSET)
                                                .border_1()
                                                .border_color(BORDER)
                                                .focus(|s| s.border_color(ACCENT))
                                                .text_size(px(12.))
                                                .text_color(TEXT)
                                                .placeholder("Bot Token (xoxb-…)")
                                                .masked(move || !token_revealed.get())
                                                .value(move || {
                                                    ui.chats
                                                        .channel
                                                        .bind_draft
                                                        .with(|d| d.token.clone())
                                                })
                                                .on_change(move |v: &str| {
                                                    ui.chats.channel.bind_draft.update(|d| {
                                                        d.token = v.to_owned();
                                                        d.verify = ChannelVerifyStatus::Idle;
                                                        d.error.clear();
                                                    });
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
                                    .gap_1()
                                    .child(
                                        view().flex_1().min_w(px(0.)).child(
                                            nsh_base::input()
                                                .w_full()
                                                .h(px(30.))
                                                .px_2p5()
                                                .rounded(px(RADIUS_MD))
                                                .bg(INSET)
                                                .border_1()
                                                .border_color(BORDER)
                                                .focus(|s| s.border_color(ACCENT))
                                                .text_size(px(12.))
                                                .text_color(TEXT)
                                                .placeholder("App Token (xapp-…)")
                                                .masked(move || !secondary_revealed.get())
                                                .value(move || {
                                                    ui.chats
                                                        .channel
                                                        .bind_draft
                                                        .with(|d| d.app_token.clone())
                                                })
                                                .on_change(move |v: &str| {
                                                    ui.chats.channel.bind_draft.update(|d| {
                                                        d.app_token = v.to_owned();
                                                        d.verify = ChannelVerifyStatus::Idle;
                                                        d.error.clear();
                                                    });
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
                                    )),
                            )
                            .into_element(),
                        ChannelPlatform::Feishu => view()
                            .gap_1p5()
                            .child(
                                nsh_base::input()
                                    .w_full()
                                    .h(px(30.))
                                    .px_2p5()
                                    .rounded(px(RADIUS_MD))
                                    .bg(INSET)
                                    .border_1()
                                    .border_color(BORDER)
                                    .focus(|s| s.border_color(ACCENT))
                                    .text_size(px(12.))
                                    .text_color(TEXT)
                                    .placeholder("App ID (cli_…)")
                                    .value(move || {
                                        ui.chats.channel.bind_draft.with(|d| d.app_id.clone())
                                    })
                                    .on_change(move |v: &str| {
                                        ui.chats.channel.bind_draft.update(|d| {
                                            d.app_id = v.to_owned();
                                            d.verify = ChannelVerifyStatus::Idle;
                                            d.error.clear();
                                        });
                                    }),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        view().flex_1().min_w(px(0.)).child(
                                            nsh_base::input()
                                                .w_full()
                                                .h(px(30.))
                                                .px_2p5()
                                                .rounded(px(RADIUS_MD))
                                                .bg(INSET)
                                                .border_1()
                                                .border_color(BORDER)
                                                .focus(|s| s.border_color(ACCENT))
                                                .text_size(px(12.))
                                                .text_color(TEXT)
                                                .placeholder("App Secret")
                                                .masked(move || !secondary_revealed.get())
                                                .value(move || {
                                                    ui.chats
                                                        .channel
                                                        .bind_draft
                                                        .with(|d| d.app_secret.clone())
                                                })
                                                .on_change(move |v: &str| {
                                                    ui.chats.channel.bind_draft.update(|d| {
                                                        d.app_secret = v.to_owned();
                                                        d.verify = ChannelVerifyStatus::Idle;
                                                        d.error.clear();
                                                    });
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
                                    )),
                            )
                            .into_element(),
                    }))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                compact_action(
                                    move || format!("{} docs ↗", platform.get().display_name()),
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
                            )
                            .child(
                                compact_action("Verify", Variant::Secondary, move |_| {
                                    channel_state::verify_channel_credentials(ui, false);
                                })
                                .disabled(move || {
                                    matches!(verify.get(), ChannelVerifyStatus::Verifying)
                                }),
                            ),
                    )
                    .child(dynamic(move || match verify.get() {
                        ChannelVerifyStatus::Idle => view().into_element(),
                        ChannelVerifyStatus::Verifying => {
                            muted("Verifying…").text_size(px(11.5)).into_element()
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
                                        .text_size(px(11.5))
                                        .text_color(SUCCESS),
                                )
                                .into_element()
                        }
                        ChannelVerifyStatus::Failed(msg) => label(msg)
                            .text_size(px(11.5))
                            .text_color(DANGER)
                            .into_element(),
                    }))
                    .into_element()
            }
        }))
        .child(policy_row(
            "DM Scope",
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .child(compact_segment(
                    "Unified",
                    None,
                    move || dm_scope.get() == DmScope::UnifiedMain,
                    move |_| {
                        ui.chats
                            .channel
                            .bind_draft
                            .update(|d| d.dm_scope = DmScope::UnifiedMain);
                    },
                ))
                .child(compact_segment(
                    "Isolated",
                    None,
                    move || dm_scope.get() == DmScope::PerPeer,
                    move |_| {
                        ui.chats
                            .channel
                            .bind_draft
                            .update(|d| d.dm_scope = DmScope::PerPeer);
                    },
                )),
        ))
        .child(policy_row(
            "DM Policy",
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(compact_segment(
                    "Pairing",
                    None,
                    move || dm_policy.get() == DmPolicy::Pairing,
                    move |_| {
                        ui.chats
                            .channel
                            .bind_draft
                            .update(|d| d.dm_policy = DmPolicy::Pairing);
                    },
                ))
                .child(compact_segment(
                    "Allowlist",
                    None,
                    move || dm_policy.get() == DmPolicy::Allowlist,
                    move |_| {
                        ui.chats
                            .channel
                            .bind_draft
                            .update(|d| d.dm_policy = DmPolicy::Allowlist);
                    },
                ))
                .child(compact_segment(
                    "Open",
                    None,
                    move || dm_policy.get() == DmPolicy::Open,
                    move |_| {
                        ui.chats
                            .channel
                            .bind_draft
                            .update(|d| d.dm_policy = DmPolicy::Open);
                    },
                )),
        ))
        .child(policy_row(
            "Group",
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .child(compact_segment(
                    "Allowlist",
                    None,
                    move || group_policy.get() == GroupPolicy::Allowlist,
                    move |_| {
                        ui.chats
                            .channel
                            .bind_draft
                            .update(|d| d.group_policy = GroupPolicy::Allowlist);
                    },
                ))
                .child(compact_segment(
                    "Open",
                    None,
                    move || group_policy.get() == GroupPolicy::Open,
                    move |_| {
                        ui.chats
                            .channel
                            .bind_draft
                            .update(|d| d.group_policy = GroupPolicy::Open);
                    },
                )),
        ))
        .child(policy_row(
            "Trigger",
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .child(compact_segment(
                    "Mention only",
                    None,
                    move || group_trigger.get() == GroupTrigger::MentionOnly,
                    move |_| {
                        ui.chats
                            .channel
                            .bind_draft
                            .update(|d| d.group_trigger = GroupTrigger::MentionOnly);
                    },
                ))
                .child(compact_segment(
                    "Always",
                    None,
                    move || group_trigger.get() == GroupTrigger::Always,
                    move |_| {
                        ui.chats
                            .channel
                            .bind_draft
                            .update(|d| d.group_trigger = GroupTrigger::Always);
                    },
                )),
        ))
        .child(policy_row(
            "Sender",
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(compact_segment(
                    "Owner",
                    None,
                    move || sender_policy.get() == GroupSenderPolicy::OwnerOnly,
                    move |_| {
                        ui.chats
                            .channel
                            .bind_draft
                            .update(|d| d.group_sender_policy = GroupSenderPolicy::OwnerOnly);
                    },
                ))
                .child(compact_segment(
                    "Allowlist",
                    None,
                    move || sender_policy.get() == GroupSenderPolicy::Allowlist,
                    move |_| {
                        ui.chats
                            .channel
                            .bind_draft
                            .update(|d| d.group_sender_policy = GroupSenderPolicy::Allowlist);
                    },
                ))
                .child(compact_segment(
                    "Approval",
                    None,
                    move || sender_policy.get() == GroupSenderPolicy::EveryoneUntrusted,
                    move |_| {
                        ui.chats.channel.bind_draft.update(|d| {
                            d.group_sender_policy = GroupSenderPolicy::EveryoneUntrusted
                        });
                    },
                )),
        ))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_end()
                .gap_1p5()
                .pt_1()
                .child(compact_action("Cancel", Variant::Quiet, move |_| {
                    channel_state::close_bind_panel(ui);
                }))
                .child(
                    compact_action("Bind Now", Variant::Primary, move |_| {
                        let bot_id = ui
                            .chats
                            .bot_editor
                            .draft
                            .with_untracked(|s| s.edit_bot_id().unwrap_or_default().to_owned());
                        match ui.chats.channel.bind_draft.with_untracked(|d| d.tab) {
                            BindSourceTab::Existing => {
                                channel_state::bind_existing_channel(ui, bot_id);
                            }
                            BindSourceTab::NewAccount => {
                                channel_state::create_channel_account_and_bind(ui, bot_id);
                            }
                        }
                    })
                    .disabled(move || busy.get()),
                ),
        )
}

fn policy_row(title: &'static str, control: impl IntoElement) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(muted(title).text_size(px(11.)).flex_shrink_0())
        .child(control)
}

fn pending_pairings_section(ui: Ui, channel_data: Memo<DrawerChannelData>) -> impl IntoElement {
    view()
        .gap_1p5()
        .pt_2()
        .border_t_1()
        .border_color(BORDER)
        .child(
            muted(move || {
                format!(
                    "PENDING PAIRINGS ({})",
                    channel_data.with(|d| d.pairings.len())
                )
            })
            .text_size(px(10.5))
            .font_weight(FontWeight::SEMIBOLD),
        )
        .child(dynamic(move || {
            let list = channel_data.with(|d| d.pairings.clone());
            let mut col = view().gap_0();
            for p in list {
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
                        .py_1p5()
                        .border_b_1()
                        .border_color(BORDER)
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            view()
                                .min_w(px(0.))
                                .flex_1()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    icon_tinted(channel_platform_icon(p.platform), ACCENT)
                                        .w(px(13.))
                                        .h(px(13.))
                                        .flex_shrink_0(),
                                )
                                .child(
                                    label(peer)
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .truncate(),
                                )
                                .child(
                                    muted(p.code.clone())
                                        .font_family(MONO_FONT)
                                        .text_size(px(11.))
                                        .flex_shrink_0(),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .child(
                                    compact_action("Approve", Variant::Primary, move |_| {
                                        channel_state::approve_pairing(ui, pid_ok.clone());
                                    })
                                    .disabled(move || channel_state::is_busy(ui, &busy_key)),
                                )
                                .child(
                                    compact_action("Reject", Variant::Quiet, move |_| {
                                        channel_state::reject_pairing(ui, pid_no.clone());
                                    })
                                    .disabled(move || channel_state::is_busy(ui, &busy_key2)),
                                ),
                        ),
                );
            }
            col.into_element()
        }))
}

fn schedules_section(
    ui: Ui,
    schedules: Memo<Vec<BotSchedule>>,
    new_schedule_open: Memo<bool>,
    schedule_busy: Memo<bool>,
    schedule_err: Memo<String>,
) -> impl IntoElement {
    view()
        .gap_1p5()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    muted("SCHEDULES")
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(compact_action(
                    move || {
                        if new_schedule_open.get() {
                            "Cancel"
                        } else {
                            "+ Add"
                        }
                    },
                    Variant::Quiet,
                    move |_| {
                        ui.chats
                            .bot_editor
                            .draft
                            .update(state::BotSettingsDraft::toggle_new_schedule);
                    },
                )),
        )
        .child(when(
            move || !schedule_err.get().is_empty(),
            move || notice(move || schedule_err.get(), Tone::Attention),
        ))
        .child(when(
            move || new_schedule_open.get(),
            move || {
                view()
                    .py_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(BORDER)
                    .child(bound_field(
                        move || {
                            ui.chats.bot_editor.draft.with(|s| {
                                s.schedule_draft()
                                    .map(|d| d.name.clone())
                                    .unwrap_or_default()
                            })
                        },
                        move |v| {
                            ui.chats.bot_editor.draft.update(|s| {
                                s.update_new_schedule(|d| d.name = v.to_owned());
                            });
                        },
                        "Schedule name",
                    ))
                    .child(bound_field(
                        move || {
                            ui.chats.bot_editor.draft.with(|s| {
                                s.schedule_draft()
                                    .map(|d| d.cron.clone())
                                    .unwrap_or_default()
                            })
                        },
                        move |v| {
                            ui.chats.bot_editor.draft.update(|s| {
                                s.update_new_schedule(|d| d.cron = v.to_owned());
                            });
                        },
                        "0 9 * * *",
                    ))
                    .child(
                        nsh_base::input()
                            .multiline(true)
                            .placeholder("Prompt")
                            .value(move || {
                                ui.chats.bot_editor.draft.with(|s| {
                                    s.schedule_draft()
                                        .map(|d| d.prompt.clone())
                                        .unwrap_or_default()
                                })
                            })
                            .on_change(move |v: &str| {
                                ui.chats.bot_editor.draft.update(|s| {
                                    s.update_new_schedule(|d| d.prompt = v.to_owned());
                                });
                            })
                            .min_h(px(64.))
                            .px_2p5()
                            .py_1p5()
                            .bg(BACKGROUND)
                            .border_1()
                            .border_color(BORDER)
                            .rounded(px(RADIUS))
                            .text_size(px(12.))
                            .text_color(TEXT),
                    )
                    .child(
                        view().flex_row().justify_end().child(
                            compact_action("Create Schedule", Variant::Primary, move |_| {
                                state::create_bot_schedule(ui);
                            })
                            .disabled(move || schedule_busy.get()),
                        ),
                    )
            },
        ))
        .child(dynamic(move || {
            let list = schedules.get();
            if list.is_empty() {
                return muted("No schedules").text_size(px(12.)).into_element();
            }
            let mut col = view().gap_0();
            for sc in list {
                let sid_toggle = sc.id.clone();
                let sid_del = sc.id.clone();
                let next_enabled = !sc.enabled;
                col = col.child(
                    view()
                        .py_1p5()
                        .border_b_1()
                        .border_color(BORDER)
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            view()
                                .min_w(px(0.))
                                .flex_1()
                                .gap_0()
                                .child(
                                    label(sc.name)
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .truncate(),
                                )
                                .child(
                                    muted(sc.cron)
                                        .font_family(MONO_FONT)
                                        .text_size(px(11.))
                                        .truncate(),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .child(compact_segment(
                                    if sc.enabled { "On" } else { "Off" },
                                    None,
                                    move || sc.enabled,
                                    move |_| {
                                        state::toggle_bot_schedule(
                                            ui,
                                            sid_toggle.clone(),
                                            next_enabled,
                                        );
                                    },
                                ))
                                .child(
                                    compact_action("×", Variant::Quiet, move |_| {
                                        state::delete_bot_schedule(ui, sid_del.clone());
                                    })
                                    .accessibility_label(|| Some("Delete schedule".into())),
                                ),
                        ),
                );
            }
            col.into_element()
        }))
}
