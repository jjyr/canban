//! Mobile `Settings` tab (flat hairline Hosts / Preferences / Sync),
//! device-local Theme picker persisted via local `utilities.configure`,
//! pushed `HostDetail` page, Offline Sync Queue sheet, and Host Diagnostics sheet.
#[cfg(not(target_arch = "wasm32"))]
use super::chrome::confirm_destructive;
#[cfg(target_arch = "wasm32")]
use super::chrome::hairline_divider;
use super::{
    MobileSheet, MobileState,
    chrome::{
        MOBILE_BODY, MOBILE_CAPTION, MOBILE_FOOTNOTE, MOBILE_SUBHEAD, disclosure_chevron,
        empty_state, hairline_list, hairline_list_inset, host_connection_status, is_mobile_os,
        mobile_footnote, mobile_inline_button, mobile_subhead, mobile_switch, mobile_title,
        section_header, surface_block, tab_scroll_bottom_pad, trigger_haptic,
    },
    is_tailscale_auto_host, mobile_hosts,
};
use crate::presenter::*;
use canban_types::{HostConnectionState, HostSummary, SyncAction, SyncItemState, SyncItemView};
use canban_ui_kit::{tokens::*, *};
use nsh_base::nav_page;
use nsh_core::{Haptic, element::rgb, prelude::*};
use serde_json::json;

fn sync_items_for_ui(ui: Ui) -> Vec<SyncItemView> {
    if !crate::backend::is_connected() {
        return ui.sync_preview.get();
    }
    let _ = ui.snapshot.get();
    let _ = ui.hosts.get();
    crate::backend::sync_items()
}

fn dispatch_sync(ui: Ui, host_id: String, mutation_id: String, action: SyncAction) {
    trigger_haptic(Haptic::Selection);
    if !crate::backend::is_connected() {
        ui.sync_preview.update(|items| {
            items.retain(|i| i.mutation_id != mutation_id);
        });
        ui.notify("Sync queue updated");
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    ui.spawn(async move {
        let res =
            blocking(move || crate::backend::sync_action(&host_id, &mutation_id, action)).await;
        match res {
            Ok(Ok(())) => {
                ui.notify("Sync queue updated");
                refresh(ui);
            }
            Ok(Err(e)) => {
                ui.operation_error.try_set(format!("{e:#}"));
            }
            Err(e) => {
                ui.operation_error.try_set(e.to_string());
            }
        }
    });
    #[cfg(target_arch = "wasm32")]
    let _ = (host_id, mutation_id, action);
}

#[cfg(not(target_arch = "wasm32"))]
fn toggle_host_enabled(ui: Ui, host_id: String, next_enabled: bool) {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(backend) = crate::backend::get().filter(|b| b.has_host_registry()) {
        ui.spawn(async move {
            let res = blocking(move || {
                backend.set_host_enabled(&host_id, next_enabled)?;
                let sums = backend.host_summaries();
                let snap = backend.merged_snapshot()?;
                anyhow::Ok((sums, snap))
            })
            .await;
            if let Ok(Ok((sums, snap))) = res {
                let _ = ui.hosts.try_set(sums);
                ui.accept_snapshot(snap);
            }
        });
        return;
    }
    let _ = host_id;
    ui.notify(if next_enabled {
        "Host enabled"
    } else {
        "Host paused"
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn remove_host_action(ui: Ui, host_id: String) {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(backend) = crate::backend::get().filter(|b| b.has_host_registry()) {
        ui.spawn(async move {
            let res = blocking(move || {
                backend.remove_host(&host_id)?;
                let sums = backend.host_summaries();
                let snap = backend.merged_snapshot()?;
                anyhow::Ok((sums, snap))
            })
            .await;
            if let Ok(Ok((sums, snap))) = res {
                let _ = ui.hosts.try_set(sums);
                ui.accept_snapshot(snap);
                ui.notify("Host removed");
            }
        });
        return;
    }
    ui.hosts.update(|hs| hs.retain(|h| h.id != host_id));
    ui.notify("Host removed");
}

fn host_error_detail(host: &HostSummary) -> Option<(String, bool)> {
    match &host.connection {
        HostConnectionState::Offline { error, .. } if !error.is_empty() && error != "Disabled" => {
            Some((error.clone(), false))
        }
        HostConnectionState::AuthFailed { error }
        | HostConnectionState::KeyMismatch { error, .. } => Some((error.clone(), true)),
        HostConnectionState::ApiMismatch {
            app_api,
            server_api,
            ..
        } => Some((
            format!("API mismatch (app v{app_api}, host v{server_api})"),
            false,
        )),
        _ => None,
    }
}

fn key_value_row(title: &'static str, value: impl Into<SharedString>) -> AnyElement {
    view()
        .w_full()
        .min_h(px(48.))
        .px_4()
        .py_2p5()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            text(title)
                .text_size(px(15.5))
                .text_color(TEXT)
                .flex_shrink_0(),
        )
        .child(
            text(value.into())
                .text_size(px(14.5))
                .text_color(MUTED)
                .truncate()
                .min_w(px(0.)),
        )
        .into_element()
}

fn current_theme_name(ui: Ui) -> String {
    let id = ui.utility.with(|v| {
        v["preferences"]["theme"]
            .as_str()
            .unwrap_or(canban_themes::DEFAULT)
            .to_owned()
    });
    canban_themes::THEMES
        .iter()
        .find(|t| t.id == id)
        .map(|t| t.name.to_owned())
        .unwrap_or(id)
}

pub(crate) fn screen(ui: Ui, state: MobileState) -> impl IntoElement {
    #[cfg(target_arch = "wasm32")]
    crate::backend_web::request_push_status();

    effect(move || {
        let loaded = ui
            .chats
            .acp_runtimes
            .with_untracked(|s| s.loaded || s.loading);
        if !loaded {
            crate::chats::state::refresh_acp_runtimes(ui);
        }
    });
    let hosts_memo = computed(move || mobile_hosts(ui));

    let sync_memo = computed(move || {
        let items = sync_items_for_ui(ui);
        let conflicts = items
            .iter()
            .filter(|i| i.state == SyncItemState::Conflict)
            .count();
        let failed = items
            .iter()
            .filter(|i| i.state == SyncItemState::Failed)
            .count();
        (items.len(), conflicts, failed)
    });
    let schedule_count_memo = computed(move || {
        ui.snapshot
            .with(|s| s.schedule_states.len() + s.bot_schedules.len())
    });
    let channels_summary_memo = computed(move || {
        ui.snapshot.with(|s| {
            let connected = s
                .channel_accounts
                .iter()
                .filter(|a| a.status == canban_types::ChannelAccountStatus::Connected)
                .count();
            let total = s.channel_accounts.len();
            let pending = s
                .channel_pairings
                .iter()
                .filter(|p| p.status == canban_types::PairingStatus::Pending)
                .count();
            (connected, total, pending)
        })
    });

    scroll().size_full().bg(BACKGROUND).child(
        view()
            .w_full()
            .pt_2()
            .pb(px(tab_scroll_bottom_pad()))
            .gap_6()
            .child(dynamic(move || {
                let hosts = hosts_memo.get();
                let (total_sync, conflicts, failed) = sync_memo.get();
                let theme_name = current_theme_name(ui);

                #[allow(unused_mut)]
                let mut host_rows: Vec<AnyElement> = hosts
                    .into_iter()
                    .map(|host| {
                        let (conn_label, conn_tone) = host_connection_status(&host);
                        let (_, badge_fg) = tone_colors(conn_tone);
                        let hid = host.id.clone();
                        let err_info = host_error_detail(&host);
                        let err_is_danger = err_info.as_ref().is_some_and(|(_, d)| *d);
                        let has_err = err_info.is_some();
                        let project_count = host.project_count;
                        let is_offline = host.is_offline();
                        let live_offline = is_offline.then(|| {
                            crate::hosts::live_offline_status_text(
                                ui,
                                host.connection.clone(),
                                host.next_retry_at,
                            )
                        });
                        let static_subtitle = if let Some((err, _)) = err_info {
                            err
                        } else {
                            format!(
                                "{conn_label} · {} project{}",
                                project_count,
                                if project_count == 1 { "" } else { "s" }
                            )
                        };
                        let subtitle_el = if let Some(live_fn) = live_offline {
                            text(move || {
                                let status = live_fn();
                                SharedString::from(format!(
                                    "{status} · {} project{}",
                                    project_count,
                                    if project_count == 1 { "" } else { "s" }
                                ))
                            })
                            .text_size(px(13.))
                            .text_color(if err_is_danger {
                                DANGER
                            } else if has_err {
                                ATTENTION
                            } else {
                                MUTED
                            })
                            .tabular_nums()
                            .truncate()
                            .into_element()
                        } else {
                            text(static_subtitle)
                                .text_size(px(13.))
                                .text_color(if err_is_danger {
                                    DANGER
                                } else if has_err {
                                    ATTENTION
                                } else {
                                    MUTED
                                })
                                .truncate()
                                .into_element()
                        };

                        press_target()
                            .w_full()
                            .min_h(px(58.))
                            .px_4()
                            .py_2p5()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .cursor_pointer()
                            .active(|s| s.opacity(0.72))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_3()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(
                                        icon_tinted(Icon::Server, badge_fg)
                                            .w(px(18.))
                                            .h(px(18.))
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        view()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .gap_0p5()
                                            .child(
                                                text(host.name)
                                                    .text_size(px(16.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(TEXT)
                                                    .truncate(),
                                            )
                                            .child(subtitle_el),
                                    ),
                            )
                            .child(disclosure_chevron())
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                state.push_host_detail(hid.clone());
                            })
                            .into_element()
                    })
                    .collect();

                #[cfg(not(target_arch = "wasm32"))]
                {
                    let has_any_host = !host_rows.is_empty();
                    host_rows.push(
                        press_target()
                            .w_full()
                            .min_h(px(50.))
                            .px_4()
                            .py_2p5()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .cursor_pointer()
                            .active(|s| s.opacity(0.72))
                            .child(icon_tinted(Icon::Plus, ACCENT).w(px(18.)).h(px(18.)))
                            .child(
                                text("Pair Machine")
                                    .text_size(px(15.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ACCENT),
                            )
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                state.open_pairing(None);
                            })
                            .into_element(),
                    );
                    if has_any_host {
                        let disc_count = state.discovered_hosts.with(|h| h.len());
                        let disc_badge = if disc_count > 0 {
                            Some(status(format!("{disc_count} found"), Tone::Info))
                        } else {
                            None
                        };
                        host_rows.push(
                            press_target()
                                .w_full()
                                .min_h(px(50.))
                                .px_4()
                                .py_2p5()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .cursor_pointer()
                                .active(|s| s.opacity(0.72))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_3()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .child(
                                            icon_tinted(Icon::Refresh, ACCENT)
                                                .w(px(17.))
                                                .h(px(17.)),
                                        )
                                        .child(
                                            text("Discover on Tailnet")
                                                .text_size(px(15.5))
                                                .text_color(TEXT)
                                                .truncate(),
                                        ),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .flex_shrink_0()
                                        .children(disc_badge)
                                        .child(disclosure_chevron()),
                                )
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    state.open_sheet(MobileSheet::DiscoverHosts);
                                    super::pairing::run_tailnet_discovery(ui, state, None, false);
                                })
                                .into_element(),
                        );
                    }
                }

                let hosts_section = (!host_rows.is_empty()).then(|| {
                    view()
                        .w_full()
                        .child(view().px_4().child(section_header("HOSTS", None)))
                        .child(hairline_list_inset(host_rows, 44.0))
                });

                let theme_row = press_target()
                    .w_full()
                    .min_h(px(50.))
                    .px_4()
                    .py_2p5()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .active(|s| s.opacity(0.72))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(icon_tinted(Icon::Theme, ACCENT).w(px(17.)).h(px(17.)))
                            .child(text("Theme").text_size(px(15.5)).text_color(TEXT)),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(mobile_footnote(theme_name))
                            .child(disclosure_chevron()),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        state.open_sheet(MobileSheet::ThemePicker);
                    })
                    .into_element();

                let acp_runtimes_section = {
                    let rt_state = ui.chats.acp_runtimes.get();
                    let entries = if rt_state.runtimes.is_empty() {
                        crate::chats::state::AcpRuntimesState::fallback_preview().runtimes
                    } else {
                        rt_state.runtimes
                    };
                    let refresh_btn = press_target()
                        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                        .min_h(px(44.))
                        .min_w(px(44.))
                        .px_2p5()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .active(|s| s.opacity(0.65).scale(0.96))
                        .child(
                            text("Refresh")
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(ACCENT),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            crate::chats::state::refresh_acp_runtimes(ui);
                        })
                        .into_element();
                    let rt_rows: Vec<AnyElement> = entries
                        .into_iter()
                        .map(|rt| {
                            let rid = rt.id.clone();
                            let icon_kind = crate::runtimes::agent_icon(&rt.id);
                            let title = if rt.name.trim().is_empty() {
                                rt.id.clone()
                            } else {
                                rt.name.clone()
                            };
                            let base_subtitle = rt
                                .path
                                .as_deref()
                                .filter(|p| !p.is_empty())
                                .unwrap_or(&rt.binary)
                                .to_owned();
                            let mut meta_parts = Vec::new();
                            if let Some(caps) = &rt.capabilities {
                                if !caps.models.is_empty() {
                                    meta_parts.push(format!("{} models", caps.models.len()));
                                }
                                if !caps.modes.is_empty() {
                                    meta_parts.push(format!("{} modes", caps.modes.len()));
                                }
                                if caps.supports_image {
                                    meta_parts.push("images".to_owned());
                                }
                            }
                            let subtitle = if meta_parts.is_empty() {
                                base_subtitle
                            } else {
                                format!("{base_subtitle} · {}", meta_parts.join(" · "))
                            };
                            let mut trailing =
                                view().flex_row().items_center().gap_1p5().flex_shrink_0();
                            trailing = trailing.child(status(
                                if rt.installed { "Installed" } else { "Missing" },
                                if rt.installed {
                                    Tone::Success
                                } else {
                                    Tone::Neutral
                                },
                            ));
                            if rt.is_default {
                                trailing = trailing.child(status("Default", Tone::Info));
                            } else {
                                trailing = trailing.child(mobile_inline_button(
                                    "Set Default",
                                    Variant::Secondary,
                                    move |_| {
                                        trigger_haptic(Haptic::Selection);
                                        crate::chats::state::set_default_acp_runtime(
                                            ui,
                                            rid.clone(),
                                        );
                                    },
                                ));
                            }
                            view()
                                .w_full()
                                .min_h(px(54.))
                                .px_4()
                                .py_2p5()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_2p5()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .child(
                                            icon_tinted(
                                                icon_kind,
                                                if rt.installed { TEXT } else { MUTED },
                                            )
                                            .w(px(17.))
                                            .h(px(17.))
                                            .flex_shrink_0(),
                                        )
                                        .child(
                                            view()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .gap_0p5()
                                                .child(mobile_title(title).truncate())
                                                .child(
                                                    mobile_footnote(subtitle)
                                                        .font_family(MONO_FONT)
                                                        .truncate(),
                                                ),
                                        ),
                                )
                                .child(trailing)
                                .into_element()
                        })
                        .collect();
                    view()
                        .w_full()
                        .child(
                            view()
                                .px_4()
                                .child(section_header("ACP RUNTIMES", Some(refresh_btn))),
                        )
                        .child(hairline_list_inset(rt_rows, 44.0))
                };

                let schedule_count = schedule_count_memo.get();
                let schedules_row = press_target()
                    .w_full()
                    .min_h(px(50.))
                    .px_4()
                    .py_2p5()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .cursor_pointer()
                    .active(|s| s.opacity(0.72))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .flex_1()
                            .min_w(px(0.))
                            .child(icon_tinted(Icon::Clock, ACCENT).w(px(17.)).h(px(17.)))
                            .child(
                                text("Schedules")
                                    .text_size(px(15.5))
                                    .text_color(TEXT)
                                    .truncate(),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .flex_shrink_0()
                            .children(
                                (schedule_count > 0)
                                    .then(|| mobile_footnote(schedule_count.to_string())),
                            )
                            .child(disclosure_chevron()),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        state.push_schedules();
                    })
                    .into_element();

                let (ch_connected, ch_total, ch_pending) = channels_summary_memo.get();
                let ch_count_label = if ch_total > 0 {
                    Some(format!("{ch_connected}/{ch_total}"))
                } else {
                    None
                };
                let channels_row = press_target()
                    .w_full()
                    .min_h(px(50.))
                    .px_4()
                    .py_2p5()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .cursor_pointer()
                    .active(|s| s.opacity(0.72))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .flex_1()
                            .min_w(px(0.))
                            .child(icon_tinted(Icon::Inbox, ACCENT).w(px(17.)).h(px(17.)))
                            .child(
                                text("Channels")
                                    .text_size(px(15.5))
                                    .text_color(TEXT)
                                    .truncate(),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .flex_shrink_0()
                            .children((ch_pending > 0).then(|| {
                                view()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(ACCENT_FILL)
                                    .child(
                                        text(ch_pending.to_string())
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(ON_ACCENT)
                                            .tabular_nums(),
                                    )
                            }))
                            .children(ch_count_label.map(|lbl| mobile_footnote(lbl).tabular_nums()))
                            .child(disclosure_chevron()),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        state.push_channels();
                    })
                    .into_element();

                let pref_rows: Vec<AnyElement> =
                    vec![theme_row.into_element(), schedules_row, channels_row];
                let prefs_section = view()
                    .w_full()
                    .child(view().px_4().child(section_header("PREFERENCES", None)))
                    .child(hairline_list_inset(pref_rows, 44.0));

                #[cfg(target_arch = "wasm32")]
                let account_section: Option<View> = {
                    let sign_out_row = press_target()
                        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                        .w_full()
                        .min_h(px(50.))
                        .px_4()
                        .py_2p5()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .cursor_pointer()
                        .active(|s| s.opacity(0.72).scale(0.99))
                        .child(
                            text("Sign Out")
                                .text_size(px(15.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(DANGER),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            ui.spawn(async move {
                                let _ = crate::backend_web::auth_logout().await;
                            });
                        });
                    Some(
                        view()
                            .w_full()
                            .child(view().px_4().child(section_header("ACCOUNT", None)))
                            .child(hairline_divider())
                            .child(sign_out_row)
                            .child(hairline_divider()),
                    )
                };
                #[cfg(not(target_arch = "wasm32"))]
                let account_section: Option<View> = None;

                #[cfg(target_arch = "wasm32")]
                let notifications_section = {
                    let push = crate::backend_web::push_status();
                    let push_busy = crate::backend_web::push_busy();
                    let push_err = crate::backend_web::push_error();
                    let push_test = crate::backend_web::push_test_status();

                    let is_denied = push.permission.eq_ignore_ascii_case("denied");
                    let is_enabled = push.supported
                        && push.subscribed
                        && push.permission.eq_ignore_ascii_case("granted");
                    let can_toggle = push.supported && !is_denied;

                    let (status_label, status_tone) = if !push.supported {
                        ("Unavailable", Tone::Neutral)
                    } else if is_denied {
                        ("Denied", Tone::Danger)
                    } else if is_enabled {
                        ("Enabled", Tone::Success)
                    } else {
                        ("Off", Tone::Neutral)
                    };
                    let (_, status_fg) = tone_colors(status_tone);

                    let mut status_trailing =
                        view().flex_row().items_center().gap_2().flex_shrink_0();
                    status_trailing = status_trailing.child(status(status_label, status_tone));
                    if can_toggle {
                        status_trailing = status_trailing.child(
                            mobile_inline_button(
                                if is_enabled { "Disable" } else { "Enable" },
                                if is_enabled {
                                    Variant::Secondary
                                } else {
                                    Variant::Primary
                                },
                                move |_| {
                                    trigger_haptic(Haptic::Selection);
                                    if is_enabled {
                                        crate::backend_web::disable_web_push();
                                    } else {
                                        crate::backend_web::enable_web_push();
                                    }
                                },
                            )
                            .disabled(move || push_busy),
                        );
                    }

                    let mut notif_rows: Vec<AnyElement> = vec![
                        view()
                            .w_full()
                            .min_h(px(50.))
                            .px_4()
                            .py_2p5()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_3()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(
                                        icon_tinted(Icon::Inbox, status_fg)
                                            .w(px(17.))
                                            .h(px(17.))
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        text("Push Notifications")
                                            .text_size(px(15.5))
                                            .text_color(TEXT)
                                            .truncate(),
                                    ),
                            )
                            .child(status_trailing)
                            .into_element(),
                    ];

                    if is_enabled {
                        let mut test_trailing =
                            view().flex_row().items_center().gap_2().flex_shrink_0();
                        if !push_test.is_empty() {
                            test_trailing = test_trailing.child(status(push_test, Tone::Success));
                        }
                        test_trailing = test_trailing.child(
                            mobile_inline_button("Send Test", Variant::Secondary, move |_| {
                                trigger_haptic(Haptic::Selection);
                                crate::backend_web::send_test_web_push();
                            })
                            .disabled(move || push_busy),
                        );
                        notif_rows.push(
                            view()
                                .w_full()
                                .min_h(px(50.))
                                .px_4()
                                .py_2p5()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    text("Test Notification")
                                        .text_size(px(15.5))
                                        .text_color(TEXT)
                                        .truncate(),
                                )
                                .child(test_trailing)
                                .into_element(),
                        );
                    }

                    if !push_err.is_empty() {
                        notif_rows.push(
                            view()
                                .w_full()
                                .min_h(px(40.))
                                .px_4()
                                .py_2()
                                .flex_row()
                                .items_center()
                                .child(
                                    text(push_err)
                                        .text_size(px(13.))
                                        .text_color(DANGER)
                                        .w_full()
                                        .min_w(px(0.)),
                                )
                                .into_element(),
                        );
                    }

                    Some(
                        view()
                            .w_full()
                            .child(view().px_4().child(section_header("NOTIFICATIONS", None)))
                            .child(hairline_list_inset(notif_rows, 44.0)),
                    )
                };
                #[cfg(not(target_arch = "wasm32"))]
                let notifications_section: Option<View> = None;

                #[cfg(not(target_arch = "wasm32"))]
                let sync_section: Option<View> = {
                    let sync_tone = if conflicts > 0 || failed > 0 {
                        Tone::Attention
                    } else if total_sync > 0 {
                        Tone::Info
                    } else {
                        Tone::Success
                    };
                    let (_, sync_fg) = tone_colors(sync_tone);
                    let sync_badge_text = if conflicts > 0 {
                        format!("{total_sync} · {conflicts} issue")
                    } else if total_sync > 0 {
                        format!("{total_sync} queued")
                    } else {
                        "Synced".to_owned()
                    };

                    let sync_row = press_target()
                        .w_full()
                        .min_h(px(50.))
                        .px_4()
                        .py_2p5()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .cursor_pointer()
                        .active(|s| s.opacity(0.72))
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_3()
                                .flex_1()
                                .min_w(px(0.))
                                .child(icon_tinted(Icon::Refresh, sync_fg).w(px(17.)).h(px(17.)))
                                .child(
                                    text("Offline Sync Queue")
                                        .text_size(px(15.5))
                                        .text_color(TEXT)
                                        .truncate(),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .flex_shrink_0()
                                .child(status(sync_badge_text, sync_tone))
                                .child(disclosure_chevron()),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            state.open_sheet(MobileSheet::SyncConflicts);
                        })
                        .into_element();

                    Some(
                        view()
                            .w_full()
                            .child(view().px_4().child(section_header("SYNC", None)))
                            .child(hairline_list(vec![sync_row])),
                    )
                };
                #[cfg(target_arch = "wasm32")]
                let sync_section: Option<View> = {
                    let _ = (total_sync, conflicts, failed);
                    None
                };

                view()
                    .w_full()
                    .gap_6()
                    .children(hosts_section)
                    .child(acp_runtimes_section)
                    .child(prefs_section)
                    .children(notifications_section)
                    .children(sync_section)
                    .children(account_section)
                    .into_element()
            })),
    )
}

/// Bottom sheet for choosing a built-in Canban theme (persisted locally on this device).
pub(crate) fn theme_picker_sheet_body(ui: Ui, state: MobileState) -> impl IntoElement {
    let active_id = computed(move || {
        ui.utility.with(|v| {
            v["preferences"]["theme"]
                .as_str()
                .unwrap_or(canban_themes::DEFAULT)
                .to_owned()
        })
    });

    dynamic(move || {
        let cur = active_id.get();
        let rows: Vec<AnyElement> = canban_themes::THEMES
            .iter()
            .map(|theme| {
                let is_sel = theme.id == cur;
                let tid = theme.id.to_owned();
                let bg_swatch = rgb(theme.background);
                let accent_swatch = rgb(theme.cursor);
                press_target()
                    .w_full()
                    .min_h(px(50.))
                    .px_4()
                    .py_2p5()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .active(|s| s.opacity(0.72))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(
                                view()
                                    .w(px(22.))
                                    .h(px(22.))
                                    .rounded_full()
                                    .bg(bg_swatch)
                                    .border_1()
                                    .border_color(BORDER)
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        view().w(px(8.)).h(px(8.)).rounded_full().bg(accent_swatch),
                                    ),
                            )
                            .child(
                                text(theme.name)
                                    .text_size(px(MOBILE_BODY))
                                    .font_weight(if is_sel {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if is_sel { ACCENT } else { TEXT }),
                            ),
                    )
                    .children(
                        is_sel.then(|| icon_tinted(Icon::Check, ACCENT).w(px(18.)).h(px(18.))),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        if !crate::backend::is_connected() {
                            set_theme(&tid);
                            ui.utility.update(|v| {
                                v["preferences"]["theme"] = json!(tid);
                            });
                        } else {
                            crate::utilities::configure(ui, tid.clone());
                        }
                        state.close_sheet();
                    })
                    .into_element()
            })
            .collect();
        hairline_list_inset(rows, 50.0)
    })
}

/// Pushed secondary route displaying connection status, switch toggle, reconnect, diagnostics, and removal.
pub(crate) fn host_detail_page(ui: Ui, state: MobileState, host_id: String) -> impl IntoElement {
    let hid_lookup = host_id.clone();
    let host_memo = computed(move || mobile_hosts(ui).into_iter().find(|h| h.id == hid_lookup));

    let title_fn = move || {
        host_memo
            .get()
            .map(|h| h.name)
            .unwrap_or_else(|| "Host".to_owned())
    };

    let desktop_header = view()
        .w_full()
        .h(px(52.))
        .px_3()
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
        .child(mobile_title(title_fn).truncate().flex_1().min_w(px(0.)))
        .child(view().w(px(56.)).flex_shrink_0());

    let mut page = nav_page()
        .key(format!("mobile-host:{host_id}"))
        .title(title_fn)
        .header_large_title(false)
        .header_shadow_visible(false)
        .header_style_with(|s| s.text_color(TEXT).tint_color(ACCENT))
        .hides_bottom_bar_when_pushed(true)
        .on_dismiss(move |_: &()| state.pop());

    if !is_mobile_os() {
        page = page.header(desktop_header);
    }

    page.child(
        scroll().size_full().bg(BACKGROUND).child(
            view()
                .w_full()
                .py_4()
                .pb(px(40.))
                .gap_6()
                .child(dynamic(move || {
                    let Some(host) = host_memo.get() else {
                        return view()
                            .px_4()
                            .child(mobile_subhead("Host unavailable"))
                            .into_element();
                    };
                    let (conn_label, conn_tone) = host_connection_status(&host);
                    let is_enabled = host.connection.is_connected()
                        || !matches!(
                            &host.connection,
                            HostConnectionState::Offline { error, .. } if error == "Disabled"
                        );
                    let err_detail = host_error_detail(&host);

                    let status_badge = if host.is_offline() {
                        let live_fn = crate::hosts::live_offline_status_text(
                            ui,
                            host.connection.clone(),
                            host.next_retry_at,
                        );
                        if matches!(
                            host.connection,
                            HostConnectionState::Connecting
                                | HostConnectionState::Reconnecting { .. }
                        ) {
                            live_status(live_fn, conn_tone)
                        } else {
                            status(live_fn, conn_tone)
                        }
                    } else {
                        status(conn_label, conn_tone)
                    };

                    let status_row = view()
                        .w_full()
                        .min_h(px(48.))
                        .px_4()
                        .py_2p5()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(text("Status").text_size(px(MOBILE_BODY)).text_color(TEXT))
                        .child(status_badge)
                        .into_element();

                    let address_row = view()
                        .w_full()
                        .min_h(px(48.))
                        .px_4()
                        .py_2p5()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(text("Address").text_size(px(MOBILE_BODY)).text_color(TEXT))
                        .child(
                            text(host.endpoint_label.clone())
                                .text_size(px(MOBILE_SUBHEAD))
                                .font_family(MONO_FONT)
                                .text_color(MUTED)
                                .truncate()
                                .min_w(px(0.)),
                        )
                        .into_element();

                    let auth_label = if host.transport_label.eq_ignore_ascii_case("web") {
                        host.transport_label.clone()
                    } else if is_tailscale_auto_host(&host.id) {
                        format!("{} · Tailscale WhoIs", host.transport_label)
                    } else {
                        format!("{} · Noise E2EE", host.transport_label)
                    };
                    let transport_row = key_value_row("Transport", auth_label);

                    let workload_row = key_value_row(
                        "Workload",
                        format!(
                            "{} projects · {} active engines",
                            host.project_count, host.active_agents
                        ),
                    );

                    let mut conn_rows = vec![status_row, address_row, transport_row];
                    if let Some(fp) = host.server_pubkey_fingerprint.clone() {
                        conn_rows.push(
                            view()
                                .w_full()
                                .min_h(px(48.))
                                .px_4()
                                .py_2p5()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    text("Host Key")
                                        .text_size(px(15.5))
                                        .text_color(TEXT)
                                        .flex_shrink_0(),
                                )
                                .child(
                                    text(fp)
                                        .text_size(px(13.5))
                                        .font_family(MONO_FONT)
                                        .text_color(MUTED)
                                        .truncate()
                                        .min_w(px(0.)),
                                )
                                .into_element(),
                        );
                    }
                    conn_rows.push(workload_row);

                    let mut col = view().w_full().gap_6().child(
                        view()
                            .w_full()
                            .child(view().px_4().child(section_header("CONNECTION", None)))
                            .child(hairline_list_inset(conn_rows, 16.0)),
                    );

                    if let Some((err_text, is_danger)) = err_detail {
                        col = col.child(view().px_4().child(notice(
                            err_text,
                            if is_danger {
                                Tone::Danger
                            } else {
                                Tone::Attention
                            },
                        )));
                    }

                    #[cfg(not(target_arch = "wasm32"))]
                    if !host.is_local {
                        let hid_toggle = host.id.clone();
                        let hid_reconn = host.id.clone();
                        let hid_diag = host.id.clone();
                        let hid_remove = host.id.clone();
                        let host_name_remove = host.name.clone();

                        let enabled_row = view()
                            .w_full()
                            .min_h(px(52.))
                            .px_4()
                            .py_2()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(text("Enabled").text_size(px(MOBILE_BODY)).text_color(TEXT))
                            .child(mobile_switch(
                                move || is_enabled,
                                "Enable host",
                                move |next| toggle_host_enabled(ui, hid_toggle.clone(), next),
                            ))
                            .into_element();

                        let reconnect_row = press_target()
                            .w_full()
                            .min_h(px(50.))
                            .px_4()
                            .py_2p5()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .cursor_pointer()
                            .active(|s| s.opacity(0.72))
                            .child(icon_tinted(Icon::Refresh, ACCENT).w(px(17.)).h(px(17.)))
                            .child(
                                text("Reconnect Now")
                                    .text_size(px(MOBILE_BODY))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ACCENT),
                            )
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                crate::hosts::reconnect_host(ui, Some(hid_reconn.clone()));
                            })
                            .into_element();

                        let diag_row = press_target()
                            .w_full()
                            .min_h(px(50.))
                            .px_4()
                            .py_2p5()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .cursor_pointer()
                            .active(|s| s.opacity(0.72))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        icon_tinted(Icon::Diagnostics, MUTED).w(px(17.)).h(px(17.)),
                                    )
                                    .child(
                                        text("Diagnostics & Logs")
                                            .text_size(px(MOBILE_BODY))
                                            .text_color(TEXT),
                                    ),
                            )
                            .child(disclosure_chevron())
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                ui.settings_host.set(hid_diag.clone());
                                crate::diagnostics::refresh_diagnostics(ui);
                                state.open_sheet(MobileSheet::Diagnostics(hid_diag.clone()));
                            })
                            .into_element();

                        let remove_row = press_target()
                            .w_full()
                            .min_h(px(50.))
                            .px_4()
                            .py_2p5()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .cursor_pointer()
                            .active(|s| s.opacity(0.72))
                            .child(icon_tinted(Icon::Close, DANGER).w(px(17.)).h(px(17.)))
                            .child(
                                text("Remove Host")
                                    .text_size(px(MOBILE_BODY))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(DANGER),
                            )
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                let hid_confirm = hid_remove.clone();
                                confirm_destructive(
                                    ui,
                                    format!("Remove {host_name_remove}?"),
                                    "Disconnects this host and clears its offline queue.",
                                    "Remove",
                                    move || {
                                        remove_host_action(ui, hid_confirm.clone());
                                        state.pop();
                                    },
                                );
                            })
                            .into_element();

                        col = col.child(
                            view()
                                .w_full()
                                .child(view().px_4().child(section_header("ACTIONS", None)))
                                .child(hairline_list_inset(
                                    vec![enabled_row, reconnect_row, diag_row, remove_row],
                                    16.0,
                                )),
                        );
                    }
                    #[cfg(target_arch = "wasm32")]
                    {
                        let _ = is_enabled;
                        let hid_diag = host.id.clone();
                        let diag_row = press_target()
                            .w_full()
                            .min_h(px(50.))
                            .px_4()
                            .py_2p5()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .cursor_pointer()
                            .active(|s| s.opacity(0.72))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        icon_tinted(Icon::Diagnostics, MUTED).w(px(17.)).h(px(17.)),
                                    )
                                    .child(
                                        text("Diagnostics & Logs")
                                            .text_size(px(MOBILE_BODY))
                                            .text_color(TEXT),
                                    ),
                            )
                            .child(disclosure_chevron())
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                ui.settings_host.set(hid_diag.clone());
                                crate::diagnostics::refresh_diagnostics(ui);
                                state.open_sheet(MobileSheet::Diagnostics(hid_diag.clone()));
                            })
                            .into_element();

                        col = col.child(
                            view()
                                .w_full()
                                .child(view().px_4().child(section_header("ACTIONS", None)))
                                .child(hairline_list_inset(vec![diag_row], 16.0)),
                        );
                    }

                    col.into_element()
                })),
        ),
    )
}

pub(crate) fn sync_conflicts_sheet_body(ui: Ui) -> impl IntoElement {
    let items_memo = computed(move || sync_items_for_ui(ui));

    dynamic(move || {
        let items = items_memo.get();
        if items.is_empty() {
            return empty_state(Icon::Check, Tone::Success, "Sync queue empty", "", None)
                .into_element();
        }
        let mut col = view().w_full().gap_3();
        for item in items {
            let (state_lbl, tone) = match item.state {
                SyncItemState::Queued => ("Queued", Tone::Neutral),
                SyncItemState::InFlight => ("Syncing…", Tone::Info),
                SyncItemState::Failed => ("Failed", Tone::Danger),
                SyncItemState::Conflict => ("Conflict", Tone::Attention),
            };
            let mut card = surface_block()
                .p_4()
                .gap_3()
                .child(
                    view()
                        .w_full()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            mobile_title(format!("{} · {}", item.host_name, item.card_title))
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        )
                        .child(status(state_lbl, tone)),
                )
                .child(mobile_subhead(format!("{} — {}", item.kind, item.message)));

            for field_name in &item.conflict_fields {
                let mine = item.mine.get(field_name).map(String::as_str).unwrap_or("");
                let server = item
                    .server
                    .get(field_name)
                    .map(String::as_str)
                    .unwrap_or("");
                card = card.child(
                    view()
                        .w_full()
                        .p_3()
                        .rounded(px(8.))
                        .bg(INSET)
                        .gap_1()
                        .child(
                            text(field_name.clone())
                                .text_size(px(MOBILE_FOOTNOTE))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(TEXT),
                        )
                        .child(mobile_footnote(format!("Mine: {mine}")))
                        .child(mobile_footnote(format!("Server: {server}"))),
                );
            }

            let hid_a = item.host_id.clone();
            let mid_a = item.mutation_id.clone();
            let hid_b = item.host_id.clone();
            let mid_b = item.mutation_id.clone();

            let actions = match item.state {
                SyncItemState::Conflict => view()
                    .w_full()
                    .flex_row()
                    .gap_2()
                    .child(
                        mobile_inline_button("Discard Mine", Variant::Secondary, move |_| {
                            dispatch_sync(ui, hid_b.clone(), mid_b.clone(), SyncAction::Discard);
                        })
                        .flex_1(),
                    )
                    .child(
                        mobile_inline_button("Overwrite Remote", Variant::Primary, move |_| {
                            dispatch_sync(ui, hid_a.clone(), mid_a.clone(), SyncAction::UseMine);
                        })
                        .flex_1(),
                    ),
                SyncItemState::Failed => view()
                    .w_full()
                    .flex_row()
                    .gap_2()
                    .child(
                        mobile_inline_button("Discard", Variant::Secondary, move |_| {
                            dispatch_sync(ui, hid_b.clone(), mid_b.clone(), SyncAction::Discard);
                        })
                        .flex_1(),
                    )
                    .child(
                        mobile_inline_button("Retry", Variant::Primary, move |_| {
                            dispatch_sync(ui, hid_a.clone(), mid_a.clone(), SyncAction::Retry);
                        })
                        .flex_1(),
                    ),
                SyncItemState::Queued => view().w_full().child(mobile_inline_button(
                    "Discard",
                    Variant::Secondary,
                    move |_| {
                        dispatch_sync(ui, hid_b.clone(), mid_b.clone(), SyncAction::Discard);
                    },
                )),
                SyncItemState::InFlight => view(),
            };
            col = col.child(card.child(actions));
        }
        col.into_element()
    })
}

pub(crate) fn diagnostics_sheet_body(ui: Ui, host_id: String) -> impl IntoElement {
    let model = computed(move || {
        let diag = ui.diagnostics.get();
        let logs = ui.diagnostics_logs.get();
        let loading = ui.diagnostics_loading.get();
        (diag, logs, loading)
    });

    view().w_full().gap_4().child(dynamic(move || {
        let (diag, logs, loading) = model.get();
        let hid_refresh = host_id.clone();
        if loading && diag.is_null() {
            return loading_panel("Loading diagnostics…", "").into_element();
        }
        let server = &diag["server"];
        let storage = &diag["storage"];
        let log_text = logs["text"].as_str().unwrap_or("No logs");

        let refresh_btn = press_target()
            .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
            .min_h(px(44.))
            .min_w(px(44.))
            .px_2p5()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .active(|s| s.opacity(0.65).scale(0.96))
            .child(
                text("Refresh")
                    .text_size(px(13.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ACCENT),
            )
            .on_press(move |_: &()| {
                trigger_haptic(Haptic::Selection);
                ui.settings_host.set(hid_refresh.clone());
                crate::diagnostics::refresh_diagnostics(ui);
            })
            .into_element();

        let hostname = server["hostname"]
            .as_str()
            .unwrap_or(host_id.as_str())
            .to_owned();
        let ver = format!(
            "API v{} · {}",
            server["api_version"].as_u64().unwrap_or(0),
            server["build"]["version"].as_str().unwrap_or("unknown"),
        );
        let plat = server["build"]["platform"]
            .as_str()
            .unwrap_or("unknown")
            .to_owned();
        let storage_str = format!(
            "{} ({} projects, {} active)",
            if storage["healthy"] == true {
                "Healthy"
            } else {
                "Unknown"
            },
            storage["project_count"].as_u64().unwrap_or(0),
            storage["active_card_count"].as_u64().unwrap_or(0),
        );

        view()
            .w_full()
            .gap_5()
            .child(
                view()
                    .w_full()
                    .child(section_header("DAEMON", Some(refresh_btn)))
                    .child(hairline_list(vec![
                        key_value_row("Host", hostname),
                        key_value_row("Build", ver),
                        key_value_row("Platform", plat),
                        key_value_row("Storage", storage_str),
                    ])),
            )
            .child(
                view()
                    .w_full()
                    .child(section_header("RECENT LOGS", None))
                    .child(
                        surface_block().p_3p5().child(
                            text(log_text.to_owned())
                                .text_size(px(MOBILE_CAPTION))
                                .line_height(px(17.))
                                .font_family(MONO_FONT)
                                .text_color(MUTED),
                        ),
                    ),
            )
            .into_element()
    }))
}
