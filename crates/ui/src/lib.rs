//! Production UI components and desktop host, shared with standalone examples.
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]
use anyhow::Result;
pub mod activity;
#[cfg(not(target_arch = "wasm32"))]
pub mod archive;
pub mod autopilot;
pub mod backend;
#[cfg(target_arch = "wasm32")]
pub mod backend_web;
#[cfg(not(target_arch = "wasm32"))]
pub mod board;
pub(crate) mod cache;
pub mod card;
#[cfg(not(target_arch = "wasm32"))]
pub mod card_actions;
#[cfg(not(target_arch = "wasm32"))]
pub mod channels_settings;
pub mod chats;
#[cfg(not(target_arch = "wasm32"))]
pub mod commands;
pub mod components;
pub mod diagnostics;
pub mod drafts;
#[cfg(not(target_arch = "wasm32"))]
pub mod editor;
#[cfg(not(target_arch = "wasm32"))]
pub mod files;
#[cfg(not(target_arch = "wasm32"))]
pub mod frame;
pub mod github;
pub mod hosts;
pub mod image_preview;
pub mod index;
pub mod insights;
pub mod links;
pub mod mobile;
#[cfg(not(target_arch = "wasm32"))]
pub mod navigation;
#[cfg(not(target_arch = "wasm32"))]
pub mod overview;
#[cfg(not(target_arch = "wasm32"))]
mod panes;
pub mod platform;
#[cfg(not(target_arch = "wasm32"))]
pub mod presence;
pub mod presenter;
pub mod projects;
#[cfg(not(target_arch = "wasm32"))]
pub mod rail;
#[cfg(not(target_arch = "wasm32"))]
pub mod references;
pub mod review;
pub mod runtimes;
#[cfg(not(target_arch = "wasm32"))]
pub mod runtimes_setup;
#[cfg(not(target_arch = "wasm32"))]
mod screens;
#[cfg(not(target_arch = "wasm32"))]
pub mod updates;
pub mod utilities;
pub mod web_engine;
#[cfg(target_arch = "wasm32")]
pub mod web_host_wasm;
pub mod web_sync;
#[cfg(not(target_arch = "wasm32"))]
pub use rail::sidebar;
#[cfg(not(target_arch = "wasm32"))]
pub use screens::screen;
#[cfg(not(target_arch = "wasm32"))]
pub mod quick_open;
#[cfg(not(target_arch = "wasm32"))]
pub mod reminders;
#[cfg(not(target_arch = "wasm32"))]
pub mod schedules;
pub mod sessions;
#[cfg(not(target_arch = "wasm32"))]
pub mod settings;
pub mod snippets;
#[cfg(feature = "local-host")]
pub mod startup;
pub mod tags;
#[cfg(not(target_arch = "wasm32"))]
pub mod terminals;
pub mod tool_display;
pub mod workflow_trigger;
#[cfg(not(target_arch = "wasm32"))]
pub mod workflows;
#[cfg(not(target_arch = "wasm32"))]
pub mod workspace;
use nsh_core::prelude::*;
use presenter::*;

pub fn with_ui_projection(method: &str, mut params: serde_json::Value) -> serde_json::Value {
    if params.get("fields").is_none()
        && matches!(
            method,
            "card.create"
                | "card.update"
                | "card.move"
                | "card.resolve"
                | "card.reopen"
                | "card.hold_auto_merge"
                | "card.restore"
                | "card.context.update"
                | "comment.add"
                | "comment.update"
                | "timeline.list"
        )
    {
        params["view"] = serde_json::json!("full");
    }
    params
}

pub(crate) fn routed_call(
    method: &str,
    params: serde_json::Value,
    active_project_id: Option<&str>,
) -> Result<serde_json::Value> {
    backend::call_routed(method, params, active_project_id)
}

pub(crate) fn call_all_hosts(
    method: &str,
    params: serde_json::Value,
) -> Vec<(String, Result<serde_json::Value>)> {
    backend::call_all_hosts(method, params)
}

pub(crate) fn merged_snapshot() -> Result<canban_types::Snapshot> {
    backend::merged_snapshot()
}

pub(crate) fn host_summaries() -> Vec<canban_types::HostSummary> {
    backend::host_summaries()
}

pub(crate) fn config_for_host(host_id: &str) -> canban_types::Config {
    backend::config_for_host(host_id)
}
#[native_module("canban/native")]
fn native(_: &mut Registry) {}

/// Host capabilities granted to the Mobile WebUI root (`canban:*` host calls on top of `all()`).
pub fn web_capabilities() -> nsh_core::access::Capabilities {
    let mut caps = nsh_core::access::Capabilities::all();
    caps.host = vec!["canban:*".into()];
    caps
}

/// Applies the Mobile WebUI `app_id` and explicit host capabilities to a [`nsh_core::element::Root`].
pub fn configure_web_root(root: nsh_core::element::Root) -> nsh_core::element::Root {
    root.app_id("dev.canban.web")
        .capabilities(web_capabilities())
}

#[cfg(target_arch = "wasm32")]
pub fn web_root() -> nsh_core::element::Root {
    configure_web_root(nsh_core::element::Root::of::<mobile::web_pair::CanbanWeb>())
}

#[cfg(not(target_arch = "wasm32"))]
#[component]
pub fn Canban() -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    workspace_root()
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn workspace_root() -> impl IntoElement {
    #[cfg(feature = "local-host")]
    startup::ready();
    let ui = Ui::new();
    #[cfg(feature = "local-host")]
    if let Some(boot) = startup::take_initial_bootstrap() {
        batch(move || {
            ui.apply_config(&boot.config);
            let restored = crate::projects::selection::restore(
                &boot.snapshot.projects,
                boot.saved_project.as_deref(),
            );
            ui.pending_remote_project.replace(
                crate::projects::selection::PendingRemoteRestore::from_bootstrap(
                    &boot.snapshot.projects,
                    boot.saved_project.as_deref(),
                    restored.as_deref(),
                ),
            );
            if let Some(id) = restored {
                ui.project.set(id);
            }
            ui.runtime_clock.set(canban_types::now());
            ui.accept_snapshot(boot.snapshot);
            ui.snapshot_ready.set(true);
        });
    }
    ui.backend_notice
        .set(ui.server_notice().unwrap_or_default());
    updates::restore(ui);
    links::install(ui);
    let mut draft_err_rx = drafts::persistence::subscribe_error_epoch();
    ui.spawn(async move {
        while draft_err_rx.changed().await.is_ok() {
            let Some(cur) = ui.draft_submit.draft_status.try_get() else {
                break;
            };
            let _ = ui.draft_submit.draft_status.try_set(cur.wrapping_add(1));
        }
    });
    commands::bindings(ui);
    utilities::init(ui);
    activity::init(ui);
    presence::init(ui);
    updates::init(ui);
    github::init(ui);
    github::filters::init(ui);
    chats::init(ui);
    reminders::init(ui);
    projects::selection::remember(ui);
    terminals::bindings(ui);
    let window = nsh_core::element::desktop::current_window();
    let in_terminals = computed(move || ui.page.get() == "terminals");
    effect(move || {
        if !in_terminals.get() {
            let mut attributes = nsh_core::desktop::WindowAttributes::default();
            attributes.title = Some("Canban — Human Context".into());
            window.set(attributes);
        }
    });
    frame::configure_window_chrome();
    refresh(ui);
    set_interval(std::time::Duration::from_secs(5), move || {
        let has_active_runtime = ui.snapshot.with_untracked(|s| {
            s.workflow_runs.iter().any(|r| {
                r.active()
                    && matches!(
                        r.state.as_str(),
                        "waiting_agent" | "running" | "waiting_script"
                    )
            }) || s.terminals.iter().any(|t| {
                matches!(
                    t.herdr_status(),
                    canban_types::HerdrStatus::Working
                        | canban_types::HerdrStatus::Starting
                        | canban_types::HerdrStatus::Blocked
                )
            })
        });
        if has_active_runtime {
            ui.runtime_clock.set(canban_types::now());
        }
    });
    let last_cfg_host = signal(String::from("local"));
    effect(move || {
        let page = ui.page.get();
        let _ = ui.project.get();
        let _ = ui.settings_host.get();
        if ui.is_backend_connected() {
            let target = ui.effective_config_host();
            ui.apply_config(&ui.config_for_host(&target));
            if last_cfg_host.get_untracked() != target {
                last_cfg_host.set(target);
                ui.catalog_sync.catalog.set(serde_json::Value::Null);
                if page == "settings" || page == "agent-setup" {
                    runtimes_setup::refresh_catalog(ui);
                }
            }
        }
    });
    review::init(ui);
    if let Some(mut events_rx) = ui.subscribe_backend() {
        ui.spawn(async move {
            while let Some(first) = events_rx.recv().await {
                let mut events = vec![first];
                while let Ok(more) = events_rx.try_recv() {
                    events.push(more);
                }
                handle_backend_events(ui, events);
            }
        });
    }
    frame::screen(ui)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BackendRefreshAction {
    #[default]
    None,
    Runtime,
    Full,
}

#[derive(Clone, Debug)]
pub struct ChatDeltaPush {
    pub host_id: String,
    pub thread_id: String,
    pub patch: Option<serde_json::Value>,
    pub message: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatOutboxAppliedPush {
    pub host_id: String,
    pub thread_id: String,
    pub request_key: String,
    pub assistant_message_id: Option<String>,
    pub native_steer: bool,
    pub user_message_sequence: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatOutboxFailedPush {
    pub host_id: String,
    pub thread_id: String,
    pub request_key: String,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrchestrationDeltaPush {
    pub host_id: String,
    pub seq: u64,
    pub thread_id: String,
    pub swarm_id: Option<String>,
    pub run_id: Option<String>,
    pub board_head_seq: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct BackendEventPlan {
    pub local_update_pushes: Vec<serde_json::Value>,
    pub local_utility_pushes: Vec<serde_json::Value>,
    pub usage_pushes: Vec<(String, serde_json::Value)>,
    pub chat_deltas: Vec<ChatDeltaPush>,
    pub chat_outbox_applied: Vec<ChatOutboxAppliedPush>,
    pub chat_outbox_failed: Vec<ChatOutboxFailedPush>,
    pub orchestration_deltas: Vec<OrchestrationDeltaPush>,
    pub host_events: Vec<backend::BackendEvent>,
    pub refresh_hosts: bool,
    pub notification_resync: bool,
    pub refresh_local_side_channels: bool,
    pub usage_resync_hosts: Vec<String>,
    pub acp_runtimes_hosts: Vec<String>,
    pub bump_github_epoch: bool,
    pub bump_chat_epoch: bool,
    pub chat_resync_hosts: Vec<String>,
    pub bump_env_sync_epoch: bool,
    pub refresh_action: BackendRefreshAction,
}

pub fn is_runtime_only_event_batch(events: &[backend::BackendEvent]) -> bool {
    let mut has_runtime_topic = false;
    for ev in events {
        match ev.app_event() {
            Some(canban_types::AppEvent::Changed {
                topic: "terminals" | "reclaim",
                ..
            }) => {
                has_runtime_topic = true;
            }
            Some(canban_types::AppEvent::Changed {
                topic: "acp_runtimes" | "global_env_sync",
                ..
            }) => {}
            _ => return false,
        }
    }
    has_runtime_topic
}

pub fn plan_backend_events(
    events: Vec<backend::BackendEvent>,
    snapshot_ready: bool,
) -> BackendEventPlan {
    let mut plan = BackendEventPlan::default();
    for ev in events {
        match ev {
            backend::BackendEvent::UpdateChanged { host_id, state } => {
                if host_id == "local" {
                    plan.local_update_pushes.push(state);
                }
            }
            backend::BackendEvent::UtilitiesChanged { host_id, state } => {
                if host_id == "local" {
                    plan.local_utility_pushes.push(state);
                }
            }
            backend::BackendEvent::UsageChanged { host_id, state } => {
                plan.usage_pushes.push((host_id, state));
            }
            backend::BackendEvent::HerdrInstall { .. } => {}
            backend::BackendEvent::ChatDelta {
                host_id,
                thread_id,
                patch,
                message,
            } => {
                plan.chat_deltas.push(ChatDeltaPush {
                    host_id,
                    thread_id,
                    patch,
                    message,
                });
            }
            backend::BackendEvent::ChatOutboxApplied {
                host_id,
                thread_id,
                request_key,
                assistant_message_id,
                native_steer,
                user_message_sequence,
            } => {
                plan.chat_outbox_applied.push(ChatOutboxAppliedPush {
                    host_id,
                    thread_id,
                    request_key,
                    assistant_message_id,
                    native_steer,
                    user_message_sequence,
                });
            }
            backend::BackendEvent::ChatOutboxFailed {
                host_id,
                thread_id,
                request_key,
                error,
            } => {
                plan.chat_outbox_failed.push(ChatOutboxFailedPush {
                    host_id,
                    thread_id,
                    request_key,
                    error,
                });
            }
            backend::BackendEvent::OrchestrationDelta {
                host_id,
                seq,
                thread_id,
                swarm_id,
                run_id,
                board_head_seq,
            } => {
                plan.orchestration_deltas.push(OrchestrationDeltaPush {
                    host_id,
                    seq,
                    thread_id,
                    swarm_id,
                    run_id,
                    board_head_seq,
                });
            }
            backend::BackendEvent::HostStatusChanged => {
                plan.refresh_hosts = true;
            }
            ev @ backend::BackendEvent::Host { .. } => {
                plan.host_events.push(ev);
            }
        }
    }
    if plan.host_events.is_empty() {
        return plan;
    }
    plan.notification_resync = plan.host_events.iter().any(|e| {
        matches!(
            e.app_event(),
            Some(canban_types::AppEvent::Changed {
                topic: "resync",
                ..
            })
        )
    });
    plan.refresh_local_side_channels = plan.host_events.iter().any(|e| {
        e.host_id() == "local"
            && matches!(
                e.app_event(),
                Some(canban_types::AppEvent::Changed {
                    topic: "resync",
                    ..
                })
            )
    });
    for e in &plan.host_events {
        if matches!(
            e.app_event(),
            Some(canban_types::AppEvent::Changed {
                topic: "resync",
                ..
            })
        ) {
            let hid = e.host_id();
            if !hid.is_empty() && !plan.usage_resync_hosts.iter().any(|h| h == hid) {
                plan.usage_resync_hosts.push(hid.to_owned());
            }
        }
        if matches!(
            e.app_event(),
            Some(canban_types::AppEvent::Changed {
                topic: "acp_runtimes",
                ..
            })
        ) {
            let hid = e.host_id();
            let target = if hid.is_empty() { "local" } else { hid };
            if !plan.acp_runtimes_hosts.iter().any(|h| h == target) {
                plan.acp_runtimes_hosts.push(target.to_owned());
            }
        }
    }
    plan.bump_github_epoch = plan.host_events.iter().any(|e| {
        matches!(
            e.app_event(),
            Some(canban_types::AppEvent::Changed {
                topic: "github" | "resync",
                ..
            })
        )
    });
    plan.bump_chat_epoch = plan.host_events.iter().any(|e| {
        matches!(
            e.app_event(),
            Some(canban_types::AppEvent::Changed {
                topic: "chat" | "resync",
                ..
            })
        )
    });
    for e in &plan.host_events {
        if matches!(
            e.app_event(),
            Some(canban_types::AppEvent::Changed {
                topic: "resync",
                ..
            })
        ) {
            let hid = e.host_id();
            let target = if hid.is_empty() { "local" } else { hid };
            if !plan.chat_resync_hosts.iter().any(|h| h == target) {
                plan.chat_resync_hosts.push(target.to_owned());
            }
        }
    }
    plan.bump_env_sync_epoch = plan.host_events.iter().any(|e| {
        matches!(
            e.app_event(),
            Some(canban_types::AppEvent::Changed {
                topic: "global_env_sync" | "configuration" | "host" | "resync",
                ..
            })
        )
    });
    let no_snapshot_refresh_only = plan.host_events.iter().all(|e| {
        matches!(
            e.app_event(),
            Some(canban_types::AppEvent::Changed {
                topic: "global_env_sync" | "acp_runtimes",
                ..
            })
        )
    });
    if !no_snapshot_refresh_only {
        plan.refresh_action = if snapshot_ready && is_runtime_only_event_batch(&plan.host_events) {
            BackendRefreshAction::Runtime
        } else {
            BackendRefreshAction::Full
        };
    }
    plan
}

pub fn handle_backend_events(ui: Ui, events: Vec<backend::BackendEvent>) {
    let Some(snapshot_ready) = ui.snapshot_ready.try_get() else {
        return;
    };
    let plan = plan_backend_events(events, snapshot_ready);
    #[cfg(not(target_arch = "wasm32"))]
    for state in plan.local_update_pushes {
        updates::apply_push(ui, state);
    }
    for state in plan.local_utility_pushes {
        utilities::apply_push(ui, state);
    }
    if plan.refresh_hosts {
        let summaries = ui.host_summaries();
        if !summaries.is_empty() {
            ui.apply_hosts(summaries);
        }
    }
    for (host_id, state) in plan.usage_pushes {
        utilities::apply_usage_push(ui, &host_id, state);
    }
    for delta in plan.chat_deltas {
        chats::state::apply_chat_delta_event(
            ui,
            &delta.host_id,
            &delta.thread_id,
            delta.patch,
            delta.message,
        );
    }
    for applied in plan.chat_outbox_applied {
        chats::turn_engine::apply_chat_outbox_applied(
            ui,
            &applied.host_id,
            &applied.thread_id,
            &applied.request_key,
            applied.assistant_message_id,
            applied.native_steer,
            applied.user_message_sequence,
        );
    }
    for failed in plan.chat_outbox_failed {
        chats::turn_engine::apply_chat_outbox_failed(
            ui,
            &failed.host_id,
            &failed.thread_id,
            &failed.request_key,
            &failed.error,
        );
    }
    for delta in plan.orchestration_deltas {
        chats::orchestration::apply_orchestration_delta(
            ui,
            &delta.host_id,
            delta.seq,
            &delta.thread_id,
            delta.swarm_id.as_deref(),
            delta.run_id.as_deref(),
            delta.board_head_seq,
        );
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(other) = ui.other_visible_pane() {
            chats::orchestration::apply_orchestration_delta(
                other,
                &delta.host_id,
                delta.seq,
                &delta.thread_id,
                delta.swarm_id.as_deref(),
                delta.run_id.as_deref(),
                delta.board_head_seq,
            );
        }
    }
    if plan.host_events.is_empty() {
        return;
    }
    if plan.notification_resync {
        ui.notifications.resync.replace(true);
    }
    if plan.refresh_local_side_channels {
        #[cfg(not(target_arch = "wasm32"))]
        updates::refresh(ui);
        utilities::refresh(ui);
    }
    if !plan.usage_resync_hosts.is_empty() {
        let active_usage_host = untracked(|| utilities::host(ui));
        if plan
            .usage_resync_hosts
            .iter()
            .any(|h| utilities::should_apply_usage_push(&active_usage_host, h))
        {
            utilities::usage_resync(ui, active_usage_host);
        }
    }
    for host_id in plan.acp_runtimes_hosts {
        chats::state::refresh_acp_runtimes_for_host(ui, &host_id);
    }
    if plan.bump_github_epoch {
        ui.github.epoch.update(|v| *v += 1);
    }
    if plan.bump_chat_epoch {
        ui.chats.epoch.update(|v| *v = v.wrapping_add(1));
    }
    if !plan.chat_resync_hosts.is_empty() {
        let hosts = plan.chat_resync_hosts;
        if matches!(plan.refresh_action, BackendRefreshAction::Full) {
            let _ = ui.chats.sync_cursors.pending_resync_hosts.try_with(|set| {
                for hid in hosts {
                    set.insert(hid);
                }
            });
        } else {
            ui.chats.sync_cursors.resync_epochs.update(|map| {
                for hid in hosts {
                    let entry = map.entry(hid).or_insert(0);
                    *entry = entry.wrapping_add(1);
                }
            });
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    review::handle_host_events(ui, &plan.host_events);
    #[cfg(target_arch = "wasm32")]
    if plan.host_events.iter().any(|e| {
        matches!(
            e.app_event(),
            Some(canban_types::AppEvent::Changed {
                topic: "resync" | "review",
                ..
            })
        )
    }) {
        ui.review_state.read_cache.with(|cache| {
            cache.invalidate_scope("local", None);
        });
    }
    if plan.bump_env_sync_epoch {
        ui.sync_state.env_sync_epoch.update(|v| *v += 1);
    }
    match plan.refresh_action {
        BackendRefreshAction::None => {}
        BackendRefreshAction::Runtime => refresh_runtime(ui),
        BackendRefreshAction::Full => refresh(ui),
    }
}

#[cfg(feature = "local-host")]
pub fn run() -> Result<()> {
    platform::init_host(vec![nsh_base::registry(), registry()]);
    let mut session = None;
    let mut ran_window = false;
    let result = (|| {
        session = startup::prepare()?;
        run_application(&mut ran_window)
    })();
    if let Err(error) = &result
        && !ran_window
    {
        startup::show(error);
    }
    drop(session);
    result
}

#[cfg(feature = "local-host")]
fn run_application(ran_window: &mut bool) -> Result<()> {
    let home = canban_app_server::default_home()?;
    let cli = std::env::current_exe()?.with_file_name("canban");
    anyhow::ensure!(
        cli.exists(),
        "Build the Agent CLI first: mise exec -- cargo build -p canban-cli"
    );
    let app_id = startup::app_id()?;
    let manual_recovery = canban_updater::handoff::journal(&home).map_or_else(
        |_| home.join("updates/install.json").exists(),
        |j| j.phase == "manual_recovery",
    );
    *ran_window = true;
    let ok = if manual_recovery {
        platform::run_root::<updates::Recovery>(app_id, "Canban — Human Context", (1360, 900))
    } else {
        platform::run_root::<startup::Bootstrap>(app_id, "Canban — Human Context", (1360, 900))
    };
    github::filters::flush();
    drafts::persistence::flush();
    presence::clear_blocking();
    if startup::fatal_exit() {
        anyhow::bail!("Canban startup failed");
    }
    if !ok {
        anyhow::bail!("Native application exited with an error");
    }
    Ok(())
}
