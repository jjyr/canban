//! Shared bottom utility bar and overlays, outside workspace navigation.
#[cfg(not(target_arch = "wasm32"))]
pub mod panel;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod report;
use crate::presenter::*;
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;
use serde_json::{Value, json};
pub fn is_open(ui: Ui) -> bool {
    !ui.utility_bar.popup.get_untracked().is_empty()
}

pub fn close(ui: Ui) {
    ui.utility_bar.popup.set(String::new());
    ui.terminals.focus.update(|n| *n += 1);
}
pub fn open(ui: Ui, name: &str) {
    ui.overlays.quick_open.set(false);
    #[cfg(not(target_arch = "wasm32"))]
    ui.agent_popover.close();
    ui.utility_bar.query.set(String::new());
    let opening_usage = ui.utility_bar.popup.get_untracked() != "usage" && name == "usage";
    ui.utility_bar
        .popup
        .set(if ui.utility_bar.popup.get_untracked() == name {
            String::new()
        } else {
            name.into()
        });
    if opening_usage {
        usage(ui, untracked(|| host(ui)), false);
    }
    ui.terminals.focus.update(|n| *n += 1);
}
pub fn host(ui: Ui) -> String {
    ui.active_project_host_tracked()
}
pub fn init(ui: Ui) {
    ensure_fonts_loaded(ui);
    refresh(ui);
    let target = computed(move || host(ui));
    effect(move || {
        let host_id = target.get();
        untracked(|| usage(ui, host_id, false));
    });
    let usage_minutes = stored(0_u32);
    set_interval(std::time::Duration::from_secs(60), move || {
        ui.utility_clock.set(canban_types::now() / 1000);
        #[cfg(not(target_arch = "wasm32"))]
        crate::activity::tick(ui);
        let next = usage_minutes.get() + 1;
        if next >= 10 {
            usage_minutes.replace(0);
            usage(ui, untracked(|| host(ui)), false);
        } else {
            usage_minutes.replace(next);
        }
    });
    effect(move || {
        let v = ui.utility_bar.data.get();
        let saved = v["preferences"]["theme"]
            .as_str()
            .unwrap_or(canban_themes::DEFAULT);
        #[cfg(not(target_arch = "wasm32"))]
        let preview_allowed = ui.utility_bar.popup.get() == "theme"
            || (ui.page.get() == "settings"
                && crate::settings::SectionId::resolve(&ui.settings_section.get())
                    == crate::settings::SectionId::Appearance);
        #[cfg(target_arch = "wasm32")]
        let preview_allowed = ui.utility_bar.popup.get() == "theme";
        if preview_allowed {
            let preview = ui.overlays.theme_preview.get();
            set_theme(preview.as_deref().unwrap_or(saved));
        } else {
            // Every dismissal/navigation path discards temporary preview state.
            ui.overlays.theme_preview.set(None);
            set_theme(saved);
        }
    });
}
pub fn should_apply_utilities_push(
    pending_methods: &std::collections::BTreeSet<&'static str>,
) -> bool {
    !pending_methods.contains("utilities.configure") && !pending_methods.contains("utilities.awake")
}

pub fn should_apply_usage_push(active_host: &str, event_host: &str) -> bool {
    !active_host.is_empty() && active_host == event_host
}

/// Guards usage updates (both RPC responses and `UsageChanged` pushes) against wrong-host
/// cross-talk, stale `updated_at` regressions, and in-flight `{busy: true, readings: []}`
/// snapshots clobbering already-received readings for the same host.
pub fn should_apply_usage_response(
    current: &Value,
    incoming: &Value,
    active_host: &str,
    response_host: &str,
) -> bool {
    if !should_apply_usage_push(active_host, response_host) {
        return false;
    }
    if current["host_id"].as_str() == Some(response_host) {
        let cur_has_readings = current["readings"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty());
        let inc_empty = incoming["readings"]
            .as_array()
            .is_none_or(|rows| rows.is_empty());
        let cur_ts = current["updated_at"].as_u64();
        let inc_ts = incoming["updated_at"].as_u64();
        if let (Some(c), Some(i)) = (cur_ts, inc_ts)
            && i < c
        {
            return false;
        }
        let is_newer_update = matches!((cur_ts, inc_ts), (Some(c), Some(i)) if i > c);
        if incoming["busy"] == true && inc_empty && cur_has_readings && !is_newer_update {
            return false;
        }
    }
    true
}

pub(crate) fn apply_push(ui: Ui, v: Value) {
    if ui
        .sync_state
        .pending_methods
        .try_get()
        .is_some_and(|s| !should_apply_utilities_push(&s))
    {
        return;
    }
    if ui.utility_bar.data.try_get().is_some_and(|cur| cur != v) {
        let _ = ui.utility_bar.data.try_set(v);
    }
}
pub(crate) fn apply_usage_push(ui: Ui, host_id: &str, mut v: Value) {
    if ui.snapshot_ready.try_get().is_none() {
        return;
    }
    let active_host = untracked(|| host(ui));
    v["host_id"] = json!(host_id);
    let Some(cur) = ui.usage.try_get() else {
        return;
    };
    if !should_apply_usage_response(&cur, &v, &active_host, host_id) {
        return;
    }
    if let Some(n) = ui.utility_bar.usage_epoch.try_get() {
        let _ = ui.utility_bar.usage_epoch.try_set(n.wrapping_add(1));
    }
    let _ = ui.usage_loading.try_set(false);
    if cur != v {
        let _ = ui.usage.try_set(v);
    }
}
pub(crate) fn refresh(ui: Ui) {
    if !crate::backend::is_connected() {
        return;
    }
    if ui.utility_bar.loading.get_untracked() {
        return;
    }
    ui.utility_bar.loading.set(true);
    let epoch = ui.utility_bar.epoch.get_untracked();
    ui.spawn(async move {
        let r = crate::backend::call_local_async("utilities.state", json!({})).await;
        let _ = ui.utility_bar.loading.try_set(false);
        if ui.utility_bar.epoch.try_get() != Some(epoch) {
            return;
        }
        if let Ok(v) = r {
            apply_push(ui, v);
        }
    });
}
pub const DEFAULT_TERMINAL_FONT_SIZE: u16 = 13;
pub const MIN_TERMINAL_FONT_SIZE: u16 = 9;
pub const MAX_TERMINAL_FONT_SIZE: u16 = 32;

fn apply_preferences_patch(state: &mut Value, patch: &Value) {
    if let Some(obj) = patch.as_object() {
        for (k, val) in obj {
            if val.is_null() {
                if let Some(prefs) = state["preferences"].as_object_mut() {
                    prefs.remove(k);
                }
            } else {
                state["preferences"][k] = val.clone();
            }
        }
    }
}

pub fn configure_preferences(ui: Ui, patch: Value) {
    if !crate::backend::is_connected() {
        ui.utility_bar
            .data
            .update(|v| apply_preferences_patch(v, &patch));
        return;
    }
    if ui.is_method_pending("utilities.configure") {
        return;
    }
    let prev = ui.utility_bar.data.get_untracked();
    ui.utility_bar.epoch.update(|n| *n += 1);
    ui.utility_bar
        .data
        .update(|v| apply_preferences_patch(v, &patch));
    dispatch_complete(ui, "utilities.configure", patch, move |r| {
        if let Ok(v) = r {
            ui.utility_bar.epoch.update(|n| *n += 1);
            ui.utility_bar.data.set(v);
        } else {
            ui.utility_bar.data.set(prev);
            ui.overlays.theme_preview.set(None);
        }
    });
}

pub fn configure(ui: Ui, theme: String) {
    configure_preferences(ui, json!({"theme":theme}));
}

pub fn terminal_font(ui: Ui) -> Value {
    ui.utility_bar.data.with(|v| {
        let family = v["preferences"]["terminal_font_family"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let size = v["preferences"]["terminal_font_size"]
            .as_u64()
            .map(|n| (n as u16).clamp(MIN_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE))
            .unwrap_or(DEFAULT_TERMINAL_FONT_SIZE);
        json!({"family":family,"size":size})
    })
}

/// Pre-warms the installed terminal font catalog on a background thread without blocking UI frames.
pub fn ensure_fonts_loaded(ui: Ui) {
    #[cfg(not(feature = "native-client"))]
    let _ = ui;
    #[cfg(feature = "native-client")]
    {
        if ui.fonts.installed.with_untracked(Option::is_some) {
            return;
        }
        if let Some(cached) = canban_terminal::try_installed_fonts() {
            ui.fonts.installed.set(Some(cached));
            return;
        }
        if ui.fonts.loading.get_untracked() {
            return;
        }
        ui.fonts.loading.set(true);
        ui.spawn(async move {
            let res = blocking(canban_terminal::installed_fonts).await;
            let _ = ui.fonts.loading.try_set(false);
            if let Ok(catalog) = res {
                let _ = ui.fonts.installed.try_set(Some(catalog));
            }
        });
    }
}

pub(crate) fn terminal_appearance_group(ui: Ui) -> impl IntoElement {
    ensure_fonts_loaded(ui);
    let adjust_size = move |delta: i32| {
        let current = ui.utility_bar.data.with_untracked(|v| {
            v["preferences"]["terminal_font_size"]
                .as_u64()
                .map(|n| n as i32)
                .unwrap_or(i32::from(DEFAULT_TERMINAL_FONT_SIZE))
        });
        let next = (current + delta).clamp(
            i32::from(MIN_TERMINAL_FONT_SIZE),
            i32::from(MAX_TERMINAL_FONT_SIZE),
        ) as u16;
        let payload = if next == DEFAULT_TERMINAL_FONT_SIZE {
            json!({"terminal_font_size":null})
        } else {
            json!({"terminal_font_size":next})
        };
        configure_preferences(ui, payload);
    };

    let font_family_row = view()
        .px_0()
        .py_3()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_3()
        .min_w(px(0.))
        .child(
            view()
                .flex_1()
                .min_w(px(200.))
                .gap_0p5()
                .child(label("Font family").font_weight(FontWeight::MEDIUM))
                .child(dynamic(move || {
                    if let Some(catalog) = ui.fonts.installed.get() {
                        muted(format!("{} installed", catalog.monospaced.len()))
                            .text_size(px(CAPTION_SIZE))
                            .into_element()
                    } else {
                        loading_indicator("Scanning installed monospaced font families…")
                            .into_element()
                    }
                })),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1p5()
                .flex_shrink_0()
                .child(
                    compact_action(
                        move || {
                            let current = ui.utility_bar.data.with(|v| {
                                v["preferences"]["terminal_font_family"]
                                    .as_str()
                                    .unwrap_or("")
                                    .trim()
                                    .to_owned()
                            });
                            if current.is_empty() {
                                "System Mono ▾".into()
                            } else {
                                format!("{current} ▾")
                            }
                        },
                        Variant::Secondary,
                        move |_| open(ui, "terminal-font"),
                    )
                    .accessibility_label("Choose terminal font family")
                    .disabled(move || ui.is_method_pending("utilities.configure")),
                )
                .child(when(
                    move || {
                        ui.utility_bar.data.with(|v| {
                            v["preferences"]["terminal_font_family"]
                                .as_str()
                                .is_some_and(|s| !s.trim().is_empty())
                        })
                    },
                    move || {
                        compact_action("Use System Mono", Variant::Quiet, move |_| {
                            configure_preferences(ui, json!({"terminal_font_family":null}));
                        })
                        .disabled(move || ui.is_method_pending("utilities.configure"))
                    },
                )),
        );

    let size_stepper = view()
        .flex_row()
        .items_center()
        .rounded(px(RADIUS))
        .border_1()
        .border_color(BORDER)
        .bg(INSET)
        .overflow_hidden()
        .child(
            press_target()
                .w(px(28.))
                .h(px(30.))
                .items_center()
                .justify_center()
                .border_r_1()
                .border_color(BORDER)
                .hover(|s| s.bg(SURFACE))
                .active(|s| s.opacity(0.6))
                .focus(|s| s.bg(SELECTED))
                .disabled(move || {
                    ui.is_method_pending("utilities.configure")
                        || ui.utility_bar.data.with(|v| {
                            v["preferences"]["terminal_font_size"]
                                .as_u64()
                                .unwrap_or(u64::from(DEFAULT_TERMINAL_FONT_SIZE))
                                <= u64::from(MIN_TERMINAL_FONT_SIZE)
                        })
                })
                .disabled_style(|s| s.opacity(0.4))
                .accessibility_label("Decrease terminal font size")
                .child(
                    label("−")
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM),
                )
                .on_press(move |_: &()| adjust_size(-1)),
        )
        .child(
            view()
                .px_2p5()
                .h(px(30.))
                .items_center()
                .justify_center()
                .bg(SURFACE)
                .child(
                    label(move || {
                        let sz = ui.utility_bar.data.with(|v| {
                            v["preferences"]["terminal_font_size"]
                                .as_u64()
                                .unwrap_or(u64::from(DEFAULT_TERMINAL_FONT_SIZE))
                        });
                        format!("{sz} pt")
                    })
                    .font_family(MONO_FONT)
                    .text_size(px(CAPTION_SIZE)),
                ),
        )
        .child(
            press_target()
                .w(px(28.))
                .h(px(30.))
                .items_center()
                .justify_center()
                .border_l_1()
                .border_color(BORDER)
                .hover(|s| s.bg(SURFACE))
                .active(|s| s.opacity(0.6))
                .focus(|s| s.bg(SELECTED))
                .disabled(move || {
                    ui.is_method_pending("utilities.configure")
                        || ui.utility_bar.data.with(|v| {
                            v["preferences"]["terminal_font_size"]
                                .as_u64()
                                .unwrap_or(u64::from(DEFAULT_TERMINAL_FONT_SIZE))
                                >= u64::from(MAX_TERMINAL_FONT_SIZE)
                        })
                })
                .disabled_style(|s| s.opacity(0.4))
                .accessibility_label("Increase terminal font size")
                .child(
                    label("+")
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM),
                )
                .on_press(move |_: &()| adjust_size(1)),
        );

    let font_size_row = settings_row(
        "Font size",
        "",
        view()
            .flex_row()
            .items_center()
            .gap_1p5()
            .child(size_stepper)
            .child(
                compact_action("Reset", Variant::Quiet, move |_| {
                    configure_preferences(
                        ui,
                        json!({"terminal_font_family":null,"terminal_font_size":null}),
                    );
                })
                .disabled(move || {
                    ui.is_method_pending("utilities.configure")
                        || ui.utility_bar.data.with(|v| {
                            v["preferences"]["terminal_font_family"].is_null()
                                && v["preferences"]["terminal_font_size"].is_null()
                        })
                }),
            ),
    );

    settings_group()
        .title("Appearance")
        .trailing(badge(move || {
            ui.utility_bar.data.with(|v| {
                let fam = v["preferences"]["terminal_font_family"]
                    .as_str()
                    .unwrap_or("")
                    .trim();
                let sz = v["preferences"]["terminal_font_size"]
                    .as_u64()
                    .unwrap_or(u64::from(DEFAULT_TERMINAL_FONT_SIZE));
                let name = if fam.is_empty() { "System Mono" } else { fam };
                format!("{name} · {sz} pt")
            })
        }))
        .row(font_family_row)
        .row(font_size_row)
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum UsageTrigger {
    Poll,
    Recovery,
    ManualRefresh,
}

pub fn usage(ui: Ui, host_id: String, force: bool) {
    request_usage(
        ui,
        host_id,
        if force {
            UsageTrigger::ManualRefresh
        } else {
            UsageTrigger::Poll
        },
    );
}

/// Superseding recovery fetch used after reconnect/`resync`, auth completion, or mobile
/// foreground resume. Bypasses `usage_loading` coalescing so a hung pre-reconnect RPC
/// cannot swallow the post-recovery `usage.status` check.
pub fn usage_resync(ui: Ui, host_id: String) {
    request_usage(ui, host_id, UsageTrigger::Recovery);
}

fn request_usage(ui: Ui, host_id: String, trigger: UsageTrigger) {
    let force = trigger == UsageTrigger::ManualRefresh;
    if host_id.trim().is_empty() {
        ui.utility_bar
            .usage_epoch
            .update(|n| *n = n.wrapping_add(1));
        ui.usage_loading.set(false);
        let empty = json!({"readings": []});
        if ui.usage.with_untracked(|cur| *cur != empty) {
            ui.usage.set(empty);
        }
        return;
    }
    if !ui.has_rpc_dispatcher() {
        if force {
            ui.notify("Subscription usage refreshed");
        }
        return;
    }
    if trigger == UsageTrigger::Poll
        && ui.usage_loading.get_untracked()
        && ui.usage.with_untracked(|v| v["host_id"] == host_id)
    {
        return;
    }
    if ui.usage.with_untracked(|v| v["host_id"] != host_id) {
        ui.usage.set(json!({"host_id":host_id,"readings":[]}));
    } else if force {
        // Clear any prior `updated_at` baseline on explicit manual refresh so a backwards host
        // clock step (NTP/VM snapshot restore) cannot pin stale readings forever.
        ui.usage.update(|v| {
            if let Some(obj) = v.as_object_mut() {
                obj.remove("updated_at");
            }
        });
    }
    if force {
        ui.notify("Refreshing subscription usage…");
    }
    ui.usage_loading.set(true);
    ui.utility_bar
        .usage_epoch
        .update(|n| *n = n.wrapping_add(1));
    let epoch = ui.utility_bar.usage_epoch.get_untracked();
    let req_host = host_id.clone();
    ui.spawn(async move {
        let r: Result<anyhow::Result<Value>, &'static str> = Ok(ui
            .call_routed_async(
                if force {
                    "usage.refresh"
                } else {
                    "usage.status"
                },
                json!({"host_id":req_host}),
                None,
            )
            .await);
        if ui.utility_bar.usage_epoch.try_get() != Some(epoch) {
            return;
        }
        let _ = ui.usage_loading.try_set(false);
        let active_host = untracked(|| host(ui));
        match r {
            Ok(Ok(mut v)) => {
                v["host_id"] = json!(host_id);
                if let Some(cur) = ui.usage.try_get()
                    && should_apply_usage_response(&cur, &v, &active_host, &host_id)
                    && cur != v
                {
                    let _ = ui.usage.try_set(v);
                }
                if force {
                    ui.notify("Subscription usage refreshed");
                }
            }
            Ok(Err(e)) if force => {
                let _ = ui.operation_error.try_set(format!("{e:#}"));
            }
            Err(e) if force => {
                let _ = ui.operation_error.try_set(e.to_string());
            }
            _ => {}
        }
    });
}
pub fn readings(v: &Value) -> Vec<Value> {
    v["readings"].as_array().cloned().unwrap_or_default()
}
pub fn toggle_awake(ui: Ui) {
    if ui.is_method_pending("utilities.awake") {
        return;
    }
    let on = ui.utility_bar.data.with_untracked(|v| v["awake"] == true);
    if !crate::backend::is_connected() {
        ui.utility_bar.data.update(|v| v["awake"] = json!(!on));
        return;
    }
    let prev = ui.utility_bar.data.get_untracked();
    ui.utility_bar.epoch.update(|n| *n += 1);
    ui.utility_bar.data.update(|v| v["awake"] = json!(!on));
    dispatch_complete(ui, "utilities.awake", json!({"enabled":!on}), move |r| {
        if let Ok(v) = r {
            ui.utility_bar.epoch.update(|n| *n += 1);
            ui.utility_bar.data.set(v);
        } else {
            ui.utility_bar.data.set(prev);
        }
    });
}
#[cfg(not(target_arch = "wasm32"))]
pub fn bar(ui: Ui) -> impl IntoElement {
    view()
        .h(px(32.))
        .flex_shrink_0()
        .min_w(px(0.))
        .border_t_1()
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .gap_1()
        .px_2()
        .bg(SURFACE)
        .child(usage_summary(ui))
        .child(view().flex_1().min_w(px(0.)))
        .child(utility_button(
            Icon::Coffee,
            "Keep AppServer host awake · display may sleep",
            move || ui.utility_bar.data.with(|v| v["awake"] == true),
            move || ui.is_method_pending("utilities.awake"),
            move |_| toggle_awake(ui),
        ))
        .child(utility_button(
            Icon::Theme,
            "Theme",
            move || ui.utility_bar.popup.get() == "theme",
            || false,
            move |_| open(ui, "theme"),
        ))
        .child(utility_button(
            Icon::Keyboard,
            format!(
                "Commands & Shortcuts · / or {}",
                crate::commands::shortcuts::COMMANDS_DISPLAY
            ),
            move || {
                ui.overlays.quick_open.get()
                    && crate::quick_open::is_command_query(&ui.search_query.get())
            },
            || false,
            move |_| crate::commands::execute(ui, "shortcuts"),
        ))
        .child(utility_button(
            Icon::Bug,
            "Report issue",
            || false,
            || false,
            move |_| report::open(ui),
        ))
}
/// Returns `[codex, claude, agy]` enabled flags for the active usage host, subscribing to the
/// relevant reactive host/config signals so toggling a runtime in Settings or switching hosts
/// updates usage display immediately.
pub(crate) fn enabled_usage_providers_tracked(ui: Ui) -> [bool; 3] {
    let usage_host = host(ui);
    if usage_host.trim().is_empty() {
        return [false, false, false];
    }
    let page = ui.page.get();
    let cfg_host = if page == "settings" || page == "agent-setup" {
        let h = ui.settings_host.get();
        if h.is_empty() { "local".to_owned() } else { h }
    } else {
        usage_host.clone()
    };

    if usage_host == cfg_host {
        ui.all_runtimes.with(|runtimes| {
            ["codex", "claude", "agy"]
                .map(|provider| canban_types::is_usage_provider_enabled(runtimes, provider))
        })
    } else {
        let _ = ui.hosts.with(Vec::len);
        let _ = ui.snapshot.with(|s| s.client.host_summaries.len());
        let _ = ui.all_runtimes.with(Vec::len);
        let runtimes = ui.config_for_host(&usage_host).runtimes;
        ["codex", "claude", "agy"]
            .map(|provider| canban_types::is_usage_provider_enabled(&runtimes, provider))
    }
}

fn usage_summary(ui: Ui) -> impl IntoElement {
    let visible = computed(move || {
        let enabled = enabled_usage_providers_tracked(ui);
        ui.usage.with(|usage| {
            let rows = usage["readings"].as_array().into_iter().flatten();
            [
                enabled[0] && rows.clone().any(|row| row["provider"] == "codex"),
                enabled[1] && rows.clone().any(|row| row["provider"] == "claude"),
                enabled[2] && rows.clone().any(|row| row["provider"] == "agy"),
            ]
        })
    });
    let has_usage = computed(move || visible.get().into_iter().any(|present| present));
    when(
        move || has_usage.get(),
        move || {
            view()
                .flex_row()
                .min_w(px(0.))
                .items_center()
                .gap_1()
                .overflow_hidden()
                .child(when(
                    move || visible.get()[0],
                    move || usage_chip(ui, "codex", "Codex", Icon::Codex),
                ))
                .child(when(
                    move || visible.get()[1],
                    move || usage_chip(ui, "claude", "Claude", Icon::Claude),
                ))
                .child(when(
                    move || visible.get()[2],
                    move || usage_chip(ui, "agy", "Antigravity", Icon::Agy),
                ))
        },
    )
}

fn usage_chip(ui: Ui, provider: &'static str, provider_name: &'static str, glyph: Icon) -> View {
    let rows = computed(move || {
        ui.usage.with(|usage| {
            usage["readings"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|row| row["provider"] == provider)
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let summary = computed(move || {
        let now = ui.utility_clock.get();
        rows.with(|rows| {
            let stale = rows
                .iter()
                .any(|row| row["stale"] == true || row["error"].is_string());
            summary_quota_window(rows, provider)
                .map(|window| window_summary(window, now, stale))
                .unwrap_or_else(|| "Unavailable".into())
        })
    });
    let busy = computed(move || ui.usage.with(|usage| usage["busy"] == true));

    view()
        .tooltip(
            tooltip_box()
                .placement(Placement::Top)
                .child(dynamic(move || {
                    let now = ui.utility_clock.get();
                    let values = rows.get();
                    let account = values.iter().find_map(|row| {
                        row["account"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    });
                    let header = match account {
                        Some(acc) => format!("{provider_name} · {acc}"),
                        None => format!("{provider_name} subscription"),
                    };
                    let mut tip = view()
                        .gap_1()
                        .child(label(header).font_weight(FontWeight::SEMIBOLD));
                    let lines = usage_tooltip_lines(&values, now);
                    if lines.is_empty() {
                        tip = tip.child(muted("Subscription usage unavailable"));
                    }
                    for line in lines {
                        tip = tip.child(label(line));
                    }
                    if let Some(err) = values.iter().find_map(|row| row["error"].as_str()) {
                        tip = tip.child(muted(err.to_owned()));
                    }
                    tip.child(muted(if busy.get() {
                        "Refreshing subscription usage…"
                    } else {
                        "Click to refresh usage"
                    }))
                })),
        )
        .child(
            canban_ui_kit::press_target()
                .min_h(px(28.))
                .px_2()
                .rounded(px(RADIUS_SM))
                .flex_row()
                .items_center()
                .gap_1()
                .bg(CLEAR)
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .accessibility_label(move || {
                    Some(format!("Refresh {provider_name} subscription usage").into())
                })
                .child(icon(glyph).w(px(14.)).h(px(14.)))
                .child(muted(move || summary.get()))
                .on_press(move |_: &()| usage(ui, host(ui), true)),
        )
}

fn window_remaining_percent(window: &Value) -> Option<f64> {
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

fn quota_windows(rows: &[Value]) -> impl Iterator<Item = &Value> {
    rows.iter()
        .flat_map(|row| row["windows"].as_array().into_iter().flatten())
        .filter(|window| window_remaining_percent(window).is_some())
}

fn tooltip_quota_windows(rows: &[Value]) -> impl Iterator<Item = &Value> {
    rows.iter()
        .flat_map(|row| row["windows"].as_array().into_iter().flatten())
        .filter(|window| window["disabled"] == true || window_remaining_percent(window).is_some())
}

/// Formatted quota lines rendered inside a provider's hover tooltip.
pub fn usage_tooltip_lines(rows: &[Value], now: u64) -> Vec<String> {
    tooltip_quota_windows(rows)
        .map(|window| {
            let name = window["name"].as_str().unwrap_or("Quota");
            let summary = window_summary(window, now, false);
            format!("{name}: {summary}")
        })
        .collect()
}

fn summary_quota_window<'a>(rows: &'a [Value], provider: &str) -> Option<&'a Value> {
    if let Some(explicit) = quota_windows(rows).find(|window| {
        window["summary"] == true
            || (provider == "agy"
                && (window["id"].as_str() == Some("gemini-weekly")
                    || window["name"].as_str() == Some("Gemini · Weekly")))
    }) {
        return Some(explicit);
    }
    quota_windows(rows).min_by(|a, b| {
        window_remaining_percent(a)
            .unwrap()
            .total_cmp(&window_remaining_percent(b).unwrap())
    })
}

/// Compact remaining-quota percentage and reset countdown for a quota window.
fn window_summary(window: &Value, now: u64, stale: bool) -> String {
    let mut text = if window["disabled"] == true {
        "Disabled".to_owned()
    } else {
        format!(
            "{:.0}% left",
            window_remaining_percent(window).unwrap_or(0.)
        )
    };
    if let Some(reset) = window["resets_at"]
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
    {
        let seconds = reset.timestamp().saturating_sub(now as i64).max(0) as u64;
        let remaining = if seconds == 0 {
            "due".into()
        } else if seconds >= 86400 {
            format!("{}d", seconds.div_ceil(86400))
        } else if seconds >= 3600 {
            format!("{}h", seconds.div_ceil(3600))
        } else {
            format!("{}m", seconds.div_ceil(60))
        };
        text.push_str(&format!(" · {remaining}"));
    }
    if stale {
        text.push_str(" · stale");
    }
    text
}
#[cfg(not(target_arch = "wasm32"))]
pub fn overlay(ui: Ui) -> impl IntoElement {
    panel::overlay(ui)
}
pub(crate) fn theme_palette_grid(
    ui: Ui,
    width: impl Into<Length>,
    allow_preview: impl Fn() -> bool + Copy + 'static,
) -> impl IntoElement {
    let width = width.into();
    view().flex_row().flex_wrap().gap_2().children(
        canban_themes::THEMES
            .iter()
            .map(|theme| {
                theme_choice_card(
                    theme,
                    width,
                    move || {
                        ui.utility_bar.data.with(|v| {
                            v["preferences"]["theme"]
                                .as_str()
                                .unwrap_or(canban_themes::DEFAULT)
                                == theme.id
                        })
                    },
                    move |hovered| {
                        if hovered && allow_preview() {
                            ui.overlays.theme_preview.set(Some(theme.id.into()));
                        } else if ui
                            .overlays
                            .theme_preview
                            .with_untracked(|v| v.as_deref() == Some(theme.id))
                        {
                            // A late leave from the previous tile cannot clear the next preview.
                            ui.overlays.theme_preview.set(None);
                        }
                    },
                    move || ui.is_method_pending("utilities.configure"),
                    move |_| configure(ui, theme.id.into()),
                )
                .into_element()
            })
            .collect::<Vec<_>>(),
    )
}

#[cfg(not(target_arch = "wasm32"))]
pub fn settings(ui: Ui) -> impl IntoElement {
    let sounds = signal(crate::reminders::sound_enabled(ui));
    effect(move || sounds.set(crate::reminders::sound_enabled(ui)));
    settings_section("Appearance & General", "")
        .trailing(badge(move || {
            ui.utility_bar.data.with(|v| {
                canban_themes::resolve(
                    v["preferences"]["theme"]
                        .as_str()
                        .unwrap_or(canban_themes::DEFAULT),
                )
                .name
                .to_owned()
            })
        }))
        .child(
            view()
                .gap_2()
                .min_w(px(0.))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            label("Theme")
                                .text_size(px(BODY_SIZE))
                                .font_weight(FontWeight::SEMIBOLD),
                        ),
                )
                .child(dynamic(move || {
                    let w = if ui.narrow.get() {
                        Percentage(0.48)
                    } else {
                        Percentage(0.32)
                    };
                    theme_palette_grid(ui, w, move || {
                        ui.page.get_untracked() == "settings"
                            && crate::settings::SectionId::resolve(
                                &ui.settings_section.get_untracked(),
                            ) == crate::settings::SectionId::Appearance
                    })
                    .into_element()
                })),
        )
        .child(
            settings_group()
                .title("Preferences & Support")
                .row(settings_row(
                    "Notification sounds",
                    "",
                    switch(
                        "Notification sounds",
                        move || sounds.get(),
                        move |enabled| {
                            sounds.set(enabled);
                            configure_preferences(ui, json!({"notification_sound": enabled}));
                        },
                    )
                    .disabled(move || ui.is_method_pending("utilities.configure")),
                ))
                .row(settings_row(
                    "Commands & Shortcuts",
                    "",
                    compact_action(
                        format!(
                            "Shortcuts · {}",
                            crate::commands::shortcuts::COMMANDS_DISPLAY
                        ),
                        Variant::Secondary,
                        move |_| crate::commands::execute(ui, "shortcuts"),
                    ),
                ))
                .row(settings_row(
                    "Support & Feedback",
                    "",
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_1p5()
                        .child(compact_action(
                            "Report issue",
                            Variant::Secondary,
                            move |_| report::open(ui),
                        ))
                        .child(compact_action(
                            "Copy diagnostics",
                            Variant::Quiet,
                            move |_| copy_text(ui, report::diagnostics()),
                        )),
                )),
        )
}

/// Exact terminal theme background as an `AdaptiveColor` for seamless placeholder/viewer mounts.
pub fn terminal_bg_color() -> AdaptiveColor {
    let color = rgb(current_theme().background).to_hsla();
    AdaptiveColor {
        light: color,
        dark: color,
    }
}

/// Use the exact Terminal palette; App chrome derives separate semantic colors.
pub fn terminal_theme() -> Value {
    let theme = current_theme();
    let rgb = |value: u32| [(value >> 16) as u8, (value >> 8) as u8, value as u8];
    json!({"foreground":rgb(theme.foreground),"background":rgb(theme.background),
        "cursor":rgb(theme.cursor),"ansi":theme.ansi.map(rgb)})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_patch_updates_and_clears_keys_immediately() {
        let mut state =
            json!({"awake": false, "preferences": {"theme": "nord", "terminal_font_size": 14}});
        apply_preferences_patch(
            &mut state,
            &json!({"theme": "dracula", "notification_sound": false, "terminal_font_size": null}),
        );
        assert_eq!(state["preferences"]["theme"], json!("dracula"));
        assert_eq!(state["preferences"]["notification_sound"], json!(false));
        assert!(state["preferences"].get("terminal_font_size").is_none());
    }
}
