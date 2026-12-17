//! Mobile WebUI root (`CanbanWeb`) and flat Pairing screen (`#[cfg(target_arch = "wasm32")]`).

#![cfg(target_arch = "wasm32")]

use super::{
    DeepLinkTarget, MobileState,
    chrome::{mobile_button, mobile_field},
};
use crate::{backend_web, presenter::Ui};
use canban_ui_kit::{tokens::*, *};
use nsh_core::{platform::Lifecycle, prelude::*};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuthPhase {
    Checking,
    Unauthenticated,
    Authenticated,
}

#[component]
pub fn CanbanWeb() -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let phase = signal(AuthPhase::Checking);
    let code_input = signal(String::new());
    let busy = signal(false);
    let error = signal(String::new());
    let pending_deep_link: Signal<Option<DeepLinkTarget>> = signal(None);

    let ui = Ui::new();
    let state = MobileState::new();
    crate::links::install(ui);
    crate::utilities::init(ui);
    crate::github::init(ui);
    backend_web::init_ws_signals();
    backend_web::install_push_bridge();

    // Return to Pairing screen if any RPC reports 401 Unauthorized.
    backend_web::set_on_unauthorized(move || {
        let _ = phase.try_set(AuthPhase::Unauthenticated);
        let _ = busy.try_set(false);
    });

    // Live ServiceWorker push notification deep-link navigation (`canban:navigate`).
    backend_web::set_on_navigate(move |url| {
        if let Some(target) = DeepLinkTarget::parse_url(&url) {
            if phase.get_untracked() == AuthPhase::Authenticated {
                state.navigate_deep_link(ui, target);
                crate::presenter::refresh(ui);
            } else {
                let _ = pending_deep_link.try_set(Some(target));
            }
        }
    });

    // Apply any queued deep-link once authenticated (waiting for snapshot only for action-only links).
    effect(move || {
        if phase.get() != AuthPhase::Authenticated {
            return;
        }
        let Some(target) = pending_deep_link.get() else {
            return;
        };
        let needs_snapshot =
            target.thread_id.is_none() && target.card_id.is_none() && target.action_id.is_some();
        if needs_snapshot {
            let ready = ui.snapshot.with(|s| {
                !s.pending_actions.is_empty() || !s.bots.is_empty() || !s.projects.is_empty()
            });
            if !ready {
                return;
            }
        }
        pending_deep_link.set(None);
        state.navigate_deep_link(ui, target);
    });

    // Seed project selection once snapshots arrive.
    effect(move || {
        if ui.project.get_untracked().is_empty()
            && let Some(pid) = ui
                .snapshot
                .with(|s| s.projects.first().map(|p| p.id.clone()))
        {
            ui.project.set(pid);
        }
    });

    if let Some(mut events_rx) = ui.subscribe_backend() {
        ui.spawn(async move {
            while let Some(first) = events_rx.recv().await {
                let mut events = vec![first];
                while let Ok(more) = events_rx.try_recv() {
                    events.push(more);
                }
                crate::handle_backend_events(ui, events);
            }
        });
    }

    let runtime_timer = set_interval(Duration::from_secs(5), move || {
        if phase.try_get() != Some(AuthPhase::Authenticated) {
            return;
        }
        let Some(snap) = ui.snapshot.try_get() else {
            return;
        };
        let has_active_runtime = snap.workflow_runs.iter().any(|r| {
            r.active()
                && matches!(
                    r.state.as_str(),
                    "waiting_agent" | "running" | "waiting_script"
                )
        }) || snap.acp_sessions.iter().any(|a| a.state.is_active());
        if has_active_runtime {
            let _ = ui.runtime_clock.try_set(ui.now_ms());
        }
    });
    cleanup(move || drop(runtime_timer));

    // Presence heartbeat + lifecycle transitions.
    let presence_timer = set_interval(Duration::from_secs(25), move || {
        if phase.try_get() == Some(AuthPhase::Authenticated) {
            backend_web::send_presence(untracked(lifecycle) == Lifecycle::Active);
        }
    });
    cleanup(move || drop(presence_timer));

    let prev_lifecycle = stored(untracked(lifecycle));
    effect(move || {
        let cur = lifecycle();
        let was = prev_lifecycle.replace(cur);
        if phase.get_untracked() != AuthPhase::Authenticated {
            return;
        }
        let active = cur == Lifecycle::Active;
        if active && was != Lifecycle::Active {
            backend_web::on_foreground();
            crate::presenter::refresh(ui);
        } else if !active && was == Lifecycle::Active {
            backend_web::send_presence(false);
        }
    });

    let enter_authenticated = move || {
        if !phase.try_set(AuthPhase::Authenticated) {
            return;
        }
        backend_web::connect_events();
        backend_web::request_push_status();
        crate::presenter::refresh(ui);
    };

    // Startup auth check + optional `?pair=<code>` auto-submit + initial deep-link parsing.
    ui.spawn(async move {
        if let Some(initial_url) = backend_web::current_app_url().await
            && let Some(target) = DeepLinkTarget::parse_url(&initial_url)
        {
            let _ = pending_deep_link.try_set(Some(target));
        }
        let pair_code = backend_web::current_pair_query_param().await;
        match backend_web::auth_session().await {
            Ok(session) if session.authenticated => {
                if pair_code.is_some() {
                    backend_web::clear_pair_query_param();
                }
                enter_authenticated();
                return;
            }
            _ => {}
        }

        if let Some(code) = pair_code {
            let _ = code_input.try_set(code.clone());
            let _ = busy.try_set(true);
            match backend_web::auth_pair(&code, "Mobile Web").await {
                Ok(session) if session.authenticated => {
                    backend_web::clear_pair_query_param();
                    let _ = busy.try_set(false);
                    let _ = error.try_set(String::new());
                    enter_authenticated();
                    return;
                }
                Ok(_) => {
                    let _ = busy.try_set(false);
                    let _ = error.try_set("Pairing failed".into());
                }
                Err(err) => {
                    let _ = busy.try_set(false);
                    let _ = error.try_set(err.to_string());
                }
            }
        }

        let _ = phase.try_set(AuthPhase::Unauthenticated);
    });

    let submit_pair = move || {
        if busy.try_get() == Some(true) {
            return;
        }
        let Some(code) = code_input.try_get().map(|s| s.trim().to_owned()) else {
            return;
        };
        if code.is_empty() {
            let _ = error.try_set("Pairing code required".into());
            return;
        }
        let _ = busy.try_set(true);
        let _ = error.try_set(String::new());
        ui.spawn(async move {
            match backend_web::auth_pair(&code, "Mobile Web").await {
                Ok(session) if session.authenticated => {
                    backend_web::clear_pair_query_param();
                    let _ = busy.try_set(false);
                    let _ = code_input.try_set(String::new());
                    let _ = error.try_set(String::new());
                    enter_authenticated();
                }
                Ok(_) => {
                    let _ = busy.try_set(false);
                    let _ = error.try_set("Pairing failed".into());
                }
                Err(err) => {
                    let _ = busy.try_set(false);
                    let _ = error.try_set(err.to_string());
                }
            }
        });
    };

    view()
        .size_full()
        .bg(BACKGROUND)
        .child(dynamic(move || -> AnyElement {
            match phase.get() {
                AuthPhase::Checking => view()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .bg(BACKGROUND)
                    .child(text("Connecting…").text_size(px(14.)).text_color(MUTED))
                    .into_element(),
                AuthPhase::Unauthenticated => {
                    let submit_btn = submit_pair;
                    let submit_enter = submit_pair;
                    view()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .px_6()
                        .bg(BACKGROUND)
                        .child(
                            view()
                                .w_full()
                                .max_w(px(360.))
                                .gap_4()
                                .child(
                                    text("Canban")
                                        .text_size(px(24.))
                                        .font_weight(FontWeight::BOLD)
                                        .letter_spacing(px(-0.4))
                                        .text_color(TEXT),
                                )
                                .child(
                                    mobile_field(code_input, "Pairing code")
                                        .on_submit(move |_: &str| submit_enter()),
                                )
                                .child(when(
                                    move || !error.with(String::is_empty),
                                    move || {
                                        text(move || error.get())
                                            .text_size(px(13.))
                                            .text_color(DANGER)
                                    },
                                ))
                                .child(
                                    mobile_button(
                                        move || -> SharedString {
                                            if busy.get() {
                                                "Connecting…".into()
                                            } else {
                                                "Connect".into()
                                            }
                                        },
                                        Variant::Primary,
                                        move |_: &()| submit_btn(),
                                    )
                                    .disabled(move || busy.get()),
                                ),
                        )
                        .into_element()
                }
                AuthPhase::Authenticated => super::screen(ui, state).into_element(),
            }
        }))
}
