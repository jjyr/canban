//! `Settings -> Hosts` section: manage connected `canband` machines, incoming paired
//! devices, and local daemon pairing tokens.

use super::mobile_webui::mobile_webui_section;
use super::{
    dot_color_for_tone, effective_hosts, host_status_badge_live, open_connect_modal,
    open_host_settings, reconnect_host, status_tone, update_host_daemon,
};
use crate::presenter::*;
use canban_types::*;
#[cfg(not(target_arch = "wasm32"))]
use canban_ui_kit::tokens::*;
#[cfg(not(target_arch = "wasm32"))]
use canban_ui_kit::*;
use nsh_core::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use serde_json::json;

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn format_relative_age(ts_ms: u64) -> String {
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

#[cfg(not(target_arch = "wasm32"))]
fn update_paired_devices(
    live: Signal<PairedDevicesPreview>,
    update: impl FnOnce(&mut PairedDevicesPreview),
) {
    if let Some(mut cur) = live.try_get() {
        update(&mut cur);
        let _ = live.try_set(cur);
    }
}

#[cfg(not(target_arch = "wasm32"))]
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
#[cfg(not(target_arch = "wasm32"))]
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
        if let Some(backend) = ui.backend().filter(|b| b.has_host_registry()) {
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
                                    ui.backend().filter(|b| b.has_host_registry())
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
                                            ui.backend().filter(|b| b.has_host_registry())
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
                                                s.client.host_summaries.remove(&confirm_id);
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
                                ui.backend().filter(|b| b.has_host_registry())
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
            ui.host_previews.paired_devices.get().unwrap_or_default()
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
                                ui.host_previews.paired_devices.update(|slot| {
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
                                        ui.host_previews.paired_devices.update(|slot| {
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
                                ui.host_previews.paired_devices.update(|slot| {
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
                                            ui.host_previews.paired_devices.update(|slot| {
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
                            ui.host_previews.paired_devices.update(|slot| {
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
