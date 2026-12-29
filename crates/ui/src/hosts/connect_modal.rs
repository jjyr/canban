//! Remote `canband` connection & pairing wizard (`connect_modal`): Tailscale discovery,
//! SSH bootstrap terminal launch, and manual pairing URI registration.

use super::{close_overlays, effective_hosts, refresh_discovery};
use crate::presenter::*;
use canban_types::*;
#[cfg(not(target_arch = "wasm32"))]
use canban_ui_kit::tokens::*;
#[cfg(not(target_arch = "wasm32"))]
use canban_ui_kit::*;
#[cfg(not(target_arch = "wasm32"))]
use nsh_core::keymap::When;
use nsh_core::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use serde_json::json;

#[cfg(not(target_arch = "wasm32"))]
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

#[cfg(feature = "native-client")]
pub(super) fn spawn_ssh_bootstrap_terminal(
    ui: Ui,
    ssh_target: &str,
    prefer_tailscale: bool,
    port: u16,
) {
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

/// Calm read-only banner shown at the top of `Board` / `Card` when viewing an offline cached remote Project.
#[cfg(not(target_arch = "wasm32"))]
fn finish_host_registration(
    ui: Ui,
    saved: SavedHost,
    pairing_code: Option<String>,
    busy: Signal<bool>,
    feedback: Signal<String>,
    feedback_tone: Signal<Tone>,
) {
    let Some(backend) = ui.backend().filter(|b| b.has_host_registry()) else {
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
            max_agents: canban_types::default_max_agents(),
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
            s.client.host_summaries.insert(sum.id.clone(), sum);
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
#[cfg(all(not(target_arch = "wasm32"), not(feature = "native-client")))]
pub fn connect_modal(_ui: Ui) -> impl IntoElement {
    view()
}

/// Modal wizard for discovering, bootstrapping, and pairing a remote `canband` (`popup == "connect-host"`).
#[cfg(all(not(target_arch = "wasm32"), feature = "native-client"))]
pub fn connect_modal(ui: Ui) -> impl IntoElement {
    let caps = crate::backend::capabilities();
    let initial_tab = if caps.local_tailscale_discovery {
        "tailscale"
    } else {
        "uri"
    };
    let active_tab = signal(initial_tab.to_owned());
    let feedback_ctx = ConnectFeedbackSignals::new();
    let ts_form = TailscaleConnectSignals::new();
    let ssh_form = SshConnectSignals::new();
    let uri_input = signal(String::new());
    let uri_display_name = signal(String::new());

    if ui
        .host_previews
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
                                                feedback_ctx.clear();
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
                                                feedback_ctx.clear();
                                                active_tab.set("ssh".into());
                                            },
                                        ));
                                    }
                                    tabs.child(compact_segment(
                                        "Address / URI",
                                        Some(Icon::Copy),
                                        move || active_tab.get() == "uri",
                                        move |_| {
                                            feedback_ctx.clear();
                                            active_tab.set("uri".into());
                                        },
                                    ))
                                })
                                .children(caps.local_tailscale_discovery.then(|| {
                                    compact_action(
                                        move || {
                                            if ui.host_previews.discovery_loading.get() {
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

                            if !feedback_ctx.feedback.get().is_empty() {
                                body = body.child(notice(
                                    move || feedback_ctx.feedback.get(),
                                    feedback_ctx.tone.get(),
                                ));
                            }

                            if tab == "tailscale" {
                                body = body.child(ts_form.render_tab(ui, feedback_ctx));
                            } else if tab == "ssh" {
                                body = body.child(ssh_form.render_tab(ui, feedback_ctx));
                            } else {
                                body = body.child(connect_uri_tab(
                                    ui,
                                    feedback_ctx,
                                    uri_input,
                                    uri_display_name,
                                ));
                            }

                            body
                        }))),
                ),
        )
}

/// Shared busy/feedback signal state across all Connect a Machine modal tabs.
#[cfg(feature = "native-client")]
#[derive(Clone, Copy)]
struct ConnectFeedbackSignals {
    busy: Signal<bool>,
    feedback: Signal<String>,
    tone: Signal<Tone>,
}

#[cfg(feature = "native-client")]
impl ConnectFeedbackSignals {
    fn new() -> Self {
        Self {
            busy: signal(false),
            feedback: signal(String::new()),
            tone: signal(Tone::Neutral),
        }
    }

    fn clear(self) {
        self.feedback.set(String::new());
    }
}

/// Stateful Tailscale machine-connection tab form signals.
#[cfg(feature = "native-client")]
#[derive(Clone, Copy)]
struct TailscaleConnectSignals {
    selected_ip: Signal<String>,
    selected_name: Signal<String>,
    ssh_user: Signal<String>,
    manual_uri: Signal<String>,
    needs_bootstrap: Signal<bool>,
}

#[cfg(feature = "native-client")]
impl TailscaleConnectSignals {
    fn new() -> Self {
        Self {
            selected_ip: signal(String::new()),
            selected_name: signal(String::new()),
            ssh_user: signal(std::env::var("USER").unwrap_or_else(|_| "root".into())),
            manual_uri: signal(String::new()),
            needs_bootstrap: signal(false),
        }
    }

    fn render_tab(self, ui: Ui, status: ConnectFeedbackSignals) -> View {
        let ConnectFeedbackSignals {
            busy,
            feedback,
            tone: feedback_tone,
        } = status;
        let Self {
            selected_ip: selected_ts_ip,
            selected_name: selected_ts_name,
            ssh_user: ts_ssh_user,
            manual_uri: ts_manual_uri,
            needs_bootstrap: ts_needs_bootstrap,
        } = self;
        let mut body = view().gap_3().min_w(px(0.));
        let cat = ui.host_previews.discovery.get();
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
}

/// Stateful SSH host-connection tab form signals.
#[cfg(feature = "native-client")]
#[derive(Clone, Copy)]
struct SshConnectSignals {
    target: Signal<String>,
    display_name: Signal<String>,
    prefer_tailscale: Signal<bool>,
    needs_bootstrap: Signal<bool>,
}

#[cfg(feature = "native-client")]
impl SshConnectSignals {
    fn new() -> Self {
        Self {
            target: signal(String::new()),
            display_name: signal(String::new()),
            prefer_tailscale: signal(true),
            needs_bootstrap: signal(false),
        }
    }

    fn render_tab(self, ui: Ui, status: ConnectFeedbackSignals) -> View {
        let ConnectFeedbackSignals {
            busy,
            feedback,
            tone: feedback_tone,
        } = status;
        let Self {
            target: ssh_target,
            display_name: ssh_display_name,
            prefer_tailscale: ssh_prefer_tailscale,
            needs_bootstrap: ssh_needs_bootstrap,
        } = self;
        let mut body = view().gap_3().min_w(px(0.));
        let cat = ui.host_previews.discovery.get();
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
}

#[cfg(feature = "native-client")]
fn connect_uri_tab(
    ui: Ui,
    status: ConnectFeedbackSignals,
    uri_input: Signal<String>,
    uri_display_name: Signal<String>,
) -> View {
    let ConnectFeedbackSignals {
        busy,
        feedback,
        tone: feedback_tone,
    } = status;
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
