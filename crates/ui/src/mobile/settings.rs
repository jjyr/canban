//! Mobile `Settings` tab (flat hairline Hosts / Preferences / Sync),
//! device-local Theme picker persisted via local `utilities.configure`,
//! pushed `HostDetail` page, Offline Sync Queue sheet, and Host Diagnostics sheet.
use super::{
    MobileSheet, MobileState,
    chrome::{
        MOBILE_BODY, MOBILE_CAPTION, MOBILE_FOOTNOTE, MOBILE_SUBHEAD, MobileAmbientKind,
        active_mobile_ambient_status, confirm_destructive, disclosure_chevron, empty_state,
        hairline_list, hairline_list_inset, host_connection_status, ios_header_reconnect_item,
        is_ios, is_mobile_os, mobile_button, mobile_field, mobile_footnote, mobile_inline_button,
        mobile_pushed_header, mobile_subhead, mobile_switch, mobile_title, section_header,
        surface_block, tab_scroll_bottom_pad, trigger_haptic,
    },
    is_tailscale_auto_host, mobile_hosts,
};
use crate::presenter::*;
use canban_types::{HostConnectionState, HostSummary, SyncAction, SyncItemState, SyncItemView};
use canban_ui_kit::{pull_refresh_scroll, tokens::*, *};
use nsh_base::nav_page;
use nsh_core::{Haptic, element::rgb, prelude::*};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const ROW_ICON_SIZE: f32 = 17.0;
/// `px_4()` (16px) + `ROW_ICON_SIZE` (17px) + `gap_3()` (12px) = 45px text start.
const ICON_ROW_DIVIDER_INSET: f32 = 45.0;
const TEXT_ROW_DIVIDER_INSET: f32 = 16.0;

/// Resolved presentation for the Web Push Notifications status row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushStatusDisplay {
    pub label: String,
    pub tone: Tone,
    pub is_enabled: bool,
    pub can_toggle: bool,
}

/// Maps Web Push capability/permission/subscription fields into a concise badge label,
/// semantic tone, and toggle eligibility for Mobile Settings.
pub fn resolve_push_status_display(
    supported: bool,
    permission: &str,
    subscribed: bool,
    reason: &str,
) -> PushStatusDisplay {
    let is_denied = permission.eq_ignore_ascii_case("denied");
    let is_enabled = supported && subscribed && permission.eq_ignore_ascii_case("granted");
    let can_toggle = supported && !is_denied;
    let trimmed_reason = reason.trim();

    let (label, tone) = if !supported {
        if !trimmed_reason.is_empty() {
            (trimmed_reason.to_owned(), Tone::Neutral)
        } else {
            ("Unavailable".to_owned(), Tone::Neutral)
        }
    } else if is_denied {
        ("Denied".to_owned(), Tone::Danger)
    } else if is_enabled {
        ("Enabled".to_owned(), Tone::Success)
    } else {
        ("Off".to_owned(), Tone::Neutral)
    };

    PushStatusDisplay {
        label,
        tone,
        is_enabled,
        can_toggle,
    }
}

/// Formats the secondary metadata subtitle for an ACP runtime row in Mobile Settings.
pub fn format_acp_runtime_subtitle(
    installed: bool,
    model_count: usize,
    mode_count: usize,
    supports_image: bool,
) -> String {
    if !installed {
        return "Unavailable".to_owned();
    }
    let mut parts = vec!["Ready".to_owned()];
    if model_count > 0 {
        parts.push(if model_count == 1 {
            "1 model".to_owned()
        } else {
            format!("{model_count} models")
        });
    }
    if mode_count > 0 {
        parts.push(if mode_count == 1 {
            "1 mode".to_owned()
        } else {
            format!("{mode_count} modes")
        });
    }
    if supports_image {
        parts.push("images".to_owned());
    }
    parts.join(" · ")
}

/// Force-refreshes `acp.runtimes.list` (`force_refresh: true`) for `host_id`,
/// updating `acp_runtimes_by_host` (and mirroring into `ui.chats.acp_runtimes`
/// when `host_id` is the active operating host) with toast feedback.
pub(crate) fn force_refresh_acp_runtimes_for_host(ui: Ui, host_id: &str) {
    crate::chats::state::force_refresh_acp_runtimes_for_host(ui, host_id);
}

fn section_action_button(
    label: &'static str,
    disabled: bool,
    on_press: impl Fn(&()) + 'static,
) -> AnyElement {
    let mut btn = press_target()
        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
        .min_h(px(44.))
        .min_w(px(44.))
        .px_2p5()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .disabled(disabled)
        .child(
            text(label)
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if disabled { MUTED } else { ACCENT }),
        );
    if !disabled {
        btn = btn
            .cursor_pointer()
            .active(|s| s.opacity(0.65).scale(0.96))
            .on_press(move |ev: &()| {
                trigger_haptic(Haptic::Selection);
                on_press(ev);
            });
    }
    btn.into_element()
}

fn sync_items_for_ui(ui: Ui) -> Vec<SyncItemView> {
    if !ui.is_backend_connected() {
        return ui.host_previews.sync.get();
    }
    let _ = ui.hosts.with(Vec::len);
    ui.sync_items()
}

fn dispatch_sync(ui: Ui, host_id: String, mutation_id: String, action: SyncAction) {
    trigger_haptic(Haptic::Selection);
    if !ui.is_backend_connected() {
        ui.host_previews.sync.update(|items| {
            items.retain(|i| i.mutation_id != mutation_id);
        });
        ui.notify("Sync queue updated");
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let backend = ui.backend();
        ui.spawn(async move {
            let res = blocking(move || match backend {
                Some(b) => b.sync_action(&host_id, &mutation_id, action),
                None => crate::backend::sync_action(&host_id, &mutation_id, action),
            })
            .await;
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
    }
    #[cfg(target_arch = "wasm32")]
    match ui.sync_action(&host_id, &mutation_id, action) {
        Ok(()) => {
            ui.notify("Sync queue updated");
            refresh(ui);
        }
        Err(e) => {
            let _ = ui.operation_error.try_set(format!("{e:#}"));
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn toggle_host_enabled(ui: Ui, host_id: String, next_enabled: bool) {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(backend) = ui.backend().filter(|b| b.has_host_registry()) {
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
    if let Some(backend) = ui.backend().filter(|b| b.has_host_registry()) {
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

fn key_value_row_padded(
    title: &'static str,
    value: impl Into<SharedString>,
    horizontal_pad: f32,
) -> AnyElement {
    view()
        .w_full()
        .min_h(px(50.))
        .px(px(horizontal_pad))
        .py_2p5()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            text(title)
                .text_size(px(MOBILE_BODY))
                .text_color(TEXT)
                .flex_shrink_0(),
        )
        .child(
            text(value.into())
                .text_size(px(MOBILE_SUBHEAD))
                .text_color(MUTED)
                .text_right()
                .truncate()
                .flex_1()
                .min_w(px(0.)),
        )
        .into_element()
}

fn key_value_row(title: &'static str, value: impl Into<SharedString>) -> AnyElement {
    key_value_row_padded(title, value, 16.0)
}

fn sheet_key_value_row(title: &'static str, value: impl Into<SharedString>) -> AnyElement {
    key_value_row_padded(title, value, 4.0)
}

fn current_theme_name(ui: Ui) -> String {
    let id = ui.utility_bar.data.with(|v| {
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

fn usage_window_remaining_percent(window: &Value) -> Option<f64> {
    if window["disabled"] == true {
        return None;
    }
    if let Some(remaining) = window["remaining"].as_f64().filter(|v| v.is_finite()) {
        return Some(remaining.clamp(0.0, 100.0));
    }
    window["used"]
        .as_f64()
        .filter(|v| v.is_finite())
        .map(|used| (100.0 - used).clamp(0.0, 100.0))
}

fn usage_window_countdown(window: &Value, now_secs: u64) -> Option<String> {
    let reset = window["resets_at"]
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())?;
    let seconds = reset.timestamp().saturating_sub(now_secs as i64).max(0) as u64;
    Some(if seconds == 0 {
        "due".to_owned()
    } else if seconds >= 86400 {
        format!("{}d", seconds.div_ceil(86400))
    } else if seconds >= 3600 {
        format!("{}h", seconds.div_ceil(3600))
    } else {
        format!("{}m", seconds.div_ceil(60))
    })
}

fn usage_summary_window<'a>(rows: &'a [Value], provider: &str) -> Option<&'a Value> {
    let windows = rows
        .iter()
        .flat_map(|row| row["windows"].as_array().into_iter().flatten())
        .filter(|w| usage_window_remaining_percent(w).is_some());
    if let Some(explicit) = windows.clone().find(|w| {
        w["summary"] == true
            || (provider == "agy"
                && (w["id"].as_str() == Some("gemini-weekly")
                    || w["name"].as_str() == Some("Gemini · Weekly")))
    }) {
        return Some(explicit);
    }
    windows.min_by(|a, b| {
        usage_window_remaining_percent(a)
            .unwrap_or(0.0)
            .total_cmp(&usage_window_remaining_percent(b).unwrap_or(0.0))
    })
}

pub fn usage_quota_section(ui: Ui) -> impl IntoElement {
    let usage_model = computed(move || {
        let now_secs = ui.utility_clock.get();
        let loading = ui.usage_loading.get() || ui.usage.with(|v| v["busy"] == true);
        let enabled = crate::utilities::enabled_usage_providers_tracked(ui);
        let all_readings = ui.usage.with(crate::utilities::readings);
        let providers = [
            (2_usize, "agy", "Antigravity", Icon::Agy),
            (0_usize, "codex", "Codex", Icon::Codex),
            (1_usize, "claude", "Claude", Icon::Claude),
        ];
        let mut items = Vec::new();
        for (enabled_idx, pid, name, ic) in providers {
            if !enabled[enabled_idx] {
                continue;
            }
            let rows: Vec<Value> = all_readings
                .iter()
                .filter(|r| r["provider"] == pid)
                .cloned()
                .collect();
            if rows.is_empty() {
                continue;
            }
            let stale = rows
                .iter()
                .any(|r| r["stale"] == true || r["error"].is_string());
            let account = rows.iter().find_map(|r| {
                r["account"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
            let (pct, countdown) = usage_summary_window(&rows, pid)
                .map(|w| {
                    (
                        usage_window_remaining_percent(w),
                        usage_window_countdown(w, now_secs),
                    )
                })
                .unwrap_or((None, None));
            let err = rows.iter().find_map(|r| {
                r["error"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
            items.push((pid, name, ic, account, pct, countdown, stale, err));
        }
        (loading, items)
    });

    dynamic(move || {
        let (loading, items) = usage_model.get();
        let refresh_btn = section_action_button(
            if loading { "Refreshing…" } else { "Refresh" },
            loading,
            move |_| {
                crate::utilities::usage(ui, crate::utilities::host(ui), true);
            },
        );
        if items.is_empty() {
            let placeholder = press_target()
                .w_full()
                .min_h(px(50.))
                .px_4()
                .py_2p5()
                .flex_row()
                .items_center()
                .justify_between()
                .cursor_pointer()
                .active(|s| s.opacity(0.72))
                .child(
                    text(if loading {
                        "Loading quota…"
                    } else {
                        "No quota readings"
                    })
                    .text_size(px(MOBILE_BODY))
                    .text_color(MUTED),
                )
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    crate::utilities::usage(ui, crate::utilities::host(ui), true);
                })
                .into_element();
            return view()
                .w_full()
                .child(
                    view()
                        .px_4()
                        .child(section_header("USAGE & QUOTA", Some(refresh_btn))),
                )
                .child(hairline_list(vec![placeholder]));
        }

        let rows: Vec<AnyElement> = items
            .into_iter()
            .map(|(_pid, name, ic, account, pct, countdown, stale, err)| {
                let pct_f = pct.unwrap_or(0.0);
                let bar_color = if pct.is_none() {
                    MUTED
                } else if pct_f < 20.0 {
                    DANGER
                } else if pct_f < 50.0 {
                    ATTENTION
                } else {
                    SUCCESS
                };
                let mut right_label = match pct {
                    Some(v) => format!("{v:.0}% left"),
                    None => "Unavailable".to_owned(),
                };
                if let Some(cd) = countdown {
                    right_label.push_str(&format!(" · {cd}"));
                }
                if stale {
                    right_label.push_str(" · stale");
                }
                let title = match account {
                    Some(acc) => format!("{name} · {acc}"),
                    None => name.to_owned(),
                };
                press_target()
                    .w_full()
                    .min_h(px(56.))
                    .px_4()
                    .py_2p5()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .cursor_pointer()
                    .active(|s| s.opacity(0.72))
                    .child(
                        icon_tinted(ic, TEXT)
                            .w(px(ROW_ICON_SIZE))
                            .h(px(ROW_ICON_SIZE))
                            .flex_shrink_0(),
                    )
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .gap_1p5()
                            .child(
                                view()
                                    .w_full()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        text(title)
                                            .text_size(px(15.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(TEXT)
                                            .truncate()
                                            .flex_1()
                                            .min_w(px(0.)),
                                    )
                                    .child(
                                        text(right_label)
                                            .text_size(px(MOBILE_FOOTNOTE))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if pct.is_some_and(|v| v < 20.0) {
                                                DANGER
                                            } else {
                                                MUTED
                                            })
                                            .tabular_nums()
                                            .flex_shrink_0(),
                                    ),
                            )
                            .children(pct.map(|v| {
                                view()
                                    .w_full()
                                    .h(px(4.))
                                    .rounded_full()
                                    .bg(INSET)
                                    .overflow_hidden()
                                    .child(
                                        view()
                                            .h_full()
                                            .w(Percentage((v as f32 / 100.0).clamp(0.0, 1.0)))
                                            .rounded_full()
                                            .bg(bar_color),
                                    )
                            }))
                            .children(err.map(|e| mobile_footnote(e).truncate().min_w(px(0.)))),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        crate::utilities::usage(ui, crate::utilities::host(ui), true);
                    })
                    .into_element()
            })
            .collect();

        view()
            .w_full()
            .child(
                view()
                    .px_4()
                    .child(section_header("USAGE & QUOTA", Some(refresh_btn))),
            )
            .child(hairline_list_inset(rows, ICON_ROW_DIVIDER_INSET))
    })
}

pub(crate) fn screen(ui: Ui, state: MobileState) -> impl IntoElement {
    effect(move || {
        let loaded = ui
            .chats
            .acp_runtimes
            .with_untracked(|s| s.loaded || s.loading);
        if !loaded {
            crate::chats::state::refresh_acp_runtimes(ui);
        }
    });

    #[cfg(target_arch = "wasm32")]
    effect(move || {
        if state.tab.get() == super::MobileTab::Settings {
            crate::backend_web::request_push_status();
        }
    });

    let hosts_memo = computed(move || mobile_hosts(ui));
    let theme_name_memo = computed(move || current_theme_name(ui));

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

    let hosts_section = dynamic(move || -> AnyElement {
        let hosts = hosts_memo.get();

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
                    .min_w(px(0.))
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
                        .min_w(px(0.))
                        .into_element()
                };

                press_target()
                    .w_full()
                    .min_h(px(56.))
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
                                    .w(px(ROW_ICON_SIZE))
                                    .h(px(ROW_ICON_SIZE))
                                    .flex_shrink_0(),
                            )
                            .child(
                                view()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .gap_0p5()
                                    .child(
                                        text(host.name)
                                            .text_size(px(MOBILE_BODY))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(TEXT)
                                            .truncate()
                                            .min_w(px(0.)),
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
                    .child(
                        icon_tinted(Icon::Plus, ACCENT)
                            .w(px(ROW_ICON_SIZE))
                            .h(px(ROW_ICON_SIZE))
                            .flex_shrink_0(),
                    )
                    .child(
                        text("Pair Machine")
                            .text_size(px(MOBILE_BODY))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ACCENT)
                            .flex_1()
                            .min_w(px(0.))
                            .truncate(),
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
                                        .w(px(ROW_ICON_SIZE))
                                        .h(px(ROW_ICON_SIZE))
                                        .flex_shrink_0(),
                                )
                                .child(
                                    text("Discover on Tailnet")
                                        .text_size(px(MOBILE_BODY))
                                        .text_color(TEXT)
                                        .truncate()
                                        .min_w(px(0.)),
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

        if host_rows.is_empty() {
            return view().hidden().into_element();
        }
        view()
            .w_full()
            .child(view().px_4().child(section_header("HOSTS", None)))
            .child(hairline_list_inset(host_rows, ICON_ROW_DIVIDER_INSET))
            .into_element()
    });

    let acp_runtimes_section = move || {
        dynamic(move || {
            let op_host = ui.hosts.with(|hosts| {
                ui.snapshot
                    .with(|s| crate::chats::state::operating_host_id(hosts, s))
            });
            let rt_state = crate::chats::state::acp_runtimes_for_host(ui, &op_host);
            let is_loading = rt_state.loading;
            let op_host_click = op_host.clone();
            let refresh_btn = section_action_button(
                if is_loading {
                    "Refreshing…"
                } else {
                    "Refresh Models"
                },
                is_loading,
                move |_| {
                    force_refresh_acp_runtimes_for_host(ui, &op_host_click);
                },
            );
            let err_notice = (!rt_state.error.trim().is_empty()).then(|| {
                view()
                    .px_4()
                    .pb_2()
                    .child(notice(rt_state.error.trim().to_owned(), Tone::Attention))
            });
            let entries = if rt_state.runtimes.is_empty() {
                if !crate::backend::is_connected() {
                    crate::chats::state::AcpRuntimesState::fallback_preview().runtimes
                } else {
                    let status_text = if rt_state.loading || !rt_state.loaded {
                        "Loading…"
                    } else {
                        "No runtimes available"
                    };
                    let placeholder_row = view()
                        .w_full()
                        .min_h(px(50.))
                        .px_4()
                        .py_2p5()
                        .flex_row()
                        .items_center()
                        .child(
                            text(status_text)
                                .text_size(px(MOBILE_BODY))
                                .text_color(MUTED),
                        )
                        .into_element();
                    return view()
                        .w_full()
                        .child(
                            view()
                                .px_4()
                                .child(section_header("AGENT RUNTIMES", Some(refresh_btn))),
                        )
                        .children(err_notice)
                        .child(hairline_list(vec![placeholder_row]));
                }
            } else {
                rt_state.runtimes
            };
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
                    let (model_count, mode_count, supports_image) = rt
                        .capabilities
                        .as_ref()
                        .map(|caps| (caps.models.len(), caps.modes.len(), caps.supports_image))
                        .unwrap_or((0, 0, false));
                    let subtitle = format_acp_runtime_subtitle(
                        rt.installed,
                        model_count,
                        mode_count,
                        supports_image,
                    );
                    let probe_error = rt
                        .probe_error
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let can_select = rt.installed && !rt.is_default;
                    let mut row = press_target()
                        .w_full()
                        .min_h(px(56.))
                        .px_4()
                        .py_2p5()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3();
                    if can_select {
                        row = row.cursor_pointer().active(|s| s.opacity(0.72));
                    }
                    row.child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .flex_1()
                            .min_w(px(0.))
                            .child(
                                icon_tinted(icon_kind, if rt.installed { TEXT } else { MUTED })
                                    .w(px(ROW_ICON_SIZE))
                                    .h(px(ROW_ICON_SIZE))
                                    .flex_shrink_0(),
                            )
                            .child(
                                view()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .gap_0p5()
                                    .child(
                                        text(title)
                                            .text_size(px(15.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(TEXT)
                                            .truncate()
                                            .min_w(px(0.)),
                                    )
                                    .child(mobile_footnote(subtitle).truncate().min_w(px(0.)))
                                    .children(probe_error.map(|err| {
                                        text(err)
                                            .text_size(px(11.5))
                                            .text_color(ATTENTION)
                                            .truncate()
                                            .min_w(px(0.))
                                    })),
                            ),
                    )
                    .children(rt.is_default.then(|| {
                        icon_tinted(Icon::Check, ACCENT)
                            .w(px(ROW_ICON_SIZE))
                            .h(px(ROW_ICON_SIZE))
                            .flex_shrink_0()
                    }))
                    .on_press(move |_: &()| {
                        if can_select {
                            trigger_haptic(Haptic::Selection);
                            crate::chats::state::set_default_acp_runtime(ui, rid.clone());
                        }
                    })
                    .into_element()
                })
                .collect();
            view()
                .w_full()
                .child(
                    view()
                        .px_4()
                        .child(section_header("AGENT RUNTIMES", Some(refresh_btn))),
                )
                .children(err_notice)
                .child(hairline_list_inset(rt_rows, ICON_ROW_DIVIDER_INSET))
        })
    };

    let snippet_count_memo = computed(move || ui.snapshot.with(|s| s.prompt_snippets.len()));
    let prefs_section = dynamic(move || {
        let theme_name = theme_name_memo.get();
        let theme_row = press_target()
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
                        icon_tinted(Icon::Theme, ACCENT)
                            .w(px(ROW_ICON_SIZE))
                            .h(px(ROW_ICON_SIZE))
                            .flex_shrink_0(),
                    )
                    .child(
                        text("Theme")
                            .text_size(px(MOBILE_BODY))
                            .text_color(TEXT)
                            .truncate()
                            .min_w(px(0.)),
                    ),
            )
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .flex_shrink_0()
                    .child(mobile_footnote(theme_name))
                    .child(disclosure_chevron()),
            )
            .on_press(move |_: &()| {
                trigger_haptic(Haptic::Selection);
                state.open_sheet(MobileSheet::ThemePicker);
            })
            .into_element();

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
                    .child(
                        icon_tinted(Icon::Clock, ACCENT)
                            .w(px(ROW_ICON_SIZE))
                            .h(px(ROW_ICON_SIZE))
                            .flex_shrink_0(),
                    )
                    .child(
                        text("Schedules")
                            .text_size(px(MOBILE_BODY))
                            .text_color(TEXT)
                            .truncate()
                            .min_w(px(0.)),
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
                            .then(|| mobile_footnote(schedule_count.to_string()).tabular_nums()),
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
                    .child(
                        icon_tinted(Icon::Inbox, ACCENT)
                            .w(px(ROW_ICON_SIZE))
                            .h(px(ROW_ICON_SIZE))
                            .flex_shrink_0(),
                    )
                    .child(
                        text("Channels")
                            .text_size(px(MOBILE_BODY))
                            .text_color(TEXT)
                            .truncate()
                            .min_w(px(0.)),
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

        let insights_row = press_target()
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
                        icon_tinted(Icon::Insights, ACCENT)
                            .w(px(ROW_ICON_SIZE))
                            .h(px(ROW_ICON_SIZE))
                            .flex_shrink_0(),
                    )
                    .child(
                        text("Insights")
                            .text_size(px(MOBILE_BODY))
                            .text_color(TEXT)
                            .truncate()
                            .min_w(px(0.)),
                    ),
            )
            .child(disclosure_chevron())
            .on_press(move |_: &()| {
                trigger_haptic(Haptic::Selection);
                state.push_insights();
            })
            .into_element();

        let snippet_count = snippet_count_memo.get();
        let snippets_row = press_target()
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
                        icon_tinted(Icon::Bookmark, ACCENT)
                            .w(px(ROW_ICON_SIZE))
                            .h(px(ROW_ICON_SIZE))
                            .flex_shrink_0(),
                    )
                    .child(
                        text("Snippets")
                            .text_size(px(MOBILE_BODY))
                            .text_color(TEXT)
                            .truncate()
                            .min_w(px(0.)),
                    ),
            )
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .flex_shrink_0()
                    .children(
                        (snippet_count > 0)
                            .then(|| mobile_footnote(snippet_count.to_string()).tabular_nums()),
                    )
                    .child(disclosure_chevron()),
            )
            .on_press(move |_: &()| {
                trigger_haptic(Haptic::Selection);
                state.open_sheet(MobileSheet::Snippets {
                    thread_id: None,
                    project_id: None,
                    initial_body: None,
                });
            })
            .into_element();

        let pref_rows: Vec<AnyElement> = vec![
            theme_row.into_element(),
            snippets_row,
            insights_row,
            schedules_row,
            channels_row,
        ];
        view()
            .w_full()
            .child(view().px_4().child(section_header("PREFERENCES", None)))
            .child(hairline_list_inset(pref_rows, ICON_ROW_DIVIDER_INSET))
    });

    #[cfg(target_arch = "wasm32")]
    let notifications_and_account = move || {
        let notifications_section = dynamic(move || {
            let push = crate::backend_web::push_status();
            let push_busy = crate::backend_web::push_busy();
            let push_err = crate::backend_web::push_error();
            let push_test = crate::backend_web::push_test_status();

            let display = resolve_push_status_display(
                push.supported,
                &push.permission,
                push.subscribed,
                &push.reason,
            );
            let is_enabled = display.is_enabled;
            let (_, status_fg) = tone_colors(display.tone);

            let push_refresh_btn = section_action_button("Refresh", push_busy, move |_| {
                crate::backend_web::request_push_status();
            });

            let push_trailing: AnyElement = if display.can_toggle {
                view()
                    .flex_shrink_0()
                    .opacity(if push_busy { 0.45 } else { 1.0 })
                    .child(mobile_switch(
                        move || is_enabled,
                        "Push Notifications",
                        move |next| {
                            if push_busy {
                                return;
                            }
                            if next {
                                crate::backend_web::enable_web_push();
                            } else {
                                crate::backend_web::disable_web_push();
                            }
                        },
                    ))
                    .into_element()
            } else {
                view()
                    .flex_shrink_0()
                    .child(status(display.label, display.tone))
                    .into_element()
            };

            let mut notif_rows: Vec<AnyElement> = vec![
                view()
                    .w_full()
                    .min_h(px(50.))
                    .px_4()
                    .py_2()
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
                            .overflow_hidden()
                            .child(
                                icon_tinted(Icon::Inbox, status_fg)
                                    .w(px(ROW_ICON_SIZE))
                                    .h(px(ROW_ICON_SIZE))
                                    .flex_shrink_0(),
                            )
                            .child(
                                text("Push Notifications")
                                    .text_size(px(MOBILE_BODY))
                                    .text_color(TEXT)
                                    .truncate()
                                    .min_w(px(0.)),
                            ),
                    )
                    .child(push_trailing)
                    .into_element(),
            ];

            if is_enabled {
                let mut test_row = press_target()
                    .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                    .w_full()
                    .min_h(px(50.))
                    .px_4()
                    .py_2p5()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .cursor_pointer()
                    .active(|s| s.opacity(0.72).scale(0.99))
                    .disabled(move || push_busy)
                    .disabled_style(|s| s.opacity(0.42))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .child(
                                icon_tinted(Icon::Zap, ACCENT)
                                    .w(px(ROW_ICON_SIZE))
                                    .h(px(ROW_ICON_SIZE))
                                    .flex_shrink_0(),
                            )
                            .child(
                                text(if push_busy {
                                    "Sending…"
                                } else {
                                    "Send Test Notification"
                                })
                                .text_size(px(MOBILE_BODY))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(ACCENT)
                                .truncate()
                                .min_w(px(0.)),
                            ),
                    )
                    .on_press(move |_: &()| {
                        if push_busy {
                            return;
                        }
                        trigger_haptic(Haptic::Selection);
                        crate::backend_web::send_test_web_push();
                    });
                if !push_test.is_empty() {
                    test_row = test_row.child(
                        view()
                            .flex_shrink_0()
                            .child(status(push_test, Tone::Success)),
                    );
                }
                notif_rows.push(test_row.into_element());
            }

            let mut section = view()
                .w_full()
                .child(
                    view()
                        .px_4()
                        .child(section_header("NOTIFICATIONS", Some(push_refresh_btn))),
                )
                .child(hairline_list_inset(notif_rows, ICON_ROW_DIVIDER_INSET));
            if !push_err.is_empty() {
                section = section.child(view().px_4().pt_2().child(notice(push_err, Tone::Danger)));
            }
            section
        });

        let account_section = dynamic(move || {
            let sign_out_row = press_target()
                .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                .w_full()
                .min_h(px(50.))
                .px_4()
                .py_2p5()
                .flex_row()
                .items_center()
                .gap_3()
                .cursor_pointer()
                .active(|s| s.opacity(0.72).scale(0.99))
                .child(
                    icon_tinted(Icon::Close, DANGER)
                        .w(px(ROW_ICON_SIZE))
                        .h(px(ROW_ICON_SIZE))
                        .flex_shrink_0(),
                )
                .child(
                    text("Sign Out")
                        .text_size(px(MOBILE_BODY))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(DANGER)
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                )
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    confirm_destructive(
                        ui,
                        "Sign out?",
                        "You will need a new pairing code to reconnect.",
                        "Sign Out",
                        move || {
                            ui.spawn(async move {
                                let _ = crate::backend_web::auth_logout().await;
                            });
                        },
                    );
                })
                .into_element();

            let mut account_rows = vec![sign_out_row];
            if crate::backend_web::pwa_installable() {
                let install_row = press_target()
                    .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                    .w_full()
                    .min_h(px(50.))
                    .px_4()
                    .py_2p5()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .cursor_pointer()
                    .active(|s| s.opacity(0.72).scale(0.99))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .flex_1()
                            .min_w(px(0.))
                            .child(
                                icon_tinted(Icon::Update, ACCENT)
                                    .w(px(ROW_ICON_SIZE))
                                    .h(px(ROW_ICON_SIZE))
                                    .flex_shrink_0(),
                            )
                            .child(
                                text("Install App")
                                    .text_size(px(MOBILE_BODY))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ACCENT)
                                    .truncate()
                                    .min_w(px(0.)),
                            ),
                    )
                    .child(status("Install", Tone::Info).flex_shrink_0())
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        crate::backend_web::prompt_pwa_install();
                    })
                    .into_element();
                account_rows.insert(0, install_row);
            }
            if crate::backend_web::sw_update_ready() {
                let update_row = press_target()
                    .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                    .w_full()
                    .min_h(px(50.))
                    .px_4()
                    .py_2p5()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .cursor_pointer()
                    .active(|s| s.opacity(0.72).scale(0.99))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .flex_1()
                            .min_w(px(0.))
                            .child(
                                icon_tinted(Icon::Refresh, ACCENT)
                                    .w(px(ROW_ICON_SIZE))
                                    .h(px(ROW_ICON_SIZE))
                                    .flex_shrink_0(),
                            )
                            .child(
                                text("Update Available")
                                    .text_size(px(MOBILE_BODY))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ACCENT)
                                    .truncate()
                                    .min_w(px(0.)),
                            ),
                    )
                    .child(status("Reload", Tone::Info).flex_shrink_0())
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        crate::backend_web::apply_sw_update();
                    })
                    .into_element();
                account_rows.insert(0, update_row);
            }

            view()
                .w_full()
                .child(view().px_4().child(section_header("ACCOUNT", None)))
                .child(hairline_list_inset(account_rows, ICON_ROW_DIVIDER_INSET))
        });

        view()
            .w_full()
            .gap_6()
            .child(notifications_section)
            .child(account_section)
    };

    let sync_section = dynamic(move || {
        let (total_sync, conflicts, failed) = sync_memo.get();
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
                    .child(
                        icon_tinted(Icon::Refresh, sync_fg)
                            .w(px(ROW_ICON_SIZE))
                            .h(px(ROW_ICON_SIZE))
                            .flex_shrink_0(),
                    )
                    .child(
                        text("Offline Sync Queue")
                            .text_size(px(MOBILE_BODY))
                            .text_color(TEXT)
                            .truncate()
                            .min_w(px(0.)),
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

        view()
            .w_full()
            .child(view().px_4().child(section_header("SYNC", None)))
            .child(hairline_list(vec![sync_row]))
    });

    #[cfg(target_arch = "wasm32")]
    let body = view()
        .w_full()
        .gap_6()
        .child(hosts_section)
        .child(usage_quota_section(ui))
        .child(acp_runtimes_section())
        .child(prefs_section)
        .child(sync_section)
        .child(notifications_and_account());

    #[cfg(not(target_arch = "wasm32"))]
    let body = view()
        .w_full()
        .gap_6()
        .child(hosts_section)
        .child(usage_quota_section(ui))
        .child(acp_runtimes_section())
        .child(prefs_section)
        .child(sync_section);

    let scroll_ref = element_ref();
    let refreshing = signal(false);

    pull_refresh_scroll(
        scroll().size_full().bg(BACKGROUND).child(
            view()
                .w_full()
                .pt_2()
                .pb(px(tab_scroll_bottom_pad()))
                .gap_6()
                .child(body),
        ),
        scroll_ref,
        move || refreshing.get(),
        move || refresh_from_pull(ui, refreshing),
    )
}

/// Bottom sheet for choosing a built-in Canban theme (persisted locally on this device).
pub(crate) fn theme_picker_sheet_body(ui: Ui, state: MobileState) -> impl IntoElement {
    let active_id = computed(move || {
        ui.utility_bar.data.with(|v| {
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
                    .px_1()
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
                                view()
                                    .w(px(22.))
                                    .h(px(22.))
                                    .flex_shrink_0()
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
                                    .text_color(if is_sel { ACCENT } else { TEXT })
                                    .truncate()
                                    .min_w(px(0.)),
                            ),
                    )
                    .children(is_sel.then(|| {
                        icon_tinted(Icon::Check, ACCENT)
                            .w(px(18.))
                            .h(px(18.))
                            .flex_shrink_0()
                    }))
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        if !ui.is_backend_connected() {
                            set_theme(&tid);
                            ui.utility_bar.data.update(|v| {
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
        // `px_1()` (4px) + swatch (22px) + `gap_3()` (12px) = 38px text start.
        hairline_list_inset(rows, 38.0)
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

    let desktop_header = mobile_pushed_header(
        ui,
        state,
        Some(host_id.clone()),
        "Settings",
        move || state.pop(),
        mobile_title(title_fn).truncate().min_w(px(0.)),
        None,
    );

    let hid_ios = host_id.clone();
    let mut page = nav_page()
        .key(format!("mobile-host:{host_id}"))
        .title(title_fn)
        .header_large_title(false)
        .header_shadow_visible(false)
        .header_style_with(|s| s.text_color(TEXT).tint_color(ACCENT))
        .hides_bottom_bar_when_pushed(true)
        .on_dismiss(move |_: &()| state.pop());

    if is_ios() {
        page = page.header_right_items(move || {
            ios_header_reconnect_item(ui, state, Some(&hid_ios))
                .into_iter()
                .collect::<Vec<_>>()
        });
    } else if !is_mobile_os() {
        page = page.header(desktop_header);
    }

    page.child(
        scroll().size_full().bg(BACKGROUND).child(
            view()
                .w_full()
                .pt_4()
                .pb(move || px(safe_area().bottom.0.max(40.)))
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
                        .min_h(px(50.))
                        .px_4()
                        .py_2p5()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            text("Status")
                                .text_size(px(MOBILE_BODY))
                                .text_color(TEXT)
                                .flex_shrink_0(),
                        )
                        .child(view().flex_shrink_0().child(status_badge))
                        .into_element();

                    let address_row = view()
                        .w_full()
                        .min_h(px(50.))
                        .px_4()
                        .py_2p5()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            text("Address")
                                .text_size(px(MOBILE_BODY))
                                .text_color(TEXT)
                                .flex_shrink_0(),
                        )
                        .child(
                            text(host.endpoint_label.clone())
                                .text_size(px(MOBILE_SUBHEAD))
                                .font_family(MONO_FONT)
                                .text_color(MUTED)
                                .text_right()
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        )
                        .into_element();

                    let auth_label = if host.transport_label.eq_ignore_ascii_case("web") {
                        host.transport_label.clone()
                    } else if is_tailscale_auto_host(ui, &host.id) {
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
                                .min_h(px(50.))
                                .px_4()
                                .py_2p5()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    text("Host Key")
                                        .text_size(px(MOBILE_BODY))
                                        .text_color(TEXT)
                                        .flex_shrink_0(),
                                )
                                .child(
                                    text(fp)
                                        .text_size(px(13.5))
                                        .font_family(MONO_FONT)
                                        .text_color(MUTED)
                                        .text_right()
                                        .truncate()
                                        .flex_1()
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
                            .child(hairline_list_inset(conn_rows, TEXT_ROW_DIVIDER_INSET)),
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
                            .min_h(px(50.))
                            .px_4()
                            .py_2()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                text("Enabled")
                                    .text_size(px(MOBILE_BODY))
                                    .text_color(TEXT)
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate(),
                            )
                            .child(view().flex_shrink_0().child(mobile_switch(
                                move || is_enabled,
                                "Enable host",
                                move |next| toggle_host_enabled(ui, hid_toggle.clone(), next),
                            )))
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
                            .child(
                                icon_tinted(Icon::Refresh, ACCENT)
                                    .w(px(ROW_ICON_SIZE))
                                    .h(px(ROW_ICON_SIZE))
                                    .flex_shrink_0(),
                            )
                            .child(
                                text("Reconnect Now")
                                    .text_size(px(MOBILE_BODY))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ACCENT)
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate(),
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
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(
                                        icon_tinted(Icon::Diagnostics, MUTED)
                                            .w(px(ROW_ICON_SIZE))
                                            .h(px(ROW_ICON_SIZE))
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        text("Diagnostics & Logs")
                                            .text_size(px(MOBILE_BODY))
                                            .text_color(TEXT)
                                            .truncate()
                                            .min_w(px(0.)),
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
                            .child(
                                icon_tinted(Icon::Close, DANGER)
                                    .w(px(ROW_ICON_SIZE))
                                    .h(px(ROW_ICON_SIZE))
                                    .flex_shrink_0(),
                            )
                            .child(
                                text("Remove Host")
                                    .text_size(px(MOBILE_BODY))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(DANGER)
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate(),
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
                                    TEXT_ROW_DIVIDER_INSET,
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
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(
                                        icon_tinted(Icon::Diagnostics, MUTED)
                                            .w(px(ROW_ICON_SIZE))
                                            .h(px(ROW_ICON_SIZE))
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        text("Diagnostics & Logs")
                                            .text_size(px(MOBILE_BODY))
                                            .text_color(TEXT)
                                            .truncate()
                                            .min_w(px(0.)),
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
                                .child(hairline_list_inset(vec![diag_row], TEXT_ROW_DIVIDER_INSET)),
                        );
                    }

                    col.into_element()
                })),
        ),
    )
}

fn format_sync_relative_age(last_synced_at: Option<u64>, now_ms: u64) -> String {
    let Some(ts) = last_synced_at.filter(|&v| v > 0) else {
        return "Never".to_owned();
    };
    let delta_secs = now_ms.saturating_sub(ts) / 1000;
    if delta_secs < 5 {
        "Just now".to_owned()
    } else if delta_secs < 60 {
        format!("{delta_secs}s ago")
    } else if delta_secs < 3_600 {
        format!("{}m ago", delta_secs / 60)
    } else if delta_secs < 86_400 {
        format!("{}h ago", delta_secs / 3_600)
    } else {
        format!("{}d ago", delta_secs / 86_400)
    }
}

/// Unified medium-detent bottom sheet for `MobileSheet::NetworkSync`, opened from the
/// fixed `44×44` ambient status button on any mobile screen.
pub(crate) fn network_sync_sheet_body(ui: Ui) -> impl IntoElement {
    let status_memo = computed(move || active_mobile_ambient_status(ui, None));
    let sync_clock = signal(ui.runtime_clock.get_untracked().max(ui.now_ms()));
    let clock_timer = set_interval(std::time::Duration::from_secs(15), move || {
        let _ = sync_clock.try_set(ui.now_ms());
    });
    cleanup(move || clock_timer.cancel());

    view()
        .w_full()
        .gap_5()
        .child(dynamic(move || {
            let st = status_memo.get();
            let state_color = match st.kind {
                MobileAmbientKind::Conflict => DANGER,
                MobileAmbientKind::Offline
                | MobileAmbientKind::Reconnecting
                | MobileAmbientKind::Degraded => ATTENTION,
                MobileAmbientKind::Syncing => ACCENT,
                MobileAmbientKind::Connected => SUCCESS,
            };
            let state_row = view()
                .w_full()
                .min_h(px(50.))
                .px(px(4.))
                .py_2p5()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    text("Status")
                        .text_size(px(MOBILE_BODY))
                        .text_color(TEXT)
                        .flex_shrink_0(),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap_1p5()
                        .flex_1()
                        .min_w(px(0.))
                        .child(
                            view()
                                .w(px(7.))
                                .h(px(7.))
                                .rounded_full()
                                .bg(state_color)
                                .flex_shrink_0(),
                        )
                        .child(
                            text(st.label.clone())
                                .text_size(px(MOBILE_SUBHEAD))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(state_color)
                                .tabular_nums()
                                .truncate()
                                .min_w(px(0.)),
                        ),
                )
                .into_element();

            let last_synced = st.last_synced_at;
            let synced_row = view()
                .w_full()
                .min_h(px(50.))
                .px(px(4.))
                .py_2p5()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    text("Last synced")
                        .text_size(px(MOBILE_BODY))
                        .text_color(TEXT)
                        .flex_shrink_0(),
                )
                .child(
                    text(move || {
                        format_sync_relative_age(
                            last_synced,
                            sync_clock
                                .get()
                                .max(ui.runtime_clock.get())
                                .max(ui.now_ms()),
                        )
                    })
                    .text_size(px(MOBILE_SUBHEAD))
                    .text_color(MUTED)
                    .tabular_nums()
                    .text_right()
                    .truncate()
                    .flex_1()
                    .min_w(px(0.)),
                )
                .into_element();

            let pending_val = if st.pending_total == 0 {
                "None".to_owned()
            } else {
                format!("{} queued", st.pending_total)
            };
            let mut rows = vec![
                state_row,
                synced_row,
                sheet_key_value_row("Pending", pending_val),
            ];
            if st.conflict_total > 0 {
                rows.push(sheet_key_value_row(
                    "Conflicts",
                    st.conflict_total.to_string(),
                ));
            }
            if let Some(rtt) = st.rtt_ms {
                rows.push(sheet_key_value_row("Latency", format!("{rtt}ms")));
            }

            #[cfg(target_arch = "wasm32")]
            let proxy_reauth = crate::backend_web::proxy_auth_required();
            #[cfg(not(target_arch = "wasm32"))]
            let proxy_reauth = false;
            let needs_reconnect = proxy_reauth
                || matches!(
                    st.kind,
                    MobileAmbientKind::Offline
                        | MobileAmbientKind::Reconnecting
                        | MobileAmbientKind::Conflict
                );
            let btn_label = if proxy_reauth {
                "Sign In"
            } else if needs_reconnect {
                "Reconnect"
            } else {
                "Sync Now"
            };
            let btn_variant = if needs_reconnect {
                Variant::Primary
            } else {
                Variant::Secondary
            };
            let action_btn = mobile_button(btn_label, btn_variant, move |_| {
                if needs_reconnect {
                    #[cfg(target_arch = "wasm32")]
                    crate::backend_web::retry_ws_connect();
                    #[cfg(not(target_arch = "wasm32"))]
                    crate::hosts::reconnect_host(ui, None);
                }
                if !proxy_reauth {
                    refresh(ui);
                }
            });

            view()
                .w_full()
                .gap_3()
                .child(
                    view()
                        .w_full()
                        .child(section_header("CONNECTION", None))
                        .child(hairline_list(rows)),
                )
                .child(action_btn)
                .into_element()
        }))
        .child(
            view()
                .w_full()
                .gap_2()
                .child(section_header("SYNC QUEUE & CONFLICTS", None))
                .child(sync_conflicts_sheet_body(ui)),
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
        let retryable: Vec<(String, String)> = items
            .iter()
            .filter(|i| matches!(i.state, SyncItemState::Failed | SyncItemState::Queued))
            .map(|i| (i.host_id.clone(), i.mutation_id.clone()))
            .collect();
        let mut col = view().w_full().gap_3();
        if !retryable.is_empty() {
            let count = retryable.len();
            col = col.child(mobile_button(
                format!("Retry All ({count})"),
                Variant::Primary,
                move |_| {
                    for (hid, mid) in &retryable {
                        dispatch_sync(ui, hid.clone(), mid.clone(), SyncAction::Retry);
                    }
                },
            ));
        }
        for item in items {
            let (state_lbl, tone) = match item.state {
                SyncItemState::Queued => ("Queued", Tone::Neutral),
                SyncItemState::InFlight => ("Syncing…", Tone::Info),
                SyncItemState::Failed => ("Failed", Tone::Danger),
                SyncItemState::Conflict => ("Conflict", Tone::Attention),
            };
            let has_field_conflicts =
                item.state == SyncItemState::Conflict && !item.conflict_fields.is_empty();
            let merge_open = signal(false);
            let mut initial_fields = BTreeMap::new();
            for f in &item.conflict_fields {
                let val = item.mine.get(f).cloned().unwrap_or_default();
                initial_fields.insert(f.clone(), val);
            }
            let edited_fields: Signal<BTreeMap<String, String>> = signal(initial_fields);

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
                        .child(view().flex_shrink_0().child(status(state_lbl, tone))),
                )
                .child(mobile_subhead(format!("{} — {}", item.kind, item.message)));

            for field_name in &item.conflict_fields {
                let mine = item.mine.get(field_name).cloned().unwrap_or_default();
                let server = item.server.get(field_name).cloned().unwrap_or_default();
                let field_sig = signal(mine.clone());
                let fname_sync = field_name.clone();
                effect(move || {
                    let v = field_sig.get();
                    edited_fields.update(|map| {
                        map.insert(fname_sync.clone(), v);
                    });
                });
                let mine_fill = mine.clone();
                let server_fill = server.clone();
                card = card.child(
                    view()
                        .w_full()
                        .p_3()
                        .rounded(px(RADIUS))
                        .bg(INSET)
                        .gap_1p5()
                        .child(
                            text(field_name.clone())
                                .text_size(px(MOBILE_FOOTNOTE))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(TEXT),
                        )
                        .child(mobile_footnote(format!("Mine: {mine}")))
                        .child(mobile_footnote(format!("Server: {server}")))
                        .child(when(
                            move || merge_open.get(),
                            move || {
                                let mf = mine_fill.clone();
                                let sf = server_fill.clone();
                                view()
                                    .w_full()
                                    .pt_1()
                                    .gap_1p5()
                                    .child(mobile_field(field_sig, "Merged value"))
                                    .child(
                                        view()
                                            .flex_row()
                                            .gap_1p5()
                                            .child(mobile_inline_button(
                                                "Use Mine",
                                                Variant::Quiet,
                                                move |_| field_sig.set(mf.clone()),
                                            ))
                                            .child(mobile_inline_button(
                                                "Use Server",
                                                Variant::Quiet,
                                                move |_| field_sig.set(sf.clone()),
                                            )),
                                    )
                            },
                        )),
                );
            }

            let hid_a = item.host_id.clone();
            let mid_a = item.mutation_id.clone();
            let hid_b = item.host_id.clone();
            let mid_b = item.mutation_id.clone();
            let hid_c = item.host_id.clone();
            let mid_c = item.mutation_id.clone();

            let actions = match item.state {
                SyncItemState::Conflict => view()
                    .w_full()
                    .gap_2()
                    .children(has_field_conflicts.then(|| {
                        dynamic(move || {
                            if merge_open.get() {
                                let hid_save = hid_c.clone();
                                let mid_save = mid_c.clone();
                                mobile_button("Save Merged", Variant::Primary, move |_| {
                                    let fields = edited_fields.get_untracked();
                                    dispatch_sync(
                                        ui,
                                        hid_save.clone(),
                                        mid_save.clone(),
                                        SyncAction::UseEdited { fields },
                                    );
                                })
                                .into_element()
                            } else {
                                mobile_inline_button(
                                    "Edit & Merge",
                                    Variant::Secondary,
                                    move |_| {
                                        merge_open.set(true);
                                    },
                                )
                                .w_full()
                                .into_element()
                            }
                        })
                    }))
                    .child(
                        view()
                            .w_full()
                            .flex_row()
                            .gap_2()
                            .child(
                                mobile_inline_button(
                                    "Discard Mine",
                                    Variant::Secondary,
                                    move |_| {
                                        dispatch_sync(
                                            ui,
                                            hid_b.clone(),
                                            mid_b.clone(),
                                            SyncAction::Discard,
                                        );
                                    },
                                )
                                .flex_1(),
                            )
                            .child(
                                mobile_inline_button(
                                    "Overwrite Remote",
                                    Variant::Primary,
                                    move |_| {
                                        dispatch_sync(
                                            ui,
                                            hid_a.clone(),
                                            mid_a.clone(),
                                            SyncAction::UseMine,
                                        );
                                    },
                                )
                                .flex_1(),
                            ),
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
        let diag = ui.diagnostics_ui.data.get();
        let logs = ui.diagnostics_ui.logs.get();
        let loading = ui.diagnostics_ui.loading.get();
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

        let refresh_btn = section_action_button("Refresh", loading, move |_| {
            ui.settings_host.set(hid_refresh.clone());
            crate::diagnostics::refresh_diagnostics(ui);
        });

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
                        sheet_key_value_row("Host", hostname),
                        sheet_key_value_row("Build", ver),
                        sheet_key_value_row("Platform", plat),
                        sheet_key_value_row("Storage", storage_str),
                    ])),
            )
            .child({
                let log_copy = log_text.to_owned();
                let copy_btn = press_target()
                    .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                    .w(px(44.))
                    .h(px(44.))
                    .min_w(px(44.))
                    .min_h(px(44.))
                    .rounded(px(RADIUS))
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .active(|s| s.opacity(0.65).scale(0.94))
                    .accessibility_label(Some(SharedString::from("Copy logs")))
                    .child(icon_tinted(Icon::Copy, MUTED).w(px(16.)).h(px(16.)))
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        copy_text(ui, log_copy.clone());
                    })
                    .into_element();
                view()
                    .w_full()
                    .child(section_header("RECENT LOGS", Some(copy_btn)))
                    .child(
                        surface_block().p_3p5().child(
                            scroll().horizontal().w_full().child(
                                text(log_text.to_owned())
                                    .select_text()
                                    .text_size(px(MOBILE_CAPTION))
                                    .line_height(px(17.))
                                    .font_family(MONO_FONT)
                                    .text_color(MUTED),
                            ),
                        ),
                    )
            })
            .into_element()
    }))
}
