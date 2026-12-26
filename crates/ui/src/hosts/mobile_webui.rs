//! Mobile WebUI hosting controls, pairing code & QR code generation, Tailscale Serve,
//! and Cloudflare Tunnel configuration (`mobile_webui_section`).

use super::{open_host_settings, settings::format_relative_age};
use crate::presenter::*;
use canban_types::*;
#[cfg(not(target_arch = "wasm32"))]
use canban_ui_kit::tokens::*;
#[cfg(not(target_arch = "wasm32"))]
use canban_ui_kit::*;
#[cfg(not(target_arch = "wasm32"))]
use nsh_core::element::ImageSrc;
use nsh_core::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use serde_json::json;
use std::time::Duration;

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct WebPairCodeState {
    code: String,
    expires_at: u64,
    created_at_host_ms: u64,
}

#[cfg(not(target_arch = "wasm32"))]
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

#[cfg(not(target_arch = "wasm32"))]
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

#[cfg(not(target_arch = "wasm32"))]
const CF_SETUP_GUIDE_URL: &str = "https://github.com/jjyr/canban/blob/main/docs/mobile-web.md#3-cloudflare-named-tunnel-mobile-webui";
#[cfg(not(target_arch = "wasm32"))]
const CF_INSTALL_URL: &str =
    "https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/";
#[cfg(not(target_arch = "wasm32"))]
const CF_DASHBOARD_URL: &str = "https://one.dash.cloudflare.com/";

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WebUrlSource {
    Cloudflare,
    Tailscale,
}

#[cfg(not(target_arch = "wasm32"))]
fn open_external_url(ui: Ui, url: &'static str) {
    if !ui.has_external_url_opener() && !crate::backend::is_connected() {
        ui.notify(format!("Fixture: opens {url}"));
        return;
    }
    ui.open_external_url_with_error(url.to_owned(), "Could not open link in browser");
}

#[cfg(not(target_arch = "wasm32"))]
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

#[cfg(not(target_arch = "wasm32"))]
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

#[cfg(not(target_arch = "wasm32"))]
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

#[cfg(not(target_arch = "wasm32"))]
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

#[cfg(not(target_arch = "wasm32"))]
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

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy)]
struct HostWebRpcContext {
    ui: Ui,
    request_epoch: Signal<u64>,
    expected_epoch: u64,
    busy: Signal<bool>,
    err: Signal<Option<String>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl HostWebRpcContext {
    fn call(
        self,
        host_id: String,
        method: &'static str,
        mut params: serde_json::Value,
        on_ok: impl FnOnce(serde_json::Value) + 'static,
    ) {
        let Self {
            ui,
            request_epoch,
            expected_epoch,
            busy,
            err,
        } = self;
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
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn mobile_webui_section(ui: Ui, in_popover: bool) -> impl IntoElement {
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
        HostWebRpcContext {
            ui,
            request_epoch,
            expected_epoch: epoch,
            busy: pair_busy,
            err: web_err,
        }
        .call(host_id, "web.pair.create", json!({}), move |val| {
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
        });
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
            HostWebRpcContext {
                ui,
                request_epoch,
                expected_epoch: epoch,
                busy: web_busy,
                err: web_err,
            }
            .call(host_id, "web.server.start", params, move |val| {
                apply_status(val);
            });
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
        HostWebRpcContext {
            ui,
            request_epoch,
            expected_epoch: epoch,
            busy: web_busy,
            err: web_err,
        }
        .call(host_id, "web.server.stop", json!({}), move |val| {
            let _ = pair_open.try_set(false);
            let _ = pair_state.try_set(None);
            let _ = pair_baseline_ids.try_set(None);
            let _ = just_paired_label.try_set(None);
            apply_status(val);
        });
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
                            HostWebRpcContext {
                                ui,
                                request_epoch,
                                expected_epoch: epoch,
                                busy: web_busy,
                                err: web_err,
                            }
                            .call(
                                target_host,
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
