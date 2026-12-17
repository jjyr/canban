//! Multi-host `canband` connection chrome, `Connect a Machine` discovery/pairing wizard,
//! `Settings -> Hosts` management surface, `+ New Project` host selector, and offline banner.
use crate::presenter::*;
use canban_types::*;
use canban_ui_kit::{tokens::*, *};
use nsh_core::{element::ImageSrc, keymap::When, prelude::*};
use serde_json::json;
use std::time::Duration;

fn sanitize_host_id(raw: &str) -> String {
    let mut slug: String = raw
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let clean = slug.trim_matches('-').to_owned();
    let base = if clean.is_empty() || clean == "local" {
        "host".to_owned()
    } else {
        clean
    };
    format!("{base}-{}", &canban_types::id()[..6])
}

/// Parses either a `canban://<addr>?pk=<key>#pair_...` pairing URI or a bare Tailscale endpoint
/// (`host.ts.net`, `100.x.y.z`, `fd7a:115c:a1e0::1`) for automatic Tailscale WhoIs sign-in.
#[cfg(feature = "native-client")]
fn parse_desktop_connect_input(raw: &str) -> Option<canban_client::PairingInvite> {
    canban_client::parse_pairing_invite(raw)
        .or_else(|| canban_client::parse_tailscale_host_input(raw))
}

pub(crate) fn sync_chip_spec(mark: SyncMark) -> (&'static str, Tone) {
    match mark {
        SyncMark::Pending => ("Not synced", Tone::Neutral),
        SyncMark::Conflict | SyncMark::Failed => ("Sync issue", Tone::Attention),
    }
}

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
pub fn effective_hosts(ui: Ui) -> Vec<HostSummary> {
    let direct = ui.hosts.get();
    if !direct.is_empty() {
        return direct;
    }
    let from_snapshot: Vec<HostSummary> = ui.snapshot.with(|s| {
        let mut list: Vec<HostSummary> = s.host_summaries.values().cloned().collect();
        list.sort_by(|a, b| {
            b.is_local
                .cmp(&a.is_local)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        list
    });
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
        max_agents: ui.max_agents.get(),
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

pub fn toggle_popover(ui: Ui) {
    crate::utilities::open(ui, "hosts");
}

pub fn open_connect_modal(ui: Ui) {
    refresh_discovery(ui);
    crate::utilities::open(ui, "connect-host");
}

pub fn open_sync_modal(ui: Ui) {
    crate::utilities::open(ui, "sync");
}

pub fn close_overlays(ui: Ui) {
    let cur = ui.utility_popup.get_untracked();
    if cur == "hosts" || cur == "connect-host" || cur == "sync" {
        crate::utilities::close(ui);
        ui.restore_active_surface_focus();
    }
}

pub fn refresh_discovery(ui: Ui) {
    #[cfg(feature = "native-client")]
    {
        if ui.discovery_loading.get_untracked() || !crate::backend::is_connected() {
            return;
        }
        let Some(provider) = crate::backend::discovery_provider() else {
            return;
        };
        ui.discovery_loading.set(true);
        ui.spawn(async move {
            let res = blocking(move || provider.discover_local()).await;
            let _ = ui.discovery_loading.try_set(false);
            if let Ok(cat) = res {
                let _ = ui.discovery.try_set(cat);
            }
        });
    }
    #[cfg(not(feature = "native-client"))]
    let _ = ui;
}

pub fn reconnect_host(ui: Ui, host_id: Option<String>) {
    if let Some(backend) = crate::backend::get().filter(|b| b.has_host_registry()) {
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
        if let Some(h) = s.host_summaries.get_mut(host_id) {
            h.connection = next.clone();
        }
    });
}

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

    if let Some(backend) = crate::backend::get().filter(|b| b.has_host_registry()) {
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
                    && let Some(h) = snap.host_summaries.get_mut(&hid)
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

pub fn open_host_settings(ui: Ui, host_id: String, section: &'static str) {
    close_overlays(ui);
    ui.settings_host.set(host_id);
    ui.settings_section.set(section.into());
    ui.navigate("settings");
}

#[cfg(feature = "native-client")]
fn spawn_ssh_bootstrap_terminal(ui: Ui, ssh_target: &str, prefer_tailscale: bool, port: u16) {
    let Some(ssh_provider) = crate::backend::ssh_provider() else {
        ui.operation_error
            .set("SSH bootstrap is not supported by the active client backend".into());
        return;
    };
    let repo = std::env::var("CANBAN_UPDATE_REPOSITORY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "jjyr/canban".into());
    let script =
        ssh_provider.build_ssh_bootstrap_command(ssh_target, &repo, prefer_tailscale, port);
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let title = ui
        .snapshot
        .with_untracked(|s| s.next_unique_terminal_title("Add machine"));
    close_overlays(ui);
    crate::terminals::launch_custom(
        ui,
        json!({
            "host_id": "local",
            "name": title,
            "setup_argv": [shell, "-lc", script],
        }),
    );
    ui.notify(format!(
        "Opened interactive setup terminal for {}",
        ssh_target.trim()
    ));
}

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

pub fn format_host_offline_status(summary: &HostSummary, now_ms: u64) -> String {
    format_host_offline_status_parts(&summary.connection, summary.next_retry_at, now_ms)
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

pub(crate) fn host_status_badge(summary: &HostSummary) -> View {
    let tone = status_tone(summary);
    let label = summary.connection.short_status();
    if summary.is_updating() {
        live_status(label, tone)
    } else {
        status(label, tone)
    }
}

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

/// Top-chrome status pill mounted next to `Activity & Notifications`.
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
        let p = ui.utility_popup.get();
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

/// Calm read-only banner shown at the top of `Board` / `Card` when viewing an offline cached remote Project.
#[derive(Clone, PartialEq)]
struct OfflineBannerModel {
    host_id: String,
    host_name: String,
    is_updating: bool,
    pending_mutations: usize,
    sync_conflicts: usize,
    connection: HostConnectionState,
    next_retry_at: Option<u64>,
    mismatch_sum: Option<HostSummary>,
}

pub fn offline_banner(ui: Ui) -> impl IntoElement {
    let banner_model = computed(move || {
        let _ = ui.project.get();
        let host_id = if ui.page.get() == "review" {
            crate::review::git_host(ui)
        } else {
            ui.active_project_host()
        };
        let list = effective_hosts(ui);
        let host_sum = list
            .into_iter()
            .find(|h| h.id == host_id)
            .or_else(|| ui.snapshot.with(|s| s.host_summary(&host_id).cloned()));
        let host_name = host_sum
            .as_ref()
            .map(|h| h.name.clone())
            .unwrap_or_else(|| {
                ui.snapshot
                    .with(|s| s.host_display_name(&host_id).to_owned())
            });
        let is_updating = host_sum.as_ref().is_some_and(HostSummary::is_updating);
        let pending_mutations = host_sum.as_ref().map(|h| h.pending_mutations).unwrap_or(0);
        let sync_conflicts = host_sum.as_ref().map(|h| h.sync_conflicts).unwrap_or(0);
        let connection = host_sum
            .as_ref()
            .map(|h| h.connection.clone())
            .unwrap_or_else(|| HostConnectionState::Offline {
                error: String::new(),
                cached_at: None,
            });
        let next_retry_at = host_sum.as_ref().and_then(|h| h.next_retry_at);
        let mismatch_sum =
            host_sum.filter(|h| matches!(h.connection, HostConnectionState::ApiMismatch { .. }));
        OfflineBannerModel {
            host_id,
            host_name,
            is_updating,
            pending_mutations,
            sync_conflicts,
            connection,
            next_retry_at,
            mismatch_sum,
        }
    });
    when(
        move || {
            if ui.page.get() == "review" {
                crate::review::git_host_offline(ui)
            } else {
                ui.is_active_project_offline()
            }
        },
        move || {
            dynamic(move || {
                let OfflineBannerModel {
                    host_id,
                    host_name,
                    is_updating,
                    pending_mutations,
                    sync_conflicts,
                    connection,
                    next_retry_at,
                    mismatch_sum,
                } = banner_model.get();
                let hid_rec = host_id.clone();
                let hid_diag = host_id;
                let mut trailing = view().flex_row().items_center().gap_1p5();
                if pending_mutations > 0 || sync_conflicts > 0 {
                    trailing =
                        trailing.child(compact_action("Sync…", Variant::Secondary, move |_| {
                            open_sync_modal(ui)
                        }));
                }
                if is_updating {
                    trailing = trailing.child(
                        compact_action("Updating…", Variant::Secondary, |_| {}).disabled(|| true),
                    );
                } else {
                    if let Some(h_upd) = mismatch_sum {
                        trailing = trailing.child(compact_action(
                            "Update Daemon",
                            Variant::Primary,
                            move |_| update_host_daemon(ui, h_upd.clone()),
                        ));
                    }
                    trailing = trailing.child(compact_action(
                        "Retry now",
                        Variant::Secondary,
                        move |_| {
                            reconnect_host(ui, Some(hid_rec.clone()));
                        },
                    ));
                }
                trailing =
                    trailing.child(compact_action("Diagnostics", Variant::Quiet, move |_| {
                        open_host_settings(ui, hid_diag.clone(), "diagnostics");
                    }));
                let banner_bg = if is_updating {
                    SELECTED
                } else {
                    ATTENTION_SURFACE
                };
                let banner_border = if is_updating { ACCENT } else { ATTENTION };
                let sync_counts = format_sync_counts(pending_mutations, sync_conflicts);
                let suffix = if sync_counts.is_empty() {
                    String::new()
                } else {
                    format!(" · {sync_counts}")
                };
                let live_detail = live_offline_status_text(ui, connection, next_retry_at);
                let banner_text = move || {
                    let detail = live_detail();
                    SharedString::from(format!("{host_name} · {detail}{suffix}"))
                };
                view()
                    .px_4()
                    .py_2()
                    .bg(banner_bg)
                    .border_b_1()
                    .border_color(banner_border)
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .min_w(px(0.))
                            .child(live_dot(banner_border))
                            .child(label(banner_text).text_size(px(12.5))),
                    )
                    .child(trailing)
            })
        },
    )
}

fn finish_host_registration(
    ui: Ui,
    saved: SavedHost,
    pairing_code: Option<String>,
    busy: Signal<bool>,
    feedback: Signal<String>,
    feedback_tone: Signal<Tone>,
) {
    let Some(backend) = crate::backend::get().filter(|b| b.has_host_registry()) else {
        let sum = HostSummary {
            id: saved.id.clone(),
            name: saved.name.clone(),
            is_local: false,
            transport_label: saved.transport.label().into(),
            endpoint_label: saved.transport.endpoint_display(),
            ssh_target: saved.ssh_target.clone(),
            server_id: Some(format!("srv-{}", saved.id)),
            server_pubkey_fingerprint: None,
            connection: HostConnectionState::Connected {
                rtt_ms: 14,
                api_version: crate::backend::desktop_api(),
                version: env!("CARGO_PKG_VERSION").into(),
                platform: "linux-x86_64".into(),
            },
            active_agents: 0,
            max_agents: 8,
            project_count: 0,
            reconnect_count: 0,
            last_synced_at: Some(canban_types::now()),
            pending_mutations: 0,
            sync_conflicts: 0,
            next_retry_at: None,
        };
        ui.hosts.update(|list| {
            if list.is_empty() {
                *list = effective_hosts(ui);
            }
            list.push(sum.clone());
        });
        ui.snapshot.update(|s| {
            s.host_summaries.insert(sum.id.clone(), sum);
        });
        close_overlays(ui);
        ui.notify(format!("Connected to {}", saved.name));
        return;
    };
    busy.set(true);
    feedback.set(format!("Connecting to {}…", saved.name));
    feedback_tone.set(Tone::Neutral);
    ui.spawn(async move {
        let host_name = saved.name.clone();
        let res = blocking(move || {
            let sum = backend.add_host_with_pairing_code(saved, pairing_code.as_deref())?;
            let snap = backend.merged_snapshot()?;
            let all = backend.host_summaries();
            Ok::<_, anyhow::Error>((sum, snap, all))
        })
        .await;
        let _ = busy.try_set(false);
        match res {
            Ok(Ok((_sum, snap, all))) => {
                let _ = ui.hosts.try_set(all);
                ui.accept_snapshot(snap);
                close_overlays(ui);
                ui.notify(format!("Connected to {host_name}"));
            }
            Ok(Err(e)) => {
                let _ = feedback_tone.try_set(Tone::Danger);
                let _ = feedback.try_set(format!("{e:#}"));
            }
            Err(e) => {
                let _ = feedback_tone.try_set(Tone::Danger);
                let _ = feedback.try_set(e.to_string());
            }
        }
    });
}

/// Modal wizard for discovering, bootstrapping, and pairing a remote `canband` (`popup == "connect-host"`).
#[cfg(not(feature = "native-client"))]
pub fn connect_modal(_ui: Ui) -> impl IntoElement {
    view()
}

/// Modal wizard for discovering, bootstrapping, and pairing a remote `canband` (`popup == "connect-host"`).
#[cfg(feature = "native-client")]
pub fn connect_modal(ui: Ui) -> impl IntoElement {
    let caps = crate::backend::capabilities();
    let initial_tab = if caps.local_tailscale_discovery {
        "tailscale"
    } else {
        "uri"
    };
    let active_tab = signal(initial_tab.to_owned());
    let busy = signal(false);
    let feedback = signal(String::new());
    let feedback_tone = signal(Tone::Neutral);

    let selected_ts_ip = signal(String::new());
    let selected_ts_name = signal(String::new());
    let ts_ssh_user = signal(std::env::var("USER").unwrap_or_else(|_| "root".into()));
    let ts_manual_uri = signal(String::new());
    let ts_needs_bootstrap = signal(false);

    let ssh_target = signal(String::new());
    let ssh_display_name = signal(String::new());
    let ssh_prefer_tailscale = signal(true);
    let ssh_needs_bootstrap = signal(false);

    let uri_input = signal(String::new());
    let uri_display_name = signal(String::new());

    if ui
        .discovery
        .with_untracked(|d| d.tailscale_peers.is_empty() && d.ssh_hosts.is_empty())
    {
        refresh_discovery(ui);
    }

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
                .items_center()
                .justify_center()
                .p_6()
                .bg(rgba(0x00000055))
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .label("Close Connect a Machine")
                        .on_press(move || close_overlays(ui)),
                )
                .child(
                    panel()
                        .w(px(620.))
                        .max_w(Percentage(0.95))
                        .max_h(Percentage(0.88))
                        .p_0()
                        .gap_0()
                        .overflow_hidden()
                        .border_1()
                        .border_color(BORDER)
                        .bg(SURFACE)
                        .child(
                            view()
                                .px_4()
                                .py_3()
                                .border_b_1()
                                .border_color(BORDER)
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    label("Connect a Machine")
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_size(px(15.)),
                                )
                                .child(chrome_button(Icon::Close, "Close", move |_| {
                                    close_overlays(ui)
                                })),
                        )
                        .child(
                            view()
                                .px_4()
                                .py_2p5()
                                .bg(INSET)
                                .border_b_1()
                                .border_color(BORDER)
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child({
                                    let mut tabs = segmented();
                                    if caps.local_tailscale_discovery {
                                        tabs = tabs.child(compact_segment(
                                            "Tailscale",
                                            Some(Icon::Server),
                                            move || active_tab.get() == "tailscale",
                                            move |_| {
                                                feedback.set(String::new());
                                                active_tab.set("tailscale".into());
                                            },
                                        ));
                                    }
                                    if caps.ssh {
                                        tabs = tabs.child(compact_segment(
                                            "SSH Host",
                                            Some(Icon::Terminal),
                                            move || active_tab.get() == "ssh",
                                            move |_| {
                                                feedback.set(String::new());
                                                active_tab.set("ssh".into());
                                            },
                                        ));
                                    }
                                    tabs.child(compact_segment(
                                        "Address / URI",
                                        Some(Icon::Copy),
                                        move || active_tab.get() == "uri",
                                        move |_| {
                                            feedback.set(String::new());
                                            active_tab.set("uri".into());
                                        },
                                    ))
                                })
                                .children(caps.local_tailscale_discovery.then(|| {
                                    compact_action(
                                        move || {
                                            if ui.discovery_loading.get() {
                                                "Scanning…".to_owned()
                                            } else {
                                                "Refresh".to_owned()
                                            }
                                        },
                                        Variant::Quiet,
                                        move |_| refresh_discovery(ui),
                                    )
                                })),
                        )
                        .child(scroll().p_4().max_h(px(460.)).child(dynamic(move || {
                            let tab = active_tab.get();
                            let mut body = view().gap_3().min_w(px(0.));

                            if !feedback.get().is_empty() {
                                body =
                                    body.child(notice(move || feedback.get(), feedback_tone.get()));
                            }

                            if tab == "tailscale" {
                                body = body.child(connect_tailscale_tab(
                                    ui,
                                    busy,
                                    feedback,
                                    feedback_tone,
                                    selected_ts_ip,
                                    selected_ts_name,
                                    ts_ssh_user,
                                    ts_manual_uri,
                                    ts_needs_bootstrap,
                                ));
                            } else if tab == "ssh" {
                                body = body.child(connect_ssh_tab(
                                    ui,
                                    busy,
                                    feedback,
                                    feedback_tone,
                                    ssh_target,
                                    ssh_display_name,
                                    ssh_prefer_tailscale,
                                    ssh_needs_bootstrap,
                                ));
                            } else {
                                body = body.child(connect_uri_tab(
                                    ui,
                                    busy,
                                    feedback,
                                    feedback_tone,
                                    uri_input,
                                    uri_display_name,
                                ));
                            }

                            body
                        }))),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
#[cfg(feature = "native-client")]
fn connect_tailscale_tab(
    ui: Ui,
    busy: Signal<bool>,
    feedback: Signal<String>,
    feedback_tone: Signal<Tone>,
    selected_ts_ip: Signal<String>,
    selected_ts_name: Signal<String>,
    ts_ssh_user: Signal<String>,
    ts_manual_uri: Signal<String>,
    ts_needs_bootstrap: Signal<bool>,
) -> View {
    let mut body = view().gap_3().min_w(px(0.));
    let cat = ui.discovery.get();
    if !cat.tailscale_available && cat.tailscale_peers.is_empty() {
        body = body.child(notice(
            cat.tailscale_error.unwrap_or_else(|| {
                format!(
                    "Tailscale CLI is not running on {}. Start Tailscale, or enter a Tailscale address (host.ts.net / 100.x.y.z) or Pairing URI in the Address / URI tab.",
                    crate::platform::LOCAL_HOST_NAME
                )
            }),
            Tone::Attention,
        ));
    } else if cat.tailscale_peers.is_empty() {
        body = body.child(muted("No other Tailscale peers found in your tailnet."));
    } else {
        let mut peer_list = view()
            .p_0()
            .gap_0()
            .border_t_1()
            .border_b_1()
            .border_color(BORDER);
        for (idx, peer) in cat.tailscale_peers.iter().enumerate() {
            let ip = peer.preferred_ip().unwrap_or("").to_owned();
            let host_label = peer.hostname.clone();
            let os_badge = peer.os.clone();
            let online = peer.online;
            let ip_for_btn = ip.clone();
            let name_for_btn = host_label.clone();

            let mut row = view()
                .px_3p5()
                .py_2p5()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    view()
                        .gap_0p5()
                        .min_w(px(0.))
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(live_dot(if online {
                                    SUCCESS
                                } else {
                                    MUTED
                                }))
                                .child(label(host_label).font_weight(FontWeight::SEMIBOLD))
                                .child(badge(os_badge)),
                        )
                        .child(
                            muted(format!(
                                "{} · {}",
                                ip,
                                if peer.dns_name.is_empty() {
                                    if online { "online" } else { "offline" }
                                } else {
                                    peer.dns_name.as_str()
                                }
                            ))
                            .font_family(MONO_FONT)
                            .text_size(px(11.5)),
                        ),
                )
                .child(
                    compact_action(
                        "Connect",
                        if online {
                            Variant::Primary
                        } else {
                            Variant::Secondary
                        },
                        move |_| {
                            let peer_ip = ip_for_btn.clone();
                            let peer_name = name_for_btn.clone();
                            selected_ts_ip.set(peer_ip.clone());
                            selected_ts_name.set(peer_name.clone());
                            ts_needs_bootstrap.set(false);
                            if !crate::backend::is_connected() {
                                finish_host_registration(
                                    ui,
                                    SavedHost {
                                        id: sanitize_host_id(&peer_name),
                                        name: peer_name,
                                        transport: HostTransport::Tcp {
                                            addr: format!("{peer_ip}:{DEFAULT_DAEMON_PORT}"),
                                            server_pubkey: None,
                                            tailscale_auth: true,
                                        },
                                        ssh_target: None,
                                        server_id: None,
                                        enabled: true,
                                        added_at: canban_types::now(),
                                    },
                                    None,
                                    busy,
                                    feedback,
                                    feedback_tone,
                                );
                                return;
                            }
                            let ssh_usr = ts_ssh_user.get_untracked();
                            let ssh_spec = if ssh_usr.trim().is_empty() {
                                peer_ip.clone()
                            } else {
                                format!("{}@{}", ssh_usr.trim(), peer_ip)
                            };
                            busy.set(true);
                            feedback_tone.set(Tone::Neutral);
                            feedback.set(format!(
                                "Connecting to {peer_name} ({peer_ip}:{DEFAULT_DAEMON_PORT}) via Tailscale…"
                            ));
                            ui.spawn(async move {
                                let ip_c = peer_ip.clone();
                                let ssh_c = ssh_spec.clone();
                                let ssh_provider = crate::backend::ssh_provider();
                                let res = blocking(move || {
                                    if let Some(provider) = ssh_provider {
                                        provider.connect_tailscale_peer_or_ssh(
                                            &ip_c,
                                            &ssh_c,
                                            DEFAULT_DAEMON_PORT,
                                        )
                                    } else {
                                        canban_client::TailscalePeerConnectResult {
                                            tcp_reachable: false,
                                            tailscale_auth_error: None,
                                            paired: Err(
                                                "Local host probing and SSH pairing are not supported by the active client backend".into(),
                                            ),
                                        }
                                    }
                                })
                                .await;
                                let _ = busy.try_set(false);
                                if let Ok(outcome) = res {
                                    match outcome.paired {
                                        Ok(paired) => {
                                            let server_pubkey = paired["server_pubkey"]
                                                .as_str()
                                                .map(str::trim)
                                                .filter(|s| !s.is_empty())
                                                .map(str::to_owned);
                                            let addr = paired["addr"]
                                                .as_str()
                                                .filter(|s| !s.is_empty())
                                                .map(str::to_owned)
                                                .unwrap_or_else(|| {
                                                    format!("{peer_ip}:{DEFAULT_DAEMON_PORT}")
                                                });
                                            let via_ts = paired.get("via").and_then(|v| v.as_str())
                                                == Some("tailscale_whois")
                                                || paired["tailscale_auth"] == true;
                                            finish_host_registration(
                                                ui,
                                                SavedHost {
                                                    id: sanitize_host_id(&peer_name),
                                                    name: peer_name,
                                                    transport: HostTransport::Tcp {
                                                        addr,
                                                        server_pubkey,
                                                        tailscale_auth: via_ts,
                                                    },
                                                    ssh_target: (!via_ts).then_some(ssh_spec),
                                                    server_id: paired["server_id"]
                                                        .as_str()
                                                        .map(str::to_owned),
                                                    enabled: true,
                                                    added_at: canban_types::now(),
                                                },
                                                None,
                                                busy,
                                                feedback,
                                                feedback_tone,
                                            );
                                        }
                                        Err(msg) => {
                                            if outcome.tcp_reachable {
                                                let _ = feedback_tone.try_set(Tone::Attention);
                                                let detail = if let Some(ts_msg) =
                                                    outcome.tailscale_auth_error
                                                {
                                                    format!(
                                                        "Tailscale direct auth failed ({ts_msg}); SSH auto-pair fallback also failed ({msg})."
                                                    )
                                                } else {
                                                    format!("automatic SSH key auth was skipped ({msg}).")
                                                };
                                                let _ = feedback.try_set(format!(
                                                    "Canban daemon is running on {peer_name}:{DEFAULT_DAEMON_PORT}, {detail} Paste `canban pair --tailscale` URI below or adjust SSH user."
                                                ));
                                            } else {
                                                let _ = ts_needs_bootstrap.try_set(true);
                                                let _ = feedback_tone.try_set(Tone::Attention);
                                                let _ = feedback.try_set(format!(
                                                    "Canban is not yet listening on {peer_name}:{DEFAULT_DAEMON_PORT}. Click 'Install & Pair in Terminal…' below for 1-click setup."
                                                ));
                                            }
                                        }
                                    }
                                }
                            });
                        },
                    )
                    .disabled(move || busy.get()),
                );
            if idx + 1 < cat.tailscale_peers.len() {
                row = row.border_b_1().border_color(BORDER);
            }
            peer_list = peer_list.child(row);
        }
        body = body.child(peer_list);
    }

    if !selected_ts_ip.get().is_empty() {
        let sel_ip = selected_ts_ip.get();
        let sel_name = selected_ts_name.get();
        body = body.child(
            view()
                .pt_3()
                .gap_2p5()
                .border_t_1()
                .border_color(BORDER)
                .child(
                    label(format!("Setup / Pair {sel_name} ({sel_ip})"))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_end()
                        .gap_2()
                        .child(
                            view()
                                .w(px(160.))
                                .gap_1()
                                .child(muted("SSH user").text_size(px(11.5)))
                                .child(field(ts_ssh_user, "ubuntu").label("SSH user")),
                        )
                        .child(compact_action(
                            "Install & Pair in Terminal…",
                            if ts_needs_bootstrap.get() {
                                Variant::Primary
                            } else {
                                Variant::Secondary
                            },
                            move |_| {
                                let usr = ts_ssh_user.get_untracked();
                                let ip = selected_ts_ip.get_untracked();
                                let spec = if usr.trim().is_empty() {
                                    ip
                                } else {
                                    format!("{}@{}", usr.trim(), ip)
                                };
                                spawn_ssh_bootstrap_terminal(ui, &spec, true, DEFAULT_DAEMON_PORT);
                            },
                        )),
                )
                .child(
                    view()
                        .gap_1()
                        .child(
                            muted("Or enter a Tailscale address (host.ts.net / 100.x.y.z) or paste a `canban pair --tailscale` URI:")
                                .text_size(px(11.5)),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    view().flex_1().child(
                                        field(ts_manual_uri, "host.ts.net, 100.x.y.z, or canban://100.x.y.z:7680#pair_...")
                                            .label("Address or Pairing URI"),
                                    ),
                                )
                                .child(compact_action(
                                    "Connect",
                                    Variant::Primary,
                                    move |_| {
                                        let raw = ts_manual_uri.get_untracked();
                                        let Some(invite) = parse_desktop_connect_input(&raw) else {
                                            feedback_tone.set(Tone::Danger);
                                            feedback.set(
                                                "Enter a Tailscale address (`host.ts.net` or `100.x.y.z`) or a `canban://host:port?pk=<key>#pair_...` URI."
                                                    .into(),
                                            );
                                            return;
                                        };
                                        let nm = selected_ts_name.get_untracked();
                                        let display = if !nm.trim().is_empty() {
                                            nm
                                        } else {
                                            invite
                                                .host_name
                                                .clone()
                                                .unwrap_or_else(|| invite.addr.clone())
                                        };
                                        finish_host_registration(
                                            ui,
                                            SavedHost {
                                                id: sanitize_host_id(&display),
                                                name: display,
                                                transport: HostTransport::Tcp {
                                                    addr: invite.addr,
                                                    server_pubkey: invite.server_pubkey,
                                                    tailscale_auth: invite.tailscale_auth,
                                                },
                                                ssh_target: None,
                                                server_id: None,
                                                enabled: true,
                                                added_at: canban_types::now(),
                                            },
                                            invite.pairing_code,
                                            busy,
                                            feedback,
                                            feedback_tone,
                                        );
                                    },
                                )),
                        ),
                ),
        );
    }

    body
}

#[allow(clippy::too_many_arguments)]
#[cfg(feature = "native-client")]
fn connect_ssh_tab(
    ui: Ui,
    busy: Signal<bool>,
    feedback: Signal<String>,
    feedback_tone: Signal<Tone>,
    ssh_target: Signal<String>,
    ssh_display_name: Signal<String>,
    ssh_prefer_tailscale: Signal<bool>,
    ssh_needs_bootstrap: Signal<bool>,
) -> View {
    let mut body = view().gap_3().min_w(px(0.));
    let cat = ui.discovery.get();
    if !cat.ssh_hosts.is_empty() {
        let mut chips = view().flex_row().flex_wrap().gap_1p5();
        for entry in &cat.ssh_hosts {
            let spec = entry.target_spec();
            let alias = entry.alias.clone();
            chips = chips.child(compact_action(
                alias.clone(),
                if ssh_target.get() == spec {
                    Variant::Primary
                } else {
                    Variant::Secondary
                },
                move |_| {
                    ssh_target.set(spec.clone());
                    if ssh_display_name.get_untracked().trim().is_empty() {
                        ssh_display_name.set(alias.clone());
                    }
                },
            ));
        }
        body = body.child(
            view()
                .gap_1p5()
                .child(muted("Discovered in ~/.ssh/config:"))
                .child(chips),
        );
    }
    body.child(
        view()
            .gap_1p5()
            .child(label("SSH Target"))
            .child(field(ssh_target, "user@host or ~/.ssh/config alias").label("SSH target")),
    )
    .child(
        view()
            .gap_1p5()
            .child(label("Display Name"))
            .child(field(ssh_display_name, "Home Linux").label("Display name")),
    )
    .child(checkbox(
        "Prefer direct Tailscale TCP data transport when reachable (recommended)".to_owned(),
        ssh_prefer_tailscale,
        move |checked| ssh_prefer_tailscale.set(*checked),
    ))
    .child(
        view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .pt_1()
            .child(compact_action(
                "Install & Pair in Terminal…",
                if ssh_needs_bootstrap.get() {
                    Variant::Primary
                } else {
                    Variant::Secondary
                },
                move |_| {
                    let target = ssh_target.get_untracked();
                    if target.trim().is_empty() {
                        feedback_tone.set(Tone::Danger);
                        feedback.set("Enter an SSH target first.".into());
                        return;
                    }
                    spawn_ssh_bootstrap_terminal(
                        ui,
                        &target,
                        ssh_prefer_tailscale.get_untracked(),
                        DEFAULT_DAEMON_PORT,
                    );
                },
            ))
            .child(
                action("Connect via SSH", Variant::Primary, move |_| {
                    let target = ssh_target.get_untracked().trim().to_owned();
                    if target.is_empty() {
                        feedback_tone.set(Tone::Danger);
                        feedback.set("Enter an SSH target such as `user@host`.".into());
                        return;
                    }
                    let disp = {
                        let raw = ssh_display_name.get_untracked();
                        if raw.trim().is_empty() {
                            target.split('@').next_back().unwrap_or(&target).to_owned()
                        } else {
                            raw.trim().to_owned()
                        }
                    };
                    let prefer_ts = ssh_prefer_tailscale.get_untracked();
                    if !crate::backend::is_connected() {
                        finish_host_registration(
                            ui,
                            SavedHost {
                                id: sanitize_host_id(&disp),
                                name: disp,
                                transport: HostTransport::Ssh {
                                    target: target.clone(),
                                    remote_home: None,
                                },
                                ssh_target: Some(target),
                                server_id: None,
                                enabled: true,
                                added_at: canban_types::now(),
                            },
                            None,
                            busy,
                            feedback,
                            feedback_tone,
                        );
                        return;
                    }
                    busy.set(true);
                    ssh_needs_bootstrap.set(false);
                    feedback_tone.set(Tone::Neutral);
                    feedback.set(format!("Connecting to {target} over SSH…"));
                    ui.spawn(async move {
                        let t_clone = target.clone();
                        let ssh_provider = crate::backend::ssh_provider();
                        let pair_res = blocking(move || {
                            if let Some(provider) = ssh_provider {
                                provider.pair_via_ssh(&t_clone, prefer_ts, DEFAULT_DAEMON_PORT)
                            } else {
                                Err(anyhow::anyhow!(
                                    "SSH pairing is not supported by the active client backend"
                                ))
                            }
                        })
                        .await;
                        let _ = busy.try_set(false);
                        match pair_res {
                            Ok(Ok(paired)) => {
                                let ts_addr = paired["addr"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty() && prefer_ts)
                                    .map(str::to_owned);
                                let server_pubkey = paired["server_pubkey"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned);
                                let transport = if let Some(addr) = ts_addr
                                    && server_pubkey.is_some()
                                {
                                    HostTransport::Tcp {
                                        addr,
                                        server_pubkey,
                                        tailscale_auth: false,
                                    }
                                } else {
                                    HostTransport::Ssh {
                                        target: target.clone(),
                                        remote_home: paired["home"].as_str().map(str::to_owned),
                                    }
                                };
                                finish_host_registration(
                                    ui,
                                    SavedHost {
                                        id: sanitize_host_id(&disp),
                                        name: disp,
                                        transport,
                                        ssh_target: Some(target),
                                        server_id: paired["server_id"].as_str().map(str::to_owned),
                                        enabled: true,
                                        added_at: canban_types::now(),
                                    },
                                    None,
                                    busy,
                                    feedback,
                                    feedback_tone,
                                );
                            }
                            Ok(Err(e)) => {
                                let msg = format!("{e:#}");
                                let _ = ssh_needs_bootstrap.try_set(true);
                                let _ = feedback_tone.try_set(Tone::Attention);
                                if msg.contains("canban_not_installed") {
                                    let _ = feedback.try_set(format!(
                                        "Canban is not yet installed on {target}. Click 'Install & Pair in Terminal…' to bootstrap `canban` and the systemd user service."
                                    ));
                                } else {
                                    let _ = feedback.try_set(format!(
                                        "{msg}. You can also run interactive setup via 'Install & Pair in Terminal…'."
                                    ));
                                }
                            }
                            Err(e) => {
                                let _ = feedback_tone.try_set(Tone::Danger);
                                let _ = feedback.try_set(e.to_string());
                            }
                        }
                    });
                })
                .disabled(move || busy.get()),
            ),
    )
}

#[cfg(feature = "native-client")]
fn connect_uri_tab(
    ui: Ui,
    busy: Signal<bool>,
    feedback: Signal<String>,
    feedback_tone: Signal<Tone>,
    uri_input: Signal<String>,
    uri_display_name: Signal<String>,
) -> View {
    view()
        .gap_3()
        .min_w(px(0.))
        .child(muted(
            "Enter a Tailscale address (host.ts.net or 100.x.y.z) for automatic same-account sign-in, or paste a pairing URI from `canban pair --tailscale`:",
        ))
        .child(
            view()
                .gap_1p5()
                .child(label("Address or Pairing URI"))
                .child(
                    field(
                        uri_input,
                        "host.ts.net, 100.x.y.z, or canban://100.64.0.10:7680#pair_...",
                    )
                    .label("Address or Pairing URI"),
                ),
        )
        .child(
            view()
                .gap_1p5()
                .child(label("Display Name (optional)"))
                .child(field(uri_display_name, "Home Linux").label("Display name")),
        )
        .child(
            view()
                .flex_row()
                .justify_end()
                .pt_1()
                .child(
                    action("Connect Machine", Variant::Primary, move |_| {
                        let raw = uri_input.get_untracked();
                        let Some(invite) = parse_desktop_connect_input(&raw) else {
                            feedback_tone.set(Tone::Danger);
                            feedback.set(
                                "Enter a Tailscale address (`host.ts.net` or `100.x.y.z`) or a pairing URI (`canban://<host>:<port>?pk=<key>#pair_...`)."
                                    .into(),
                            );
                            return;
                        };
                        let disp = {
                            let custom = uri_display_name.get_untracked();
                            if !custom.trim().is_empty() {
                                custom.trim().to_owned()
                            } else if let Some(name) = invite.host_name.clone() {
                                name
                            } else {
                                extract_daemon_host(&invite.addr).to_owned()
                            }
                        };
                        finish_host_registration(
                            ui,
                            SavedHost {
                                id: sanitize_host_id(&disp),
                                name: disp,
                                transport: HostTransport::Tcp {
                                    addr: invite.addr,
                                    server_pubkey: invite.server_pubkey,
                                    tailscale_auth: invite.tailscale_auth,
                                },
                                ssh_target: None,
                                server_id: None,
                                enabled: true,
                                added_at: canban_types::now(),
                            },
                            invite.pairing_code,
                            busy,
                            feedback,
                            feedback_tone,
                        );
                    })
                    .disabled(move || busy.get()),
                ),
        )
}

/// Sync queue & conflict resolution modal (`popup == "sync"`).
pub fn sync_modal(ui: Ui) -> impl IntoElement {
    let refresh = signal(0u64);
    let items = signal(if crate::backend::is_connected() {
        crate::backend::sync_items()
    } else {
        ui.sync_preview.get_untracked()
    });
    let busy_id = signal(None::<String>);
    let feedback = signal(None::<(String, Tone)>);
    let editing_id = signal(None::<String>);
    let edit_title = signal(String::new());
    let edit_body = signal(String::new());

    effect(move || {
        let _ = refresh.get();
        let _ = ui.hosts.get();
        let _ = ui.snapshot_epoch.get();
        if crate::backend::is_connected() {
            ui.spawn(async move {
                if let Ok(loaded) = blocking(crate::backend::sync_items).await {
                    let _ = items.try_set(loaded);
                }
            });
        } else {
            items.set(ui.sync_preview.get());
        }
    });

    let dispatch_sync_action = move |host_id: String,
                                     mutation_id: String,
                                     sync_action: SyncAction| {
        if busy_id.get_untracked().is_some() {
            return;
        }
        feedback.set(None);
        if !crate::backend::is_connected() {
            ui.sync_preview.update(|list| {
                list.retain(|entry| {
                    !(entry.host_id == host_id && entry.mutation_id == mutation_id)
                });
            });
            if editing_id.get_untracked().as_deref() == Some(mutation_id.as_str()) {
                editing_id.set(None);
            }
            return;
        }
        busy_id.set(Some(mutation_id.clone()));
        ui.spawn(async move {
            let res =
                blocking(move || crate::backend::sync_action(&host_id, &mutation_id, sync_action))
                    .await;
            let _ = busy_id.try_set(None);
            match res {
                Ok(Ok(())) => {
                    let _ = editing_id.try_set(None);
                    refresh.update(|v| *v += 1);
                    crate::presenter::refresh(ui);
                }
                Ok(Err(e)) => {
                    let msg = format!("Sync action failed: {e}");
                    let _ = feedback.try_set(Some((msg.clone(), Tone::Danger)));
                    ui.notify(msg);
                }
                Err(e) => {
                    let msg = format!("Sync action failed: {e}");
                    let _ = feedback.try_set(Some((msg.clone(), Tone::Danger)));
                    ui.notify(msg);
                }
            }
        });
    };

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
                .items_center()
                .justify_center()
                .p_6()
                .bg(rgba(0x00000055))
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .label("Close Sync")
                        .on_press(move || close_overlays(ui)),
                )
                .child(
                    panel()
                        .w(px(560.))
                        .max_w(Percentage(0.95))
                        .max_h(Percentage(0.88))
                        .p_0()
                        .gap_0()
                        .overflow_hidden()
                        .border_1()
                        .border_color(BORDER)
                        .bg(SURFACE)
                        .child(
                            view()
                                .px_4()
                                .py_3()
                                .border_b_1()
                                .border_color(BORDER)
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    label("Sync")
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_size(px(15.)),
                                )
                                .child(chrome_button(Icon::Close, "Close", move |_| {
                                    close_overlays(ui)
                                })),
                        )
                        .child(scroll().p_4().max_h(px(480.)).child(dynamic(move || {
                            let list = items.get();
                            let fb = feedback.get();
                            let mut body = view().gap_2p5().min_w(px(0.));
                            if let Some((msg, tone)) = fb {
                                body = body.child(notice(msg, tone));
                            }
                            if list.is_empty() {
                                return body.child(muted("Everything is synced"));
                            }
                            for (idx, item) in list.into_iter().enumerate() {
                                let state_chip = match item.state {
                                    SyncItemState::Queued => {
                                        status("Pending", Tone::Neutral).into_element()
                                    }
                                    SyncItemState::InFlight => {
                                        live_status("Syncing", Tone::Info).into_element()
                                    }
                                    SyncItemState::Conflict => {
                                        status("Conflict", Tone::Attention).into_element()
                                    }
                                    SyncItemState::Failed => {
                                        status("Failed", Tone::Danger).into_element()
                                    }
                                };
                                let title_text = if item.card_title.is_empty() {
                                    item.card_id.clone()
                                } else {
                                    item.card_title.clone()
                                };
                                let mut row = view().py_3().gap_2().min_w(px(0.));
                                if idx > 0 {
                                    row = row.border_t_1().border_color(BORDER);
                                }
                                row = row.child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            view()
                                                .flex_row()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .flex_wrap()
                                                .items_center()
                                                .gap_1p5()
                                                .child(
                                                    label(title_text)
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .truncate()
                                                        .min_w(px(0.)),
                                                )
                                                .child(badge(item.host_name.clone()))
                                                .child(badge(item.kind.clone())),
                                        )
                                        .child(view().flex_shrink_0().child(state_chip)),
                                );
                                if !item.message.is_empty() {
                                    row = row.child(
                                        muted(item.message.clone()).text_size(px(12.)).text_color(
                                            if item.state == SyncItemState::Failed {
                                                DANGER
                                            } else {
                                                MUTED
                                            },
                                        ),
                                    );
                                }
                                if item.state == SyncItemState::Conflict
                                    && !item.conflict_fields.is_empty()
                                {
                                    let mut diffs = view()
                                        .pt_2()
                                        .border_t_1()
                                        .border_color(BORDER)
                                        .gap_1p5()
                                        .min_w(px(0.));
                                    for field_name in &item.conflict_fields {
                                        let mine_val =
                                            item.mine.get(field_name).cloned().unwrap_or_default();
                                        let srv_val = item
                                            .server
                                            .get(field_name)
                                            .cloned()
                                            .unwrap_or_default();
                                        diffs = diffs
                                            .child(
                                                muted(format!("{field_name} · Mine: {mine_val}"))
                                                    .text_size(px(11.5))
                                                    .truncate(),
                                            )
                                            .child(
                                                muted(format!("{field_name} · Server: {srv_val}"))
                                                    .text_size(px(11.5))
                                                    .truncate(),
                                            );
                                    }
                                    row = row.child(diffs);
                                }

                                let mut actions =
                                    view().flex_row().flex_wrap().items_center().gap_1p5();
                                match item.state {
                                    SyncItemState::Queued => {
                                        let hid = item.host_id.clone();
                                        let mid = item.mutation_id.clone();
                                        let mid_dis = mid.clone();
                                        actions = actions.child(
                                            compact_action("Discard", Variant::Quiet, move |_| {
                                                dispatch_sync_action(
                                                    hid.clone(),
                                                    mid.clone(),
                                                    SyncAction::Discard,
                                                );
                                            })
                                            .disabled(move || {
                                                busy_id.get().as_deref() == Some(mid_dis.as_str())
                                            }),
                                        );
                                    }
                                    SyncItemState::InFlight => {}
                                    SyncItemState::Failed => {
                                        let hid_r = item.host_id.clone();
                                        let mid_r = item.mutation_id.clone();
                                        let mid_r_dis = mid_r.clone();
                                        let hid_d = item.host_id.clone();
                                        let mid_d = item.mutation_id.clone();
                                        let mid_d_dis = mid_d.clone();
                                        actions = actions
                                            .child(
                                                compact_action(
                                                    "Retry",
                                                    Variant::Primary,
                                                    move |_| {
                                                        dispatch_sync_action(
                                                            hid_r.clone(),
                                                            mid_r.clone(),
                                                            SyncAction::Retry,
                                                        );
                                                    },
                                                )
                                                .disabled(move || {
                                                    busy_id.get().as_deref()
                                                        == Some(mid_r_dis.as_str())
                                                }),
                                            )
                                            .child(
                                                compact_action(
                                                    "Discard",
                                                    Variant::Quiet,
                                                    move |_| {
                                                        dispatch_sync_action(
                                                            hid_d.clone(),
                                                            mid_d.clone(),
                                                            SyncAction::Discard,
                                                        );
                                                    },
                                                )
                                                .disabled(move || {
                                                    busy_id.get().as_deref()
                                                        == Some(mid_d_dis.as_str())
                                                }),
                                            );
                                    }
                                    SyncItemState::Conflict => {
                                        let hid_m = item.host_id.clone();
                                        let mid_m = item.mutation_id.clone();
                                        let mid_m_dis = mid_m.clone();
                                        let hid_s = item.host_id.clone();
                                        let mid_s = item.mutation_id.clone();
                                        let mid_s_dis = mid_s.clone();
                                        let mid_e = item.mutation_id.clone();
                                        let mine_title = item
                                            .mine
                                            .get("title")
                                            .or_else(|| item.server.get("title"))
                                            .cloned()
                                            .unwrap_or_default();
                                        let mine_body = item
                                            .mine
                                            .get("body")
                                            .or_else(|| item.server.get("body"))
                                            .cloned()
                                            .unwrap_or_default();
                                        actions = actions
                                            .child(
                                                compact_action(
                                                    "Use mine",
                                                    Variant::Primary,
                                                    move |_| {
                                                        dispatch_sync_action(
                                                            hid_m.clone(),
                                                            mid_m.clone(),
                                                            SyncAction::UseMine,
                                                        );
                                                    },
                                                )
                                                .disabled(move || {
                                                    busy_id.get().as_deref()
                                                        == Some(mid_m_dis.as_str())
                                                }),
                                            )
                                            .child(
                                                compact_action(
                                                    "Use server",
                                                    Variant::Secondary,
                                                    move |_| {
                                                        dispatch_sync_action(
                                                            hid_s.clone(),
                                                            mid_s.clone(),
                                                            SyncAction::Discard,
                                                        );
                                                    },
                                                )
                                                .disabled(move || {
                                                    busy_id.get().as_deref()
                                                        == Some(mid_s_dis.as_str())
                                                }),
                                            )
                                            .child(compact_action(
                                                "Edit merged",
                                                Variant::Secondary,
                                                move |_| {
                                                    if editing_id.get_untracked().as_deref()
                                                        == Some(mid_e.as_str())
                                                    {
                                                        editing_id.set(None);
                                                    } else {
                                                        edit_title.set(mine_title.clone());
                                                        edit_body.set(mine_body.clone());
                                                        editing_id.set(Some(mid_e.clone()));
                                                    }
                                                },
                                            ));
                                    }
                                }
                                row = row.child(actions);

                                if item.state == SyncItemState::Conflict {
                                    let mid_edit = item.mutation_id.clone();
                                    let hid_save = item.host_id.clone();
                                    let mid_save = item.mutation_id.clone();
                                    let mid_save_dis = mid_save.clone();
                                    let conflict_fields = item.conflict_fields.clone();
                                    row = row.child(when(
                                        move || {
                                            editing_id.get().as_deref() == Some(mid_edit.as_str())
                                        },
                                        move || {
                                            let mut form = view()
                                                .p_2p5()
                                                .rounded(px(RADIUS))
                                                .bg(SURFACE)
                                                .border_1()
                                                .border_color(BORDER)
                                                .gap_2()
                                                .min_w(px(0.));
                                            let has_title =
                                                conflict_fields.iter().any(|f| f == "title");
                                            let has_body =
                                                conflict_fields.iter().any(|f| f == "body");
                                            if has_title {
                                                form = form.child(muted("Title")).child(
                                                    field(edit_title, "Merged title")
                                                        .label("Merged title"),
                                                );
                                            }
                                            if has_body {
                                                form = form.child(muted("Body")).child(
                                                    field(edit_body, "Merged body")
                                                        .label("Merged body"),
                                                );
                                            }
                                            let save_fields = conflict_fields.clone();
                                            let hid_apply = hid_save.clone();
                                            let mid_apply = mid_save.clone();
                                            let mid_apply_dis = mid_save_dis.clone();
                                            form.child(
                                                view()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        compact_action(
                                                            "Save merged",
                                                            Variant::Primary,
                                                            move |_| {
                                                                let mut fields =
                                                                    std::collections::BTreeMap::new(
                                                                    );
                                                                for f in &save_fields {
                                                                    match f.as_str() {
                                                                        "title" => {
                                                                            fields.insert(
                                                                                "title".into(),
                                                                                edit_title
                                                                                    .get_untracked(
                                                                                    ),
                                                                            );
                                                                        }
                                                                        "body" => {
                                                                            fields.insert(
                                                                                "body".into(),
                                                                                edit_body
                                                                                    .get_untracked(
                                                                                    ),
                                                                            );
                                                                        }
                                                                        _ => {}
                                                                    }
                                                                }
                                                                dispatch_sync_action(
                                                                    hid_apply.clone(),
                                                                    mid_apply.clone(),
                                                                    SyncAction::UseEdited {
                                                                        fields,
                                                                    },
                                                                );
                                                            },
                                                        )
                                                        .disabled(move || {
                                                            busy_id.get().as_deref()
                                                                == Some(mid_apply_dis.as_str())
                                                        }),
                                                    )
                                                    .child(compact_action(
                                                        "Cancel",
                                                        Variant::Quiet,
                                                        move |_| editing_id.set(None),
                                                    )),
                                            )
                                        },
                                    ));
                                }
                                body = body.child(row);
                            }
                            body
                        }))),
                ),
        )
}

fn format_relative_age(ts_ms: u64) -> String {
    let delta_secs = canban_types::now().saturating_sub(ts_ms) / 1000;
    if delta_secs < 60 {
        "just now".into()
    } else if delta_secs < 3600 {
        format!("{}m ago", delta_secs / 60)
    } else if delta_secs < 86_400 {
        format!("{}h ago", delta_secs / 3600)
    } else {
        format!("{}d ago", delta_secs / 86_400)
    }
}

fn update_paired_devices(
    live: Signal<PairedDevicesPreview>,
    update: impl FnOnce(&mut PairedDevicesPreview),
) {
    if let Some(mut cur) = live.try_get() {
        update(&mut cur);
        let _ = live.try_set(cur);
    }
}

fn run_device_rpc(
    ui: Ui,
    busy: Signal<bool>,
    err: Signal<Option<String>>,
    method: &'static str,
    params: serde_json::Value,
    on_ok: impl FnOnce(serde_json::Value) + 'static,
) {
    err.set(None);
    busy.set(true);
    ui.spawn(async move {
        let res = blocking(move || crate::backend::call_local(method, params)).await;
        let _ = busy.try_set(false);
        match res {
            Ok(Ok(val)) => on_ok(val),
            Ok(Err(e)) => {
                let _ = err.try_set(Some(format!("{e:#}")));
            }
            Err(e) => {
                let _ = err.try_set(Some(e.to_string()));
            }
        }
    });
}

/// `Settings -> Hosts` section: manage connected `canband` machines (Rename, Enable/Disable, Reconnect, Remove)
/// and per-device incoming pairing tokens on this daemon.
pub fn settings_section_view(ui: Ui) -> impl IntoElement {
    let renaming_id = signal(Option::<String>::None);
    let rename_draft = signal(String::new());
    let remove_confirm_id = signal(Option::<String>::None);
    let saved_map = signal(Vec::<SavedHost>::new());
    let devices_live = signal(PairedDevicesPreview::default());
    let devices_loading = signal(false);
    let devices_busy = signal(false);
    let devices_err = signal(Option::<String>::None);
    let cli_guide_open = signal(false);

    let apply_device_list_payload = move |val: serde_json::Value| {
        let devices: Vec<PairedDevice> =
            serde_json::from_value(val["devices"].clone()).unwrap_or_default();
        let server_pubkey_fingerprint = val["server_pubkey_fingerprint"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let tcp_enabled = val["tcp_enabled"] == true;
        let listen_addrs: Vec<String> =
            serde_json::from_value(val["listen_addrs"].clone()).unwrap_or_default();
        let listening = val
            .get("listening")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(!listen_addrs.is_empty());
        let trust_tailscale_self = val["trust_tailscale_self"] == true;
        update_paired_devices(devices_live, |cur| {
            cur.devices = devices;
            cur.server_pubkey_fingerprint = server_pubkey_fingerprint;
            cur.tcp_enabled = tcp_enabled;
            cur.listening = listening;
            cur.listen_addrs = listen_addrs;
            cur.trust_tailscale_self = trust_tailscale_self;
        });
    };

    let reload_devices = move || {
        if !crate::backend::is_connected() || devices_loading.get_untracked() {
            return;
        }
        run_device_rpc(
            ui,
            devices_loading,
            devices_err,
            "device.list",
            json!({}),
            apply_device_list_payload,
        );
    };
    reload_devices();

    let reload_saved = move || {
        if let Some(backend) = crate::backend::get().filter(|b| b.has_host_registry()) {
            saved_map.set(backend.saved_hosts());
            let mut sums = backend.host_summaries();
            if let Some(local) = sums
                .iter_mut()
                .find(|h| h.is_local && h.last_synced_at.is_none())
                && let Some(existing) = ui.hosts.with_untracked(|cur| {
                    cur.iter()
                        .find(|h| h.is_local && h.last_synced_at.is_some())
                        .cloned()
                })
            {
                local.active_agents = existing.active_agents;
                local.project_count = existing.project_count;
                local.last_synced_at = existing.last_synced_at;
            }
            ui.apply_hosts(sums);
        }
    };
    reload_saved();

    settings_section("Hosts & Pairing", "")
    .trailing(
        view()
            .flex_row()
            .items_center()
            .gap_1p5()
            .child(compact_action(
                "+ Connect Machine…",
                Variant::Primary,
                move |_| open_connect_modal(ui),
            ))
            .child(compact_action(
                "Reconnect All",
                Variant::Quiet,
                move |_| reconnect_host(ui, None),
            )),
    )
    .child(dynamic(move || {
        let summaries = effective_hosts(ui);
        let saved = saved_map.get();
        let editing = renaming_id.get();
        let removing = remove_confirm_id.get();

        let mut list = view()
            .rounded(px(RADIUS))
            .bg(SURFACE)
            .border_1()
            .border_color(BORDER)
            .overflow_hidden()
            .min_w(px(0.))
            .gap_0();

        for (idx, h) in summaries.iter().enumerate() {
            let tone = status_tone(h);
            let is_enabled = h.is_local
                || saved
                    .iter()
                    .find(|s| s.id == h.id)
                    .map(|s| s.enabled)
                    .unwrap_or(true);
            let hid = h.id.clone();
            let hid_rec = h.id.clone();
            let hid_diag = h.id.clone();
            let hid_toggle = h.id.clone();
            let hid_remove = h.id.clone();
            let hid_edit = h.id.clone();
            let cur_name = h.name.clone();
            let is_editing = editing.as_deref() == Some(h.id.as_str());
            let is_removing = removing.as_deref() == Some(h.id.as_str());
            let key_mismatch_info = match &h.connection {
                HostConnectionState::KeyMismatch {
                    expected_fingerprint,
                    actual_fingerprint,
                    error,
                } => Some((
                    expected_fingerprint.clone(),
                    actual_fingerprint.clone(),
                    error.clone(),
                )),
                _ => None,
            };

            let mut controls = view().flex_row().flex_wrap().items_center().gap_1p5();
            if !h.is_local {
                if is_enabled {
                    if h.is_updating() {
                        controls = controls.child(
                            compact_action("Updating…", Variant::Secondary, |_| {})
                                .disabled(|| true),
                        );
                    } else if key_mismatch_info.is_some() {
                        controls = controls.child(compact_action(
                            "Re-pair…",
                            Variant::Danger,
                            move |_| open_connect_modal(ui),
                        ));
                    } else {
                        if matches!(h.connection, HostConnectionState::ApiMismatch { .. }) {
                            let h_upd = h.clone();
                            controls = controls.child(compact_action(
                                "Update Daemon",
                                Variant::Primary,
                                move |_| update_host_daemon(ui, h_upd.clone()),
                            ));
                        }
                        controls = controls.child(compact_action(
                            if h.is_offline() {
                                "Retry now"
                            } else {
                                "Reconnect"
                            },
                            if h.is_offline() {
                                Variant::Secondary
                            } else {
                                Variant::Quiet
                            },
                            move |_| reconnect_host(ui, Some(hid_rec.clone())),
                        ));
                    }
                }
                controls = controls
                    .child(
                        compact_action(
                            if is_enabled { "Disable" } else { "Enable" },
                            Variant::Quiet,
                            move |_| {
                                if let Some(backend) =
                                    crate::backend::get().filter(|b| b.has_host_registry())
                                {
                                    if let Err(e) =
                                        backend.set_host_enabled(&hid_toggle, !is_enabled)
                                    {
                                        ui.operation_error.set(format!("{e:#}"));
                                    } else {
                                        reload_saved();
                                        refresh(ui);
                                    }
                                }
                            },
                        )
                        .disabled({
                            let updating = h.is_updating();
                            move || updating
                        }),
                    )
                    .child(compact_action("Rename", Variant::Quiet, move |_| {
                        remove_confirm_id.set(None);
                        rename_draft.set(cur_name.clone());
                        renaming_id.set(Some(hid_edit.clone()));
                    }))
                    .child(compact_action("Remove", Variant::Danger, move |_| {
                        renaming_id.set(None);
                        remove_confirm_id.set(Some(hid_remove.clone()));
                    }));
            }
            controls = controls.child(compact_action(
                "Diagnostics",
                Variant::Secondary,
                move |_| open_host_settings(ui, hid_diag.clone(), "diagnostics"),
            ));

            let mut row = view()
                .px_3p5()
                .py_3()
                .gap_1p5()
                .min_w(px(0.))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .min_w(px(0.))
                                .child(live_dot(dot_color_for_tone(tone)))
                                .child(label(h.name.clone()).font_weight(FontWeight::SEMIBOLD))
                                .child(badge(h.transport_label.clone()))
                                .child(host_status_badge_live(ui, h)),
                        )
                        .child(controls),
                )
                .child(
                    muted(format!(
                        "Endpoint: {} · {} project{} · {}/{} active agents",
                        h.endpoint_label,
                        h.project_count,
                        if h.project_count == 1 { "" } else { "s" },
                        h.active_agents,
                        h.max_agents
                    ))
                    .font_family(MONO_FONT)
                    .text_size(px(11.5)),
                );

            if let Some((expected_fp, actual_fp, err_msg)) = key_mismatch_info {
                let mut detail_parts = Vec::new();
                if !expected_fp.is_empty() {
                    detail_parts.push(format!("Expected: {expected_fp}"));
                }
                if !actual_fp.is_empty() {
                    detail_parts.push(format!("Received: {actual_fp}"));
                }
                let summary = if detail_parts.is_empty() {
                    if err_msg.is_empty() {
                        "Host key fingerprint changed. Re-pair to verify.".to_owned()
                    } else {
                        err_msg
                    }
                } else {
                    format!("Host key fingerprint changed · {}", detail_parts.join(" · "))
                };
                row = row.child(notice(summary, Tone::Danger));
            }

            if is_removing {
                let confirm_id = hid.clone();
                let pending_count = h.pending_mutations;
                let prompt = if pending_count > 0 {
                    format!(
                        "Remove {}? {} queued offline operation{} will be discarded.",
                        h.name,
                        pending_count,
                        if pending_count == 1 { "" } else { "s" }
                    )
                } else {
                    format!("Remove {}?", h.name)
                };
                row = row.child(
                    view()
                        .pt_2()
                        .border_t_1()
                        .border_color(BORDER)
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            label(prompt)
                                .text_size(px(12.5))
                                .text_color(if pending_count > 0 { DANGER } else { TEXT }),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(compact_action("Cancel", Variant::Quiet, move |_| {
                                    remove_confirm_id.set(None);
                                }))
                                .child(compact_action(
                                    "Confirm Remove",
                                    Variant::Danger,
                                    move |_| {
                                        remove_confirm_id.set(None);
                                        if let Some(backend) =
                                            crate::backend::get().filter(|b| b.has_host_registry())
                                        {
                                            if let Err(e) = backend.remove_host(&confirm_id) {
                                                ui.operation_error.set(format!("{e:#}"));
                                            } else {
                                                if ui.settings_host.get_untracked() == confirm_id {
                                                    ui.settings_host.set("local".into());
                                                }
                                                reload_saved();
                                                refresh(ui);
                                                ui.notify("Removed remote host");
                                            }
                                        } else {
                                            ui.hosts.update(|rows| {
                                                rows.retain(|x| x.id != confirm_id)
                                            });
                                            ui.snapshot.update(|s| {
                                                s.host_summaries.remove(&confirm_id);
                                            });
                                        }
                                    },
                                )),
                        ),
                );
            }

            if is_editing {
                let save_id = hid.clone();
                row = row.child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .pt_1()
                        .child(
                            view()
                                .w(px(240.))
                                .child(field(rename_draft, "Host name").label("Host name")),
                        )
                        .child(compact_action("Save", Variant::Primary, move |_| {
                            let next = rename_draft.get_untracked();
                            if let Some(backend) =
                                crate::backend::get().filter(|b| b.has_host_registry())
                            {
                                match backend.rename_host(&save_id, &next) {
                                    Ok(()) => {
                                        renaming_id.set(None);
                                        reload_saved();
                                        refresh(ui);
                                    }
                                    Err(e) => ui.operation_error.set(format!("{e:#}")),
                                }
                            } else {
                                renaming_id.set(None);
                            }
                        }))
                        .child(compact_action("Cancel", Variant::Quiet, move |_| {
                            renaming_id.set(None);
                        })),
                );
            }

            if idx + 1 < summaries.len() {
                row = row.border_b_1().border_color(BORDER);
            }
            list = list.child(row);
        }

        view()
            .gap_2()
            .min_w(px(0.))
            .child(label("Connected Machines").font_weight(FontWeight::SEMIBOLD))
            .child(list)
    }))
    .child(dynamic(move || {
        let state = if crate::backend::is_connected() {
            devices_live.get()
        } else {
            ui.paired_devices_preview.get().unwrap_or_default()
        };
        let err_msg = devices_err.get();
        let header = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .min_w(px(0.))
            .child(
                view()
                    .flex_1()
                    .min_w(px(220.))
                    .gap_0p5()
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(label("Paired Devices").font_weight(FontWeight::SEMIBOLD))
                            .child(badge(format!("{}", state.devices.len())))
                            .children(
                                state
                                    .server_pubkey_fingerprint
                                    .clone()
                                    .map(|fp| badge(format!("Key {fp}"))),
                            ),
                    ),
            )
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(
                        compact_action("Generate Pairing URI", Variant::Secondary, move |_| {
                            if !crate::backend::is_connected() {
                                devices_err.set(None);
                                let demo_uri = "canban://100.84.0.1:7680?pk=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA#pair_demo9f8e7d6c5b4a3210fedcba987654".to_owned();
                                ui.paired_devices_preview.update(|slot| {
                                    let p = slot.get_or_insert_with(Default::default);
                                    p.generated_uri = Some(demo_uri);
                                    p.generated_expires_at = Some(canban_types::now() + 300_000);
                                });
                                return;
                            }
                            run_device_rpc(
                                ui,
                                devices_busy,
                                devices_err,
                                "device.invite.create",
                                json!({"ttl_secs": 300}),
                                move |val| {
                                    let uri = val["uri"].as_str().map(str::to_owned);
                                    let code = val["code"].as_str().unwrap_or_default().to_owned();
                                    let pk = val["server_pubkey"].as_str().unwrap_or_default();
                                    let exp = val["expires_at"].as_u64();
                                    let display_uri = uri.unwrap_or_else(|| {
                                        format!("canban://<host-ip>:{DEFAULT_DAEMON_PORT}?pk={pk}#{code}")
                                    });
                                    update_paired_devices(devices_live, |cur| {
                                        cur.generated_uri = Some(display_uri);
                                        cur.generated_expires_at = exp;
                                    });
                                },
                            );
                        })
                        .disabled(move || devices_busy.get() || !state.listening),
                    )
                    .child(
                        compact_action("Refresh", Variant::Quiet, move |_| reload_devices())
                            .disabled(move || devices_loading.get()),
                    ),
            );

        let mut card = view()
            .rounded(px(RADIUS))
            .bg(SURFACE)
            .border_1()
            .border_color(BORDER)
            .overflow_hidden()
            .min_w(px(0.))
            .gap_0();

        if state.listening {
            let primary_addr = state
                .listen_addrs
                .first()
                .cloned()
                .unwrap_or_default();
            let addr_copy = primary_addr.clone();
            let addrs_label = state.listen_addrs.join(", ");
            card = card.child(
                view()
                    .px_3p5()
                    .py_2p5()
                    .border_b_1()
                    .border_color(BORDER)
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        view()
                            .gap_0p5()
                            .min_w(px(0.))
                            .child(
                                view()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(live_dot(SUCCESS))
                                    .child(
                                        label("Remote Access Active")
                                            .font_weight(FontWeight::SEMIBOLD),
                                    )
                                    .children(
                                        state
                                            .trust_tailscale_self
                                            .then(|| badge("Tailscale Auto-Auth")),
                                    ),
                            )
                            .child(
                                muted(format!("Listening on {addrs_label}"))
                                    .font_family(MONO_FONT)
                                    .text_size(px(11.5)),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .children((!primary_addr.is_empty()).then(|| {
                                compact_action("Copy Address", Variant::Secondary, move |_| {
                                    copy_text(ui, addr_copy.clone());
                                    ui.notify("Copied remote address");
                                })
                            }))
                            .child(
                                compact_action("Disable", Variant::Quiet, move |_| {
                                    if !crate::backend::is_connected() {
                                        ui.paired_devices_preview.update(|slot| {
                                            if let Some(p) = slot.as_mut() {
                                                p.tcp_enabled = false;
                                                p.listening = false;
                                                p.listen_addrs.clear();
                                                p.trust_tailscale_self = false;
                                            }
                                        });
                                        return;
                                    }
                                    run_device_rpc(
                                        ui,
                                        devices_busy,
                                        devices_err,
                                        "device.remote_access.set",
                                        json!({
                                            "tailscale": false,
                                            "clear_listen": true,
                                        }),
                                        move |val| {
                                            apply_device_list_payload(val);
                                            ui.notify("Disabled remote access on this machine");
                                        },
                                    );
                                })
                                .disabled(move || devices_busy.get()),
                            ),
                    ),
            );
        } else {
            card = card.child(
                view()
                    .px_3p5()
                    .py_2p5()
                    .border_b_1()
                    .border_color(BORDER)
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(220.))
                            .gap_0p5()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(label("Remote Access").font_weight(FontWeight::SEMIBOLD))
                                    .child(status("Off", Tone::Attention)),
                            )
                            .child(
                                muted(format!(
                                    "{} is only listening on its local socket. Enable Tailscale access so your phone or other machines can connect.",
                                    crate::platform::LOCAL_HOST_NAME
                                ))
                                .text_size(px(11.5)),
                            ),
                    )
                    .child(
                        compact_action("Enable Tailscale Access", Variant::Primary, move |_| {
                            if !crate::backend::is_connected() {
                                ui.paired_devices_preview.update(|slot| {
                                    let p = slot.get_or_insert_with(Default::default);
                                    p.tcp_enabled = true;
                                    p.listening = true;
                                    p.listen_addrs = vec!["100.84.0.1:7680".into()];
                                    p.trust_tailscale_self = true;
                                });
                                return;
                            }
                            run_device_rpc(
                                ui,
                                devices_busy,
                                devices_err,
                                "device.remote_access.set",
                                json!({
                                    "tailscale": true,
                                    "trust_tailscale_self": true,
                                }),
                                move |val| {
                                    apply_device_list_payload(val);
                                    ui.notify("Enabled Tailscale remote access");
                                },
                            );
                        })
                        .disabled(move || devices_busy.get()),
                    ),
            );
        }

        if let Some(err) = err_msg {
            card = card.child(
                view()
                    .px_3p5()
                    .py_2()
                    .border_b_1()
                    .border_color(BORDER)
                    .child(text(err).text_size(px(BODY_SIZE)).text_color(DANGER)),
            );
        }

        if let Some(uri) = state.generated_uri.clone() {
            let uri_copy = uri.clone();
            let exp_label = match state.generated_expires_at {
                Some(exp) if exp > canban_types::now() => {
                    let secs = exp.saturating_sub(canban_types::now()) / 1000;
                    format!("Single-use · expires in {}m {}s", secs / 60, secs % 60)
                }
                _ => "Single-use · expires in 5m".to_owned(),
            };
            card = card.child(
                view()
                    .px_3p5()
                    .py_2p5()
                    .gap_1p5()
                    .bg(SELECTED)
                    .border_b_1()
                    .border_color(BORDER)
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(label("Single-use Pairing URI").font_weight(FontWeight::SEMIBOLD))
                                    .child(badge(exp_label)),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(compact_action("Copy URI", Variant::Primary, move |_| {
                                        copy_text(ui, uri_copy.clone());
                                        ui.notify("Copied pairing URI");
                                    }))
                                    .child(compact_action("Dismiss", Variant::Quiet, move |_| {
                                        if crate::backend::is_connected() {
                                            devices_live.update(|cur| {
                                                cur.generated_uri = None;
                                                cur.generated_expires_at = None;
                                            });
                                        } else {
                                            ui.paired_devices_preview.update(|slot| {
                                                if let Some(p) = slot.as_mut() {
                                                    p.generated_uri = None;
                                                    p.generated_expires_at = None;
                                                }
                                            });
                                        }
                                    })),
                            ),
                    )
                    .child(
                        muted(uri)
                            .font_family(MONO_FONT)
                            .text_size(px(11.5)),
                    ),
            );
        }

        if state.devices.is_empty() {
            card = card.child(
                view()
                    .px_3p5()
                    .py_3()
                    .child(muted("No paired devices").text_size(px(12.))),
            );
        } else {
            let count = state.devices.len();
            for (idx, dev) in state.devices.into_iter().enumerate() {
                let is_tailscale = dev.auth_kind == "tailscale";
                let rev_id = dev.id.clone();
                let rev_name = dev.name.clone();
                let dot_color = if dev.last_seen_at.is_some() {
                    SUCCESS
                } else {
                    MUTED
                };
                let seen_text = dev
                    .last_seen_at
                    .map(|ts| format!("Last seen {}", format_relative_age(ts)))
                    .unwrap_or_else(|| "Pending first connection".into());
                let meta_line = if is_tailscale {
                    format!("Tailscale · {seen_text}")
                } else {
                    format!("Paired {} · {seen_text}", format_relative_age(dev.created_at))
                };
                let trailing: AnyElement = if is_tailscale {
                    muted("Managed in Tailscale Admin")
                        .text_size(px(11.5))
                        .into_element()
                } else {
                    compact_action("Revoke", Variant::Danger, move |_| {
                        let did = rev_id.clone();
                        let dname = rev_name.clone();
                        if !crate::backend::is_connected() {
                            ui.paired_devices_preview.update(|slot| {
                                if let Some(p) = slot.as_mut() {
                                    p.devices.retain(|d| d.id != did);
                                }
                            });
                            return;
                        }
                        let did_rpc = did.clone();
                        run_device_rpc(
                            ui,
                            devices_busy,
                            devices_err,
                            "device.revoke",
                            json!({"device_id": did_rpc}),
                            move |_| {
                                update_paired_devices(devices_live, |cur| {
                                    cur.devices.retain(|d| d.id != did);
                                });
                                ui.notify(format!("Revoked device {dname}"));
                            },
                        );
                    })
                    .disabled(move || devices_busy.get())
                    .into_element()
                };
                let mut row = view()
                    .px_3p5()
                    .py_3()
                    .gap_1()
                    .min_w(px(0.))
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .min_w(px(0.))
                                    .child(live_dot(dot_color))
                                    .child(label(dev.name).font_weight(FontWeight::SEMIBOLD))
                                    .children(is_tailscale.then(|| badge("Tailscale")))
                                    .children(
                                        (!dev.pubkey_fingerprint.is_empty())
                                            .then(|| badge(dev.pubkey_fingerprint)),
                                    )
                                    .child(badge(dev.id)),
                            )
                            .child(trailing),
                    )
                    .child(
                        muted(meta_line)
                            .font_family(MONO_FONT)
                            .text_size(px(11.5)),
                    );
                if idx + 1 < count {
                    row = row.border_b_1().border_color(BORDER);
                }
                card = card.child(row);
            }
        }
        view().gap_2().min_w(px(0.)).child(header).child(card)
    }))
    .child(mobile_webui_section(ui, false))
    .child(dynamic(move || {
        let open = cli_guide_open.get();
        let cmd = "canban service install --tailscale && canban pair --tailscale";
        let body = if open {
            view()
                .gap_2()
                .pt_1()
                .min_w(px(0.))
                .child(
                    view()
                        .px_3()
                        .py_2()
                        .rounded(px(RADIUS))
                        .border_1()
                        .border_color(BORDER)
                        .bg(SURFACE)
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            label(cmd)
                                .font_family(MONO_FONT)
                                .text_size(px(12.))
                                .min_w(px(0.))
                                .flex_1(),
                        )
                        .child(compact_action("Copy", Variant::Secondary, move |_| {
                            copy_text(ui, cmd.to_owned());
                            ui.notify("Copied remote CLI setup command");
                        })),
                )
                .into_element()
        } else {
            view().into_element()
        };
        collapsible_section_group(
            "Remote CLI Quick Reference",
            None,
            open,
            move |_| cli_guide_open.update(|v| *v = !*v),
            body,
        )
        .into_element()
    }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WebPairCodeState {
    code: String,
    expires_at: u64,
    created_at_host_ms: u64,
}

fn format_web_pair_code(code: &str) -> String {
    let clean: String = code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if clean.len() == 8 {
        format!("{}-{}", &clean[..4], &clean[4..])
    } else {
        clean
    }
}

fn format_expiry_countdown(expires_at: u64, now_ms: u64) -> String {
    if expires_at <= now_ms {
        return "Expired".to_owned();
    }
    let secs = expires_at.saturating_sub(now_ms) / 1000;
    if secs >= 60 {
        format!("Expires in {}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("Expires in {secs}s")
    }
}

const CF_SETUP_GUIDE_URL: &str =
    "https://github.com/jjyr/canban/blob/main/docs/cloudflare-tunnel.md";
const CF_INSTALL_URL: &str =
    "https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/";
const CF_DASHBOARD_URL: &str = "https://one.dash.cloudflare.com/";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WebUrlSource {
    Cloudflare,
    Tailscale,
}

fn open_external_url(ui: Ui, url: &'static str) {
    if !crate::backend::is_connected() {
        ui.notify(format!("Fixture: opens {url}"));
        return;
    }
    let target = url.to_owned();
    ui.spawn(async move {
        #[cfg(feature = "local-host")]
        let opened = matches!(
            blocking(move || crate::platform::open_external(&target)).await,
            Ok(Ok(()))
        );
        #[cfg(not(feature = "local-host"))]
        let opened = nsh_core::prelude::open_url(target).await;
        if !opened {
            let _ = ui
                .operation_error
                .try_set("Could not open link in browser".into());
        }
    });
}

fn validate_cloudflare_public_url(raw: &str) -> Result<String, &'static str> {
    if raw.chars().any(char::is_control) {
        return Err("Public URL must not contain control characters");
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Public URL is required");
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err("Public URL must not contain whitespace");
    }
    if trimmed.len() < 8 || !trimmed[..8].eq_ignore_ascii_case("https://") {
        return Err("Public URL must start with https://");
    }
    let rest = &trimmed[8..];
    if rest.contains('?') || rest.contains('#') || rest.contains('@') || rest.contains('\\') {
        return Err("Public URL must be a bare https:// host");
    }
    let authority = match rest.find('/') {
        Some(idx) if &rest[idx..] == "/" => &rest[..idx],
        Some(_) => return Err("Public URL must not contain a path"),
        None => rest,
    };
    if authority.is_empty() {
        return Err("Public URL must include a hostname");
    }
    Ok(format!("https://{}", authority.to_ascii_lowercase()))
}

fn active_cf_url(status: &WebServerStatus) -> Option<&str> {
    status
        .cloudflare_tunnel
        .then(|| {
            status
                .cloudflare_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .flatten()
}

fn active_ts_url(status: &WebServerStatus) -> Option<&str> {
    status
        .tailscale_serve
        .then(|| {
            status
                .tailscale_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .flatten()
}

fn web_pair_base_url(status: &WebServerStatus, preferred: WebUrlSource) -> String {
    let chosen = match (active_cf_url(status), active_ts_url(status)) {
        (Some(cf_url), Some(ts_url)) => match preferred {
            WebUrlSource::Cloudflare => Some(cf_url),
            WebUrlSource::Tailscale => Some(ts_url),
        },
        (Some(cf_url), None) => Some(cf_url),
        (None, Some(ts_url)) => Some(ts_url),
        (None, None) => None,
    };
    if let Some(public_url) = chosen {
        return public_url.trim_end_matches('/').to_owned();
    }
    if let Some(url) = status.url.as_deref().filter(|s| !s.is_empty()) {
        return url.trim_end_matches('/').to_owned();
    }
    let bind = if status.bind_addr.is_empty() {
        "127.0.0.1"
    } else {
        status.bind_addr.as_str()
    };
    let port = if status.port == 0 { 7421 } else { status.port };
    format!("http://{bind}:{port}")
}

#[cfg(not(target_arch = "wasm32"))]
fn qr_svg_markup(data: &str) -> Option<String> {
    let code = qrcode::QrCode::new(data.as_bytes()).ok()?;
    let width = code.width();
    let quiet = 2usize;
    let total = width + quiet * 2;
    let mut path_d = String::with_capacity(width * width * 8);
    use std::fmt::Write as _;
    for y in 0..width {
        for x in 0..width {
            if code[(x, y)] == qrcode::Color::Dark {
                let _ = write!(path_d, "M{} {}h1v1h-1z", x + quiet, y + quiet);
            }
        }
    }
    Some(format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {total} {total}" shape-rendering="crispEdges"><rect width="{total}" height="{total}" fill="#ffffff"/><path d="{path_d}" fill="#000000"/></svg>"##
    ))
}

#[cfg(target_arch = "wasm32")]
fn qr_svg_markup(_data: &str) -> Option<String> {
    None
}

fn default_web_server_status() -> WebServerStatus {
    WebServerStatus {
        running: false,
        port: 7421,
        bind_addr: "127.0.0.1".to_owned(),
        url: None,
        tailscale_serve: false,
        tailscale_url: None,
        cloudflared_available: !crate::backend::is_connected(),
        error: None,
        ..Default::default()
    }
}

#[allow(clippy::too_many_arguments)]
fn run_host_web_rpc(
    ui: Ui,
    host_id: String,
    request_epoch: Signal<u64>,
    expected_epoch: u64,
    busy: Signal<bool>,
    err: Signal<Option<String>>,
    method: &'static str,
    mut params: serde_json::Value,
    on_ok: impl FnOnce(serde_json::Value) + 'static,
) {
    err.set(None);
    busy.set(true);
    if let Some(obj) = params.as_object_mut() {
        obj.insert("host_id".to_owned(), json!(host_id));
    }
    ui.spawn(async move {
        let res = blocking(move || crate::backend::call_routed(method, params, None)).await;
        if request_epoch.try_get() != Some(expected_epoch) {
            return;
        }
        let _ = busy.try_set(false);
        match res {
            Ok(Ok(val)) => on_ok(val),
            Ok(Err(e)) => {
                let _ = err.try_set(Some(format!("{e:#}")));
            }
            Err(e) => {
                let _ = err.try_set(Some(e.to_string()));
            }
        }
    });
}

fn mobile_webui_section(ui: Ui, in_popover: bool) -> impl IntoElement {
    let selected_host = signal("local".to_owned());
    let request_epoch = signal(0_u64);
    let status_loaded = signal(!crate::backend::is_connected());
    let web_status = signal(default_web_server_status());
    let web_sessions = signal(Vec::<WebSessionInfo>::new());
    let web_busy = signal(false);
    let web_err = signal(Option::<String>::None);
    let pair_open = signal(false);
    let pair_state = signal(Option::<WebPairCodeState>::None);
    let pair_busy = signal(false);
    let sessions_loaded = signal(false);
    let pair_baseline_ids = signal(Option::<std::collections::HashSet<String>>::None);
    let pair_poll_in_flight = signal(false);
    let pair_poll_counter = signal(0_u64);
    let just_paired_label = signal(Option::<String>::None);
    let now_tick = signal(canban_types::now());

    let cf_url_draft = signal(String::new());
    let cf_url_dirty = signal(false);
    let cf_token_draft = signal(String::new());
    let cf_expanded = signal(false);
    let cf_poll_in_flight = signal(false);
    let cf_poll_counter = signal(0_u64);
    let selected_url_source = signal(WebUrlSource::Cloudflare);

    let apply_status = move |val: serde_json::Value| {
        if let Ok(st) = serde_json::from_value::<WebServerStatus>(val) {
            let err = st.error.clone();
            let next_cf_url = st.cloudflare_url.clone().unwrap_or_default();
            let cf_on = st.cloudflare_tunnel;
            let _ = status_loaded.try_set(true);
            let _ = web_status.try_set(st);
            if !cf_url_dirty.try_get().unwrap_or(false) {
                let _ = cf_url_draft.try_set(next_cf_url);
            }
            if cf_on {
                let _ = cf_expanded.try_set(true);
            }
            if err.is_some() {
                let _ = web_err.try_set(err);
            }
        }
    };

    let tick = set_interval(Duration::from_secs(1), move || {
        if pair_open.try_get().unwrap_or(false) {
            let _ = now_tick.try_set(canban_types::now());
            if let Some(step) = pair_poll_counter.try_get().map(|n| n.wrapping_add(1)) {
                let _ = pair_poll_counter.try_set(step);
                if step.is_multiple_of(2)
                    && !pair_poll_in_flight.try_get().unwrap_or(true)
                    && crate::backend::is_connected()
                    && let Some(Some(active_pair)) = pair_state.try_get()
                    && let Some(host_id) = selected_host.try_get()
                    && let Some(epoch) = request_epoch.try_get()
                {
                    let _ = pair_poll_in_flight.try_set(true);
                    ui.spawn(async move {
                        let res = blocking(move || {
                            crate::backend::call_routed(
                                "web.session.list",
                                json!({ "host_id": host_id, "include_revoked": false }),
                                None,
                            )
                        })
                        .await;
                        if request_epoch.try_get() != Some(epoch) {
                            return;
                        }
                        let _ = pair_poll_in_flight.try_set(false);
                        if !pair_open.try_get().unwrap_or(false) {
                            return;
                        }
                        if let Ok(Ok(val)) = res
                            && let Ok(list) = serde_json::from_value::<Vec<WebSessionInfo>>(
                                val.get("sessions").cloned().unwrap_or(json!([])),
                            )
                        {
                            let _ = sessions_loaded.try_set(true);
                            let baseline = pair_baseline_ids.try_get().flatten();
                            let newly_paired = list.iter().find(|s| match &baseline {
                                Some(ids) => !ids.contains(&s.id),
                                None => s.created_at >= active_pair.created_at_host_ms,
                            });
                            let paired_device = newly_paired.map(|s| s.device_label.clone());
                            let _ = web_sessions.try_set(list);
                            if let Some(device_label) = paired_device {
                                let _ = pair_open.try_set(false);
                                let _ = pair_state.try_set(None);
                                let _ = pair_baseline_ids.try_set(None);
                                let _ = just_paired_label.try_set(Some(device_label.clone()));
                                ui.notify(format!("Paired {device_label}"));
                            }
                        }
                    });
                }
            }
        }

        let should_poll_cf = web_status.try_get().is_some_and(|st| {
            st.running
                && st.cloudflare_tunnel
                && matches!(
                    st.cloudflare_state,
                    CloudflareTunnelState::Starting | CloudflareTunnelState::Reconnecting
                )
        });
        if !should_poll_cf {
            let _ = cf_poll_counter.try_set(0);
            return;
        }
        if !crate::backend::is_connected() || cf_poll_in_flight.try_get().unwrap_or(true) {
            return;
        }
        let Some(step) = cf_poll_counter.try_get().map(|n| n.wrapping_add(1)) else {
            return;
        };
        let _ = cf_poll_counter.try_set(step);
        if !step.is_multiple_of(2) {
            return;
        }
        let Some(host_id) = selected_host.try_get() else {
            return;
        };
        let Some(epoch) = request_epoch.try_get() else {
            return;
        };
        let _ = cf_poll_in_flight.try_set(true);
        ui.spawn(async move {
            let res = blocking(move || {
                crate::backend::call_routed(
                    "web.server.status",
                    json!({ "host_id": host_id }),
                    None,
                )
            })
            .await;
            if request_epoch.try_get() != Some(epoch) {
                return;
            }
            let _ = cf_poll_in_flight.try_set(false);
            if let Ok(Ok(val)) = res {
                apply_status(val);
            }
        });
    });
    cleanup(move || drop(tick));

    let reload_for_host = move |host_id: String, epoch: u64| {
        if !crate::backend::is_connected() {
            return;
        }
        let host_for_status = host_id.clone();
        ui.spawn(async move {
            let res = blocking(move || {
                crate::backend::call_routed(
                    "web.server.status",
                    json!({ "host_id": host_for_status }),
                    None,
                )
            })
            .await;
            if request_epoch.try_get() != Some(epoch) {
                return;
            }
            match res {
                Ok(Ok(val)) => apply_status(val),
                Ok(Err(e)) => {
                    let _ = status_loaded.try_set(true);
                    let _ = web_err.try_set(Some(format!("{e:#}")));
                }
                Err(e) => {
                    let _ = status_loaded.try_set(true);
                    let _ = web_err.try_set(Some(e.to_string()));
                }
            }
        });
        ui.spawn(async move {
            let res = blocking(move || {
                crate::backend::call_routed(
                    "web.session.list",
                    json!({ "host_id": host_id, "include_revoked": false }),
                    None,
                )
            })
            .await;
            if request_epoch.try_get() != Some(epoch) {
                return;
            }
            if let Ok(Ok(val)) = res
                && let Ok(list) = serde_json::from_value::<Vec<WebSessionInfo>>(
                    val.get("sessions").cloned().unwrap_or(json!([])),
                )
            {
                let _ = sessions_loaded.try_set(true);
                let _ = web_sessions.try_set(list);
            }
        });
    };

    let select_host = move |next_host: String| {
        if selected_host.get_untracked() == next_host {
            return;
        }
        let next_epoch = request_epoch.get_untracked().wrapping_add(1);
        request_epoch.set(next_epoch);
        selected_host.set(next_host.clone());
        status_loaded.set(!crate::backend::is_connected());
        web_busy.set(false);
        pair_busy.set(false);
        pair_open.set(false);
        pair_state.set(None);
        sessions_loaded.set(false);
        pair_baseline_ids.set(None);
        pair_poll_in_flight.set(false);
        just_paired_label.set(None);
        cf_url_draft.set(String::new());
        cf_url_dirty.set(false);
        cf_token_draft.set(String::new());
        cf_expanded.set(false);
        cf_poll_in_flight.set(false);
        cf_poll_counter.set(0);
        selected_url_source.set(WebUrlSource::Cloudflare);
        web_err.set(None);
        web_status.set(default_web_server_status());
        web_sessions.set(Vec::new());
        let is_offline = next_host != "local"
            && ui.hosts.with_untracked(|hosts| {
                hosts
                    .iter()
                    .find(|h| h.id == next_host)
                    .is_some_and(HostSummary::is_offline)
            });
        if !is_offline {
            reload_for_host(next_host, next_epoch);
        }
    };

    reload_for_host("local".to_owned(), 0);

    let request_pair_code = move || {
        let host_id = selected_host.get_untracked();
        let epoch = request_epoch.get_untracked();
        just_paired_label.set(None);
        if !crate::backend::is_connected() {
            let now = canban_types::now();
            let exp = now.saturating_add(600_000);
            pair_state.set(Some(WebPairCodeState {
                code: "ABCD2345".to_owned(),
                expires_at: exp,
                created_at_host_ms: now,
            }));
            now_tick.set(now);
            return;
        }
        run_host_web_rpc(
            ui,
            host_id,
            request_epoch,
            epoch,
            pair_busy,
            web_err,
            "web.pair.create",
            json!({}),
            move |val| {
                let code = val["code"].as_str().unwrap_or_default().to_owned();
                let expires_at = val["expires_at"].as_u64().unwrap_or(0);
                let ttl_secs = val["ttl_secs"].as_u64().unwrap_or(600);
                let created_at_host_ms = expires_at.saturating_sub(ttl_secs.saturating_mul(1000));
                if !code.is_empty() {
                    let baseline = sessions_loaded.get_untracked().then(|| {
                        web_sessions.with_untracked(|list| {
                            list.iter()
                                .map(|s| s.id.clone())
                                .collect::<std::collections::HashSet<_>>()
                        })
                    });
                    let _ = pair_baseline_ids.try_set(baseline);
                    let _ = pair_state.try_set(Some(WebPairCodeState {
                        code,
                        expires_at,
                        created_at_host_ms,
                    }));
                    let _ = now_tick.try_set(canban_types::now());
                }
            },
        );
    };

    let start_or_update_server =
        move |tailscale_serve: bool, cloudflare_tunnel: bool, cloudflare_url: Option<String>| {
            let host_id = selected_host.get_untracked();
            let epoch = request_epoch.get_untracked();
            let cur = web_status.get_untracked();
            let port = if cur.port == 0 { 7421 } else { cur.port };
            let cf_url_clean = cloudflare_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if !crate::backend::is_connected() {
                web_err.set(None);
                let cf_configured = cur.cloudflare_token_configured && cf_url_clean.is_some();
                web_status.set(WebServerStatus {
                    running: true,
                    port,
                    bind_addr: "127.0.0.1".to_owned(),
                    url: Some(format!("http://127.0.0.1:{port}")),
                    tailscale_serve,
                    tailscale_url: tailscale_serve
                        .then(|| "https://this-mac.tailnet.ts.net".to_owned()),
                    cloudflare_tunnel,
                    cloudflare_state: if cloudflare_tunnel && cf_configured {
                        CloudflareTunnelState::Connected
                    } else {
                        CloudflareTunnelState::Stopped
                    },
                    cloudflare_url: cf_url_clean,
                    cloudflare_error: None,
                    cloudflared_available: cur.cloudflared_available,
                    cloudflare_token_configured: cur.cloudflare_token_configured,
                    error: None,
                });
                return;
            }
            let mut params = json!({
                "port": port,
                "tailscale_serve": tailscale_serve,
                "cloudflare_tunnel": cloudflare_tunnel,
            });
            if let Some(cf_url) = cf_url_clean {
                params["cloudflare_url"] = json!(cf_url);
            }
            run_host_web_rpc(
                ui,
                host_id,
                request_epoch,
                epoch,
                web_busy,
                web_err,
                "web.server.start",
                params,
                move |val| {
                    apply_status(val);
                },
            );
        };

    let stop_server = move || {
        let host_id = selected_host.get_untracked();
        let epoch = request_epoch.get_untracked();
        if !crate::backend::is_connected() {
            let cur = web_status.get_untracked();
            web_err.set(None);
            pair_open.set(false);
            web_status.set(WebServerStatus {
                running: false,
                port: cur.port,
                bind_addr: cur.bind_addr,
                url: None,
                tailscale_serve: cur.tailscale_serve,
                tailscale_url: None,
                cloudflare_tunnel: cur.cloudflare_tunnel,
                cloudflare_state: CloudflareTunnelState::Stopped,
                cloudflare_url: cur.cloudflare_url,
                cloudflare_error: None,
                cloudflared_available: cur.cloudflared_available,
                cloudflare_token_configured: cur.cloudflare_token_configured,
                error: None,
            });
            return;
        }
        run_host_web_rpc(
            ui,
            host_id,
            request_epoch,
            epoch,
            web_busy,
            web_err,
            "web.server.stop",
            json!({}),
            move |val| {
                let _ = pair_open.try_set(false);
                let _ = pair_state.try_set(None);
                let _ = pair_baseline_ids.try_set(None);
                let _ = just_paired_label.try_set(None);
                apply_status(val);
            },
        );
    };

    let save_cloudflare_config = move || {
        let cur = web_status.get_untracked();
        let url = match validate_cloudflare_public_url(&cf_url_draft.get_untracked()) {
            Ok(u) => u,
            Err(msg) => {
                web_err.set(Some(msg.to_owned()));
                return;
            }
        };
        let token = cf_token_draft.get_untracked().trim().to_owned();
        if token.is_empty() && !cur.cloudflare_token_configured {
            web_err.set(Some("Tunnel token is required".to_owned()));
            return;
        }
        let port = if cur.port == 0 { 7421 } else { cur.port };
        let tailscale_serve = cur.tailscale_serve;
        if !crate::backend::is_connected() {
            web_err.set(None);
            cf_token_draft.set(String::new());
            cf_url_dirty.set(false);
            cf_url_draft.set(url.clone());
            cf_expanded.set(true);
            web_status.set(WebServerStatus {
                running: true,
                port,
                bind_addr: "127.0.0.1".to_owned(),
                url: Some(format!("http://127.0.0.1:{port}")),
                tailscale_serve,
                tailscale_url: tailscale_serve
                    .then(|| "https://this-mac.tailnet.ts.net".to_owned()),
                cloudflare_tunnel: true,
                cloudflare_state: CloudflareTunnelState::Connected,
                cloudflare_url: Some(url),
                cloudflare_error: None,
                cloudflared_available: cur.cloudflared_available,
                cloudflare_token_configured: true,
                error: None,
            });
            ui.notify("Saved Cloudflare Tunnel");
            return;
        }
        let host_id = selected_host.get_untracked();
        let epoch = request_epoch.get_untracked();
        web_err.set(None);
        web_busy.set(true);
        ui.spawn(async move {
            let res = blocking(move || {
                let mut token_saved = false;
                if !token.is_empty() {
                    crate::backend::call_routed(
                        "web.cloudflare.token.set",
                        json!({ "host_id": host_id, "token": token }),
                        None,
                    )?;
                    token_saved = true;
                }
                let start_res = crate::backend::call_routed(
                    "web.server.start",
                    json!({
                        "host_id": host_id,
                        "port": port,
                        "tailscale_serve": tailscale_serve,
                        "cloudflare_tunnel": true,
                        "cloudflare_url": url,
                    }),
                    None,
                );
                Ok::<_, anyhow::Error>((token_saved, start_res))
            })
            .await;
            if request_epoch.try_get() != Some(epoch) {
                return;
            }
            let _ = web_busy.try_set(false);
            match res {
                Ok(Ok((token_saved, Ok(val)))) => {
                    if token_saved || cf_token_draft.try_get().is_some_and(|t| !t.is_empty()) {
                        let _ = cf_token_draft.try_set(String::new());
                    }
                    let _ = cf_url_dirty.try_set(false);
                    let _ = cf_expanded.try_set(true);
                    apply_status(val);
                    ui.notify("Saved Cloudflare Tunnel");
                }
                Ok(Ok((token_saved, Err(e)))) => {
                    if token_saved {
                        let _ = cf_token_draft.try_set(String::new());
                        if let Some(mut s) = web_status.try_get() {
                            s.cloudflare_token_configured = true;
                            let _ = web_status.try_set(s);
                        }
                    }
                    let _ = web_err.try_set(Some(format!("{e:#}")));
                }
                Ok(Err(e)) => {
                    let _ = web_err.try_set(Some(format!("{e:#}")));
                }
                Err(e) => {
                    let _ = web_err.try_set(Some(e.to_string()));
                }
            }
        });
    };

    let clear_cloudflare_token = move || {
        if !crate::backend::is_connected() {
            cf_token_draft.set(String::new());
            web_err.set(None);
            web_status.update(|s| {
                s.cloudflare_token_configured = false;
                s.cloudflare_state = CloudflareTunnelState::Stopped;
                s.cloudflare_error = None;
            });
            ui.notify("Cleared Cloudflare Tunnel token");
            return;
        }
        let host_id = selected_host.get_untracked();
        let epoch = request_epoch.get_untracked();
        web_err.set(None);
        web_busy.set(true);
        ui.spawn(async move {
            let res = blocking(move || {
                crate::backend::call_routed(
                    "web.cloudflare.token.clear",
                    json!({ "host_id": host_id }),
                    None,
                )?;
                crate::backend::call_routed(
                    "web.server.status",
                    json!({ "host_id": host_id }),
                    None,
                )
            })
            .await;
            if request_epoch.try_get() != Some(epoch) {
                return;
            }
            let _ = web_busy.try_set(false);
            match res {
                Ok(Ok(val)) => {
                    let _ = cf_token_draft.try_set(String::new());
                    apply_status(val);
                    ui.notify("Cleared Cloudflare Tunnel token");
                }
                Ok(Err(e)) => {
                    let _ = web_err.try_set(Some(format!("{e:#}")));
                }
                Err(e) => {
                    let _ = web_err.try_set(Some(e.to_string()));
                }
            }
        });
    };

    let is_host_offline = computed(move || {
        let active_host_id = selected_host.get();
        active_host_id != "local"
            && ui.hosts.with(|hosts| {
                hosts
                    .iter()
                    .find(|h| h.id == active_host_id)
                    .is_some_and(HostSummary::is_offline)
            })
    });

    let show_cf_config = computed(move || {
        if in_popover || is_host_offline.get() {
            return false;
        }
        let st = web_status.get();
        st.cloudflared_available && (st.cloudflare_tunnel || cf_expanded.get())
    });

    let mut container = view().gap_2().min_w(px(0.));
    if in_popover {
        container = container.px_3p5().py_3().border_t_1().border_color(BORDER);
    } else {
        container = container.pt_3().border_t_1().border_color(BORDER);
    }

    let top_controls = dynamic(move || {
        let hosts = ui.hosts.get();
        let host_offline = is_host_offline.get();
        let multi_host = hosts.len() >= 2;
        let st = web_status.get();
        let loaded = status_loaded.get();
        let is_pair_open = pair_open.get();
        let running = st.running && !host_offline;
        let ts_on = st.tailscale_serve;
        let cf_on = st.cloudflare_tunnel;
        let cf_url_cur = st.cloudflare_url.clone();
        let port = if st.port == 0 { 7421 } else { st.port };

        let host_switcher = multi_host.then(|| {
            let mut row = view().flex_row().flex_wrap().items_center().gap_1p5();
            for h in &hosts {
                let hid = h.id.clone();
                let hid_sel = h.id.clone();
                let label_text = if h.is_offline() {
                    format!("{} · Offline", h.name)
                } else {
                    h.name.clone()
                };
                row = row.child(compact_segment(
                    label_text,
                    None,
                    move || selected_host.get() == hid_sel,
                    move |_| select_host(hid.clone()),
                ));
            }
            row
        });

        let header = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .min_w(px(0.))
                    .child(
                        muted("MOBILE WEBUI")
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        view()
                            .w(px(6.))
                            .h(px(6.))
                            .rounded_full()
                            .bg(if host_offline {
                                ATTENTION
                            } else if running {
                                SUCCESS
                            } else {
                                MUTED
                            }),
                    )
                    .child(
                        muted(if host_offline {
                            "Offline".to_owned()
                        } else if running {
                            format!("Running · :{port}")
                        } else {
                            "Stopped".to_owned()
                        })
                        .font_family(MONO_FONT)
                        .text_size(px(11.5)),
                    ),
            )
            .child(if running {
                compact_action("Stop", Variant::Secondary, move |_| stop_server())
                    .disabled(move || web_busy.get() || host_offline)
            } else {
                let cf_url_start = cf_url_cur.clone();
                compact_action("Start", Variant::Primary, move |_| {
                    start_or_update_server(ts_on, cf_on, cf_url_start.clone())
                })
                .disabled(move || web_busy.get() || host_offline)
            });

        let ts_row = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(label("Tailscale Serve").text_size(px(12.)))
                    .child(
                        switch(
                            "Tailscale Serve",
                            move || web_status.get().tailscale_serve,
                            move |next| {
                                let cur = web_status.get_untracked();
                                if cur.running {
                                    start_or_update_server(
                                        next,
                                        cur.cloudflare_tunnel,
                                        cur.cloudflare_url,
                                    );
                                } else {
                                    web_status.update(|s| s.tailscale_serve = next);
                                }
                            },
                        )
                        .disabled(move || web_busy.get() || host_offline),
                    ),
            )
            .child(
                compact_action(
                    if is_pair_open {
                        "Hide QR"
                    } else {
                        "Pair Phone"
                    },
                    Variant::Secondary,
                    move |_| {
                        let next = !pair_open.get_untracked();
                        pair_open.set(next);
                        if next {
                            just_paired_label.set(None);
                            let expired = pair_state
                                .get_untracked()
                                .is_none_or(|p| p.expires_at <= canban_types::now());
                            if expired {
                                request_pair_code();
                            }
                        }
                    },
                )
                .disabled(move || !running || pair_busy.get() || host_offline),
            );

        let cf_missing = loaded && !st.cloudflared_available;
        let cf_configured = st.cloudflare_token_configured
            && st
                .cloudflare_url
                .as_deref()
                .is_some_and(|u| !u.trim().is_empty());
        let cf_switch_on = st.cloudflared_available
            && (st.cloudflare_tunnel || (!in_popover && cf_expanded.get()));

        let cf_status_el = if cf_missing {
            Some(
                muted("cloudflared not found")
                    .text_color(ATTENTION)
                    .text_size(px(11.5))
                    .into_element(),
            )
        } else if cf_switch_on {
            let (dot_color, text_color, status_text, is_live) = if !cf_configured {
                (MUTED, MUTED, "Not configured", false)
            } else {
                match st.cloudflare_state {
                    CloudflareTunnelState::Connected => (SUCCESS, SUCCESS, "Connected", false),
                    CloudflareTunnelState::Starting => (ATTENTION, ATTENTION, "Starting", true),
                    CloudflareTunnelState::Reconnecting => {
                        (ATTENTION, ATTENTION, "Reconnecting", true)
                    }
                    CloudflareTunnelState::Error => (DANGER, DANGER, "Error", false),
                    CloudflareTunnelState::Stopped => (MUTED, MUTED, "Stopped", false),
                }
            };
            let dot = if is_live {
                live_dot(dot_color).into_element()
            } else {
                view()
                    .w(px(6.))
                    .h(px(6.))
                    .rounded_full()
                    .bg(dot_color)
                    .into_element()
            };
            Some(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(dot)
                    .child(
                        muted(status_text)
                            .text_color(text_color)
                            .text_size(px(11.5)),
                    )
                    .into_element(),
            )
        } else {
            None
        };

        let cf_trailing = if cf_missing {
            Some(
                compact_action("Install ↗", Variant::Quiet, move |_| {
                    open_external_url(ui, CF_INSTALL_URL);
                })
                .into_element(),
            )
        } else if st.cloudflared_available && !in_popover {
            Some(
                compact_action("Setup Guide ↗", Variant::Quiet, move |_| {
                    open_external_url(ui, CF_SETUP_GUIDE_URL);
                })
                .into_element(),
            )
        } else {
            None
        };

        let cf_row = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(label("Cloudflare Tunnel").text_size(px(12.)))
                    .child(
                        switch(
                            "Cloudflare Tunnel",
                            move || {
                                let cur = web_status.get();
                                cur.cloudflared_available
                                    && (cur.cloudflare_tunnel || (!in_popover && cf_expanded.get()))
                            },
                            move |next| {
                                let cur = web_status.get_untracked();
                                let configured = cur.cloudflare_token_configured
                                    && cur
                                        .cloudflare_url
                                        .as_deref()
                                        .is_some_and(|u| !u.trim().is_empty());
                                if in_popover {
                                    if next && !configured {
                                        open_host_settings(
                                            ui,
                                            selected_host.get_untracked(),
                                            "hosts",
                                        );
                                    } else if cur.running {
                                        start_or_update_server(
                                            cur.tailscale_serve,
                                            next,
                                            cur.cloudflare_url,
                                        );
                                    } else {
                                        web_status.update(|s| {
                                            s.cloudflare_tunnel = next;
                                            if !next {
                                                s.cloudflare_state = CloudflareTunnelState::Stopped;
                                                s.cloudflare_error = None;
                                            }
                                        });
                                    }
                                    return;
                                }
                                if next {
                                    cf_expanded.set(true);
                                    if configured {
                                        if cur.running {
                                            start_or_update_server(
                                                cur.tailscale_serve,
                                                true,
                                                cur.cloudflare_url,
                                            );
                                        } else {
                                            web_status.update(|s| s.cloudflare_tunnel = true);
                                        }
                                    }
                                } else {
                                    cf_expanded.set(false);
                                    if cur.running && cur.cloudflare_tunnel {
                                        start_or_update_server(
                                            cur.tailscale_serve,
                                            false,
                                            cur.cloudflare_url,
                                        );
                                    } else {
                                        web_status.update(|s| {
                                            s.cloudflare_tunnel = false;
                                            s.cloudflare_state = CloudflareTunnelState::Stopped;
                                            s.cloudflare_error = None;
                                        });
                                    }
                                }
                            },
                        )
                        .disabled(move || {
                            web_busy.get()
                                || host_offline
                                || !status_loaded.get()
                                || !web_status.get().cloudflared_available
                        }),
                    )
                    .children(cf_status_el),
            )
            .children(cf_trailing);

        view()
            .gap_2()
            .min_w(px(0.))
            .child(header)
            .children(host_switcher)
            .child(ts_row)
            .child(cf_row)
    });

    let cf_config_block = when(
        move || show_cf_config.get(),
        move || {
            let public_url_row = view()
                .py_2()
                .border_b_1()
                .border_color(BORDER)
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .min_w(px(0.))
                .child(label("Public URL").w(px(96.)).text_size(px(12.)))
                .child(
                    bound_field(
                        move || cf_url_draft.get(),
                        move |v| {
                            cf_url_dirty.set(true);
                            cf_url_draft.set(v.to_owned());
                        },
                        "https://canban.example.com",
                    )
                    .font_family(MONO_FONT)
                    .text_size(px(12.))
                    .flex_1()
                    .min_w(px(180.)),
                );

            let token_row = view()
                .py_2()
                .border_b_1()
                .border_color(BORDER)
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .min_w(px(0.))
                .child(label("Tunnel Token").w(px(96.)).text_size(px(12.)))
                .child(
                    field(cf_token_draft, "Paste tunnel token (eyJ...)")
                        .masked(|| true)
                        .placeholder(move || {
                            if web_status.get().cloudflare_token_configured {
                                "Saved — enter new token to replace"
                            } else {
                                "Paste tunnel token (eyJ...)"
                            }
                        })
                        .font_family(MONO_FONT)
                        .text_size(px(12.))
                        .flex_1()
                        .min_w(px(180.)),
                )
                .child(
                    compact_action("Save", Variant::Primary, move |_| save_cloudflare_config())
                        .disabled(move || web_busy.get() || is_host_offline.get()),
                )
                .child(when(
                    move || web_status.get().cloudflare_token_configured,
                    move || {
                        compact_action("Clear", Variant::Quiet, move |_| clear_cloudflare_token())
                            .disabled(move || web_busy.get() || is_host_offline.get())
                    },
                ));

            let origin_row = view()
                .py_2()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .min_w(px(0.))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .flex_1()
                        .min_w(px(0.))
                        .child(label("Origin").w(px(96.)).text_size(px(12.)))
                        .child(
                            muted(move || {
                                let port = web_status.get().port;
                                let port = if port == 0 { 7421 } else { port };
                                format!("http://127.0.0.1:{port}")
                            })
                            .font_family(MONO_FONT)
                            .text_size(px(11.5))
                            .truncate()
                            .select_text()
                            .flex_1()
                            .min_w(px(0.)),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(compact_action("Copy", Variant::Quiet, move |_| {
                            let port = web_status.get_untracked().port;
                            let port = if port == 0 { 7421 } else { port };
                            copy_text(ui, format!("http://127.0.0.1:{port}"));
                            ui.notify("Copied origin URL");
                        }))
                        .child(compact_action(
                            "CF Dashboard ↗",
                            Variant::Quiet,
                            move |_| open_external_url(ui, CF_DASHBOARD_URL),
                        )),
                );

            view()
                .gap_0()
                .min_w(px(0.))
                .border_t_1()
                .border_color(BORDER)
                .child(public_url_row)
                .child(token_row)
                .child(origin_row)
        },
    );

    let bottom_section = dynamic(move || {
        let host_offline = is_host_offline.get();
        let st = web_status.get();
        let sessions = web_sessions.get();
        let err = web_err.get();
        let is_pair_open = pair_open.get();
        let pair = pair_state.get();
        let is_pair_busy = pair_busy.get();
        let url_source = selected_url_source.get();
        let paired_banner = (!is_pair_open)
            .then(|| just_paired_label.get())
            .flatten()
            .map(|dev_label| {
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .pt_2()
                    .border_t_1()
                    .border_color(BORDER)
                    .child(view().w(px(6.)).h(px(6.)).rounded_full().bg(SUCCESS))
                    .child(
                        label(format!("Paired · {dev_label}"))
                            .text_size(px(12.))
                            .text_color(SUCCESS)
                            .truncate(),
                    )
            });
        let running = st.running && !host_offline;
        let both_public_urls =
            running && active_cf_url(&st).is_some() && active_ts_url(&st).is_some();
        let display_url = if running {
            Some(web_pair_base_url(&st, url_source))
        } else {
            None
        };

        let url_row = display_url.map(|url_text| {
            let url_copy = url_text.clone();
            let source_pills = both_public_urls.then(|| {
                segmented()
                    .child(compact_segment(
                        "CF",
                        None,
                        move || selected_url_source.get() == WebUrlSource::Cloudflare,
                        move |_| selected_url_source.set(WebUrlSource::Cloudflare),
                    ))
                    .child(compact_segment(
                        "Tailscale",
                        None,
                        move || selected_url_source.get() == WebUrlSource::Tailscale,
                        move |_| selected_url_source.set(WebUrlSource::Tailscale),
                    ))
            });
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .min_w(px(0.))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .flex_1()
                        .min_w(px(0.))
                        .children(source_pills)
                        .child(
                            muted(url_text)
                                .font_family(MONO_FONT)
                                .text_size(px(11.5))
                                .truncate()
                                .select_text()
                                .flex_1()
                                .min_w(px(0.)),
                        ),
                )
                .child(compact_action("Copy", Variant::Quiet, move |_| {
                    copy_text(ui, url_copy.clone());
                    ui.notify("Copied WebUI URL");
                }))
        });

        let mut error_messages = Vec::new();
        if let Some(msg) = err.filter(|s| !s.trim().is_empty()) {
            error_messages.push(msg);
        }
        if let Some(cf_err) = st
            .cloudflare_error
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            && !error_messages.iter().any(|existing| existing == cf_err)
        {
            error_messages.push(cf_err.to_owned());
        }
        let err_row = (!error_messages.is_empty()).then(|| {
            let mut col = view().gap_1().min_w(px(0.));
            for msg in error_messages {
                let display_err = canban_types::sanitize_error_message(
                    &msg,
                    canban_types::MAX_ERROR_MESSAGE_BYTES,
                );
                col = col.child(
                    muted(display_err)
                        .text_color(DANGER)
                        .text_size(px(11.5))
                        .select_text(),
                );
            }
            col
        });

        let pair_row = if is_pair_open && running {
            let base = web_pair_base_url(&st, url_source);
            let body = if let Some(p) = pair {
                let pair_url = format!("{base}/?pair={}", p.code);
                let pair_url_copy = pair_url.clone();
                let formatted_code = format_web_pair_code(&p.code);
                let expires_at = p.expires_at;
                let qr_el = qr_svg_markup(&pair_url).map(|markup| {
                    svg(ImageSrc::svg_markup(&markup))
                        .w(px(136.))
                        .h(px(136.))
                        .rounded(px(4.))
                });
                view()
                    .pt_2p5()
                    .border_t_1()
                    .border_color(BORDER)
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    .children(qr_el)
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(160.))
                            .gap_1p5()
                            .child(
                                label(formatted_code)
                                    .font_family(MONO_FONT)
                                    .text_size(px(16.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .select_text(),
                            )
                            .child(
                                muted(move || format_expiry_countdown(expires_at, now_tick.get()))
                                    .font_family(MONO_FONT)
                                    .text_size(px(11.5)),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_1p5()
                                    .pt_0p5()
                                    .child(
                                        compact_action(
                                            "Regenerate",
                                            Variant::Secondary,
                                            move |_| request_pair_code(),
                                        )
                                        .disabled(move || pair_busy.get()),
                                    )
                                    .child(compact_action(
                                        "Copy Link",
                                        Variant::Quiet,
                                        move |_| {
                                            copy_text(ui, pair_url_copy.clone());
                                            ui.notify("Copied pairing link");
                                        },
                                    )),
                            ),
                    )
                    .into_element()
            } else if is_pair_busy {
                view()
                    .pt_2()
                    .border_t_1()
                    .border_color(BORDER)
                    .child(muted("Generating…").text_size(px(11.5)))
                    .into_element()
            } else {
                view()
                    .pt_2()
                    .border_t_1()
                    .border_color(BORDER)
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        muted("Pairing failed")
                            .text_color(DANGER)
                            .text_size(px(11.5)),
                    )
                    .child(compact_action("Retry", Variant::Secondary, move |_| {
                        request_pair_code()
                    }))
                    .into_element()
            };
            Some(body)
        } else {
            None
        };

        let mut devices_col = view()
            .pt_2p5()
            .border_t_1()
            .border_color(BORDER)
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
                            .gap_1p5()
                            .child(
                                muted("PAIRED WEB DEVICES")
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(badge(format!("{}", sessions.len()))),
                    )
                    .child(
                        compact_action("Refresh", Variant::Quiet, move |_| {
                            reload_for_host(
                                selected_host.get_untracked(),
                                request_epoch.get_untracked(),
                            );
                        })
                        .disabled(move || host_offline),
                    ),
            );

        if sessions.is_empty() {
            devices_col = devices_col.child(muted("No paired devices").text_size(px(11.5)));
        } else {
            let count = sessions.len();
            for (idx, sess) in sessions.into_iter().enumerate() {
                let sid = sess.id.clone();
                let sid_rpc = sess.id.clone();
                let dev_label = sess.device_label.clone();
                let dev_label_notify = sess.device_label.clone();
                let last_active = format_relative_age(sess.last_seen_at);
                let mut row = view()
                    .py_1p5()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .min_w(px(0.))
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .gap_0p5()
                            .child(label(dev_label).text_size(px(12.)).truncate())
                            .child(muted(last_active).font_family(MONO_FONT).text_size(px(11.))),
                    )
                    .child(
                        compact_action("Revoke", Variant::Quiet, move |_| {
                            if !crate::backend::is_connected() {
                                web_sessions.update(|list| list.retain(|s| s.id != sid));
                                ui.notify(format!("Revoked {dev_label_notify}"));
                                return;
                            }
                            let sid_remove = sid.clone();
                            let label_done = dev_label_notify.clone();
                            let target_host = selected_host.get_untracked();
                            let epoch = request_epoch.get_untracked();
                            run_host_web_rpc(
                                ui,
                                target_host,
                                request_epoch,
                                epoch,
                                web_busy,
                                web_err,
                                "web.session.revoke",
                                json!({ "id": sid_rpc }),
                                move |_| {
                                    web_sessions.update(|list| {
                                        list.retain(|s| s.id != sid_remove);
                                    });
                                    ui.notify(format!("Revoked {label_done}"));
                                },
                            );
                        })
                        .disabled(move || web_busy.get()),
                    );
                if idx + 1 < count {
                    row = row.border_b_1().border_color(BORDER);
                }
                devices_col = devices_col.child(row);
            }
        }

        view()
            .gap_2()
            .min_w(px(0.))
            .children(url_row)
            .children(err_row)
            .children(paired_banner)
            .children(pair_row)
            .child(devices_col)
    });

    container
        .child(top_controls)
        .child(cf_config_block)
        .child(bottom_section)
}
