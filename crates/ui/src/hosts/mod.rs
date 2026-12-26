//! Multi-host `canband` inventory, status chrome, popover, and host-scoped actions.
//!
//! Submodule boundaries:
//! - [`connect_modal`]: remote machine discovery, SSH bootstrap, and pairing URI wizard.
//! - [`sync_modal`]: offline mutation sync queue and conflict-resolution modal.
//! - [`settings`]: `Settings -> Hosts` machine management and incoming paired devices.
//! - [`mobile_webui`]: Mobile WebUI hosting, pairing QR/codes, Tailscale & Cloudflare controls.

#[cfg(not(target_arch = "wasm32"))]
mod connect_modal;
#[cfg(not(target_arch = "wasm32"))]
mod mobile_webui;
#[cfg(not(target_arch = "wasm32"))]
mod settings;
#[cfg(not(target_arch = "wasm32"))]
mod sync_modal;

#[cfg(not(target_arch = "wasm32"))]
pub use connect_modal::connect_modal;
#[cfg(not(target_arch = "wasm32"))]
pub use settings::settings_section_view;
#[cfg(not(target_arch = "wasm32"))]
pub use sync_modal::sync_modal;

#[cfg(not(target_arch = "wasm32"))]
use connect_modal::spawn_ssh_bootstrap_terminal;
#[cfg(not(target_arch = "wasm32"))]
use mobile_webui::mobile_webui_section;

use crate::presenter::*;
use canban_types::*;
#[cfg(not(target_arch = "wasm32"))]
use canban_ui_kit::tokens::*;
use canban_ui_kit::*;
#[cfg(not(target_arch = "wasm32"))]
use nsh_core::keymap::When;
use nsh_core::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use serde_json::json;
use std::time::Duration;

pub(crate) fn sync_chip_spec(mark: SyncMark) -> (&'static str, Tone) {
    match mark {
        SyncMark::Pending => ("Not synced", Tone::Neutral),
        SyncMark::Conflict | SyncMark::Failed => ("Sync issue", Tone::Attention),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn format_sync_counts(pending: usize, conflicts: usize) -> String {
    match (pending, conflicts) {
        (0, 0) => String::new(),
        (p, 0) => format!("{p} pending"),
        (0, c) => format!("{c} sync issue{}", if c == 1 { "" } else { "s" }),
        (p, c) => format!(
            "{p} pending · {c} sync issue{}",
            if c == 1 { "" } else { "s" }
        ),
    }
}

/// Effective list of `HostSummary` rows (`This Mac` first, followed by saved remote hosts),
/// supporting both live `HostRegistry` sessions and deterministic Gallery fixtures.
#[cfg(not(target_arch = "wasm32"))]
pub fn effective_hosts(ui: Ui) -> Vec<HostSummary> {
    let direct = ui.hosts.get();
    if !direct.is_empty() {
        return direct;
    }
    let from_snapshot: Vec<HostSummary> = ui.snapshot.with(|s| s.client.sorted_host_summaries());
    if !from_snapshot.is_empty() {
        return from_snapshot;
    }
    let active = ui.snapshot.with(crate::backend::active_agent_count);
    let projects = ui.snapshot.with(|s| s.projects.len());
    vec![HostSummary {
        id: "local".into(),
        name: crate::platform::LOCAL_HOST_NAME.into(),
        is_local: true,
        transport_label: "Local socket".into(),
        endpoint_label: "~/.canban/app.sock".into(),
        ssh_target: None,
        server_id: None,
        server_pubkey_fingerprint: None,
        connection: HostConnectionState::Connected {
            rtt_ms: 0,
            api_version: crate::backend::desktop_api(),
            version: env!("CARGO_PKG_VERSION").into(),
            platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        },
        active_agents: active,
        max_agents: ui.scheduler_prefs.max_agents.get(),
        project_count: projects,
        reconnect_count: 0,
        last_synced_at: None,
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    }]
}

/// Human-readable display name for a `canband` host (`"This Mac"` for `"local"`).
pub fn host_name(ui: Ui, host_id: &str) -> String {
    if host_id.is_empty() || host_id == "local" {
        return crate::platform::LOCAL_HOST_NAME.into();
    }
    if let Some(found) = ui
        .hosts
        .with(|hs| hs.iter().find(|h| h.id == host_id).map(|h| h.name.clone()))
    {
        return found;
    }
    ui.snapshot
        .with(|s| s.host_display_name(host_id).to_owned())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn toggle_popover(ui: Ui) {
    crate::utilities::open(ui, "hosts");
}

#[cfg(not(target_arch = "wasm32"))]
pub fn open_connect_modal(ui: Ui) {
    refresh_discovery(ui);
    crate::utilities::open(ui, "connect-host");
}

#[cfg(not(target_arch = "wasm32"))]
pub fn open_sync_modal(ui: Ui) {
    crate::utilities::open(ui, "sync");
}

#[cfg(not(target_arch = "wasm32"))]
pub fn close_overlays(ui: Ui) {
    let cur = ui.utility_bar.popup.get_untracked();
    if cur == "hosts" || cur == "connect-host" || cur == "sync" {
        crate::utilities::close(ui);
        ui.restore_active_surface_focus();
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn refresh_discovery(ui: Ui) {
    #[cfg(feature = "native-client")]
    {
        if ui.host_previews.discovery_loading.get_untracked() || !ui.is_backend_connected() {
            return;
        }
        let Some(provider) = ui
            .backend()
            .and_then(|b| b.discovery_provider())
            .or_else(crate::backend::discovery_provider)
        else {
            return;
        };
        ui.host_previews.discovery_loading.set(true);
        ui.spawn(async move {
            let res = blocking(move || provider.discover_local()).await;
            let _ = ui.host_previews.discovery_loading.try_set(false);
            if let Ok(cat) = res {
                let _ = ui.host_previews.discovery.try_set(cat);
            }
        });
    }
    #[cfg(not(feature = "native-client"))]
    let _ = ui;
}

pub fn reconnect_host(ui: Ui, host_id: Option<String>) {
    if let Some(backend) = ui.backend().filter(|b| b.has_host_registry()) {
        ui.spawn(async move {
            let target = host_id.clone();
            let _ = blocking(move || {
                backend.reconnect_host(target.as_deref());
                backend.poll_remotes_once();
                (backend.host_summaries(), backend.merged_snapshot())
            })
            .await
            .map(|(sums, snap_res)| {
                let _ = ui.hosts.try_set(sums);
                if let Ok(snap) = snap_res {
                    ui.accept_snapshot(snap);
                }
            });
            ui.notify(match host_id {
                Some(_) => "Reconnecting host…",
                None => "Reconnecting remote hosts…",
            });
        });
    } else {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = host_id;
            crate::backend_web::reconnect_now();
            crate::presenter::refresh(ui);
            ui.notify("Reconnecting…");
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = host_id;
            ui.notify("Gallery preview: simulated host reconnect");
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn infer_ssh_target_for_host(summary: &HostSummary) -> Option<String> {
    if let Some(t) = summary
        .ssh_target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(t.to_owned());
    }
    let host_part = summary
        .endpoint_label
        .split(':')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "~/.canban/app.sock")?;
    let user = std::env::var("USER").unwrap_or_default();
    if user.trim().is_empty() || host_part.contains('@') {
        Some(host_part.to_owned())
    } else {
        Some(format!("{}@{host_part}", user.trim()))
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn mark_host_connection(ui: Ui, host_id: &str, next: HostConnectionState) {
    let cur_list = untracked(|| effective_hosts(ui));
    ui.apply_hosts(
        cur_list
            .into_iter()
            .map(|mut h| {
                if h.id == host_id {
                    h.connection = next.clone();
                }
                h
            })
            .collect(),
    );
    ui.snapshot.update(|s| {
        if let Some(h) = s.client.host_summaries.get_mut(host_id) {
            h.connection = next.clone();
        }
    });
}

#[cfg(not(target_arch = "wasm32"))]
pub fn update_host_daemon(ui: Ui, summary: HostSummary) {
    if summary.is_local || summary.is_updating() {
        return;
    }
    let already_updating = untracked(|| {
        effective_hosts(ui)
            .iter()
            .any(|h| h.id == summary.id && h.is_updating())
    });
    if already_updating {
        return;
    }
    let host_id = summary.id.clone();
    let host_name = summary.name.clone();
    let ssh_fallback = infer_ssh_target_for_host(&summary);
    let prefer_tailscale = !summary.transport_label.contains("SSH");

    mark_host_connection(
        ui,
        &host_id,
        HostConnectionState::Updating {
            version: String::new(),
        },
    );

    if let Some(backend) = ui.backend().filter(|b| b.has_host_registry()) {
        ui.notify(format!("Updating Canban daemon on {host_name}…"));
        ui.spawn(async move {
            let hid = host_id.clone();
            let res = blocking(move || {
                let rpc_res = backend.update_remote_daemon(&hid);
                let sums = backend.host_summaries();
                let snap = backend.merged_snapshot();
                (rpc_res, sums, snap)
            })
            .await;
            match res {
                Ok((Ok(val), sums, snap_res)) => {
                    let _ = ui.hosts.try_set(sums);
                    if let Ok(snap) = snap_res {
                        ui.accept_snapshot(snap);
                    }
                    if val["updated"] == true {
                        let ver = val["version"].as_str().unwrap_or("latest");
                        ui.notify(format!("Updated {host_name} daemon to {ver}"));
                    } else if let Some(msg) = val["message"].as_str() {
                        let _ = ui.operation_error.try_set(msg.to_owned());
                    }
                }
                Ok((Err(err), sums, snap_res)) => {
                    let _ = ui.hosts.try_set(sums);
                    if let Ok(snap) = snap_res {
                        ui.accept_snapshot(snap);
                    }
                    let msg = format!("{err:#}");
                    #[cfg(feature = "native-client")]
                    if msg.contains("Unknown update operation: update.daemon")
                        && let Some(ssh_target) = ssh_fallback
                    {
                        spawn_ssh_bootstrap_terminal(
                            ui,
                            &ssh_target,
                            prefer_tailscale,
                            DEFAULT_DAEMON_PORT,
                        );
                    } else {
                        let _ = ui
                            .operation_error
                            .try_set(format!("Could not update daemon on {host_name}: {msg}"));
                    }
                    #[cfg(not(feature = "native-client"))]
                    {
                        let _ = (ssh_fallback, prefer_tailscale);
                        let _ = ui
                            .operation_error
                            .try_set(format!("Could not update daemon on {host_name}: {msg}"));
                    }
                }
                Err(e) => {
                    let _ = ui.operation_error.try_set(e.to_string());
                }
            }
        });
    } else {
        ui.notify(format!("Gallery preview: updating daemon on {host_name}…"));
        let hid = host_id;
        ui.owner.run(|| {
            set_timeout(Duration::from_millis(1600), move || {
                let target_ver = env!("CARGO_PKG_VERSION").to_owned();
                let connected = HostConnectionState::Connected {
                    rtt_ms: 9,
                    api_version: crate::backend::desktop_api(),
                    version: target_ver.clone(),
                    platform: "linux-x86_64".into(),
                };
                if let Some(mut rows) = ui.hosts.try_get() {
                    let mut changed = false;
                    for h in &mut rows {
                        if h.id == hid && h.is_updating() {
                            h.connection = connected.clone();
                            changed = true;
                        }
                    }
                    if changed {
                        let _ = ui.hosts.try_set(rows);
                    }
                }
                if let Some(mut snap) = ui.snapshot.try_get()
                    && let Some(h) = snap.client.host_summaries.get_mut(&hid)
                    && h.is_updating()
                {
                    h.connection = connected.clone();
                    ui.accept_snapshot(snap);
                }
                ui.notify(format!("Updated {host_name} daemon to {target_ver}"));
            });
        });
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn open_host_terminal(ui: Ui, host_id: String) {
    close_overlays(ui);
    crate::terminals::launch_custom(ui, json!({ "host_id": host_id }));
}

#[cfg(target_arch = "wasm32")]
pub fn open_host_terminal(_ui: Ui, _host_id: String) {}

#[cfg(not(target_arch = "wasm32"))]
pub fn open_host_settings(ui: Ui, host_id: String, section: &'static str) {
    close_overlays(ui);
    ui.settings_host.set(host_id);
    ui.settings_section.set(section.into());
    ui.navigate("settings");
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn status_tone(summary: &HostSummary) -> Tone {
    if summary.is_connected() {
        Tone::Success
    } else if summary.is_updating() {
        Tone::Info
    } else if summary.needs_attention() {
        Tone::Danger
    } else {
        Tone::Attention
    }
}

pub(crate) fn retry_countdown_secs(next_retry_at: Option<u64>, now_ms: u64) -> Option<u64> {
    let target = next_retry_at?;
    if target <= now_ms {
        return None;
    }
    Some((target - now_ms).div_ceil(1000).max(1))
}

pub(crate) fn format_host_offline_status_parts(
    connection: &HostConnectionState,
    next_retry_at: Option<u64>,
    now_ms: u64,
) -> String {
    match connection {
        HostConnectionState::Connecting | HostConnectionState::Reconnecting { .. } => {
            "Reconnecting…".to_owned()
        }
        HostConnectionState::Updating { version } => {
            let ver = version.trim();
            if ver.is_empty() {
                "Updating…".to_owned()
            } else {
                format!("Updating to {ver}…")
            }
        }
        HostConnectionState::AuthFailed { .. } => "Auth required".to_owned(),
        HostConnectionState::KeyMismatch { .. } => "Key mismatch".to_owned(),
        HostConnectionState::ApiMismatch { .. } => {
            if let Some(secs) = retry_countdown_secs(next_retry_at, now_ms) {
                format!("API mismatch · Retry in {secs}s")
            } else {
                "API mismatch".to_owned()
            }
        }
        HostConnectionState::Offline { .. } => {
            if let Some(secs) = retry_countdown_secs(next_retry_at, now_ms) {
                format!("Offline · Retry in {secs}s")
            } else {
                "Offline".to_owned()
            }
        }
        HostConnectionState::Connected { .. } => connection.short_status(),
    }
}

/// Returns a reactive status label closure that runs a lightweight 1s local interval
/// ONLY while `next_retry_at` is set on an offline connection, cleaning up automatically
/// when the host reconnects or the owning view unmounts.
pub(crate) fn live_offline_status_text(
    ui: Ui,
    connection: HostConnectionState,
    next_retry_at: Option<u64>,
) -> impl Fn() -> SharedString + 'static {
    let tick = if !connection.is_connected() && next_retry_at.is_some() {
        let now_sig = signal(ui.now_ms());
        let timer = set_interval(Duration::from_secs(1), move || {
            let _ = now_sig.try_set(ui.now_ms());
        });
        cleanup(move || drop(timer));
        Some(now_sig)
    } else {
        None
    };
    move || {
        let now_ms = tick.map_or_else(|| ui.now_ms(), |sig| sig.get());
        SharedString::from(format_host_offline_status_parts(
            &connection,
            next_retry_at,
            now_ms,
        ))
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn host_status_badge(summary: &HostSummary) -> View {
    let tone = status_tone(summary);
    let label = summary.connection.short_status();
    if summary.is_updating() {
        live_status(label, tone)
    } else {
        status(label, tone)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn host_status_badge_live(ui: Ui, summary: &HostSummary) -> View {
    let tone = status_tone(summary);
    if summary.is_updating() {
        live_status(summary.connection.short_status(), tone)
    } else if summary.is_offline() {
        let text_fn =
            live_offline_status_text(ui, summary.connection.clone(), summary.next_retry_at);
        if matches!(
            summary.connection,
            HostConnectionState::Connecting | HostConnectionState::Reconnecting { .. }
        ) {
            live_status(text_fn, tone)
        } else {
            status(text_fn, tone)
        }
    } else {
        status(summary.connection.short_status(), tone)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn dot_color_for_tone(tone: Tone) -> ThemeColor {
    match tone {
        Tone::Success => SUCCESS,
        Tone::Danger => DANGER,
        Tone::Attention => ATTENTION,
        Tone::Info => ACCENT,
        Tone::Highlight => HIGHLIGHT,
        Tone::Neutral => MUTED,
    }
}

/// Top-chrome status pill for connected hosts.
#[cfg(not(target_arch = "wasm32"))]
pub fn trigger_pill(ui: Ui) -> impl IntoElement {
    let hosts_memo = computed(move || effective_hosts(ui));
    let pill_summary = computed(move || {
        hosts_memo.with(|list| {
            let remote_count = list.iter().filter(|h| !h.is_local).count();
            let any_attention = list.iter().any(|h| !h.is_local && h.needs_attention());
            let updating_count = list.iter().filter(|h| h.is_updating()).count();
            let any_updating = list.iter().any(|h| !h.is_local && h.is_updating());
            let any_offline = list
                .iter()
                .any(|h| !h.is_local && h.is_offline() && !h.is_updating());
            let online_remotes = list
                .iter()
                .filter(|h| !h.is_local && h.is_connected())
                .count();
            let pending_total: usize = list
                .iter()
                .filter(|h| !h.is_local)
                .map(|h| h.pending_mutations)
                .sum();
            let conflict_total: usize = list
                .iter()
                .filter(|h| !h.is_local)
                .map(|h| h.sync_conflicts)
                .sum();
            (
                remote_count,
                any_attention,
                any_updating,
                any_offline,
                online_remotes,
                updating_count,
                pending_total,
                conflict_total,
            )
        })
    });
    let is_open = computed(move || {
        let p = ui.utility_bar.popup.get();
        p == "hosts" || p == "connect-host" || p == "sync"
    });

    view()
        .flex_shrink_0()
        .window_drag(false)
        .tooltip(
            hint_tooltip(move || {
                let (remote_count, _, _, _, online, updating, pending_total, conflict_total) =
                    pill_summary.get();
                let sync_tip = format_sync_counts(pending_total, conflict_total);
                let sync_suffix = if sync_tip.is_empty() {
                    String::new()
                } else {
                    format!("\n{sync_tip}")
                };
                if remote_count == 0 {
                    format!(
                        "Connected Hosts\n{} (local) · Click to connect a remote machine",
                        crate::platform::LOCAL_HOST_NAME
                    )
                } else if updating > 0 {
                    format!(
                        "Connected Hosts\n{} + {} / {} remote online ({} updating…){sync_suffix}",
                        crate::platform::LOCAL_HOST_NAME,
                        online,
                        remote_count,
                        updating
                    )
                } else {
                    format!(
                        "Connected Hosts\n{} + {} / {} remote online{sync_suffix}",
                        crate::platform::LOCAL_HOST_NAME,
                        online,
                        remote_count
                    )
                }
            })
            .placement(Placement::Bottom),
        )
        .child(
            press_target()
                .h(px(28.))
                .px_2p5()
                .rounded(px(RADIUS))
                .border_1()
                .border_color(move || {
                    let (_, any_attention, any_updating, any_offline, _, _, _, conflict_total) =
                        pill_summary.get();
                    if is_open.get() {
                        ACCENT
                    } else if any_attention {
                        DANGER
                    } else if any_updating {
                        ACCENT
                    } else if any_offline || conflict_total > 0 {
                        ATTENTION
                    } else {
                        BORDER
                    }
                })
                .bg(move || {
                    let (_, any_attention, any_updating, any_offline, _, _, _, conflict_total) =
                        pill_summary.get();
                    if is_open.get() {
                        SELECTED
                    } else if any_attention || any_offline || conflict_total > 0 {
                        ATTENTION_SURFACE
                    } else if any_updating {
                        SELECTED
                    } else {
                        INSET
                    }
                })
                .hover(|s| s.bg(CARD_HOVER))
                .focus(|s| s.ring(px(1.)).ring_color(ACCENT))
                .flex_row()
                .items_center()
                .gap_1p5()
                .accessibility_label(move || {
                    let (
                        remote_count,
                        _,
                        any_updating,
                        _,
                        online_remotes,
                        _,
                        pending_total,
                        conflict_total,
                    ) = pill_summary.get();
                    let sync_note = format_sync_counts(pending_total, conflict_total);
                    let suffix = if sync_note.is_empty() {
                        String::new()
                    } else {
                        format!(", {sync_note}")
                    };
                    Some(
                        if remote_count == 0 {
                            format!("Connected Hosts, {} only", crate::platform::LOCAL_HOST_NAME)
                        } else if any_updating {
                            format!(
                                "Connected Hosts, updating remote daemon ({} of {} online){suffix}",
                                online_remotes, remote_count
                            )
                        } else {
                            format!(
                                "Connected Hosts, {} of {} remote online{suffix}",
                                online_remotes, remote_count
                            )
                        }
                        .into(),
                    )
                })
                .on_press(move |_: &()| toggle_popover(ui))
                .child(
                    icon_tinted(Icon::Server, move || {
                        let (_, any_attention, any_updating, any_offline, _, _, _, conflict_total) =
                            pill_summary.get();
                        if is_open.get() {
                            ACCENT
                        } else if any_attention {
                            DANGER
                        } else if any_updating {
                            ACCENT
                        } else if any_offline || conflict_total > 0 {
                            ATTENTION
                        } else {
                            MUTED
                        }
                    })
                    .w(px(13.5))
                    .h(px(13.5)),
                )
                .child(when(
                    move || pill_summary.get().0 > 0,
                    move || {
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(when(
                                move || pill_summary.get().2,
                                move || {
                                    live_dot({
                                        let (
                                            _,
                                            any_attention,
                                            any_updating,
                                            any_offline,
                                            _,
                                            _,
                                            _,
                                            conflict_total,
                                        ) = pill_summary.get_untracked();
                                        if any_attention {
                                            DANGER
                                        } else if any_updating {
                                            ACCENT
                                        } else if any_offline || conflict_total > 0 {
                                            ATTENTION
                                        } else {
                                            SUCCESS
                                        }
                                    })
                                },
                            ))
                            .child(when(
                                move || !pill_summary.get().2,
                                move || {
                                    view().w(px(6.)).h(px(6.)).rounded_full().bg(move || {
                                        let (
                                            remote_count,
                                            any_attention,
                                            any_updating,
                                            any_offline,
                                            _,
                                            _,
                                            _,
                                            conflict_total,
                                        ) = pill_summary.get();
                                        if any_attention {
                                            DANGER
                                        } else if any_updating {
                                            ACCENT
                                        } else if any_offline || conflict_total > 0 {
                                            ATTENTION
                                        } else if remote_count > 0 {
                                            SUCCESS
                                        } else {
                                            MUTED
                                        }
                                    })
                                },
                            ))
                            .child(
                                muted(move || {
                                    let (remote_count, _, _, _, online_remotes, _, _, _) =
                                        pill_summary.get();
                                    format!("{}/{}", online_remotes + 1, remote_count + 1)
                                })
                                .text_size(px(11.5))
                                .font_family(MONO_FONT),
                            )
                            .child(when(
                                move || pill_summary.get().7 > 0,
                                move || {
                                    status(
                                        move || {
                                            SharedString::from(format!("{}!", pill_summary.get().7))
                                        },
                                        Tone::Attention,
                                    )
                                },
                            ))
                            .child(when(
                                move || pill_summary.get().6 > 0 && pill_summary.get().7 == 0,
                                move || {
                                    muted(move || format!("· {}", pill_summary.get().6))
                                        .text_size(px(11.))
                                        .font_family(MONO_FONT)
                                },
                            ))
                    },
                )),
        )
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone)]
struct PopoverHostRow {
    summary: HostSummary,
    err_opt: Option<String>,
    status_key: String,
    initial_status: String,
    is_conn: bool,
    is_upd: bool,
    is_mismatch: bool,
    needs_attn: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl PopoverHostRow {
    fn from_summary(summary: HostSummary) -> Self {
        let err_opt = summary.connection.error_detail().map(str::to_owned);
        let initial_status = summary.connection.short_status();
        let is_conn = summary.is_connected();
        let status_key = if is_conn {
            "Connected".to_owned()
        } else {
            initial_status.clone()
        };
        let is_upd = summary.is_updating();
        let is_mismatch = matches!(summary.connection, HostConnectionState::ApiMismatch { .. });
        let needs_attn = summary.needs_attention();
        Self {
            summary,
            err_opt,
            status_key,
            initial_status,
            is_conn,
            is_upd,
            is_mismatch,
            needs_attn,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl PartialEq for PopoverHostRow {
    fn eq(&self, other: &Self) -> bool {
        self.summary.id == other.summary.id
            && self.summary.name == other.summary.name
            && self.summary.is_local == other.summary.is_local
            && self.summary.transport_label == other.summary.transport_label
            && self.summary.endpoint_label == other.summary.endpoint_label
            && self.summary.project_count == other.summary.project_count
            && self.summary.active_agents == other.summary.active_agents
            && self.summary.max_agents == other.summary.max_agents
            && self.summary.pending_mutations == other.summary.pending_mutations
            && self.summary.sync_conflicts == other.summary.sync_conflicts
            && self.summary.next_retry_at == other.summary.next_retry_at
            && self.err_opt == other.err_opt
            && self.status_key == other.status_key
            && self.is_conn == other.is_conn
            && self.is_upd == other.is_upd
            && self.is_mismatch == other.is_mismatch
            && self.needs_attn == other.needs_attn
    }
}

/// Top-right anchored `Hosts` quick popover (`popup == "hosts"`).
#[cfg(not(target_arch = "wasm32"))]
pub fn popover(ui: Ui) -> impl IntoElement {
    let rows_memo = computed(move || {
        effective_hosts(ui)
            .into_iter()
            .map(PopoverHostRow::from_summary)
            .collect::<Vec<_>>()
    });
    on_key_with(
        "escape",
        KeyOptions {
            when: When::Always,
            ..Default::default()
        },
        move |_| close_overlays(ui),
    );
    nsh_base::dialog()
        .animation(canban_ui_kit::motion::modal)
        .close_on_escape(true)
        .close_on_backdrop_press(true)
        .on_cancel(move || close_overlays(ui))
        .child(
            view()
                .flex_1()
                .items_end()
                .justify_start()
                .pt(px(46.))
                .pr(px(12.))
                .pb(px(36.))
                .pl(px(12.))
                .bg(rgba(0x00000022))
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .label("Dismiss Connected Hosts")
                        .on_press(move || close_overlays(ui)),
                )
                .child(
                    panel()
                        .w(px(460.))
                        .max_w(Percentage(0.95))
                        .p_0()
                        .gap_0()
                        .overflow_hidden()
                        .border_1()
                        .border_color(BORDER)
                        .bg(SURFACE)
                        .child(
                            view()
                                .px_3p5()
                                .py_2p5()
                                .border_b_1()
                                .border_color(BORDER)
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(icon(Icon::Server).w(px(15.)).h(px(15.)))
                                        .child(
                                            label("Connected Hosts")
                                                .font_weight(FontWeight::SEMIBOLD),
                                        ),
                                )
                                .child(compact_action(
                                    "+ Connect Machine…",
                                    Variant::Primary,
                                    move |_| open_connect_modal(ui),
                                )),
                        )
                        .child(
                            scroll()
                                .max_h(px(520.))
                                .child(dynamic(move || {
                                    let list = rows_memo.get();
                                    let mut col = view().gap_0().min_w(px(0.));
                                    for (idx, row_entry) in list.iter().enumerate() {
                                        let h = &row_entry.summary;
                                        let hid_term = h.id.clone();
                                        let hid_rec = h.id.clone();
                                        let hid_set = h.id.clone();
                                        let hid_diag = h.id.clone();
                                        let tone = status_tone(h);
                                        let err_opt = row_entry.err_opt.clone();
                                        let is_local = h.is_local;
                                        let is_conn = row_entry.is_conn;
                                        let is_upd = row_entry.is_upd;
                                        let status_chip = if is_upd {
                                            let hid_status = h.id.clone();
                                            let initial_status = row_entry.initial_status.clone();
                                            live_status(
                                                move || {
                                                    effective_hosts(ui)
                                                        .into_iter()
                                                        .find(|row| row.id == hid_status)
                                                        .map(|row| {
                                                            SharedString::from(
                                                                row.connection.short_status(),
                                                            )
                                                        })
                                                        .unwrap_or_else(|| {
                                                            SharedString::from(
                                                                initial_status.clone(),
                                                            )
                                                        })
                                                },
                                                tone,
                                            )
                                        } else if !is_conn {
                                            let text_fn = live_offline_status_text(
                                                ui,
                                                h.connection.clone(),
                                                h.next_retry_at,
                                            );
                                            if matches!(
                                                h.connection,
                                                HostConnectionState::Connecting
                                                    | HostConnectionState::Reconnecting { .. }
                                            ) {
                                                live_status(text_fn, tone)
                                            } else {
                                                status(text_fn, tone)
                                            }
                                        } else {
                                            let hid_status = h.id.clone();
                                            let initial_status = row_entry.initial_status.clone();
                                            status(
                                                move || {
                                                    effective_hosts(ui)
                                                        .into_iter()
                                                        .find(|row| row.id == hid_status)
                                                        .map(|row| {
                                                            SharedString::from(
                                                                row.connection.short_status(),
                                                            )
                                                        })
                                                        .unwrap_or_else(|| {
                                                            SharedString::from(
                                                                initial_status.clone(),
                                                            )
                                                        })
                                                },
                                                tone,
                                            )
                                        };

                                        let mut actions =
                                            view().flex_row().flex_wrap().items_center().gap_1();
                                        if !is_local {
                                            if is_upd {
                                                actions = actions.child(
                                                    compact_action(
                                                        "Updating…",
                                                        Variant::Secondary,
                                                        |_| {},
                                                    )
                                                    .disabled(|| true),
                                                );
                                            } else if matches!(
                                                h.connection,
                                                HostConnectionState::KeyMismatch { .. }
                                            ) {
                                                actions = actions.child(compact_action(
                                                    "Re-pair…",
                                                    Variant::Danger,
                                                    move |_| open_connect_modal(ui),
                                                ));
                                            } else {
                                                if row_entry.is_mismatch {
                                                    let h_upd = h.clone();
                                                    actions = actions.child(compact_action(
                                                        "Update Daemon",
                                                        Variant::Primary,
                                                        move |_| {
                                                            update_host_daemon(ui, h_upd.clone())
                                                        },
                                                    ));
                                                }
                                                actions = actions.child(compact_action(
                                                    if is_conn { "Reconnect" } else { "Retry now" },
                                                    if is_conn {
                                                        Variant::Quiet
                                                    } else {
                                                        Variant::Secondary
                                                    },
                                                    move |_| {
                                                        reconnect_host(ui, Some(hid_rec.clone()))
                                                    },
                                                ));
                                            }
                                        }
                                        if is_conn {
                                            actions = actions.child(compact_action(
                                                "Terminal",
                                                Variant::Quiet,
                                                move |_| open_host_terminal(ui, hid_term.clone()),
                                            ));
                                        }
                                        actions = actions
                                            .child(compact_action(
                                                "Settings",
                                                Variant::Quiet,
                                                move |_| {
                                                    open_host_settings(
                                                        ui,
                                                        hid_set.clone(),
                                                        "scheduling",
                                                    )
                                                },
                                            ))
                                            .child(compact_action(
                                                "Diagnostics",
                                                Variant::Quiet,
                                                move |_| {
                                                    open_host_settings(
                                                        ui,
                                                        hid_diag.clone(),
                                                        "diagnostics",
                                                    )
                                                },
                                            ));

                                        let mut row = view()
                                            .px_3p5()
                                            .py_3()
                                            .gap_1p5()
                                            .min_w(px(0.))
                                            .child(
                                                view()
                                                    .flex_row()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_2()
                                                    .child(
                                                        view()
                                                            .flex_row()
                                                            .items_center()
                                                            .gap_2()
                                                            .min_w(px(0.))
                                                            .child(live_dot(dot_color_for_tone(
                                                                tone,
                                                            )))
                                                            .child(
                                                                label(h.name.clone())
                                                                    .font_weight(
                                                                        FontWeight::SEMIBOLD,
                                                                    )
                                                                    .truncate(),
                                                            )
                                                            .child(badge(
                                                                h.transport_label.clone(),
                                                            )),
                                                    )
                                                    .child(status_chip),
                                            )
                                            .child({
                                                let mut meta = view()
                                                    .flex_row()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        muted(format!(
                                                            "{} · {} project{} · {}/{} agents",
                                                            h.endpoint_label,
                                                            h.project_count,
                                                            if h.project_count == 1 {
                                                                ""
                                                            } else {
                                                                "s"
                                                            },
                                                            h.active_agents,
                                                            h.max_agents
                                                        ))
                                                        .text_size(px(11.5)),
                                                    );
                                                if h.pending_mutations > 0 {
                                                    meta = meta.child(badge(format!(
                                                        "{} pending",
                                                        h.pending_mutations
                                                    )));
                                                }
                                                if h.sync_conflicts > 0 {
                                                    meta = meta.child(status(
                                                        format!(
                                                            "{} sync issue{}",
                                                            h.sync_conflicts,
                                                            if h.sync_conflicts == 1 {
                                                                ""
                                                            } else {
                                                                "s"
                                                            }
                                                        ),
                                                        Tone::Attention,
                                                    ));
                                                }
                                                view()
                                                    .flex_row()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_2()
                                                    .child(meta)
                                                    .child(actions)
                                            });

                                        if let HostConnectionState::KeyMismatch {
                                            expected_fingerprint,
                                            actual_fingerprint,
                                            ..
                                        } = &h.connection
                                        {
                                            let mut parts = Vec::new();
                                            if !expected_fingerprint.is_empty() {
                                                parts.push(format!(
                                                    "Expected: {expected_fingerprint}"
                                                ));
                                            }
                                            if !actual_fingerprint.is_empty() {
                                                parts.push(format!(
                                                    "Received: {actual_fingerprint}"
                                                ));
                                            }
                                            if !parts.is_empty() {
                                                row = row.child(
                                                    muted(parts.join(" · "))
                                                        .font_family(MONO_FONT)
                                                        .text_color(DANGER)
                                                        .text_size(px(11.))
                                                        .select_text(),
                                                );
                                            }
                                        }
                                        if let Some(err) = err_opt {
                                            let display_err = canban_types::sanitize_error_message(
                                                &err,
                                                canban_types::MAX_ERROR_MESSAGE_BYTES,
                                            );
                                            row = row.child(
                                                scroll().max_h(px(120.)).min_w(px(0.)).child(
                                                    muted(display_err)
                                                        .text_color(if h.needs_attention() {
                                                            DANGER
                                                        } else {
                                                            ATTENTION
                                                        })
                                                        .text_size(px(11.5))
                                                        .select_text()
                                                        .w_full()
                                                        .min_w(px(0.)),
                                                ),
                                            );
                                        }
                                        if idx + 1 < list.len() {
                                            row = row.border_b_1().border_color(BORDER);
                                        }
                                        col = col.child(row);
                                    }
                                    col
                                }))
                                .child(mobile_webui_section(ui, true)),
                        )
                        .child(
                            view()
                                .px_3p5()
                                .py_2()
                                .bg(INSET)
                                .border_t_1()
                                .border_color(BORDER)
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(compact_action(
                                    "Manage Hosts…",
                                    Variant::Quiet,
                                    move |_| open_host_settings(ui, "local".into(), "hosts"),
                                ))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(when(
                                            move || {
                                                rows_memo.with(|list| {
                                                    list.iter().any(|r| {
                                                        r.summary.pending_mutations > 0
                                                            || r.summary.sync_conflicts > 0
                                                    })
                                                })
                                            },
                                            move || {
                                                compact_action(
                                                    "Sync…",
                                                    Variant::Quiet,
                                                    move |_| open_sync_modal(ui),
                                                )
                                            },
                                        ))
                                        .child(compact_action(
                                            "Reconnect All",
                                            Variant::Quiet,
                                            move |_| reconnect_host(ui, None),
                                        ))
                                        .child(compact_action(
                                            "Diagnostics →",
                                            Variant::Quiet,
                                            move |_| {
                                                let target = ui.active_project_host();
                                                open_host_settings(ui, target, "diagnostics");
                                            },
                                        )),
                                ),
                        ),
                ),
        )
}

/// `+ New Project` host selector (`This Mac` vs connected remote `canband` hosts).
#[cfg(not(target_arch = "wasm32"))]
pub fn new_project_host_picker(
    ui: Ui,
    target_host: Signal<String>,
    directory: Signal<String>,
) -> impl IntoElement {
    dynamic(move || {
        let hosts = effective_hosts(ui);
        if hosts.len() <= 1 {
            return view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(muted(format!(
                    "Creating Project on {}.",
                    crate::platform::LOCAL_HOST_NAME
                )))
                .child(compact_action(
                    "+ Connect Remote Machine…",
                    Variant::Quiet,
                    move |_| open_connect_modal(ui),
                ))
                .into_element();
        }
        let selected_id = target_host.get();
        view()
            .gap_2()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(label("Canban Host"))
                    .child(compact_action(
                        "+ Connect Machine…",
                        Variant::Quiet,
                        move |_| open_connect_modal(ui),
                    )),
            )
            .child(segmented().children(hosts.into_iter().map(|h| {
                let hid = h.id.clone();
                let hid_sel = h.id.clone();
                let cur_sel = selected_id.clone();
                let is_online = h.is_connected();
                let is_updating = h.is_updating();
                let title = if is_online {
                    h.name.clone()
                } else if is_updating {
                    format!("{} (updating…)", h.name)
                } else {
                    format!("{} (offline)", h.name)
                };
                compact_segment(
                    title,
                    Some(if h.is_local {
                        Icon::Projects
                    } else {
                        Icon::Server
                    }),
                    move || cur_sel == hid_sel,
                    move |_| {
                        if !is_online {
                            ui.operation_error.set(
                                if is_updating {
                                    "Wait for the remote daemon update to finish before creating a new Project on this host."
                                } else {
                                    "Reconnect this remote host before creating a new Project on it."
                                }
                                .into(),
                            );
                            return;
                        }
                        if target_host.get_untracked() != hid {
                            target_host.set(hid.clone());
                            directory.set(String::new());
                        }
                    },
                )
                .into_element()
            })))
            .into_element()
    })
}
