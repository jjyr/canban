//! Mobile WebUI root (`CanbanWeb`) and flat Pairing screen (`#[cfg(target_arch = "wasm32")]`).

#![cfg(target_arch = "wasm32")]

use super::{
    DeepLinkTarget, MobileState,
    chrome::{mobile_button, mobile_field},
};
use crate::{
    backend_web,
    presenter::Ui,
    web_engine::{STARTUP_AUTH_RECONNECT_HINT_MS, StartupAuthDecision, StartupAuthMachine},
};
use canban_ui_kit::{tokens::*, *};
use nsh_core::{platform::Lifecycle, prelude::*};
use std::time::Duration;
use tokio::sync::mpsc::unbounded_channel;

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
    let startup_reconnecting = signal(false);
    let code_input = signal(String::new());
    let busy = signal(false);
    let error = signal(String::new());
    let pending_deep_link: Signal<Option<DeepLinkTarget>> = signal(None);

    let (retry_tx, mut retry_rx) = unbounded_channel::<()>();

    let ui = Ui::new();
    ui.set_mobile_shell(true);
    let state = MobileState::new();
    backend_web::install_root_owner();
    crate::links::install(ui);
    crate::utilities::init(ui);
    crate::github::init(ui);
    backend_web::init_ws_signals();
    crate::projects::selection::remember(ui);
    backend_web::install_push_bridge();

    // Forward WebSocket / network recovery ticks into `Ui::reconnect_epoch` so
    // `selection::remember`, chat/diff views, and transient recovery hooks react cleanly.
    let last_ws_reconnect_epoch = stored(untracked(backend_web::reconnect_epoch));
    effect(move || {
        let cur = backend_web::reconnect_epoch();
        if cur != last_ws_reconnect_epoch.replace(cur) && cur > 0 {
            ui.bump_reconnect_epoch();
        }
    });

    let hydrate_cached_snapshot = move |snapshot: canban_types::Snapshot| {
        let saved_project = ui
            .utility
            .with_untracked(|u| u["preferences"]["last_project"].as_str().map(str::to_owned));
        let summaries = ui.host_summaries();
        batch(move || {
            if ui.project.get_untracked().is_empty()
                && let Some(id) = crate::projects::selection::restore(
                    &snapshot.projects,
                    saved_project.as_deref(),
                )
            {
                ui.project.set(id);
            }
            if !summaries.is_empty() {
                ui.apply_hosts(summaries);
            }
            ui.accept_snapshot(snapshot);
            ui.runtime_clock.set(ui.now_ms());
            ui.snapshot_ready.set(true);
        });
    };

    // Hydrate already-mounted Chat/Card/Diff views immediately when async IndexedDB / storage
    // finishes loading `read_cache` or `last_server_snapshot`.
    let last_cache_hydrated_epoch = stored(untracked(backend_web::cache_hydrated_epoch));
    effect(move || {
        let cur = backend_web::cache_hydrated_epoch();
        if cur == last_cache_hydrated_epoch.replace(cur) || cur == 0 {
            return;
        }
        if phase.get_untracked() != AuthPhase::Authenticated {
            return;
        }
        if !ui.snapshot_ready.get_untracked()
            && let Some(snap) = backend_web::projected_snapshot()
        {
            hydrate_cached_snapshot(snap);
        }
        ui.chats.epoch.update(|v| *v = v.wrapping_add(1));
        ui.review_request.update(|v| *v = v.wrapping_add(1));
        let open_card = ui.card.get_untracked();
        if !open_card.is_empty() {
            ui.ensure_card_timeline(open_card);
        }
    });

    // Pre-load device-local web preferences immediately on mount so even the Pairing
    // screen renders with the user's saved theme.
    ui.spawn(async move {
        let prefs = backend_web::preload_preferences().await;
        crate::utilities::apply_push(ui, prefs);
    });

    // Return to Pairing screen if any RPC reports 401 Unauthorized or WS closes with 4401.
    backend_web::set_on_unauthorized(move || {
        let _ = phase.try_set(AuthPhase::Unauthenticated);
        let _ = startup_reconnecting.try_set(false);
        let _ = busy.try_set(false);
        let _ = ui.project.try_set(String::new());
        let _ = ui.snapshot_ready.try_set(false);
        ui.pending_remote_project.replace(None);
        let _ = state.board_stage.try_set(String::new());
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

    // Apply any queued deep-link once authenticated, waiting for `ui.snapshot_ready` for
    // both card links and action-only links so project/stage resolution never races cold boot.
    effect(move || {
        if phase.get() != AuthPhase::Authenticated {
            return;
        }
        let Some(target) = pending_deep_link.get() else {
            return;
        };
        let needs_snapshot =
            target.card_id.is_some() || (target.thread_id.is_none() && target.action_id.is_some());
        if needs_snapshot && !ui.snapshot_ready.get() {
            return;
        }
        pending_deep_link.set(None);
        state.navigate_deep_link(ui, target);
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
        let has_active_runtime = ui.snapshot.with_untracked(|snap| {
            snap.workflow_runs.iter().any(|r| {
                r.active()
                    && matches!(
                        r.state.as_str(),
                        "waiting_agent" | "running" | "waiting_script"
                    )
            }) || snap.acp_sessions.iter().any(|a| a.state.is_active())
        });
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
            // Let `on_foreground()` verify WS liveness (or reconnect) and emit `resync`
            // once connectivity is live rather than firing a doomed immediate HTTP refresh.
            backend_web::on_foreground();
        } else if !active && was == Lifecycle::Active {
            backend_web::send_presence(false);
        }
    });

    let enter_authenticated = move || {
        let _ = startup_reconnecting.try_set(false);
        if !phase.try_set(AuthPhase::Authenticated) {
            return;
        }
        backend_web::connect_events();
        backend_web::request_push_status();
        crate::utilities::refresh(ui);
        crate::presenter::refresh(ui);
    };

    // Startup auth check with automatic backoff retry on transient errors + optional `?pair=<code>`
    // auto-submit + initial deep-link parsing. Transitions to `Unauthenticated` ONLY on definite
    // `authenticated == false` or `401 Unauthorized` (never on transient network/5xx blips).
    let retry_tx_hint = retry_tx.clone();
    ui.spawn(async move {
        if let Some(initial_url) = backend_web::current_app_url().await
            && let Some(target) = DeepLinkTarget::parse_url(&initial_url)
        {
            let _ = pending_deep_link.try_set(Some(target));
        }
        let pair_code = backend_web::current_pair_query_param().await;

        struct CancelTimerOnDrop(Option<Spawned<()>>);
        impl Drop for CancelTimerOnDrop {
            fn drop(&mut self) {
                if let Some(h) = self.0.take() {
                    h.cancel();
                }
            }
        }

        // Instant cache-first offline cold boot: if a cached session exists locally, immediately
        // enter `AuthPhase::Authenticated` and hydrate `ui.snapshot` from persisted IDB snapshot
        // at t=0ms, then verify `/api/auth/session` (using prefetched auth) asynchronously in the
        // background without blocking the user on a full-screen "Connecting…" trap.
        if let Some((_cached_session, cached_snapshot)) =
            backend_web::bootstrap_cached_session().await
        {
            if let Some(snap) = cached_snapshot {
                hydrate_cached_snapshot(snap);
            }
            enter_authenticated();

            let mut machine = StartupAuthMachine::new(backend_web::now_ms());
            loop {
                if phase.try_get() != Some(AuthPhase::Authenticated) {
                    return;
                }
                let res = backend_web::verify_auth_session_background_typed().await;
                if phase.try_get() != Some(AuthPhase::Authenticated) {
                    return;
                }
                match machine.on_result(&res, backend_web::now_ms()) {
                    StartupAuthDecision::Authenticated(_) => {
                        if pair_code.is_some() {
                            backend_web::clear_pair_query_param();
                        }
                        backend_web::flush_outbox();
                        crate::presenter::refresh(ui);
                        return;
                    }
                    StartupAuthDecision::Unauthenticated => {
                        backend_web::revoke_local_session();
                        break;
                    }
                    StartupAuthDecision::UnauthenticatedWithError(msg) => {
                        let _ = error.try_set(msg);
                        backend_web::revoke_local_session();
                        break;
                    }
                    StartupAuthDecision::RetryAfter { delay_ms, .. } => {
                        // Stay in `AuthPhase::Authenticated` working offline on cached data
                        // while retrying session verification silently in the background.
                        let tx_wake = retry_tx_hint.clone();
                        let wait_timer = CancelTimerOnDrop(Some(set_timeout(
                            Duration::from_millis(delay_ms),
                            move || {
                                let _ = tx_wake.send(());
                            },
                        )));
                        let _ = retry_rx.recv().await;
                        while retry_rx.try_recv().is_ok() {}
                        drop(wait_timer);
                    }
                }
            }
        } else {
            let mut machine = StartupAuthMachine::new(backend_web::now_ms());
            let hint_timer = CancelTimerOnDrop(Some(set_timeout(
                Duration::from_millis(STARTUP_AUTH_RECONNECT_HINT_MS),
                move || {
                    if phase.try_get() == Some(AuthPhase::Checking) {
                        let _ = startup_reconnecting.try_set(true);
                    }
                },
            )));

            loop {
                let res = backend_web::auth_session_typed().await;
                match machine.on_result(&res, backend_web::now_ms()) {
                    StartupAuthDecision::Authenticated(_) => {
                        drop(hint_timer);
                        if pair_code.is_some() {
                            backend_web::clear_pair_query_param();
                        }
                        enter_authenticated();
                        return;
                    }
                    StartupAuthDecision::Unauthenticated => {
                        drop(hint_timer);
                        break;
                    }
                    StartupAuthDecision::UnauthenticatedWithError(msg) => {
                        drop(hint_timer);
                        let _ = error.try_set(msg);
                        break;
                    }
                    StartupAuthDecision::RetryAfter {
                        delay_ms,
                        show_hint,
                    } => {
                        if show_hint {
                            let _ = startup_reconnecting.try_set(true);
                        }
                        let tx_wake = retry_tx_hint.clone();
                        let wait_timer = CancelTimerOnDrop(Some(set_timeout(
                            Duration::from_millis(delay_ms),
                            move || {
                                let _ = tx_wake.send(());
                            },
                        )));
                        // Wait for either backoff timer or manual "Retry" button press; dropping
                        // `wait_timer` cancels the underlying `Spawned` task via `.cancel()`.
                        let _ = retry_rx.recv().await;
                        while retry_rx.try_recv().is_ok() {}
                        drop(wait_timer);
                    }
                }
            }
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

        let _ = startup_reconnecting.try_set(false);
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
                AuthPhase::Checking => {
                    let retry_tx_btn = retry_tx.clone();
                    view()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .gap_3()
                        .bg(BACKGROUND)
                        .child(
                            text(move || -> SharedString {
                                if startup_reconnecting.get() {
                                    "Reconnecting…".into()
                                } else {
                                    "Connecting…".into()
                                }
                            })
                            .text_size(px(14.))
                            .text_color(MUTED),
                        )
                        .child(when(
                            move || startup_reconnecting.get(),
                            move || {
                                let tx = retry_tx_btn.clone();
                                view().w(px(120.)).child(mobile_button(
                                    "Retry",
                                    Variant::Secondary,
                                    move |_: &()| {
                                        let _ = tx.send(());
                                    },
                                ))
                            },
                        ))
                        .into_element()
                }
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
