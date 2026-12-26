//! Global bottom-rail update intent and upgrade-session persistence.
use crate::presenter::*;
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;
#[cfg(any(feature = "local-host", test))]
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
#[cfg(any(feature = "local-host", test))]
#[derive(Serialize, Deserialize)]
struct Session {
    location: Location,
    drafts: std::collections::BTreeMap<String, crate::drafts::Draft>,
    #[serde(default)]
    uploads: std::collections::BTreeMap<String, Vec<crate::card::attachments::Upload>>,
    tabs: Vec<String>,
    archive_query: String,
}
#[cfg(feature = "local-host")]
fn capture(ui: Ui) -> Session {
    let drafts = ui.drafts.get();
    Session {
        location: ui.location(),
        uploads: drafts
            .iter()
            .filter(|(_, d)| !d.uploads.is_empty())
            .map(|(k, d)| (k.clone(), d.uploads.clone()))
            .collect(),
        drafts,
        tabs: ui.terminal_tabs.get_untracked(),
        archive_query: ui.archive.query.get_untracked(),
    }
}
#[cfg(any(feature = "local-host", test))]
fn decode_session(bytes: &[u8]) -> anyhow::Result<Session> {
    let value: Value = serde_json::from_slice(bytes)?;
    let mut saved: Session = serde_json::from_value(value.clone())?;
    // Earlier updater builds stored transient uploads inside Draft. Durable
    // editor drafts intentionally omit them from SQLite; retain upgrade bytes.
    if let Some(drafts) = value["drafts"].as_object() {
        for (key, draft) in drafts {
            if !saved.uploads.contains_key(key) && draft["uploads"].is_array() {
                saved.uploads.insert(
                    key.clone(),
                    serde_json::from_value(draft["uploads"].clone())?,
                );
            }
        }
    }
    Ok(saved)
}

#[cfg(test)]
mod session_tests {
    use super::*;
    #[test]
    fn legacy_and_durable_editor_sessions_keep_transient_uploads_out_of_sql_drafts() {
        let legacy = json!({
            "location":{"page":"card","project":"project","card":"card","request":"","terminal":"","standalone":false,"terminal_card":""},
            "drafts":{"card:card":{"comment":"unsent","uploads":[{"key":"upload-key","name":"paste.txt","file":["paste.txt","text/plain",[1,2,3]],"path":null,"comment":true,"state":"Uploading"}]}},
            "tabs":[],"archive_query":""
        });
        let saved = decode_session(&serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert!(saved.location.new_draft.is_empty());
        assert_eq!(saved.uploads["card:card"].len(), 1);
        assert!(saved.drafts["card:card"].uploads.is_empty());
        let encoded = serde_json::to_value(&saved).unwrap();
        assert!(encoded["drafts"]["card:card"].get("uploads").is_none());
        let restored = decode_session(&serde_json::to_vec(&saved).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(&restored.uploads).unwrap(),
            serde_json::to_value(&saved.uploads).unwrap()
        );
        assert_eq!(restored.drafts["card:card"].comment, "unsent");
    }

    #[test]
    fn update_hints_error_truncation_and_retry_eligibility() {
        assert_eq!(compact_error_reason("   \n  "), None);
        assert_eq!(
            compact_error_reason("  first   line\nsecond line  ").as_deref(),
            Some("first line")
        );
        let long = "x".repeat(90);
        let compact = compact_error_reason(&long).unwrap();
        assert_eq!(compact.chars().count(), 72);
        assert!(compact.ends_with('…'));

        let available = json!({
            "state": {
                "phase": "available",
                "available": {"manifest": {"version": "20261123-2"}}
            }
        });
        assert_eq!(available_version(&available), Some("20261123-2"));
        assert!(can_install_value(&available));
        assert_eq!(
            hint(&available),
            "Update to 20261123-2 · Install and restart"
        );

        let downloading = json!({
            "state": {
                "phase": "downloading",
                "progress": 37,
                "available": {"manifest": {"version": "20261123-2"}}
            }
        });
        assert!(!can_install_value(&downloading));
        assert_eq!(hint(&downloading), "Downloading update 20261123-2 · 37%");

        let installing = json!({
            "state": {
                "phase": "installing",
                "available": {"manifest": {"version": "20261123-2"}}
            }
        });
        assert!(!can_install_value(&installing));
        assert_eq!(
            hint(&installing),
            "Installing update 20261123-2 and restarting…"
        );

        let error = json!({
            "state": {
                "phase": "error",
                "error": "Update download timed out after 30s without data\nstack detail",
                "available": {"manifest": {"version": "20261123-2"}}
            }
        });
        assert!(can_install_value(&error));
        assert_eq!(
            hint(&error),
            "Update to 20261123-2 failed · Click to retry\nUpdate download timed out after 30s without data"
        );

        let error_empty = json!({
            "state": {
                "phase": "error",
                "error": "   \n ",
                "available": {"manifest": {"version": "20261123-2"}}
            }
        });
        assert_eq!(
            hint(&error_empty),
            "Update to 20261123-2 failed · Click to retry"
        );

        let recovery = json!({
            "state": {
                "phase": "manual_recovery",
                "available": {"manifest": {"version": "20261123-2"}}
            }
        });
        assert!(!can_install_value(&recovery));
        assert_eq!(
            hint(&recovery),
            "Update requires manual recovery · Open Settings"
        );

        let disabled = json!({
            "disabled": true,
            "state": {
                "phase": "available",
                "available": {"manifest": {"version": "20261123-2"}}
            }
        });
        assert!(!can_install_value(&disabled));
    }
}
#[cfg(feature = "local-host")]
pub fn restore(ui: Ui) {
    let Some(home) = crate::backend::local_home() else {
        return;
    };
    let path = home.join("updates/ui-session.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let Ok(mut saved) = decode_session(&bytes) else {
        return;
    };
    for (key, draft) in &mut saved.drafts {
        if let Some(uploads) = saved.uploads.remove(key) {
            draft.uploads = uploads;
        }
        crate::card::attachments::pause_after_upgrade(draft);
    }
    ui.drafts.replace(saved.drafts);
    ui.project.set(saved.location.project.clone());
    let location = stored(Some(saved.location));
    let tabs = stored(saved.tabs);
    let query = stored(saved.archive_query);
    effect(move || {
        if !ui.snapshot_ready.get() {
            return;
        }
        let Some(saved) = location.with(|v| v.take()) else {
            return;
        };
        batch(move || {
            ui.project.set(saved.project);
            ui.draft_submit.new_draft.set(saved.new_draft);
            ui.card.set(saved.card);
            ui.request.set(saved.request);
            ui.page.set(saved.page);
            ui.card_standalone.set(saved.standalone);
            ui.terminals.card_context.set(saved.terminal_card);
            ui.terminal_selection.set(saved.terminal);
            ui.terminal_tabs.set(tabs.get());
            ui.archive.query.set(query.get());
        });
    });
    if !canban_updater::handoff::active(&home) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(not(feature = "local-host"))]
pub fn restore(_ui: Ui) {}

pub fn init(ui: Ui) {
    #[cfg(feature = "local-host")]
    let saved_token = stored(String::new());
    #[cfg(feature = "local-host")]
    let ready = stored(false);
    refresh(ui);
    #[cfg(feature = "local-host")]
    effect(move || {
        let v = ui.app_update.data.get();
        let phase = v["install"]["phase"].as_str().unwrap_or("");
        if matches!(phase, "prepared" | "stopping") {
            let token = v["install"]["token"].as_str().unwrap_or("").to_owned();
            if !token.is_empty() && saved_token.get() != token {
                saved_token.replace(token.clone());
                let snapshot = capture(ui);
                let home = crate::backend::local_home();
                ui.spawn(async move {
                    if let Some(home) = home {
                        let r = blocking(move || -> anyhow::Result<()> {
                            canban_updater::atomic(
                                &home.join("updates/ui-session.json"),
                                &serde_json::to_vec(&snapshot)?,
                            )?;
                            canban_updater::atomic(
                                &home.join("updates").join(format!("ui-saved-{token}")),
                                b"ready",
                            )
                        })
                        .await;
                        match r {
                            Ok(Ok(())) => {}
                            other => ui
                                .operation_error
                                .set(format!("Could not preserve update session: {other:?}")),
                        }
                    }
                });
            }
        }
        let snapshot_ready = ui.snapshot_ready.get();
        let refreshing = ui.refreshing.get();
        let op_error = ui.operation_error.get();
        if std::env::var_os("CANBAN_UPGRADE_TOKEN").is_some()
            && snapshot_ready
            && !refreshing
            && op_error.is_empty()
            && !ready.get()
        {
            ready.replace(true);
            // Write readiness directly instead of gating on `request_animation_frame`,
            // which macOS suspends when a background-spawned candidate window is occluded
            // or on an inactive Space.
            if let (Some(home), Ok(token)) = (
                crate::backend::local_home(),
                std::env::var("CANBAN_UPGRADE_TOKEN"),
            ) {
                ui.spawn(async move {
                    let _ = blocking(move || {
                        let path = home.join("updates").join(format!("ui-ready-{token}"));
                        canban_updater::atomic(
                            &path,
                            &serde_json::to_vec(&canban_updater::Build::current())
                                .unwrap_or_default(),
                        )
                    })
                    .await;
                });
            }
        }
    });
}
pub(crate) fn apply_push(ui: Ui, v: Value) {
    if !matches!(
        v["state"]["phase"].as_str(),
        Some("downloading" | "installing")
    ) {
        let _ = ui.app_update.busy.try_set(false);
    }
    if ui.app_update.data.try_get().is_some_and(|cur| cur != v) {
        let _ = ui.app_update.data.try_set(v);
    }
}

pub(crate) fn refresh(ui: Ui) {
    let Some(backend) = crate::backend::get() else {
        return;
    };
    if ui.app_update.loading.get_untracked() {
        return;
    }
    ui.app_update.loading.set(true);
    ui.spawn(async move {
        let r = blocking(move || backend.call_local("update.state", json!({}))).await;
        let _ = ui.app_update.loading.try_set(false);
        if let Ok(Ok(v)) = r {
            apply_push(ui, v);
        }
    });
}
pub fn check(ui: Ui) {
    let cur = ui.app_update.data.get_untracked();
    if is_busy_untracked(ui)
        || cur["disabled"] == true
        || cur["state"]["phase"] == "manual_recovery"
    {
        return;
    }
    if !crate::backend::is_connected() {
        ui.app_update
            .data
            .update(|v| v["state"]["phase"] = json!("checking"));
        return;
    }
    dispatch_complete(ui, "update.check", json!({}), move |_| refresh(ui));
}
pub(crate) fn available_version(v: &Value) -> Option<&str> {
    v["state"]["available"]["manifest"]["version"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}
pub(crate) fn can_install_value(v: &Value) -> bool {
    v["disabled"] != true
        && available_version(v).is_some()
        && !matches!(
            v["state"]["phase"].as_str(),
            Some("downloading" | "installing" | "checking" | "manual_recovery")
        )
}
fn is_busy_untracked(ui: Ui) -> bool {
    ui.app_update.busy.get_untracked()
        || matches!(
            ui.app_update.data.get_untracked()["state"]["phase"].as_str(),
            Some("downloading" | "installing" | "checking")
        )
}
fn compact_error_reason(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    const MAX_CHARS: usize = 72;
    if collapsed.chars().count() <= MAX_CHARS {
        Some(collapsed)
    } else {
        let prefix: String = collapsed.chars().take(MAX_CHARS - 1).collect();
        Some(format!("{prefix}…"))
    }
}
pub fn install(ui: Ui) {
    if is_busy_untracked(ui) || !can_install_value(&ui.app_update.data.get_untracked()) {
        return;
    }
    if !crate::backend::is_connected() {
        ui.app_update.data.update(|v| {
            v["state"]["phase"] = json!("downloading");
            v["state"]["progress"] = json!(42);
            v["state"]["error"] = Value::Null;
        });
        return;
    }
    ui.app_update.busy.set(true);
    dispatch_complete(
        ui,
        "update.install",
        json!({"version":ui.app_update.data.get_untracked()["state"]["available"]["manifest"]["version"],"ui_pid":std::process::id(),"app_id":std::env::var("CANBAN_APP_ID").unwrap_or_else(|_|"com.canban.desktop".into())}),
        move |r| {
            if r.is_err() {
                ui.app_update.busy.set(false);
            }
            refresh(ui);
        },
    );
}
fn busy(ui: Ui) -> bool {
    ui.app_update.busy.get()
        || matches!(
            ui.app_update.data.get()["state"]["phase"].as_str(),
            Some("downloading" | "installing" | "checking")
        )
}
fn hint(v: &Value) -> String {
    let ver = available_version(v);
    match v["state"]["phase"].as_str().unwrap_or("") {
        "downloading" => {
            let pct = v["state"]["progress"].as_u64().unwrap_or(0);
            match ver {
                Some(ver) => format!("Downloading update {ver} · {pct}%"),
                None => format!("Downloading update · {pct}%"),
            }
        }
        "installing" => match ver {
            Some(ver) => format!("Installing update {ver} and restarting…"),
            None => "Installing update and restarting…".into(),
        },
        "manual_recovery" => "Update requires manual recovery · Open Settings".into(),
        "error" => {
            let header = match ver {
                Some(ver) => format!("Update to {ver} failed · Click to retry"),
                None => "Update failed · Click to retry".into(),
            };
            if let Some(reason) = v["state"]["error"].as_str().and_then(compact_error_reason) {
                format!("{header}\n{reason}")
            } else {
                header
            }
        }
        _ => format!(
            "Update to {} · Install and restart",
            ver.unwrap_or("new version")
        ),
    }
}
pub fn rail(ui: Ui) -> impl IntoElement {
    when(
        move || {
            let value = ui.app_update.data.get();
            (value["disabled"] != true && !value["state"]["available"].is_null())
                || value["state"]["phase"] == "manual_recovery"
        },
        move || {
            view()
                .w(px(40.))
                .h(px(40.))
                .tooltip(
                    hint_tooltip(move || hint(&ui.app_update.data.get()))
                        .placement(Placement::Right),
                )
                .child(
                    canban_ui_kit::press_target()
                        .w_full()
                        .h_full()
                        .items_center()
                        .justify_center()
                        .relative()
                        .rounded(px(RADIUS))
                        .bg(move || {
                            if ui.app_update.data.get()["state"]["phase"] == "downloading" {
                                SELECTED
                            } else {
                                CLEAR
                            }
                        })
                        .border_1()
                        .border_color(CLEAR)
                        .hover(|s| s.bg(INSET))
                        .active(|s| s.opacity(0.7))
                        .focus(|s| s.border_color(ACCENT))
                        .disabled(move || busy(ui))
                        .disabled_style(|s| s.opacity(0.72))
                        .accessibility_label(move || Some(hint(&ui.app_update.data.get()).into()))
                        .child(dynamic(move || {
                            let v = ui.app_update.data.get();
                            match v["state"]["phase"].as_str() {
                                Some("downloading") => label(format!(
                                    "{}%",
                                    v["state"]["progress"].as_u64().unwrap_or(0)
                                ))
                                .font_family(MONO_FONT)
                                .text_size(px(10.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(ACCENT)
                                .into_element(),
                                Some("error") => {
                                    icon_tinted(Icon::Refresh, ATTENTION).into_element()
                                }
                                Some("manual_recovery") => {
                                    icon_tinted(Icon::TriangleAlert, DANGER).into_element()
                                }
                                _ => icon_tinted(Icon::Update, ACCENT).into_element(),
                            }
                        }))
                        .child(dynamic(move || {
                            let dot_color =
                                match ui.app_update.data.get()["state"]["phase"].as_str() {
                                    Some("downloading") => return view().into_element(),
                                    Some("error") => ATTENTION,
                                    Some("manual_recovery") => DANGER,
                                    _ => ACCENT,
                                };
                            view()
                                .absolute()
                                .top(px(7.))
                                .right(px(7.))
                                .w(px(7.))
                                .h(px(7.))
                                .rounded_full()
                                .bg(dot_color)
                                .into_element()
                        }))
                        .on_press(move |_: &()| {
                            if ui.app_update.data.get()["state"]["phase"] == "manual_recovery" {
                                ui.open_settings_section("updates");
                            } else {
                                install(ui);
                            }
                        }),
                )
        },
    )
}
pub fn settings(ui: Ui) -> impl IntoElement {
    let is_failed = computed(move || ui.app_update.data.get()["state"]["phase"] == "error");
    let has_available = computed(move || {
        let v = ui.app_update.data.get();
        v["disabled"] != true && !v["state"]["available"].is_null()
    });
    settings_section("Updates", "")
        .trailing(dynamic(move || {
            let value = ui.app_update.data.get();
            if value["disabled"] == true {
                return status("Dev instance", Tone::Neutral).into_element();
            }
            match value["state"]["phase"].as_str() {
                Some("manual_recovery") => {
                    status("Recovery needed", Tone::Danger).into_element()
                }
                Some("error") => status("Update failed", Tone::Attention).into_element(),
                Some("downloading") => status(
                    format!(
                        "Downloading · {}%",
                        value["state"]["progress"].as_u64().unwrap_or(0)
                    ),
                    Tone::Info,
                )
                .into_element(),
                Some("installing") => status("Installing…", Tone::Info).into_element(),
                Some("checking") => status("Checking…", Tone::Neutral).into_element(),
                Some("current") => status("Up to date", Tone::Success).into_element(),
                _ => {
                    if let Some(ver) = available_version(&value) {
                        status(format!("Update · {ver}"), Tone::Info).into_element()
                    } else {
                        badge(
                            value["build"]["version"]
                                .as_str()
                                .unwrap_or("development")
                                .to_owned(),
                        )
                        .into_element()
                    }
                }
            }
        }))
        .child(when(
            move || ui.app_update.data.get()["disabled"] == true,
            || muted("Channel updates are disabled for this development instance. Rebuild with mise run dev."),
        ))
        .child(when(
            move || {
                matches!(
                    ui.app_update.data.get()["state"]["phase"].as_str(),
                    Some("checking" | "downloading" | "installing")
                )
            },
            move || {
                muted(move || {
                    let value = ui.app_update.data.get();
                    match value["state"]["phase"].as_str().unwrap_or("") {
                        "checking" => "Checking for updates…".into(),
                        _ => hint(&value),
                    }
                })
            },
        ))
        .child(dynamic(move || {
            let version_row = view()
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
                        .child(label("Current version").font_weight(FontWeight::MEDIUM))
                        .child(
                            label(move || {
                                ui.app_update.data.get()["build"]["version"]
                                    .as_str()
                                    .unwrap_or("development")
                                    .to_owned()
                            })
                            .font_family(MONO_FONT)
                            .text_size(px(12.))
                            .text_color(MUTED),
                        ),
                )
                .child(
                    compact_action("Check for updates", Variant::Secondary, move |_| check(ui))
                        .disabled(move || {
                            busy(ui)
                                || ui.app_update.data.get()["disabled"] == true
                                || ui.app_update.data.get()["state"]["phase"] == "manual_recovery"
                        }),
                );

            let mut group = settings_group().row(version_row);
            if has_available.get() {
                let available_row = view()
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
                            .child(label("Available release").font_weight(FontWeight::MEDIUM))
                            .child(
                                label(move || {
                                    ui.app_update.data.get()["state"]["available"]["manifest"]["version"]
                                        .as_str()
                                        .unwrap_or("")
                                        .to_owned()
                                })
                                .font_family(MONO_FONT)
                                .text_size(px(12.))
                                .text_color(ACCENT),
                            ),
                    )
                    .child(dynamic(move || {
                        let btn = if is_failed.get() {
                            compact_action_with_icon(
                                Icon::Refresh,
                                "Retry update",
                                Variant::Primary,
                                move |_| install(ui),
                            )
                        } else {
                            compact_action("Install and restart", Variant::Primary, move |_| {
                                install(ui)
                            })
                        };
                        btn.disabled(move || {
                            busy(ui) || ui.app_update.data.get()["state"]["phase"] == "manual_recovery"
                        })
                        .into_element()
                    }));
                group = group.row(available_row);
            }
            group.into_element()
        }))
        .child(when(
            move || {
                ui.app_update.data.get()["state"]["error"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty())
            },
            move || {
                notice(
                    move || {
                        ui.app_update.data.get()["state"]["error"]
                            .as_str()
                            .unwrap_or("")
                            .to_owned()
                    },
                    Tone::Attention,
                )
            },
        ))
}

/// Standalone recovery UI reads only the updater journal, never application data.
#[cfg(feature = "local-host")]
#[component]
pub fn Recovery() -> impl IntoElement {
    crate::startup::watch_quit();
    canban_ui_kit::tokens::install_theme();
    let home = canban_app_server::default_home().unwrap_or_default();
    let journal = canban_updater::handoff::journal(&home).ok();
    // Automatically recover local backend handoffs on fresh user launches, while keeping
    // worker-spawned recovery windows (`CANBAN_UPGRADE_TOKEN` set) paused to prevent loops.
    let auto_start = std::env::var_os("CANBAN_UPGRADE_TOKEN").is_none()
        && canban_app_server::instance::bundled()
            .ok()
            .flatten()
            .is_none()
        && journal.as_ref().is_some_and(|j| j.local.is_some());
    let error = journal
        .and_then(|j| j.error)
        .unwrap_or_else(|| "Inspect updater.log before retrying recovery.".into());
    recovery_screen_auto(home.to_string_lossy().into_owned(), error, auto_start)
}

#[cfg(feature = "local-host")]
pub fn recovery_screen(home: String, error: String) -> impl IntoElement {
    recovery_screen_auto(home, error, false)
}

#[cfg(feature = "local-host")]
pub fn recovery_screen_auto(home: String, error: String, auto_start: bool) -> impl IntoElement {
    let directory = std::path::PathBuf::from(&home).join("updates");
    let home_path = std::path::PathBuf::from(&home);
    let retrying = signal(auto_start);
    let retry_error = signal(String::new());
    let run_recover = std::rc::Rc::new(move || {
        retrying.set(true);
        retry_error.set(String::new());
        let target_home = home_path.clone();
        let ui_pid = std::process::id();
        spawn(async move {
            let res = blocking(move || {
                let bundled = std::env::current_exe()
                    .ok()
                    .map(|p| p.with_file_name("canban-updater"));
                canban_updater::handoff::recover(&target_home, bundled.as_deref(), Some(ui_pid))
            })
            .await;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    retry_error.set(format!("{e:#}"));
                    retrying.set(false);
                }
                Err(e) => {
                    retry_error.set(e.to_string());
                    retrying.set(false);
                }
            }
        });
    });
    if auto_start {
        let auto_recover = run_recover.clone();
        set_timeout(std::time::Duration::from_millis(10), move || {
            auto_recover();
        });
    }
    view()
        .flex_1()
        .bg(BACKGROUND)
        .p_5()
        .justify_center()
        .items_center()
        .child(
            panel()
                .w_full()
                .max_w(px(680.))
                .gap_4()
                .child(heading(move || {
                    if retrying.get() {
                        "Recovering local backend…"
                    } else {
                        "Update needs manual recovery"
                    }
                }))
                .child(muted(move || {
                    if retrying.get() {
                        "Restoring and activating the backend included in this App. Your workspace will open automatically."
                    } else {
                        "Automatic recovery stopped. The database and App copies have been preserved."
                    }
                }))
                .child(notice(error, Tone::Attention))
                .child(when(
                    move || !retry_error.get().is_empty(),
                    move || notice(move || retry_error.get(), Tone::Danger),
                ))
                .child(label(format!("Details: {home}/updates/updater.log")))
                .child(muted(
                    "Click Retry recovery to restore or finish activating this App, or inspect the update folder first.",
                ))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            action(
                                move || {
                                    if retrying.get() {
                                        "Recovering…"
                                    } else {
                                        "Retry recovery"
                                    }
                                },
                                Variant::Primary,
                                move |_| {
                                    if retrying.get_untracked() {
                                        return;
                                    }
                                    run_recover();
                                },
                            )
                            .disabled(move || retrying.get()),
                        )
                        .child(action("Open update folder", Variant::Secondary, move |_| {
                            let path = directory.to_string_lossy().into_owned();
                            spawn(async move {
                                let _ = blocking(move || crate::platform::open_external(&path))
                                    .await;
                            });
                        }))
                        .child(action("Quit", Variant::Quiet, move |_| {
                            nsh_core::element::desktop::quit()
                        })),
                ),
        )
}
