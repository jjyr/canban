//! Named DST scenario: `web_gateway_lifecycle`.
//!
//! Deterministically verifies the Mobile WebUI Gateway & Web Push lifecycle:
//! 1. Pairing & rate limiting: 5 wrong codes trigger a 60s lockout, advancing simulated clock
//!    61s unlocks exchange, and pairing codes are strictly single-use.
//! 2. Session verify, foreground presence, listing, and revocation (cascading push subscription
//!    deletion and rejecting subsequent verify/presence calls).
//! 3. VAPID public key generation + persistence across bounce, and SSRF / key-length validation
//!    on `web.push.subscribe`.
//! 4. Foreground presence suppression: `foreground: true` suppresses push delivery while
//!    `foreground: false` receives RFC 8291 `aes128gcm` + VAPID `Authorization` delivery.
//! 5. `410 Gone` immediate auto-pruning and 5-consecutive-`TransientError` pruning.
//! 6. Abrupt server crash + bounce recovery preserving `web_sessions`, surviving
//!    `web_push_subscriptions`, and persisted VAPID keys under SQLite integrity & quiescent
//!    invariants.
use std::{
    fs::OpenOptions,
    io::Read as _,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use canban_app_server::{WebGatewayController as _, WebPushSendOutcome};
use canban_exec::{CommandRunner, CommandSpec, ExecOutput, ShellEnvSnapshot};
use canban_types::{
    CloudflareTunnelState, FailpointAction, GLOBAL_PROJECT_ID, WebPushMessage,
    WebServerStartConfig, WebServerStatus,
};
use canban_ui::web_engine::{
    WEB_CHAT_CACHE_STORAGE_KEY, WEB_CHAT_OUTBOX_STORAGE_KEY, WEB_DEVICE_PREFS_STORAGE_KEY,
    WEB_SESSION_PREFS_STORAGE_KEY, WS_CLOSE_SESSION_REVOKED, WebRpcError,
};
use canban_web::{
    GatewayBackend, LiveWebGatewayController,
    cloudflare::{
        CloudflareExitStatus, CloudflareTunnelFactory, CloudflareTunnelHandle, normalize_public_url,
    },
    controller::load_persisted_config,
};
use flate2::read::GzDecoder;
use serde_json::{Value, json};

use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    web_push_fake::{TEST_AUTH_B64, TEST_P256DH_B64},
    web_sim::{SimWebEngineHandle, SimWebHost, SimWebStorage, SimWsClient, SimWsFrame},
    webui_sim::{SimWebWsClient, SimWsInbound},
    world::{
        PRIMARY_CLIENT, SIM_WEB_PORT, SimHttpRequest, SimWorld, SimWorldConfig, WEB_CLIENT_HOST,
        extract_session_cookie_token, run_with_world,
    },
};

const HOST: &str = "local-server";
const AUX_ASSETS_WEB_PORT: u16 = SIM_WEB_PORT + 10;
const AUX_KEEPALIVE_WEB_PORT: u16 = SIM_WEB_PORT + 11;

fn desktop_local_call(world: &mut SimWorld, method: &str, mut params: Value) -> Result<Value> {
    if let Some(obj) = params.as_object_mut() {
        obj.entry("host_id".to_owned()).or_insert(json!("local"));
    }
    world.client_call(method, params, None)
}

fn web_auth_session_check(world: &mut SimWorld, token: Option<&str>) -> Result<Value> {
    let authority = format!("{HOST}:{SIM_WEB_PORT}");
    let mut req = SimHttpRequest::get("/api/auth/session").with_header("Host", &authority);
    if let Some(tok) = token {
        req = req.with_cookie_token(tok);
    }
    let resp = world.web_http_request(HOST, req)?;
    ensure!(
        resp.status == 200,
        "GET /api/auth/session expected 200 OK, got {}",
        resp.status
    );
    resp.json()
}

pub fn run(seed: u64) -> Result<u64> {
    let cfg = SimWorldConfig::desktop_default(seed, "web_gateway_lifecycle");
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        let web_push = world
            .web_push(HOST)
            .context("SimWebPushTransport missing on local-server")?;

        // 1. Pairing & Rate Limiting + Single-Use (Desktop `web.pair.create` + cross-host
        //    `turmoil` HTTP `POST /api/auth/pair` from `"web-client"` to `local-server:SIM_WEB_PORT`)
        let pair_created =
            desktop_local_call(world, "web.pair.create", json!({ "ttl_secs": 300 }))?;
        let pair_code = pair_created["code"]
            .as_str()
            .context("web.pair.create missing code")?
            .to_owned();
        ensure!(
            pair_code.len() == 8,
            "expected 8-char pairing code, got '{pair_code}'"
        );

        for attempt in 1..=5u32 {
            let err = world
                .web_pair_exchange(HOST, &format!("ZZZZ{attempt:04}"), "Brute Force Probe")
                .expect_err("wrong pairing code must fail");
            let msg = format!("{err:#}");
            if attempt < 5 {
                ensure!(
                    msg.contains("401") && msg.contains("Invalid or expired pairing code"),
                    "attempt {attempt}: expected 401 invalid code error, got: {msg}"
                );
            } else {
                ensure!(
                    msg.contains("429") && msg.contains("Too many failed pairing attempts"),
                    "attempt 5: expected 429 60s lockout rate-limit error, got: {msg}"
                );
            }
        }

        // Valid code must still be rejected during the 60s lockout window.
        let locked_err = world
            .web_pair_exchange(HOST, &pair_code, "Locked Phone")
            .expect_err("valid code must be rejected while rate-limited");
        ensure!(
            format!("{locked_err:#}").contains("Too many failed pairing attempts"),
            "expected lockout error during cooldown, got: {locked_err:#}"
        );

        // Advance simulated clock 61s to clear lockout; valid code must now succeed.
        world.advance(Duration::from_secs(61))?;
        let (session_1_id, session_1_token) =
            world.web_pair_exchange(HOST, &pair_code, "iPhone Safari")?;
        ensure!(
            !session_1_token.is_empty(),
            "session token must be non-empty"
        );

        // Second replay of the same pairing code MUST fail (single-use).
        let replay_err = world
            .web_pair_exchange(HOST, &pair_code, "Replay Attacker")
            .expect_err("replayed pairing code must fail");
        ensure!(
            format!("{replay_err:#}").contains("Invalid or expired pairing code"),
            "expected invalid/expired error on code replay, got: {replay_err:#}"
        );
        world.hit("web_gateway.pairing_rate_limit_and_single_use");

        // 2. Session Verify (`GET /api/auth/session`), WS Presence, & Revocation (with cascading push deletion)
        let verified = web_auth_session_check(world, Some(&session_1_token))?;
        ensure!(
            verified["authenticated"].as_bool() == Some(true)
                && verified["session_id"].as_str() == Some(session_1_id.as_str()),
            "GET /api/auth/session should authenticate active session: {verified}"
        );

        let mut ws_session_1 = SimWebWsClient::connect(world, HOST, &session_1_token)?;
        ws_session_1.set_presence(true)?;
        world.wait_until(5_000, |w| {
            Ok(w.server(HOST)
                .is_some_and(|s| s.has_foreground_web_session_id(&session_1_id)))
        })?;

        // Attach a push subscription to session_1 over real cross-host `POST /api/rpc` so
        // revocation proves cascading deletion.
        let _ = world.web_rpc(
            HOST,
            &session_1_token,
            "web.push.subscribe",
            json!({
                "endpoint": "https://fcm.googleapis.com/fcm/send/revoke-cascade-1",
                "p256dh": TEST_P256DH_B64,
                "auth": TEST_AUTH_B64,
                "user_agent": "CanbanSim/1.0",
            }),
        )?;
        let status_before_revoke =
            world.web_rpc(HOST, &session_1_token, "web.push.status", json!({}))?;
        ensure!(
            status_before_revoke["subscribed_count"].as_u64() == Some(1),
            "expected 1 push subscription before revoke: {status_before_revoke}"
        );

        let listed = desktop_local_call(world, "web.session.list", json!({}))?;
        let sessions = listed["sessions"]
            .as_array()
            .context("web.session.list missing sessions array")?;
        ensure!(
            sessions
                .iter()
                .any(|s| s["id"].as_str() == Some(session_1_id.as_str())),
            "web.session.list must include active session {session_1_id}"
        );

        let revoked =
            desktop_local_call(world, "web.session.revoke", json!({ "id": session_1_id }))?;
        ensure!(
            revoked["revoked"].as_bool() == Some(true),
            "web.session.revoke must return revoked=true: {revoked}"
        );

        // Live WS for revoked session_1 must receive explicit 4401 Close frame over turmoil TCP!
        let mut ws_1_close: Option<u16> = None;
        world.wait_until(5_000, |_| {
            while let Some(ev) = ws_session_1.try_recv() {
                if let SimWsInbound::Closed(code) = ev {
                    ws_1_close = code;
                }
            }
            Ok(ws_1_close.is_some())
        })?;
        ensure!(
            ws_1_close == Some(WS_CLOSE_SESSION_REVOKED),
            "revoking session_1 must close active WS with 4401, got {ws_1_close:?}"
        );
        ws_session_1.close();

        // Revocation must delete the session's push subscriptions.
        let status_after_revoke = desktop_local_call(
            world,
            "web.push.status",
            json!({ "session_id": session_1_id }),
        )?;
        ensure!(
            status_after_revoke["subscribed_count"].as_u64() == Some(0),
            "revoking session must delete its push subscriptions: {status_after_revoke}"
        );

        // Subsequent session check & RPC on the revoked session must be rejected over turmoil HTTP.
        let verified_after = web_auth_session_check(world, Some(&session_1_token))?;
        ensure!(
            verified_after["authenticated"].as_bool() == Some(false),
            "revoked session must not verify as authenticated: {verified_after}"
        );
        let rpc_after = world.web_rpc(HOST, &session_1_token, "app.state", json!({}));
        ensure!(
            rpc_after.is_err(),
            "POST /api/rpc on revoked session must fail with 401"
        );
        world.hit("web_gateway.session_lifecycle_and_revocation");

        // 3. VAPID Public Key & SSRF / Key Validation (over real cross-host turmoil `POST /api/rpc`)
        // Pair two active sessions (A and B) first so WebUI RPCs authenticate with real cookies.
        let (session_a_id, session_a_token) = pair_new_session(world, "Phone A")?;
        let (session_b_id, session_b_token) = pair_new_session(world, "Phone B")?;

        let vapid_res = world.web_rpc(
            HOST,
            &session_a_token,
            "web.push.vapid_public_key",
            json!({}),
        )?;
        let vapid_public_key = vapid_res["public_key"]
            .as_str()
            .context("web.push.vapid_public_key missing public_key")?
            .to_owned();
        // Unpadded base64url of a 65-byte uncompressed P-256 key (`0x04 || X || Y`) is 87 chars
        // and always begins with 'B' (`0x04 >> 2 == 1`).
        ensure!(
            vapid_public_key.len() == 87 && vapid_public_key.starts_with('B'),
            "expected valid 65-byte base64url VAPID key (87 chars starting with 'B'), got len={} '{}'",
            vapid_public_key.len(),
            vapid_public_key
        );

        let rejected_endpoints = [
            "http://fcm.googleapis.com/fcm/send/insecure",
            "https://localhost/push/1",
            "https://127.0.0.1/push/2",
            "https://10.0.0.1/push/3",
            "https://192.168.1.1/push/4",
        ];
        for bad_ep in rejected_endpoints {
            let err = world.web_rpc(
                HOST,
                &session_a_token,
                "web.push.subscribe",
                json!({
                    "endpoint": bad_ep,
                    "p256dh": TEST_P256DH_B64,
                    "auth": TEST_AUTH_B64,
                }),
            );
            ensure!(
                err.is_err(),
                "SSRF validation must reject endpoint '{bad_ep}'"
            );
        }

        // Invalid p256dh / auth keys must be rejected.
        ensure!(
            world
                .web_rpc(
                    HOST,
                    &session_a_token,
                    "web.push.subscribe",
                    json!({
                        "endpoint": "https://fcm.googleapis.com/fcm/send/bad-p256dh",
                        "p256dh": "AAAA",
                        "auth": TEST_AUTH_B64,
                    }),
                )
                .is_err(),
            "invalid p256dh key must be rejected"
        );
        ensure!(
            world
                .web_rpc(
                    HOST,
                    &session_a_token,
                    "web.push.subscribe",
                    json!({
                        "endpoint": "https://fcm.googleapis.com/fcm/send/bad-auth",
                        "p256dh": TEST_P256DH_B64,
                        "auth": "AAAA",
                    }),
                )
                .is_err(),
            "invalid auth secret must be rejected"
        );

        let endpoint_a = "https://fcm.googleapis.com/fcm/send/session-a";
        let endpoint_b = "https://fcm.googleapis.com/fcm/send/session-b";

        let _ = world.web_rpc(
            HOST,
            &session_a_token,
            "web.push.subscribe",
            json!({
                "endpoint": endpoint_a,
                "p256dh": TEST_P256DH_B64,
                "auth": TEST_AUTH_B64,
                "user_agent": "CanbanSim-A/1.0",
            }),
        )?;
        let _ = world.web_rpc(
            HOST,
            &session_b_token,
            "web.push.subscribe",
            json!({
                "endpoint": endpoint_b,
                "p256dh": TEST_P256DH_B64,
                "auth": TEST_AUTH_B64,
                "user_agent": "CanbanSim-B/1.0",
            }),
        )?;
        let status_ab = desktop_local_call(world, "web.push.status", json!({}))?;
        ensure!(
            status_ab["subscribed_count"].as_u64() == Some(2),
            "expected 2 valid subscriptions (A & B), got: {status_ab}"
        );

        // 4. Foreground Presence Suppression (via real cross-host WS `/api/events` presence frames)
        let mut ws_a = SimWebWsClient::connect(world, HOST, &session_a_token)?;
        let mut ws_b = SimWebWsClient::connect(world, HOST, &session_b_token)?;
        ws_a.set_presence(true)?;
        ws_b.set_presence(false)?;
        world.wait_until(5_000, |w| {
            let Some(s) = w.server(HOST) else {
                return Ok(false);
            };
            Ok(s.has_foreground_web_session_id(&session_a_id)
                && !s.has_foreground_web_session_id(&session_b_id))
        })?;
        web_push.clear_recorded();

        // Dispatch a real server notification (runs inline synchronously in DST with
        // `suppress_foreground == true`).
        let srv = world.server(HOST).context("server missing")?;
        srv.dispatch_web_push(WebPushMessage {
            title: "Approval needed".to_owned(),
            body: "Bot requested permission".to_owned(),
            url: "/chat".to_owned(),
            tag: Some("perm-1".to_owned()),
        });
        ws_a.close();
        ws_b.close();

        let deliveries_a = web_push.recorded_for(endpoint_a);
        let deliveries_b = web_push.recorded_for(endpoint_b);
        ensure!(
            deliveries_a.is_empty(),
            "foreground session A must be suppressed (0 deliveries), got {}",
            deliveries_a.len()
        );
        ensure!(
            deliveries_b.len() == 1,
            "background session B must receive 1 push delivery, got {}",
            deliveries_b.len()
        );
        let req_b = &deliveries_b[0];
        let auth_hdr = req_b
            .header("Authorization")
            .context("missing VAPID Authorization header")?;
        ensure!(
            auth_hdr.starts_with("vapid t=")
                && auth_hdr.contains(&format!(", k={vapid_public_key}")),
            "unexpected VAPID Authorization header: {auth_hdr}"
        );
        ensure!(
            req_b.header("Content-Encoding") == Some("aes128gcm"),
            "expected Content-Encoding: aes128gcm, got {:?}",
            req_b.header("Content-Encoding")
        );
        // RFC 8291 aes128gcm header is 86 bytes (16 salt + 4 rs + 1 idlen + 65 pubkey) + ciphertext + 16 tag.
        ensure!(
            req_b.ciphertext_len > 102,
            "expected encrypted aes128gcm payload > 102 bytes, got {}",
            req_b.ciphertext_len
        );
        world.hit("web_gateway.push_foreground_suppression");

        // 5. 410 Gone Auto-Pruning & 5x TransientError Pruning (over real cross-host `POST /api/rpc`)
        let (_session_c_id, session_c_token) = pair_new_session(world, "Phone C Pruning")?;
        let endpoint_gone = "https://fcm.googleapis.com/fcm/send/gone-1";
        let endpoint_flaky = "https://fcm.googleapis.com/fcm/send/flaky-2";
        let _ = world.web_rpc(
            HOST,
            &session_c_token,
            "web.push.subscribe",
            json!({
                "endpoint": endpoint_gone,
                "p256dh": TEST_P256DH_B64,
                "auth": TEST_AUTH_B64,
            }),
        )?;
        let _ = world.web_rpc(
            HOST,
            &session_c_token,
            "web.push.subscribe",
            json!({
                "endpoint": endpoint_flaky,
                "p256dh": TEST_P256DH_B64,
                "auth": TEST_AUTH_B64,
            }),
        )?;

        web_push.queue_outcome_for(endpoint_gone, WebPushSendOutcome::Gone);
        web_push.queue_outcomes_for(
            endpoint_flaky,
            (1..=5).map(|n| WebPushSendOutcome::TransientError(format!("HTTP 503 #{n}"))),
        );

        // 1st push: endpoint_gone is pruned immediately; endpoint_flaky records failure #1.
        let stats_1 = world.web_rpc(HOST, &session_c_token, "web.push.test", json!({}))?;
        ensure!(
            stats_1["pruned"].as_u64() == Some(1)
                && stats_1["failed"].as_u64() == Some(1)
                && stats_1["last_error"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty()),
            "expected 1 gone-pruned + 1 transient failure with last_error on attempt 1, got: {stats_1}"
        );
        // DNS-resolved Fake-IP (198.18.0.0/15, used by Surge/Clash/Mihomo TUN) must be allowed
        // strictly for known Web Push service hosts, while untrusted hosts, private/loopback/CGNAT
        // IPs, and literal Fake-IP URLs remain blocked.
        let fake_ip: std::net::IpAddr = "198.18.0.48".parse()?;
        let fake_ip_hi: std::net::IpAddr = "198.19.255.1".parse()?;
        ensure!(
            canban_app_server::web_push::is_resolved_push_ip_permitted(
                Some("web.push.apple.com"),
                fake_ip,
            ) && canban_app_server::web_push::is_resolved_push_ip_permitted(
                Some("fcm.googleapis.com"),
                fake_ip_hi,
            ),
            "expected 198.18.0.0/15 TUN Fake-IP to be permitted for trusted Web Push service hosts"
        );
        ensure!(
            !canban_app_server::web_push::is_resolved_push_ip_permitted(
                Some("evil.example.com"),
                fake_ip,
            ) && !canban_app_server::web_push::is_resolved_push_ip_permitted(
                Some("web.push.apple.com"),
                "127.0.0.1".parse()?,
            ) && !canban_app_server::web_push::is_resolved_push_ip_permitted(
                Some("web.push.apple.com"),
                "10.0.0.1".parse()?,
            ) && !canban_app_server::web_push::is_resolved_push_ip_permitted(
                Some("web.push.apple.com"),
                "100.64.0.1".parse()?,
            ) && canban_app_server::web_push::validate_push_endpoint("https://198.18.0.48/push")
                .is_err(),
            "SSRF protection must still reject untrusted Fake-IP hosts, private/loopback/CGNAT IPs, and literal Fake-IP URLs"
        );
        let status_c_1 = world.web_rpc(HOST, &session_c_token, "web.push.status", json!({}))?;
        ensure!(
            status_c_1["subscribed_count"].as_u64() == Some(1)
                && status_c_1["subscriptions"][0]["endpoint"].as_str() == Some(endpoint_flaky),
            "endpoint_gone must be pruned immediately while endpoint_flaky remains: {status_c_1}"
        );

        // Failures #2, #3, #4 keep endpoint_flaky alive.
        for attempt in 2..=4u32 {
            let st = world.web_rpc(HOST, &session_c_token, "web.push.test", json!({}))?;
            ensure!(
                st["pruned"].as_u64() == Some(0) && st["failed"].as_u64() == Some(1),
                "attempt {attempt}: expected 0 pruned + 1 failed, got: {st}"
            );
            let status_mid = world.web_rpc(HOST, &session_c_token, "web.push.status", json!({}))?;
            ensure!(
                status_mid["subscribed_count"].as_u64() == Some(1),
                "attempt {attempt}: endpoint_flaky must not be pruned before 5 consecutive failures"
            );
        }

        // Failure #5 reaches MAX_CONSECUTIVE_FAILURES (5) and prunes endpoint_flaky.
        let stats_5 = world.web_rpc(HOST, &session_c_token, "web.push.test", json!({}))?;
        ensure!(
            stats_5["pruned"].as_u64() == Some(1) && stats_5["failed"].as_u64() == Some(1),
            "attempt 5: expected endpoint_flaky to be pruned, got: {stats_5}"
        );
        let status_c_after = world.web_rpc(HOST, &session_c_token, "web.push.status", json!({}))?;
        ensure!(
            status_c_after["subscribed_count"].as_u64() == Some(0),
            "expected 0 subscriptions on session_c after 5 consecutive failures: {status_c_after}"
        );
        world.hit("web_gateway.push_gone_and_failure_pruning");

        // 6. Abrupt Crash & Bounce Recovery
        world.crash_server(HOST)?;
        world.advance(Duration::from_millis(200))?;
        world.bounce_server(HOST)?;
        InvariantOracle::check_post_bounce_recovery(world, HOST)?;

        // VAPID key must be persisted on disk and identical across bounce (over turmoil HTTP).
        let vapid_after = world.web_rpc(
            HOST,
            &session_a_token,
            "web.push.vapid_public_key",
            json!({}),
        )?;
        let vapid_key_after = vapid_after["public_key"]
            .as_str()
            .context("post-bounce web.push.vapid_public_key missing public_key")?;
        ensure!(
            vapid_key_after == vapid_public_key,
            "VAPID public key changed across server bounce! before={vapid_public_key} after={vapid_key_after}"
        );
        world.hit("web_gateway.push_ssrf_and_vapid_persisted");

        // Surviving sessions A and B must still verify after bounce via `GET /api/auth/session`.
        for (label, tok, expected_id) in [
            ("session_a", &session_a_token, &session_a_id),
            ("session_b", &session_b_token, &session_b_id),
        ] {
            let v = web_auth_session_check(world, Some(tok))?;
            ensure!(
                v["authenticated"].as_bool() == Some(true)
                    && v["session_id"].as_str() == Some(expected_id.as_str()),
                "{label} failed to survive bounce: {v}"
            );
        }

        // Surviving push subscriptions (A & B) must remain in SQLite and deliver through the
        // re-attached SimWebPushTransport (Desktop host-wide status & test).
        let status_after_bounce = desktop_local_call(world, "web.push.status", json!({}))?;
        ensure!(
            status_after_bounce["subscribed_count"].as_u64() == Some(2),
            "expected 2 surviving push subscriptions after bounce, got: {status_after_bounce}"
        );
        web_push.clear_recorded();
        let test_after_bounce = desktop_local_call(world, "web.push.test", json!({}))?;
        ensure!(
            test_after_bounce["delivered"].as_u64() == Some(2),
            "expected 2 delivered test pushes after bounce, got: {test_after_bounce}"
        );
        ensure!(
            web_push.recorded().len() == 2,
            "expected SimWebPushTransport to record 2 deliveries after bounce, got {}",
            web_push.recorded().len()
        );

        // 7. In-process HTTP Static Asset Serving: Brotli `.wasm.br` preference, stale/oversized
        //    `.br` fallback, strong/weak `If-None-Match` -> `304`, and cache invalidation on update.
        verify_web_wasm_brotli_and_etag(world)?;

        // 8. Unified content-hashed static assets, opaque RGB PWA icons, fallback routes,
        //    and authenticated `POST /api/rpc` `chat.thread.create` + `chat.send`.
        verify_web_hashed_assets_and_chat_rpc(world, seed, &session_a_token)?;

        // 9. LiveWebGatewayController persistence & Tailscale Serve auto-start/restart lifecycle.
        verify_web_controller_autostart_and_tailscale_persistence(world)?;

        // 10. Phase 1 Cloudflare Named Tunnel lifecycle, Vault token isolation, Clock-driven
        //     exponential backoff, fatal auth halt, Drop cleanup, and restart auto-recovery.
        verify_web_cloudflare_tunnel_lifecycle(world)?;

        // 11. Public Internet security hardening: CF-Visitor HTTPS + Secure cookies, non-loopback
        //     spoof rejection, per-IP CF-Connecting-IP pairing rate limiting, session host_name
        //     redaction, /api/rpc token RPC blocking, and diagnostics.status cloudflared probing.
        verify_web_public_internet_security_hardening(world)?;

        // 12. Device-local WebUI preferences (`theme` vs `last_project` session isolation,
        //     `utilities.configure` 403 block keeping host `desktop.json` untouched, 401/4401 cleanup).
        verify_web_device_local_preferences_and_session_isolation(world, seed)?;

        // 13. Gateway WS keepalive transient-fault survival, explicit `4401` close on revocation,
        //     `{"type":"ping"}` -> `{"type":"pong"}`, and HTTP `503` on transient auth backend faults.
        verify_web_ws_keepalive_revocation_and_503(world)?;

        world.heal_and_quiesce(15_000)?;
        InvariantOracle::check_sqlite_integrity(world)?;
        oracle.check_quiescent_invariants(world)?;
        world.hit("web_gateway.bounce_recovery");

        Ok(finalize_digest(world))
    })
}

fn write_asset_with_mtime(path: &Path, bytes: &[u8], epoch_secs: u64) -> Result<()> {
    std::fs::write(path, bytes).with_context(|| format!("write asset {}", path.display()))?;
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("open asset for mtime {}", path.display()))?;
    file.set_modified(UNIX_EPOCH + Duration::from_secs(epoch_secs))
        .with_context(|| format!("set mtime on {}", path.display()))?;
    Ok(())
}

fn verify_web_wasm_brotli_and_etag(world: &mut crate::world::SimWorld) -> Result<()> {
    let srv = world
        .server(HOST)
        .context("server missing for web asset verification")?;
    let assets_dir = tempfile::tempdir().context("create temp web assets dir")?;
    let wasm_path = assets_dir.path().join("canban_web.wasm");
    let br_path = assets_dir.path().join("canban_web.wasm.br");

    let mut raw_v1 = Vec::with_capacity(4096);
    raw_v1.extend_from_slice(b"\0asm\x01\0\0\0");
    raw_v1.extend(std::iter::repeat_n(b'A', 4088));
    let br_v1 = b"CANBAN-SIM-BROTLI-V1-PAYLOAD".to_vec();

    write_asset_with_mtime(&wasm_path, &raw_v1, 1_700_000_100)?;
    write_asset_with_mtime(&br_path, &br_v1, 1_700_000_200)?;

    let app = canban_web::router(
        GatewayBackend::InProcess(srv),
        Some(assets_dir.path().to_path_buf()),
    );
    let _aux_guard = world.spawn_web_router_on(HOST, AUX_ASSETS_WEB_PORT, app)?;

    // 1. Fresh sibling `.wasm.br` is preferred when client accepts `br` (over real turmoil TCP).
    let resp = world.web_http_request_on_port(
        HOST,
        AUX_ASSETS_WEB_PORT,
        SimHttpRequest::get("/canban_web.wasm").with_header("Accept-Encoding", "gzip, br"),
    )?;
    ensure!(
        resp.status == 200,
        "expected 200 OK for .wasm.br, got {}",
        resp.status
    );
    ensure!(
        resp.header("content-encoding") == Some("br"),
        "expected Content-Encoding: br, got {:?}",
        resp.header("content-encoding")
    );
    ensure!(
        resp.header("vary") == Some("Accept-Encoding"),
        "expected Vary: Accept-Encoding, got {:?}",
        resp.header("vary")
    );
    ensure!(
        resp.header("x-canban-raw-size") == Some(raw_v1.len().to_string().as_str()),
        "expected X-Canban-Raw-Size={}, got {:?}",
        raw_v1.len(),
        resp.header("x-canban-raw-size")
    );
    let etag_v1 = resp
        .header("etag")
        .context("missing ETag header on /canban_web.wasm")?
        .to_owned();
    ensure!(
        resp.body == br_v1,
        "expected sibling .wasm.br body bytes, got {} bytes",
        resp.body.len()
    );

    // 2. Strong and weak `If-None-Match` return `304 Not Modified` with empty body.
    for candidate in [etag_v1.clone(), format!("W/{etag_v1}")] {
        let resp = world.web_http_request_on_port(
            HOST,
            AUX_ASSETS_WEB_PORT,
            SimHttpRequest::get("/canban_web.wasm")
                .with_header("Accept-Encoding", "br, gzip")
                .with_header("If-None-Match", candidate.as_str()),
        )?;
        ensure!(
            resp.status == 304,
            "expected 304 Not Modified for If-None-Match={candidate}, got {}",
            resp.status
        );
        ensure!(
            resp.header("etag") == Some(etag_v1.as_str()),
            "304 response must echo ETag {etag_v1}, got {:?}",
            resp.header("etag")
        );
        ensure!(
            resp.header("vary") == Some("Accept-Encoding"),
            "304 response must include Vary: Accept-Encoding"
        );
        ensure!(
            resp.body.is_empty(),
            "304 Not Modified must have empty body, got {} bytes",
            resp.body.len()
        );
    }

    // 3. Stale `.wasm.br` (`br_mtime < raw_mtime`) falls back to gzip (and raw without Accept-Encoding).
    write_asset_with_mtime(&br_path, &br_v1, 1_700_000_050)?;
    let resp = world.web_http_request_on_port(
        HOST,
        AUX_ASSETS_WEB_PORT,
        SimHttpRequest::get("/canban_web.wasm").with_header("Accept-Encoding", "br, gzip"),
    )?;
    ensure!(
        resp.status == 200,
        "expected 200 OK on stale .br fallback, got {}",
        resp.status
    );
    ensure!(
        resp.header("content-encoding") == Some("gzip"),
        "stale .wasm.br must fall back to gzip, got {:?}",
        resp.header("content-encoding")
    );
    let mut decoded = Vec::new();
    GzDecoder::new(resp.body.as_slice()).read_to_end(&mut decoded)?;
    ensure!(
        decoded == raw_v1,
        "gzip fallback body did not decompress to raw_v1"
    );

    let resp_raw = world.web_http_request_on_port(
        HOST,
        AUX_ASSETS_WEB_PORT,
        SimHttpRequest::get("/canban_web.wasm"),
    )?;
    ensure!(
        resp_raw.status == 200 && resp_raw.header("content-encoding").is_none(),
        "request without Accept-Encoding must return raw uncompressed wasm"
    );
    ensure!(
        resp_raw.body == raw_v1,
        "raw fallback body did not match raw_v1"
    );

    // 4. Oversized `.wasm.br` (`len >= raw_len`) is rejected and falls back to gzip.
    let oversized_br = vec![b'X'; raw_v1.len() + 64];
    write_asset_with_mtime(&br_path, &oversized_br, 1_700_000_300)?;
    let resp = world.web_http_request_on_port(
        HOST,
        AUX_ASSETS_WEB_PORT,
        SimHttpRequest::get("/canban_web.wasm").with_header("Accept-Encoding", "br, gzip"),
    )?;
    ensure!(
        resp.status == 200 && resp.header("content-encoding") == Some("gzip"),
        "oversized .wasm.br must fall back to gzip, got status={} encoding={:?}",
        resp.status,
        resp.header("content-encoding")
    );

    // 5. Updating `.wasm` on disk invalidates cache and yields a new ETag (`200 OK` for old ETag).
    let mut raw_v2 = Vec::with_capacity(4224);
    raw_v2.extend_from_slice(b"\0asm\x01\0\0\0");
    raw_v2.extend(std::iter::repeat_n(b'B', 4216));
    let br_v2 = b"CANBAN-SIM-BROTLI-V2-UPDATED".to_vec();
    write_asset_with_mtime(&wasm_path, &raw_v2, 1_700_000_400)?;
    write_asset_with_mtime(&br_path, &br_v2, 1_700_000_500)?;

    let resp = world.web_http_request_on_port(
        HOST,
        AUX_ASSETS_WEB_PORT,
        SimHttpRequest::get("/canban_web.wasm")
            .with_header("Accept-Encoding", "br, gzip")
            .with_header("If-None-Match", etag_v1.as_str()),
    )?;
    ensure!(
        resp.status == 200,
        "updated .wasm with stale If-None-Match must return 200 OK, got {}",
        resp.status
    );
    ensure!(
        resp.header("content-encoding") == Some("br"),
        "updated .wasm with fresh .wasm.br must serve br"
    );
    let etag_v2 = resp
        .header("etag")
        .context("missing ETag header on updated /canban_web.wasm")?
        .to_owned();
    ensure!(
        etag_v2 != etag_v1,
        "updated .wasm must produce a new ETag (still {etag_v1})"
    );
    ensure!(
        resp.header("x-canban-raw-size") == Some(raw_v2.len().to_string().as_str()),
        "updated .wasm X-Canban-Raw-Size mismatch"
    );
    ensure!(
        resp.body == br_v2,
        "updated .wasm did not serve updated .wasm.br payload"
    );

    let resp_304_v2 = world.web_http_request_on_port(
        HOST,
        AUX_ASSETS_WEB_PORT,
        SimHttpRequest::get("/canban_web.wasm")
            .with_header("Accept-Encoding", "br, gzip")
            .with_header("If-None-Match", etag_v2.as_str()),
    )?;
    ensure!(
        resp_304_v2.status == 304,
        "new ETag {etag_v2} must yield 304 Not Modified"
    );
    world.web_http_pool().clear_host(HOST);

    world.hit("web.wasm_brotli_and_etag_verified");
    Ok(())
}

fn assert_opaque_rgb_png(
    bytes: &[u8],
    expected_w: u32,
    expected_h: u32,
    label: &str,
) -> Result<()> {
    ensure!(
        bytes.len() >= 29 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" && &bytes[12..16] == b"IHDR",
        "{label}: invalid PNG signature or missing IHDR"
    );
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    let bit_depth = bytes[24];
    let color_type = bytes[25];
    ensure!(
        width == expected_w && height == expected_h,
        "{label}: expected {expected_w}x{expected_h}, got {width}x{height}"
    );
    ensure!(
        bit_depth == 8 && color_type == 2,
        "{label}: expected opaque 8-bit RGB PNG (color_type == 2), got bit_depth={bit_depth} color_type={color_type}"
    );
    Ok(())
}

fn extract_asset_hash_from_index(html: &str) -> Result<String> {
    let marker = "/assets/";
    let start = html
        .find(marker)
        .context("index.html missing /assets/<hash>/ reference")?
        + marker.len();
    let rest = &html[start..];
    let end = rest
        .find('/')
        .context("index.html /assets/<hash> missing trailing slash")?;
    let hash = &rest[..end];
    ensure!(
        hash.len() == 12 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected 12-char hex asset hash, got '{hash}'"
    );
    Ok(hash.to_owned())
}

fn verify_web_hashed_assets_and_chat_rpc(
    world: &mut crate::world::SimWorld,
    seed: u64,
    session_token: &str,
) -> Result<()> {
    let project_dir = world.project_dir(&format!("web-gateway-chat-{seed}"))?;
    let created_project = desktop_local_call(
        world,
        "project.create",
        json!({
            "name": format!("Web Gateway Project {seed}"),
            "directory": project_dir,
            "target_branch": "main",
        }),
    )?;
    let real_project_id = created_project["id"]
        .as_str()
        .context("project.create missing id")?
        .to_owned();

    // 1. Unauthenticated GET / over cross-host turmoil TCP contains /assets/<hash>/ references and no raw template tokens.
    let resp_index = world.web_http_request(HOST, SimHttpRequest::get("/"))?;
    ensure!(
        resp_index.status == 200,
        "GET / expected 200 OK, got {}",
        resp_index.status
    );
    ensure!(
        resp_index.header("cache-control") == Some("no-cache"),
        "GET / must send Cache-Control: no-cache, got {:?}",
        resp_index.header("cache-control")
    );
    let index_html = resp_index.text()?;
    ensure!(
        !index_html.contains("{{ASSET_BASE}}") && !index_html.contains("{{ASSET_HASH}}"),
        "GET / must not contain unsubstituted template tokens"
    );
    let hash = extract_asset_hash_from_index(&index_html)?;
    let asset_base = format!("/assets/{hash}");
    for expected in [
        format!("{asset_base}/nsh.js"),
        format!("{asset_base}/canban_web.wasm"),
        "<link rel=\"manifest\" href=\"/manifest.webmanifest\">".to_owned(),
        format!("{asset_base}/icon.svg"),
        format!("{asset_base}/apple-touch-icon.png"),
        format!("{asset_base}/icon-192.png"),
        "apple-mobile-web-app-title".to_owned(),
    ] {
        ensure!(
            index_html.contains(&expected),
            "GET / missing expected reference '{expected}'"
        );
    }
    ensure!(
        !index_html.contains(&format!("{asset_base}/manifest.webmanifest")),
        "GET / must link root /manifest.webmanifest for iOS Safari PWA promotion"
    );

    // 2. Unauthenticated GET /sw.js contains the same hash and no raw template tokens.
    let resp_sw = world.web_http_request(HOST, SimHttpRequest::get("/sw.js"))?;
    ensure!(
        resp_sw.status == 200,
        "GET /sw.js expected 200 OK, got {}",
        resp_sw.status
    );
    ensure!(
        resp_sw.header("cache-control") == Some("no-cache"),
        "GET /sw.js must send Cache-Control: no-cache"
    );
    let sw_js = resp_sw.text()?;
    ensure!(
        !sw_js.contains("{{ASSET_BASE}}") && !sw_js.contains("{{ASSET_HASH}}"),
        "GET /sw.js must not contain unsubstituted template tokens"
    );
    ensure!(
        sw_js.contains(&format!("canban-shell-{hash}"))
            && sw_js.contains(&asset_base)
            && sw_js.contains("\"/manifest.webmanifest\"")
            && !sw_js.contains(&format!("{asset_base}/manifest.webmanifest")),
        "GET /sw.js must reference canban-shell-{hash}, {asset_base}, and root /manifest.webmanifest"
    );
    ensure!(
        sw_js.contains("redirect: \"manual\"")
            && sw_js.contains("opaqueredirect")
            && sw_js.contains("canban:auth:proxy_redirect")
            && !sw_js.contains("req.mode === \"navigate\" ||"),
        "GET /sw.js must detect reverse-proxy auth redirects and never hijack non-root SSO callback paths"
    );

    // 2b. GET /api/auth/reauth bounces to `/` with `303 See Other` and `Cache-Control: no-store`
    //     under `/api/` (bypassed by `sw.js`) so reverse-proxy auth gateways can re-authenticate.
    let resp_reauth = world.web_http_request(HOST, SimHttpRequest::get("/api/auth/reauth"))?;
    ensure!(
        resp_reauth.status == 303,
        "GET /api/auth/reauth expected 303 See Other, got {}",
        resp_reauth.status
    );
    ensure!(
        resp_reauth.header("location") == Some("/"),
        "GET /api/auth/reauth must redirect to `/`, got {:?}",
        resp_reauth.header("location")
    );
    ensure!(
        resp_reauth.header("cache-control") == Some("no-store"),
        "GET /api/auth/reauth must send Cache-Control: no-store, got {:?}",
        resp_reauth.header("cache-control")
    );

    // 3. Manifest at root /manifest.webmanifest (no-cache), /manifest.json (no-cache),
    //    and /assets/<hash>/manifest.webmanifest (immutable).
    for (uri, expect_immutable) in [
        ("/manifest.webmanifest".to_owned(), false),
        ("/manifest.json".to_owned(), false),
        (format!("{asset_base}/manifest.webmanifest"), true),
    ] {
        let resp = world.web_http_request(HOST, SimHttpRequest::get(&uri))?;
        ensure!(
            resp.status == 200,
            "GET {uri} expected 200 OK, got {}",
            resp.status
        );
        let ct = resp.header("content-type").unwrap_or_default();
        ensure!(
            ct.contains("application/manifest+json"),
            "GET {uri} expected application/manifest+json Content-Type, got '{ct}'"
        );
        let cc = resp.header("cache-control").unwrap_or_default();
        if expect_immutable {
            ensure!(
                cc.contains("immutable"),
                "GET {uri} must have immutable Cache-Control, got '{cc}'"
            );
        } else {
            ensure!(
                cc == "no-cache",
                "GET {uri} must send Cache-Control: no-cache, got '{cc}'"
            );
        }
        let manifest: Value = resp
            .json()
            .with_context(|| format!("invalid JSON from GET {uri}"))?;
        ensure!(
            manifest["id"].as_str() == Some("/") && manifest["scope"].as_str() == Some("/"),
            "manifest at {uri} must set id='/' and scope='/': {manifest}"
        );
        let icons = manifest["icons"]
            .as_array()
            .context("manifest missing icons array")?;
        for (icon_name, purpose) in [
            ("icon-192.png", "any"),
            ("icon-192.png", "maskable"),
            ("icon-512.png", "any"),
            ("icon-512.png", "maskable"),
        ] {
            let expected_src = format!("{asset_base}/{icon_name}");
            ensure!(
                icons.iter().any(|ic| {
                    ic["src"].as_str() == Some(expected_src.as_str())
                        && ic["purpose"].as_str() == Some(purpose)
                }),
                "manifest at {uri} missing icon src='{expected_src}' purpose='{purpose}'"
            );
        }
    }

    // 4. Versioned nsh.js and PWA icons: 200 OK + immutable Cache-Control.
    let nsh_uri = format!("{asset_base}/nsh.js");
    let resp_nsh = world.web_http_request(HOST, SimHttpRequest::get(&nsh_uri))?;
    ensure!(
        resp_nsh.status == 200,
        "GET {nsh_uri} expected 200 OK, got {}",
        resp_nsh.status
    );
    let nsh_cc = resp_nsh.header("cache-control").unwrap_or_default();
    ensure!(
        nsh_cc.contains("immutable"),
        "GET {nsh_uri} expected immutable Cache-Control, got '{nsh_cc}'"
    );
    let nsh_body = resp_nsh.text()?;
    ensure!(
        nsh_body.contains("bindModalSwipeDismiss")
            && nsh_body.contains("attachSheetSwipeGesture")
            && nsh_body.contains(".canban-mobile-sheet"),
        "GET {nsh_uri} missing mobile sheet swipe-down-to-dismiss handlers"
    );

    // 4b. Precompressed Brotli nsh.js: Accept-Encoding: br serves embedded `.br` < 100 KB.
    let resp_nsh_br = world.web_http_request(
        HOST,
        SimHttpRequest::get(&nsh_uri).with_header("Accept-Encoding", "br"),
    )?;
    ensure!(
        resp_nsh_br.status == 200,
        "GET {nsh_uri} (Accept-Encoding: br) expected 200 OK, got {}",
        resp_nsh_br.status
    );
    ensure!(
        resp_nsh_br.header("content-encoding") == Some("br"),
        "GET {nsh_uri} with Accept-Encoding: br must return Content-Encoding: br, got {:?}",
        resp_nsh_br.header("content-encoding")
    );
    ensure!(
        resp_nsh_br.header("vary") == Some("Accept-Encoding"),
        "GET {nsh_uri} (br) must include Vary: Accept-Encoding, got {:?}",
        resp_nsh_br.header("vary")
    );
    let nsh_br_cc = resp_nsh_br.header("cache-control").unwrap_or_default();
    ensure!(
        nsh_br_cc.contains("immutable"),
        "GET {nsh_uri} (br) expected immutable Cache-Control, got '{nsh_br_cc}'"
    );
    ensure!(
        !resp_nsh_br.body.is_empty()
            && resp_nsh_br.body.len() < 100_000
            && resp_nsh_br.body.len() < nsh_body.len(),
        "GET {nsh_uri} (br) expected precompressed Brotli body < 100_000 bytes (and smaller than raw {}), got {} bytes",
        nsh_body.len(),
        resp_nsh_br.body.len()
    );
    world.hit("web_gateway.nsh_js_brotli_precompressed");

    // Versioned PWA icons: 200 OK + image/png + opaque RGB PNG (color_type == 2) + immutable.
    for (name, w, h) in [
        ("apple-touch-icon.png", 180u32, 180u32),
        ("icon-192.png", 192u32, 192u32),
        ("icon-512.png", 512u32, 512u32),
    ] {
        let uri = format!("{asset_base}/{name}");
        let resp = world.web_http_request(HOST, SimHttpRequest::get(&uri))?;
        ensure!(
            resp.status == 200,
            "GET {uri} expected 200 OK, got {}",
            resp.status
        );
        ensure!(
            resp.header("content-type") == Some("image/png"),
            "GET {uri} expected Content-Type: image/png, got {:?}",
            resp.header("content-type")
        );
        let cc = resp.header("cache-control").unwrap_or_default();
        ensure!(
            cc.contains("immutable"),
            "GET {uri} expected immutable Cache-Control, got '{cc}'"
        );
        assert_opaque_rgb_png(&resp.body, w, h, &uri)?;
    }

    // 5. Root fallback routes return 200 OK; wrong hash or unknown asset returns 404.
    for fallback_uri in [
        "/apple-touch-icon.png",
        "/apple-touch-icon-precomposed.png",
        "/apple-touch-icon-180x180.png",
        "/apple-touch-icon-180x180-precomposed.png",
        "/favicon.ico",
    ] {
        let resp = world.web_http_request(HOST, SimHttpRequest::get(fallback_uri))?;
        ensure!(
            resp.status == 200,
            "GET {fallback_uri} expected 200 OK, got {}",
            resp.status
        );
    }
    for bad_uri in [
        "/assets/wronghash/apple-touch-icon.png".to_owned(),
        format!("{asset_base}/nonexistent.png"),
    ] {
        let resp = world.web_http_request(HOST, SimHttpRequest::get(&bad_uri))?;
        ensure!(
            resp.status == 404,
            "GET {bad_uri} expected 404 Not Found, got {}",
            resp.status
        );
    }

    // 6. Authenticated POST /api/rpc `chat.thread.create` + `chat.send` for both
    //    GLOBAL_PROJECT_ID ("__global") and a real project ID, plus verify
    //    standalone PWA safe-area CSS, non-blocking Web Push detection in index.html,
    //    initial `queryPushStatus()` after `player.runRust()`, and explicit `canban:*`
    //    host capabilities on the Mobile WebUI root.
    let web_root =
        canban_ui::configure_web_root(nsh_core::element::Root::of::<canban_ui::Canban>());
    let web_caps = web_root
        .capabilities_ref()
        .context("Mobile WebUI root must explicitly declare capabilities")?;
    let web_access = nsh_core::access::Access {
        declared: web_caps.clone(),
        granted: None,
    };
    for host_fn in [
        "canban:auth:probe",
        "canban:auth:reauth",
        "canban:push:status",
        "canban:push:subscribe",
        "canban:push:unsubscribe",
        "canban:ws:connect",
        "canban:ws:send",
        "canban:ws:close",
        "canban:storage:get",
        "canban:storage:set",
        "canban:location:clear_pair",
    ] {
        ensure!(
            nsh_core::access::valid_host_name(host_fn),
            "host capability name '{host_fn}' must be valid in nsh-core"
        );
        ensure!(
            web_access.allows_host(host_fn),
            "Mobile WebUI root must grant host capability '{host_fn}' (host={:?})",
            web_caps.host
        );
    }
    ensure!(
        !web_access.allows_host("other:ungranted"),
        "Mobile WebUI root must scope host capabilities to canban:* (host={:?})",
        web_caps.host
    );

    ensure!(
        index_html.contains("height: 100dvh")
            && index_html.contains("canban:viewport:keyboard")
            && index_html.contains("canban:auth:probe")
            && index_html.contains("canban:auth:reauth")
            && index_html.contains("opaqueredirect")
            && index_html.contains("appEl.style.height = `calc(${bottomEdge}px - ${topExpr})`")
            && index_html.contains("dialogs: \"container\"")
            && !index_html.contains("canban-mobile-bottom-safe")
            && index_html.contains("isWebPushSupported")
            && index_html.contains("getReadyServiceWorker")
            && index_html.contains("secure_context: Boolean(window.isSecureContext)")
            && index_html.contains("getWebPushUnsupportedReason")
            && index_html.contains("\"HTTPS required\"")
            && index_html.contains("\"Home Screen required\"")
            && index_html.contains("\"Service Worker unavailable\"")
            && index_html.contains("\"Push API unavailable\"")
            && index_html.contains("\"Notifications unavailable\"")
            && index_html.contains("visibilitychange"),
        "index.html missing iOS standalone safe-area, Web Push diagnostics (secure_context/reason), or visibilitychange refresh"
    );
    let boot_fn = index_html
        .split_once("async function boot()")
        .map(|(_, rest)| rest)
        .context("index.html missing async function boot()")?;
    let run_rust_pos = boot_fn
        .find("player.runRust();")
        .context("index.html boot() missing player.runRust();")?;
    let query_push_pos = boot_fn
        .find("queryPushStatus();")
        .context("index.html boot() missing queryPushStatus();")?;
    ensure!(
        query_push_pos > run_rust_pos,
        "index.html boot() must call queryPushStatus() after player.runRust()"
    );
    let subscribe_push_fn = index_html
        .split_once("async function subscribePush(")
        .and_then(|(_, rest)| rest.split_once("async function unsubscribePush("))
        .map(|(body, _)| body)
        .context("index.html missing async function subscribePush()")?;
    let req_perm_pos = subscribe_push_fn
        .find("Notification.requestPermission()")
        .context("index.html subscribePush() missing Notification.requestPermission()")?;
    let first_await_pos = subscribe_push_fn
        .find("await ")
        .context("index.html subscribePush() missing await")?;
    ensure!(
        req_perm_pos < first_await_pos,
        "index.html subscribePush() must invoke Notification.requestPermission() synchronously before any await to preserve iOS Safari user gesture"
    );
    let ready_sw_pos = subscribe_push_fn
        .find("getReadyServiceWorker(")
        .context("index.html subscribePush() missing getReadyServiceWorker()")?;
    let vapid_fallback_pos = subscribe_push_fn
        .find("web.push.vapid_public_key")
        .context("index.html subscribePush() missing web.push.vapid_public_key fallback fetch")?;
    ensure!(
        req_perm_pos < ready_sw_pos && req_perm_pos < vapid_fallback_pos,
        "index.html subscribePush() must call Notification.requestPermission() before getReadyServiceWorker() and web.push.vapid_public_key fallback fetch"
    );
    ensure!(
        subscribe_push_fn.contains("withTimeout(")
            && subscribe_push_fn.contains("reg.pushManager.subscribe("),
        "index.html subscribePush() must guard pushManager.subscribe() with a timeout"
    );
    for (label, project_id) in [
        ("global", GLOBAL_PROJECT_ID),
        ("project", real_project_id.as_str()),
    ] {
        let created = world.web_rpc(
            HOST,
            session_token,
            "chat.thread.create",
            json!({
                "title": format!("Web Gateway {label} chat {seed}"),
                "project_id": project_id,
            }),
        )?;
        let thread_id = created["thread"]["id"]
            .as_str()
            .with_context(|| format!("chat.thread.create ({label}) missing thread.id: {created}"))?
            .to_owned();
        ensure!(
            !thread_id.is_empty(),
            "chat.thread.create ({label}) returned empty thread.id"
        );

        let sent = world.web_rpc(
            HOST,
            session_token,
            "chat.send",
            json!({
                "thread_id": thread_id,
                "client_request_key": format!("web-gw-{label}-{seed}"),
                "text": format!("Hello from Web Gateway ({label})"),
            }),
        )?;
        ensure!(
            sent["user_message_id"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
                || sent["assistant_message_id"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty()),
            "chat.send ({label}) missing message IDs: {sent}"
        );
    }

    world.hit("web.hashed_assets_and_chat_rpc_verified");
    Ok(())
}

struct FakeTailscaleRunner {
    fail_serve: AtomicBool,
    invocations: Mutex<Vec<Vec<String>>>,
}

impl FakeTailscaleRunner {
    fn new(fail_serve: bool) -> Self {
        Self {
            fail_serve: AtomicBool::new(fail_serve),
            invocations: Mutex::new(Vec::new()),
        }
    }

    fn disable_serve_count(&self) -> usize {
        self.invocations
            .lock()
            .unwrap()
            .iter()
            .filter(|args| args.as_slice() == ["serve", "--https=443", "off"])
            .count()
    }
}

impl CommandRunner for FakeTailscaleRunner {
    fn run(&self, spec: &CommandSpec) -> Result<ExecOutput> {
        self.invocations.lock().unwrap().push(spec.args.clone());
        match spec.args.as_slice() {
            [s, bg, _target] if s == "serve" && bg == "--bg" => {
                if self.fail_serve.load(Ordering::SeqCst) {
                    Ok(ExecOutput {
                        status_code: 1,
                        stdout: Vec::new(),
                        stderr: b"tailscale backend temporarily unavailable".to_vec(),
                    })
                } else {
                    Ok(ExecOutput {
                        status_code: 0,
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    })
                }
            }
            [st, json_flag] if st == "status" && json_flag == "--json" => Ok(ExecOutput {
                status_code: 0,
                stdout:
                    br#"{"BackendState":"Running","Self":{"DNSName":"canban-sim.tailnet.ts.net."}}"#
                        .to_vec(),
                stderr: Vec::new(),
            }),
            [s, https, off] if s == "serve" && https == "--https=443" && off == "off" => {
                Ok(ExecOutput {
                    status_code: 0,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }
            _ => anyhow::bail!(
                "unexpected command in FakeTailscaleRunner: {} {:?}",
                spec.program,
                spec.args
            ),
        }
    }

    fn find_executable(&self, _name: &str) -> Option<PathBuf> {
        None
    }

    fn shell_env(&self) -> ShellEnvSnapshot {
        ShellEnvSnapshot::default()
    }

    fn hostname(&self) -> String {
        "canban-sim".to_owned()
    }
}

fn verify_web_controller_autostart_and_tailscale_persistence(
    world: &mut crate::world::SimWorld,
) -> Result<()> {
    let srv = world
        .server(HOST)
        .context("server missing for LiveWebGatewayController lifecycle verification")?;
    let data_dir =
        tempfile::tempdir().context("create temp data_dir for LiveWebGatewayController")?;
    let probe = std::net::TcpListener::bind("127.0.0.1:0")
        .context("allocate ephemeral port for LiveWebGatewayController")?;
    let port = probe.local_addr()?.port();
    drop(probe);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("build tokio runtime for LiveWebGatewayController DST check")?;
    let rt_handle = rt.handle().clone();

    let runner = Arc::new(FakeTailscaleRunner::new(true));

    // 1. Transient `tailscale serve` failure during `start(tailscale_serve: true)`:
    //    Gateway starts, reports error & tailscale_serve=false live, but persists tailscale_serve=true.
    let controller = LiveWebGatewayController::with_runtime(
        srv.clone(),
        runner.clone(),
        data_dir.path().to_path_buf(),
        rt_handle.clone(),
    );
    let status = controller.start(WebServerStartConfig {
        port: Some(port),
        tailscale_serve: true,
        ..Default::default()
    })?;
    ensure!(
        status.running && status.port == port,
        "expected gateway running on port {port} despite transient tailscale failure: {status:?}"
    );
    ensure!(
        !status.tailscale_serve && status.error.is_some(),
        "expected live tailscale_serve=false with error on transient failure: {status:?}"
    );
    let persisted = load_persisted_config(data_dir.path());
    ensure!(
        persisted.enabled && persisted.port == port && persisted.tailscale_serve,
        "web_server.json must retain enabled=true & tailscale_serve=true after transient failure: {persisted:?}"
    );

    // 2. Simulated daemon restart: drop without stop(), then auto_start_if_enabled() once Tailscale recovers.
    drop(controller);
    ensure!(
        runner.disable_serve_count() == 0,
        "dropping controller on daemon restart must not invoke `tailscale serve --https=443 off`"
    );

    runner.fail_serve.store(false, Ordering::SeqCst);
    let controller_restarted = LiveWebGatewayController::with_runtime(
        srv.clone(),
        runner.clone(),
        data_dir.path().to_path_buf(),
        rt_handle.clone(),
    );
    let restored = controller_restarted
        .auto_start_if_enabled()?
        .context("expected auto_start_if_enabled() to restore gateway after restart")?;
    ensure!(
        restored.running
            && restored.port == port
            && restored.tailscale_serve
            && restored.tailscale_url.as_deref() == Some("https://canban-sim.tailnet.ts.net")
            && restored.error.is_none(),
        "expected auto_start_if_enabled() to restore gateway + Tailscale Serve: {restored:?}"
    );

    // Dropping an active Tailscale-enabled controller (second simulated restart) must also leave
    // `tailscale serve` intact so the next daemon boot keeps serving seamlessly.
    drop(controller_restarted);
    ensure!(
        runner.disable_serve_count() == 0,
        "dropping active Tailscale controller on daemon restart must not invoke `tailscale serve --https=443 off`"
    );

    // 3. Explicit stop() MUST disable `tailscale serve` and persist `enabled=false`.
    let controller_for_stop = LiveWebGatewayController::with_runtime(
        srv.clone(),
        runner.clone(),
        data_dir.path().to_path_buf(),
        rt_handle.clone(),
    );
    let restored_again = controller_for_stop
        .auto_start_if_enabled()?
        .context("expected auto_start_if_enabled() to restore gateway before explicit stop")?;
    ensure!(
        restored_again.running && restored_again.tailscale_serve,
        "expected gateway + Tailscale Serve active before explicit stop: {restored_again:?}"
    );

    let stopped = controller_for_stop.stop()?;
    ensure!(
        !stopped.running,
        "expected gateway stopped after explicit stop(): {stopped:?}"
    );
    ensure!(
        runner.disable_serve_count() == 1,
        "explicit stop() must invoke `tailscale serve --https=443 off` exactly once, got {}",
        runner.disable_serve_count()
    );
    let persisted_after_stop = load_persisted_config(data_dir.path());
    ensure!(
        !persisted_after_stop.enabled,
        "explicit stop() must persist enabled=false in web_server.json: {persisted_after_stop:?}"
    );
    drop(controller_for_stop);

    let controller_after_stop = LiveWebGatewayController::with_runtime(
        srv,
        runner,
        data_dir.path().to_path_buf(),
        rt_handle,
    );
    ensure!(
        controller_after_stop.auto_start_if_enabled()?.is_none(),
        "auto_start_if_enabled() must return Ok(None) after explicit stop()"
    );
    drop(controller_after_stop);
    rt.shutdown_timeout(Duration::from_secs(1));

    world.hit("web_gateway.controller_autostart_and_tailscale_persistence");
    Ok(())
}

struct FakeCloudflareHandleState {
    connected: AtomicBool,
    exit_status: Mutex<Option<CloudflareExitStatus>>,
    last_error: Mutex<Option<String>>,
    terminated: AtomicBool,
    terminate_count: AtomicUsize,
}

impl FakeCloudflareHandleState {
    fn new() -> Self {
        Self {
            connected: AtomicBool::new(false),
            exit_status: Mutex::new(None),
            last_error: Mutex::new(None),
            terminated: AtomicBool::new(false),
            terminate_count: AtomicUsize::new(0),
        }
    }

    fn set_connected(&self, connected: bool) {
        self.connected.store(connected, Ordering::SeqCst);
    }

    fn inject_exit(&self, status: CloudflareExitStatus) {
        if let Some(ref msg) = status.message {
            *self.last_error.lock().unwrap() = Some(msg.clone());
        }
        *self.exit_status.lock().unwrap() = Some(status);
    }

    fn is_terminated(&self) -> bool {
        self.terminated.load(Ordering::SeqCst)
    }
}

struct FakeCloudflareTunnelHandle {
    state: Arc<FakeCloudflareHandleState>,
}

impl CloudflareTunnelHandle for FakeCloudflareTunnelHandle {
    fn try_wait(&self) -> Option<CloudflareExitStatus> {
        self.state.exit_status.lock().unwrap().clone()
    }

    fn poll_connected(&self) -> bool {
        self.state.connected.load(Ordering::SeqCst)
    }

    fn last_error(&self) -> Option<String> {
        self.state.last_error.lock().unwrap().clone()
    }

    fn terminate(&self) {
        self.state.terminated.store(true, Ordering::SeqCst);
        self.state.terminate_count.fetch_add(1, Ordering::SeqCst);
    }
}

struct FakeCloudflareSpawnRecord {
    token: String,
    handle: Arc<FakeCloudflareHandleState>,
}

struct FakeCloudflareTunnelFactory {
    available: AtomicBool,
    spawns: Mutex<Vec<FakeCloudflareSpawnRecord>>,
}

impl FakeCloudflareTunnelFactory {
    fn new(available: bool) -> Self {
        Self {
            available: AtomicBool::new(available),
            spawns: Mutex::new(Vec::new()),
        }
    }

    fn set_available(&self, available: bool) {
        self.available.store(available, Ordering::SeqCst);
    }

    fn spawn_count(&self) -> usize {
        self.spawns.lock().unwrap().len()
    }

    fn spawn_at(&self, idx: usize) -> (String, Arc<FakeCloudflareHandleState>) {
        let guard = self.spawns.lock().unwrap();
        let rec = &guard[idx];
        (rec.token.clone(), rec.handle.clone())
    }
}

impl CloudflareTunnelFactory for FakeCloudflareTunnelFactory {
    fn is_available(&self) -> bool {
        self.available.load(Ordering::SeqCst)
    }

    fn spawn_named(&self, token: &str) -> Result<Box<dyn CloudflareTunnelHandle>> {
        let handle = Arc::new(FakeCloudflareHandleState::new());
        self.spawns.lock().unwrap().push(FakeCloudflareSpawnRecord {
            token: token.to_owned(),
            handle: handle.clone(),
        });
        Ok(Box::new(FakeCloudflareTunnelHandle { state: handle }))
    }
}

struct DetachedWebGatewayController;

impl canban_app_server::WebGatewayController for DetachedWebGatewayController {
    fn status(&self) -> WebServerStatus {
        WebServerStatus::default()
    }

    fn start(&self, _cfg: WebServerStartConfig) -> Result<WebServerStatus> {
        anyhow::bail!("detached test controller")
    }

    fn stop(&self) -> Result<WebServerStatus> {
        Ok(WebServerStatus::default())
    }
}

fn wait_for_condition(
    rt: &tokio::runtime::Runtime,
    max_iters: usize,
    mut pred: impl FnMut() -> bool,
    desc: &str,
) -> Result<()> {
    for _ in 0..max_iters {
        if pred() {
            return Ok(());
        }
        rt.block_on(async {
            tokio::time::sleep(Duration::from_millis(2)).await;
        });
    }
    ensure!(pred(), "timed out waiting for condition: {desc}");
    Ok(())
}

fn pump_supervisor_ticks(rt: &tokio::runtime::Runtime, ticks: usize) {
    rt.block_on(async {
        for _ in 0..ticks {
            tokio::time::sleep(Duration::from_millis(6)).await;
        }
    });
}

fn assert_no_secret_in_disk_or_status(
    data_dir: &Path,
    status_json: &Value,
    secrets: &[&str],
    context_label: &str,
) -> Result<()> {
    let status_str = serde_json::to_string(status_json)?;
    let disk_path = data_dir.join("web_server.json");
    let disk_str = std::fs::read_to_string(&disk_path).unwrap_or_default();
    for secret in secrets {
        ensure!(
            !status_str.contains(secret),
            "{context_label}: secret token leaked into web.server.status JSON!"
        );
        ensure!(
            !disk_str.contains(secret),
            "{context_label}: secret token leaked into web_server.json!"
        );
    }
    Ok(())
}

fn verify_web_cloudflare_tunnel_lifecycle(world: &mut crate::world::SimWorld) -> Result<()> {
    let srv = world
        .server(HOST)
        .context("server missing for Cloudflare Named Tunnel DST verification")?;
    let data_dir =
        tempfile::tempdir().context("create temp data_dir for Cloudflare Tunnel controller")?;
    let probe = std::net::TcpListener::bind("127.0.0.1:0")
        .context("allocate ephemeral port for Cloudflare Tunnel controller")?;
    let port = probe.local_addr()?.port();
    drop(probe);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("build tokio runtime for Cloudflare Tunnel DST check")?;
    let rt_handle = rt.handle().clone();

    let runner = Arc::new(FakeTailscaleRunner::new(false));
    let factory = Arc::new(FakeCloudflareTunnelFactory::new(false));

    let secret_token_1 =
        "eyJhIjoiY2FuYmFuLXNpbS10b2tlbi12MSIsInQiOiJ0dW5uZWwtMSIsInMiOiJzZWNyZXQtdjEifQ==";
    let secret_token_2 =
        "eyJhIjoiY2FuYmFuLXNpbS10b2tlbi12MiIsInQiOiJ0dW5uZWwtMiIsInMiOiJzZWNyZXQtdjIifQ==";
    let secret_token_3 =
        "eyJhIjoiY2FuYmFuLXNpbS10b2tlbi12MyIsInQiOiJ0dW5uZWwtMyIsInMiOiJzZWNyZXQtdjMifQ==";
    let secret_token_4 =
        "eyJhIjoiY2FuYmFuLXNpbS10b2tlbi12NCIsInQiOiJ0dW5uZWwtNCIsInMiOiJzZWNyZXQtdjQifQ==";
    let all_secrets = [
        secret_token_1,
        secret_token_2,
        secret_token_3,
        secret_token_4,
    ];

    // 1. Direct URL validation invariants (`http://`, path, query, fragment, credentials, empty).
    for bad_url in [
        "",
        "   ",
        "http://canban.example.com",
        "https://canban.example.com/subpath",
        "https://canban.example.com?foo=bar",
        "https://canban.example.com#section",
        "https://user:pass@canban.example.com",
        "https://",
        "https://canban.example.com:0",
    ] {
        ensure!(
            normalize_public_url(bad_url).is_err(),
            "normalize_public_url must reject invalid URL '{bad_url}'"
        );
    }
    ensure!(
        normalize_public_url("https://Canban.Example.COM:443/")? == "https://canban.example.com",
        "normalize_public_url must canonicalize host case, default port, and trailing slash"
    );

    let controller = Arc::new(LiveWebGatewayController::with_cloudflare_factory(
        srv.clone(),
        runner.clone(),
        data_dir.path().to_path_buf(),
        Some(rt_handle.clone()),
        factory.clone(),
    ));
    srv.set_web_gateway_controller(controller.clone());

    // 2. Availability toggle (`cloudflared_available: false`): gateway still starts,
    //    `cloudflare_state: Error`, `cloudflare_error` mentions `cloudflared`, 0 spawns.
    let status_no_bin = controller.start(WebServerStartConfig {
        port: Some(port),
        tailscale_serve: false,
        cloudflare_tunnel: Some(true),
        cloudflare_url: Some("https://Canban.Example.COM/".to_owned()),
    })?;
    ensure!(
        status_no_bin.running
            && status_no_bin.port == port
            && !status_no_bin.cloudflared_available
            && status_no_bin.cloudflare_tunnel
            && status_no_bin.cloudflare_state == CloudflareTunnelState::Error
            && status_no_bin.cloudflare_url.as_deref() == Some("https://canban.example.com")
            && status_no_bin
                .cloudflare_error
                .as_deref()
                .is_some_and(|e| e.to_ascii_lowercase().contains("cloudflared")),
        "expected gateway running with cloudflared unavailable error: {status_no_bin:?}"
    );
    ensure!(
        factory.spawn_count() == 0,
        "must not spawn cloudflared when unavailable"
    );

    // 3. Invalid URLs passed to `start()` are rejected cleanly without mutating persisted state.
    for bad_url in [
        "http://canban.example.com",
        "https://canban.example.com/path",
        "https://canban.example.com?q=1",
    ] {
        ensure!(
            controller
                .start(WebServerStartConfig {
                    port: Some(port),
                    tailscale_serve: false,
                    cloudflare_tunnel: Some(true),
                    cloudflare_url: Some(bad_url.to_owned()),
                })
                .is_err(),
            "controller.start must reject invalid Cloudflare URL '{bad_url}'"
        );
    }
    ensure!(
        load_persisted_config(data_dir.path())
            .cloudflare_url
            .as_deref()
            == Some("https://canban.example.com"),
        "rejected invalid URL must not corrupt persisted web_server.json"
    );

    // Enable `cloudflared` binary availability; empty URL should produce clean Error state with 0 spawns.
    factory.set_available(true);
    let status_empty_url = controller.start(WebServerStartConfig {
        port: Some(port),
        tailscale_serve: false,
        cloudflare_tunnel: Some(true),
        cloudflare_url: Some("".to_owned()),
    })?;
    ensure!(
        status_empty_url.running
            && status_empty_url.cloudflared_available
            && status_empty_url.cloudflare_state == CloudflareTunnelState::Error
            && status_empty_url.cloudflare_url.is_none()
            && status_empty_url.cloudflare_error.is_some(),
        "empty Cloudflare URL with tunnel enabled must enter Error cleanly: {status_empty_url:?}"
    );
    ensure!(
        factory.spawn_count() == 0,
        "must not spawn cloudflared when URL or token is missing"
    );

    // 4. Vault token storage (`web.cloudflare.token.set` / `clear`) + never leaked to disk/status.
    let status_before_token = desktop_local_call(world, "web.server.status", json!({}))?;
    ensure!(
        status_before_token["cloudflare_token_configured"].as_bool() == Some(false),
        "expected cloudflare_token_configured=false initially: {status_before_token}"
    );
    ensure!(
        desktop_local_call(world, "web.cloudflare.token.set", json!({ "token": "   " })).is_err(),
        "empty Cloudflare token must be rejected"
    );
    ensure!(
        desktop_local_call(
            world,
            "web.cloudflare.token.set",
            json!({ "token": "bad token with space" }),
        )
        .is_err(),
        "Cloudflare token with whitespace must be rejected"
    );

    let set_resp = desktop_local_call(
        world,
        "web.cloudflare.token.set",
        json!({ "token": secret_token_1 }),
    )?;
    ensure!(
        set_resp["configured"].as_bool() == Some(true),
        "web.cloudflare.token.set must return configured=true: {set_resp}"
    );
    let status_after_set = desktop_local_call(world, "web.server.status", json!({}))?;
    ensure!(
        status_after_set["cloudflare_token_configured"].as_bool() == Some(true),
        "expected cloudflare_token_configured=true after set: {status_after_set}"
    );
    assert_no_secret_in_disk_or_status(
        data_dir.path(),
        &status_after_set,
        &all_secrets,
        "after token.set",
    )?;

    // 5. `Starting` -> `Connected` transition + orthogonal coexistence with `Tailscale Serve`.
    let status_both = controller.start(WebServerStartConfig {
        port: Some(port),
        tailscale_serve: true,
        cloudflare_tunnel: Some(true),
        cloudflare_url: Some("https://canban.example.com".to_owned()),
    })?;
    ensure!(
        status_both.running
            && status_both.tailscale_serve
            && status_both.tailscale_url.as_deref() == Some("https://canban-sim.tailnet.ts.net")
            && status_both.cloudflare_tunnel
            && status_both.cloudflare_state == CloudflareTunnelState::Starting
            && status_both.cloudflare_url.as_deref() == Some("https://canban.example.com")
            && status_both.cloudflare_token_configured
            && status_both.cloudflared_available,
        "expected both Tailscale Serve and Cloudflare Tunnel Starting: {status_both:?}"
    );
    wait_for_condition(
        &rt,
        1500,
        || factory.spawn_count() == 1,
        "initial cloudflared spawn_named",
    )?;
    let (tok_1, handle_1) = factory.spawn_at(0);
    ensure!(
        tok_1 == secret_token_1,
        "spawn_named must receive the Vault token"
    );
    ensure!(
        controller.status().cloudflare_state == CloudflareTunnelState::Starting,
        "tunnel must remain Starting until handle reports connected"
    );

    handle_1.set_connected(true);
    wait_for_condition(
        &rt,
        1500,
        || controller.status().cloudflare_state == CloudflareTunnelState::Connected,
        "cloudflared Starting -> Connected",
    )?;
    let status_connected = desktop_local_call(world, "web.server.status", json!({}))?;
    ensure!(
        status_connected["cloudflare_state"].as_str() == Some("connected")
            && status_connected["cloudflare_error"].is_null(),
        "expected connected status without error: {status_connected}"
    );
    assert_no_secret_in_disk_or_status(
        data_dir.path(),
        &status_connected,
        &all_secrets,
        "after Connected",
    )?;

    // Toggle Tailscale Serve OFF without killing Cloudflare Tunnel.
    let status_ts_off = controller.start(WebServerStartConfig {
        port: Some(port),
        tailscale_serve: false,
        cloudflare_tunnel: Some(true),
        cloudflare_url: None,
    })?;
    ensure!(
        !status_ts_off.tailscale_serve
            && status_ts_off.tailscale_url.is_none()
            && status_ts_off.cloudflare_tunnel
            && status_ts_off.cloudflare_state == CloudflareTunnelState::Connected
            && !handle_1.is_terminated()
            && factory.spawn_count() == 1
            && runner.disable_serve_count() == 1,
        "disabling Tailscale Serve must not kill or respawn Cloudflare Tunnel: {status_ts_off:?}"
    );

    // Re-enable Tailscale Serve, then toggle Cloudflare Tunnel OFF without disabling Tailscale Serve.
    let status_ts_back = controller.start(WebServerStartConfig {
        port: Some(port),
        tailscale_serve: true,
        cloudflare_tunnel: Some(true),
        cloudflare_url: None,
    })?;
    ensure!(
        status_ts_back.tailscale_serve
            && status_ts_back.cloudflare_tunnel
            && status_ts_back.cloudflare_state == CloudflareTunnelState::Connected
            && !handle_1.is_terminated()
            && factory.spawn_count() == 1,
        "re-enabling Tailscale Serve must preserve active Cloudflare Tunnel: {status_ts_back:?}"
    );

    let status_cf_off = controller.start(WebServerStartConfig {
        port: Some(port),
        tailscale_serve: true,
        cloudflare_tunnel: Some(false),
        cloudflare_url: None,
    })?;
    ensure!(
        status_cf_off.tailscale_serve
            && status_cf_off.tailscale_url.as_deref() == Some("https://canban-sim.tailnet.ts.net")
            && !status_cf_off.cloudflare_tunnel
            && status_cf_off.cloudflare_state == CloudflareTunnelState::Stopped
            && status_cf_off.cloudflare_error.is_none()
            && handle_1.is_terminated()
            && runner.disable_serve_count() == 1,
        "disabling Cloudflare Tunnel must terminate handle_1 without disabling Tailscale Serve: {status_cf_off:?}"
    );

    // Re-enable Cloudflare Tunnel alongside Tailscale Serve for crash/backoff/fatal/token tests.
    let _ = controller.start(WebServerStartConfig {
        port: Some(port),
        tailscale_serve: true,
        cloudflare_tunnel: Some(true),
        cloudflare_url: None,
    })?;
    wait_for_condition(
        &rt,
        1500,
        || factory.spawn_count() == 2,
        "re-enabled cloudflared spawn #2",
    )?;
    let (_, handle_2) = factory.spawn_at(1);
    handle_2.set_connected(true);
    wait_for_condition(
        &rt,
        1500,
        || controller.status().cloudflare_state == CloudflareTunnelState::Connected,
        "re-enabled cloudflared Connected",
    )?;

    // 6. Unexpected child exit (transient crash): `Reconnecting` + Clock-driven exponential backoff
    //    (`2s`, `4s`) + recovery to `Connected` once fault clears.
    handle_2.inject_exit(CloudflareExitStatus {
        code: Some(1),
        fatal_auth_error: false,
        message: Some("edge quic connection lost".to_owned()),
    });
    wait_for_condition(
        &rt,
        1500,
        || {
            let st = controller.status();
            st.cloudflare_state == CloudflareTunnelState::Reconnecting
                && st
                    .cloudflare_error
                    .as_deref()
                    .is_some_and(|e| e.contains("edge quic connection lost"))
        },
        "transient exit #1 -> Reconnecting",
    )?;
    // Let supervisor capture deadline_ms = clock.now_ms() + 2000 before advancing SimClock.
    pump_supervisor_ticks(&rt, 3);

    // Advance 1900ms (< 2000ms backoff): MUST NOT respawn early.
    world.advance(Duration::from_millis(1_900))?;
    pump_supervisor_ticks(&rt, 5);
    ensure!(
        factory.spawn_count() == 2,
        "supervisor must respect 2s Clock backoff and not respawn at 1900ms (spawns={})",
        factory.spawn_count()
    );

    // Advance remaining 100ms (total 2000ms): MUST respawn now.
    world.advance(Duration::from_millis(100))?;
    wait_for_condition(
        &rt,
        1500,
        || factory.spawn_count() == 3,
        "respawn after 2s Clock backoff",
    )?;

    // Second consecutive transient exit before connecting -> backoff escalates to 4s (`4000ms`).
    let (_, handle_3) = factory.spawn_at(2);
    handle_3.inject_exit(CloudflareExitStatus {
        code: Some(1),
        fatal_auth_error: false,
        message: Some("upstream handshake timeout".to_owned()),
    });
    wait_for_condition(
        &rt,
        1500,
        || {
            let st = controller.status();
            st.cloudflare_state == CloudflareTunnelState::Reconnecting
                && st
                    .cloudflare_error
                    .as_deref()
                    .is_some_and(|e| e.contains("upstream handshake timeout"))
        },
        "transient exit #2 -> Reconnecting",
    )?;
    pump_supervisor_ticks(&rt, 3);

    // Advance 3900ms (< 4000ms second backoff): MUST NOT respawn early.
    world.advance(Duration::from_millis(3_900))?;
    pump_supervisor_ticks(&rt, 5);
    ensure!(
        factory.spawn_count() == 3,
        "supervisor must respect 4s Clock backoff and not respawn at 3900ms (spawns={})",
        factory.spawn_count()
    );

    // Advance remaining 100ms (total 4000ms): MUST respawn and recover to Connected.
    world.advance(Duration::from_millis(100))?;
    wait_for_condition(
        &rt,
        1500,
        || factory.spawn_count() == 4,
        "respawn after 4s Clock backoff",
    )?;
    let (_, handle_4) = factory.spawn_at(3);
    handle_4.set_connected(true);
    wait_for_condition(
        &rt,
        1500,
        || {
            let st = controller.status();
            st.cloudflare_state == CloudflareTunnelState::Connected && st.cloudflare_error.is_none()
        },
        "recovery to Connected after transient backoff",
    )?;

    // 7. Fatal auth/token error exit: transitions to `Error` and halts retries permanently.
    handle_4.inject_exit(CloudflareExitStatus {
        code: Some(1),
        fatal_auth_error: true,
        message: Some("Provided Tunnel token is not valid.".to_owned()),
    });
    wait_for_condition(
        &rt,
        1500,
        || {
            let st = controller.status();
            st.cloudflare_state == CloudflareTunnelState::Error
                && st
                    .cloudflare_error
                    .as_deref()
                    .is_some_and(|e| e.contains("Provided Tunnel token is not valid."))
        },
        "fatal auth error -> Error state",
    )?;
    let status_fatal = desktop_local_call(world, "web.server.status", json!({}))?;
    assert_no_secret_in_disk_or_status(
        data_dir.path(),
        &status_fatal,
        &all_secrets,
        "after fatal auth error",
    )?;

    // Advance SimClock 60s (past max 30s backoff): MUST NOT spin/retry after fatal auth error.
    world.advance(Duration::from_secs(60))?;
    pump_supervisor_ticks(&rt, 5);
    ensure!(
        factory.spawn_count() == 4
            && controller.status().cloudflare_state == CloudflareTunnelState::Error,
        "fatal auth error must halt retries with zero extra spawns (spawns={})",
        factory.spawn_count()
    );
    world.hit("web_gateway.cloudflare_tunnel_lifecycle_and_recovery");

    // 8. Token update while running (`web.cloudflare.token.set` -> `on_cloudflare_token_changed`
    //    reconnects with new token; `web.cloudflare.token.clear` stops tunnel cleanly).
    let _ = desktop_local_call(
        world,
        "web.cloudflare.token.set",
        json!({ "token": secret_token_2 }),
    )?;
    wait_for_condition(
        &rt,
        1500,
        || factory.spawn_count() == 5,
        "spawn #5 after token update from Error state",
    )?;
    let (tok_5, handle_5) = factory.spawn_at(4);
    ensure!(
        tok_5 == secret_token_2,
        "token update must spawn cloudflared with new token_2"
    );
    handle_5.set_connected(true);
    wait_for_condition(
        &rt,
        1500,
        || controller.status().cloudflare_state == CloudflareTunnelState::Connected,
        "connected with token_2",
    )?;

    // Rotate token while actively Connected -> terminates handle_5 and spawns handle_6 with token_3.
    let _ = desktop_local_call(
        world,
        "web.cloudflare.token.set",
        json!({ "token": secret_token_3 }),
    )?;
    ensure!(
        handle_5.is_terminated(),
        "rotating token while running must terminate previous cloudflared handle"
    );
    wait_for_condition(
        &rt,
        1500,
        || factory.spawn_count() == 6,
        "spawn #6 after live token rotation",
    )?;
    let (tok_6, handle_6) = factory.spawn_at(5);
    ensure!(
        tok_6 == secret_token_3,
        "live token rotation must spawn cloudflared with new token_3"
    );
    handle_6.set_connected(true);
    wait_for_condition(
        &rt,
        1500,
        || controller.status().cloudflare_state == CloudflareTunnelState::Connected,
        "connected with token_3",
    )?;

    // Clearing token while running terminates handle_6 and stops tunnel cleanly (0 new spawns).
    let clear_resp = desktop_local_call(world, "web.cloudflare.token.clear", json!({}))?;
    ensure!(
        clear_resp["configured"].as_bool() == Some(false),
        "web.cloudflare.token.clear must return configured=false: {clear_resp}"
    );
    ensure!(
        handle_6.is_terminated(),
        "web.cloudflare.token.clear while running must terminate active cloudflared handle"
    );
    ensure!(
        factory.spawn_count() == 6,
        "web.cloudflare.token.clear must not spawn a replacement cloudflared process"
    );
    let status_cleared = desktop_local_call(world, "web.server.status", json!({}))?;
    ensure!(
        status_cleared["cloudflare_token_configured"].as_bool() == Some(false)
            && status_cleared["cloudflare_state"].as_str() == Some("error"),
        "expected cloudflare_token_configured=false & state=error after token.clear: {status_cleared}"
    );
    assert_no_secret_in_disk_or_status(
        data_dir.path(),
        &status_cleared,
        &all_secrets,
        "after token.clear",
    )?;

    // Re-set token_4 so tunnel reconnects before simulating daemon restart.
    let _ = desktop_local_call(
        world,
        "web.cloudflare.token.set",
        json!({ "token": secret_token_4 }),
    )?;
    wait_for_condition(
        &rt,
        1500,
        || factory.spawn_count() == 7,
        "spawn #7 after re-setting token_4",
    )?;
    let (tok_7, handle_7) = factory.spawn_at(6);
    ensure!(
        tok_7 == secret_token_4,
        "re-set token must pass token_4 to spawn_named"
    );
    handle_7.set_connected(true);
    wait_for_condition(
        &rt,
        1500,
        || controller.status().cloudflare_state == CloudflareTunnelState::Connected,
        "connected with token_4 before simulated restart",
    )?;

    // 9. Simulated daemon restart (`drop(controller)` without `stop()`):
    //    MUST terminate cloudflared handle on Drop (zero orphan process), leave Tailscale Serve
    //    intact, and `auto_start_if_enabled()` restores HTTP + Tailscale + Cloudflare via Vault!
    let disable_count_before_restart = runner.disable_serve_count();
    srv.set_web_gateway_controller(Arc::new(DetachedWebGatewayController));
    let owned_controller = Arc::try_unwrap(controller)
        .ok()
        .context("expected exclusive ownership of LiveWebGatewayController before drop")?;
    drop(owned_controller);

    ensure!(
        handle_7.is_terminated(),
        "dropping LiveWebGatewayController without stop() MUST terminate cloudflared child handle (zero orphan)"
    );
    ensure!(
        runner.disable_serve_count() == disable_count_before_restart,
        "dropping controller on daemon restart must leave Tailscale Serve intact"
    );
    let persisted_restart = load_persisted_config(data_dir.path());
    ensure!(
        persisted_restart.enabled
            && persisted_restart.port == port
            && persisted_restart.tailscale_serve
            && persisted_restart.cloudflare_tunnel
            && persisted_restart.cloudflare_url.as_deref() == Some("https://canban.example.com"),
        "web_server.json must retain full config across daemon restart: {persisted_restart:?}"
    );

    let controller_restarted = Arc::new(LiveWebGatewayController::with_cloudflare_factory(
        srv.clone(),
        runner.clone(),
        data_dir.path().to_path_buf(),
        Some(rt_handle),
        factory.clone(),
    ));
    srv.set_web_gateway_controller(controller_restarted.clone());
    let restored = controller_restarted
        .auto_start_if_enabled()?
        .context("expected auto_start_if_enabled() to restore HTTP + Tailscale + Cloudflare")?;
    ensure!(
        restored.running
            && restored.port == port
            && restored.tailscale_serve
            && restored.tailscale_url.as_deref() == Some("https://canban-sim.tailnet.ts.net")
            && restored.cloudflare_tunnel
            && restored.cloudflare_url.as_deref() == Some("https://canban.example.com")
            && restored.cloudflare_token_configured
            && restored.cloudflared_available,
        "auto_start_if_enabled() failed to restore full gateway state: {restored:?}"
    );
    wait_for_condition(
        &rt,
        1500,
        || factory.spawn_count() == 8,
        "spawn #8 after restart auto_start_if_enabled",
    )?;
    let (tok_8, handle_8) = factory.spawn_at(7);
    ensure!(
        tok_8 == secret_token_4,
        "restarted controller must load Vault token_4 automatically"
    );
    handle_8.set_connected(true);
    wait_for_condition(
        &rt,
        1500,
        || controller_restarted.status().cloudflare_state == CloudflareTunnelState::Connected,
        "restarted controller Cloudflare Connected",
    )?;
    let status_restored = desktop_local_call(world, "web.server.status", json!({}))?;
    assert_no_secret_in_disk_or_status(
        data_dir.path(),
        &status_restored,
        &all_secrets,
        "after restart auto_start_if_enabled",
    )?;

    // 10. Explicit `stop()` terminates cloudflared child handle cleanly and persists `enabled: false`.
    let stopped = controller_restarted.stop()?;
    ensure!(
        !stopped.running
            && stopped.cloudflare_state == CloudflareTunnelState::Stopped
            && stopped.cloudflare_error.is_none()
            && handle_8.is_terminated(),
        "explicit stop() must terminate cloudflared handle and report Stopped: {stopped:?}"
    );
    ensure!(
        runner.disable_serve_count() == disable_count_before_restart + 1,
        "explicit stop() must disable Tailscale Serve"
    );
    let persisted_stopped = load_persisted_config(data_dir.path());
    ensure!(
        !persisted_stopped.enabled
            && persisted_stopped.cloudflare_tunnel
            && persisted_stopped.cloudflare_url.as_deref() == Some("https://canban.example.com"),
        "explicit stop() must persist enabled=false while keeping saved tunnel settings: {persisted_stopped:?}"
    );

    srv.set_web_gateway_controller(Arc::new(DetachedWebGatewayController));
    let owned_restarted = Arc::try_unwrap(controller_restarted)
        .ok()
        .context("expected exclusive ownership of restarted controller before drop")?;
    drop(owned_restarted);

    let controller_after_stop = LiveWebGatewayController::with_cloudflare_factory(
        srv,
        runner,
        data_dir.path().to_path_buf(),
        Some(rt.handle().clone()),
        factory,
    );
    ensure!(
        controller_after_stop.auto_start_if_enabled()?.is_none(),
        "auto_start_if_enabled() must return Ok(None) after explicit stop()"
    );
    drop(controller_after_stop);
    rt.shutdown_timeout(Duration::from_secs(1));

    world.hit("web_gateway.cloudflare_tunnel_vault_and_restart");
    Ok(())
}

/// Source peer and HTTP Host/Origin framing for a simulated `/api/auth/pair` request.
struct TurmoilPairTarget<'a> {
    source_host: &'a str,
    target_addr: &'a str,
    origin: &'a str,
    host: &'a str,
}

/// Optional reverse-proxy / Cloudflare forwarded headers attached to a `/api/auth/pair` probe.
#[derive(Default)]
struct ForwardedProxyHeaders<'a> {
    cf_visitor: Option<&'a str>,
    x_fwd_proto: Option<&'a str>,
    cf_connecting_ip: Option<&'a str>,
}

fn send_turmoil_pair_request(
    world: &mut SimWorld,
    target: TurmoilPairTarget<'_>,
    proxy_headers: ForwardedProxyHeaders<'_>,
    code: &str,
    label: &str,
) -> Result<(u16, Option<String>, Value)> {
    let mut req = SimHttpRequest::post_json(
        "/api/auth/pair",
        &json!({
            "code": code,
            "device_label": label,
        }),
    )?
    .with_header("Host", target.host)
    .with_header("Origin", target.origin);
    if let Some(v) = proxy_headers.cf_visitor {
        req = req.with_header("cf-visitor", v);
    }
    if let Some(v) = proxy_headers.x_fwd_proto {
        req = req.with_header("x-forwarded-proto", v);
    }
    if let Some(v) = proxy_headers.cf_connecting_ip {
        req = req.with_header("cf-connecting-ip", v);
    }
    let resp = world.web_http_request_from_host(target.source_host, target.target_addr, req)?;
    let set_cookie = resp.header("set-cookie").map(str::to_owned);
    let body: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
    Ok((resp.status, set_cookie, body))
}

fn verify_web_public_internet_security_hardening(world: &mut crate::world::SimWorld) -> Result<()> {
    let loopback_target = format!("127.0.0.1:{SIM_WEB_PORT}");
    let cross_host_target = format!("{HOST}:{SIM_WEB_PORT}");

    // 1. When NO active pairing code exists (`entries.is_empty()`), 10 failed POST /api/auth/pair
    //    requests return 401 (NOT 429) and do NOT lock out a subsequent legitimate pairing code!
    //    Loopback peer (`source_host = HOST` dialing `127.0.0.1:SIM_WEB_PORT`) models local `cloudflared`.
    for attempt in 1..=10u32 {
        let (status, _, _) = send_turmoil_pair_request(
            world,
            TurmoilPairTarget {
                source_host: HOST,
                target_addr: &loopback_target,
                origin: "https://canban.example.com",
                host: "canban.example.com",
            },
            ForwardedProxyHeaders {
                cf_visitor: Some(r#"{"scheme":"https"}"#),
                cf_connecting_ip: Some("203.0.113.9"),
                ..Default::default()
            },
            &format!("SCAN{attempt:04}"),
            "Internet Scanner",
        )?;
        ensure!(
            status == 401,
            "attempt {attempt} with no active pairing code must return 401 (not 429), got {status}"
        );
    }

    // Immediately create a legitimate pairing code and pair via loopback + CF-Visitor: {"scheme":"https"}
    // from the same IP (`203.0.113.9`): proves 0 lockout AND verifies CF-Visitor HTTPS + `; Secure` cookie!
    let code_after_scan = desktop_local_call(world, "web.pair.create", json!({ "ttl_secs": 300 }))?
        ["code"]
        .as_str()
        .context("web.pair.create missing code")?
        .to_owned();
    let (status, set_cookie, body) = send_turmoil_pair_request(
        world,
        TurmoilPairTarget {
            source_host: HOST,
            target_addr: &loopback_target,
            origin: "https://canban.example.com",
            host: "canban.example.com",
        },
        ForwardedProxyHeaders {
            cf_visitor: Some(r#"{"scheme":"https"}"#),
            cf_connecting_ip: Some("203.0.113.9"),
            ..Default::default()
        },
        &code_after_scan,
        "Cloudflare Loopback Phone",
    )?;
    ensure!(
        status == 200 && body["authenticated"].as_bool() == Some(true),
        "legitimate pairing right after empty-queue scanner probes must succeed (200 OK), got {status}: {body}"
    );
    let cookie_hdr = set_cookie.context("missing Set-Cookie header on successful pair")?;
    ensure!(
        cookie_hdr.contains("; Secure"),
        "Set-Cookie under loopback CF-Visitor https must carry `; Secure`, got: {cookie_hdr}"
    );
    let paired_cookie_token = extract_session_cookie_token(&cookie_hdr)
        .context("failed to extract session token from Set-Cookie")?;

    // 2. Unauthenticated GET /api/auth/session MUST NOT include `host_name`;
    //    authenticated GET /api/auth/session DOES include `host_name` (over cross-host turmoil TCP).
    for token_opt in [None, Some("bogus-invalid-tok")] {
        let body = web_auth_session_check(world, token_opt)?;
        ensure!(
            body["authenticated"].as_bool() == Some(false),
            "expected authenticated=false: {body}"
        );
        ensure!(
            body.get("host_name").is_none(),
            "unauthenticated GET /api/auth/session must NOT leak host_name: {body}"
        );
    }

    let auth_body = web_auth_session_check(world, Some(&paired_cookie_token))?;
    ensure!(
        auth_body["authenticated"].as_bool() == Some(true)
            && auth_body["host_name"]
                .as_str()
                .is_some_and(|h| !h.trim().is_empty()),
        "authenticated GET /api/auth/session must include non-empty host_name: {auth_body}"
    );

    // 3. Active pairing code:
    //    - Non-loopback peer A (`web-client`) forging CF-Visitor / X-Forwarded-Proto / CF-Connecting-IP
    //      is NOT trusted (`403` on HTTPS Origin).
    //    - Non-loopback peer B (`ui-client`, distinct Turmoil IP) rotating forged CF-Connecting-IP
    //      over HTTP still rate-limits by real peer IP (`429` on attempt 5).
    //    - Loopback Cloudflare proxy: attacker `CF-Connecting-IP: 203.0.113.9` locks out after 5
    //      failures (`429`), while legitimate user `CF-Connecting-IP: 198.51.100.7` still pairs (`200`).
    let active_code =
        desktop_local_call(world, "web.pair.create", json!({ "ttl_secs": 300 }))?["code"]
            .as_str()
            .context("web.pair.create missing active code")?
            .to_owned();

    // Non-loopback peer A (`web-client`) forging CF-Visitor + X-Forwarded-Proto + CF-Connecting-IP -> 403 Forbidden.
    let (forged_status, _, _) = send_turmoil_pair_request(
        world,
        TurmoilPairTarget {
            source_host: WEB_CLIENT_HOST,
            target_addr: &cross_host_target,
            origin: "https://canban.example.com",
            host: "canban.example.com",
        },
        ForwardedProxyHeaders {
            cf_visitor: Some(r#"{"scheme":"https"}"#),
            x_fwd_proto: Some("https"),
            cf_connecting_ip: Some("198.51.100.99"),
        },
        &active_code,
        "Spoofed Proxy Attacker",
    )?;
    ensure!(
        forged_status == 403,
        "non-loopback peer with forged CF-Visitor/X-Forwarded-Proto must fail Origin check with 403, got {forged_status}"
    );

    // Non-loopback peer B (`ui-client`) rotating forged CF-Connecting-IP over HTTP still hits per-peer-IP lockout on attempt 5.
    for attempt in 1..=5u32 {
        let spoofed_ip = format!("198.51.100.{}", 20 + attempt);
        let (status, _, _) = send_turmoil_pair_request(
            world,
            TurmoilPairTarget {
                source_host: PRIMARY_CLIENT,
                target_addr: &cross_host_target,
                origin: "http://canban.example.com",
                host: "canban.example.com",
            },
            ForwardedProxyHeaders {
                cf_connecting_ip: Some(&spoofed_ip),
                ..Default::default()
            },
            &format!("NONL{attempt:04}"),
            "Spoofed IP Attacker",
        )?;
        let expected = if attempt < 5 { 401 } else { 429 };
        ensure!(
            status == expected,
            "non-loopback rotating CF-Connecting-IP attempt {attempt}: expected {expected}, got {status}"
        );
    }

    // Loopback Cloudflare proxy: attacker 203.0.113.9 fails 5 times -> 429 lockout for 203.0.113.9.
    for attempt in 1..=5u32 {
        let (status, _, _) = send_turmoil_pair_request(
            world,
            TurmoilPairTarget {
                source_host: HOST,
                target_addr: &loopback_target,
                origin: "https://canban.example.com",
                host: "canban.example.com",
            },
            ForwardedProxyHeaders {
                cf_visitor: Some(r#"{"scheme":"https"}"#),
                cf_connecting_ip: Some("203.0.113.9"),
                ..Default::default()
            },
            &format!("ATTK{attempt:04}"),
            "CF Attacker",
        )?;
        let expected = if attempt < 5 { 401 } else { 429 };
        ensure!(
            status == expected,
            "attacker 203.0.113.9 attempt {attempt}: expected {expected}, got {status}"
        );
    }

    // Locked-out attacker 203.0.113.9 is rejected with 429 even with the valid code.
    let (attacker_valid_status, _, _) = send_turmoil_pair_request(
        world,
        TurmoilPairTarget {
            source_host: HOST,
            target_addr: &loopback_target,
            origin: "https://canban.example.com",
            host: "canban.example.com",
        },
        ForwardedProxyHeaders {
            cf_visitor: Some(r#"{"scheme":"https"}"#),
            cf_connecting_ip: Some("203.0.113.9"),
            ..Default::default()
        },
        &active_code,
        "CF Attacker Locked",
    )?;
    ensure!(
        attacker_valid_status == 429,
        "locked-out attacker 203.0.113.9 must receive 429 even with valid code, got {attacker_valid_status}"
    );

    // Legitimate user 198.51.100.7 STILL pairs successfully with the valid code (200 OK + `; Secure`).
    let (legit_status, legit_cookie, legit_body) = send_turmoil_pair_request(
        world,
        TurmoilPairTarget {
            source_host: HOST,
            target_addr: &loopback_target,
            origin: "https://canban.example.com",
            host: "canban.example.com",
        },
        ForwardedProxyHeaders {
            cf_visitor: Some(r#"{"scheme":"https"}"#),
            cf_connecting_ip: Some("198.51.100.7"),
            ..Default::default()
        },
        &active_code,
        "Legitimate iPhone",
    )?;
    ensure!(
        legit_status == 200 && legit_body["authenticated"].as_bool() == Some(true),
        "legitimate user 198.51.100.7 must still pair while 203.0.113.9 is locked out, got {legit_status}: {legit_body}"
    );
    let cookie_hdr = legit_cookie.context("missing Set-Cookie for legitimate CF user")?;
    ensure!(
        cookie_hdr.contains("; Secure"),
        "legitimate CF user cookie must carry `; Secure`, got: {cookie_hdr}"
    );
    let legit_session_token = extract_session_cookie_token(&cookie_hdr)
        .context("failed to extract legitimate CF user session token")?;

    // 4. POST /api/rpc MUST block `web.cloudflare.token.set` and `web.cloudflare.token.clear` (403 Forbidden),
    //    while allowing normal authenticated RPCs over loopback CF-Visitor https.
    let had_token_before = world
        .server(HOST)
        .context("server missing")?
        .has_cloudflare_tunnel_token();
    let allowed_req = SimHttpRequest::post_json(
        "/api/rpc",
        &json!({
            "method": "app.state",
            "params": {},
        }),
    )?
    .with_header("Host", "canban.example.com")
    .with_header("Origin", "https://canban.example.com")
    .with_header("cf-visitor", r#"{"scheme":"https"}"#)
    .with_cookie_token(&legit_session_token);
    let allowed_resp = world.web_http_request_from_host(HOST, &loopback_target, allowed_req)?;
    ensure!(
        allowed_resp.status == 200,
        "allowed RPC over loopback CF-Visitor https expected 200 OK, got {}",
        allowed_resp.status
    );

    for (method, params) in [
        (
            "web.cloudflare.token.set",
            json!({ "token": "should-never-be-accepted-via-webui" }),
        ),
        ("web.cloudflare.token.clear", json!({})),
    ] {
        let req = SimHttpRequest::post_json(
            "/api/rpc",
            &json!({
                "method": method,
                "params": params,
            }),
        )?
        .with_header("Host", "canban.example.com")
        .with_header("Origin", "https://canban.example.com")
        .with_header("cf-visitor", r#"{"scheme":"https"}"#)
        .with_cookie_token(&legit_session_token);
        let resp = world.web_http_request_from_host(HOST, &loopback_target, req)?;
        ensure!(
            resp.status == 403,
            "POST /api/rpc {method} MUST be blocked with 403 Forbidden, got {}",
            resp.status
        );
    }
    ensure!(
        world
            .server(HOST)
            .context("server missing")?
            .has_cloudflare_tunnel_token()
            == had_token_before,
        "blocked POST /api/rpc cloudflare token RPCs must not mutate Vault state"
    );

    // 5. `diagnostics.status` reports `toolchain.cloudflared` cleanly (both absent & present).
    let diag_missing = desktop_local_call(world, "diagnostics.status", json!({}))?;
    let cf_diag_missing = &diag_missing["toolchain"]["cloudflared"];
    ensure!(
        cf_diag_missing["available"].as_bool() == Some(false)
            && cf_diag_missing["path"].is_null()
            && cf_diag_missing["version"].is_null()
            && cf_diag_missing["error"]
                .as_str()
                .is_some_and(|e| e.to_ascii_lowercase().contains("cloudflared")),
        "diagnostics.status toolchain.cloudflared missing-binary shape mismatch: {cf_diag_missing}"
    );

    let sim_exec = world
        .exec_runner(HOST)
        .context("SimExec missing on local-server")?;
    sim_exec.register_executable("cloudflared", "/sim/bin/cloudflared");
    let diag_present = desktop_local_call(world, "diagnostics.status", json!({}))?;
    let cf_diag_present = &diag_present["toolchain"]["cloudflared"];
    ensure!(
        cf_diag_present["available"].as_bool() == Some(true)
            && cf_diag_present["path"].as_str() == Some("/sim/bin/cloudflared")
            && cf_diag_present["version"]
                .as_str()
                .is_some_and(|v| v.contains("cloudflared"))
            && cf_diag_present["error"].is_null(),
        "diagnostics.status toolchain.cloudflared available-binary shape mismatch: {cf_diag_present}"
    );

    world.hit("web_gateway.public_internet_security_hardening");
    Ok(())
}

fn verify_web_device_local_preferences_and_session_isolation(
    world: &mut crate::world::SimWorld,
    seed: u64,
) -> Result<()> {
    let host_utilities_before = desktop_local_call(world, "utilities.state", json!({}))?;
    let desktop_json_path = world.servers[HOST].home.join("config/desktop.json");
    let desktop_json_before = std::fs::read(&desktop_json_path).ok();

    let dir = world.project_dir("web-prefs-proj")?;
    let proj = desktop_local_call(
        world,
        "project.create",
        json!({ "name": "Web Prefs Project", "directory": dir }),
    )?;
    let pid = proj["id"].as_str().context("pid")?.to_owned();

    let pair_code_1 =
        desktop_local_call(world, "web.pair.create", json!({ "ttl_secs": 300 }))?["code"]
            .as_str()
            .context("pair_code_1")?
            .to_owned();
    let pair_code_2 =
        desktop_local_call(world, "web.pair.create", json!({ "ttl_secs": 300 }))?["code"]
            .as_str()
            .context("pair_code_2")?
            .to_owned();
    let pair_code_3 =
        desktop_local_call(world, "web.pair.create", json!({ "ttl_secs": 300 }))?["code"]
            .as_str()
            .context("pair_code_3")?
            .to_owned();

    let storage = SimWebStorage::new();
    let host = SimWebHost::for_turmoil(world, HOST, storage.clone(), world.now_ms());
    let engine_actor = SimWebEngineHandle::spawn(world, host.clone())?;

    // Pair Session 1 via real cross-host turmoil `POST /api/auth/pair`.
    let (s1_id, cookie_1) = {
        let code_1 = pair_code_1.clone();
        let host_c = host.clone();
        engine_actor.run(world, 15_000, move |engine| async move {
            engine.set_chat_send_trigger_turn(Some(false));
            let s1 = engine
                .auth_pair(&code_1, "Phone Session 1")
                .await
                .map_err(|e| anyhow::anyhow!("pair s1: {e}"))?;
            ensure!(s1.authenticated && s1.session_id.is_some());
            let cookie_1 = host_c.cookie_token().context("missing session 1 cookie")?;
            Ok((s1.session_id.unwrap(), cookie_1))
        })?
    };

    // Direct HTTP POST /api/rpc for `utilities.configure` MUST remain 403 Forbidden,
    // while `usage.status` is allowed (over real cross-host turmoil TCP).
    let authority = format!("{HOST}:{SIM_WEB_PORT}");
    let blocked_req = SimHttpRequest::post_json(
        "/api/rpc",
        &json!({
            "method": "utilities.configure",
            "params": { "theme": "dracula", "last_project": pid },
        }),
    )?
    .with_header("Host", &authority)
    .with_header("Origin", format!("http://{authority}"))
    .with_cookie_token(&cookie_1);
    let blocked_resp = world.web_http_request(HOST, blocked_req)?;
    ensure!(
        blocked_resp.status == 403,
        "POST /api/rpc utilities.configure must remain 403 Forbidden, got {}",
        blocked_resp.status
    );

    let usage_req = SimHttpRequest::post_json(
        "/api/rpc",
        &json!({
            "method": "usage.status",
            "params": {},
        }),
    )?
    .with_header("Host", &authority)
    .with_header("Origin", format!("http://{authority}"))
    .with_cookie_token(&cookie_1);
    let usage_resp = world.web_http_request(HOST, usage_req)?;
    ensure!(
        usage_resp.status == 200,
        "POST /api/rpc usage.status must be allowed (200 OK), got {}",
        usage_resp.status
    );

    // Run local preference validation, Session 1 -> Session 2 switch, WS 4401 cleanup,
    // and Session 3 setup on `"web-client"`'s Turmoil `LocalSet`!
    let s3_id = {
        let pid_c = pid.clone();
        let storage_c = storage.clone();
        let host_c = host.clone();
        let code_2 = pair_code_2.clone();
        let code_3 = pair_code_3.clone();
        engine_actor.run(world, 60_000, move |engine| async move {
            // Local `WebClientEngine` configures device `theme` + session `last_project` (unqualified + qualified).
            let configured = engine
                .call_routed(
                    "utilities.configure",
                    json!({ "theme": "dracula", "last_project": pid_c }),
                )
                .await
                .map_err(|e| anyhow::anyhow!("local configure unqualified: {e}"))?;
            ensure!(
                configured["preferences"]["theme"].as_str() == Some("dracula")
                    && configured["preferences"]["last_project"].as_str() == Some(pid_c.as_str()),
                "unexpected local preferences state: {configured}"
            );

            let qualified_remote = "host::remote-alpha::proj-42";
            let configured_remote = engine
                .call_routed(
                    "utilities.configure",
                    json!({ "last_project": qualified_remote }),
                )
                .await
                .map_err(|e| anyhow::anyhow!("local configure qualified: {e}"))?;
            ensure!(
                configured_remote["preferences"]["last_project"].as_str()
                    == Some(qualified_remote),
                "qualified remote last_project must be accepted: {configured_remote}"
            );

            // Invalid `last_project` values and unknown themes must be rejected without corrupting storage.
            let stored_before_invalid = storage_c.get_raw(WEB_SESSION_PREFS_STORAGE_KEY);
            for invalid in [
                json!(""),
                json!("bad\nproject"),
                json!("host::local::proj-1"),
                json!("host::remote-a::host::nested::proj-1"),
                json!("x".repeat(600)),
                json!(12345),
            ] {
                let err = engine
                    .call_routed("utilities.configure", json!({ "last_project": invalid }))
                    .await;
                ensure!(
                    err.is_err(),
                    "invalid last_project {invalid:?} must be rejected"
                );
            }
            ensure!(
                engine
                    .call_routed("utilities.configure", json!({ "theme": "unknown-theme" }))
                    .await
                    .is_err(),
                "unknown theme must be rejected"
            );
            ensure!(
                storage_c.get_raw(WEB_SESSION_PREFS_STORAGE_KEY) == stored_before_invalid,
                "rejected preferences mutated stored JSON!"
            );

            // Populate session outbox + chat_cache before triggering session switch & WS 4401.
            host_c.set_online(false);
            let _ = engine
                .enqueue_chat_send(
                    canban_bots::MAIN_THREAD_ID.to_owned(),
                    format!("Session 1 offline msg (seed={seed})"),
                    false,
                )
                .await;
            host_c.set_online(true);
            let snap1 = engine
                .merged_snapshot_if_changed()
                .await
                .map_err(|e| anyhow::anyhow!("snap1: {e}"))?
                .context("snap1")?;
            let seq1 = snap1
                .chat_threads
                .iter()
                .find(|t| t.id == canban_bots::MAIN_THREAD_ID)
                .map(|t| t.last_sequence)
                .unwrap_or(0);
            let _ = engine
                .sync_chat_thread(canban_bots::MAIN_THREAD_ID, seq1, false, false)
                .await;
            ensure!(
                storage_c.get_raw(WEB_CHAT_OUTBOX_STORAGE_KEY).is_some()
                    && storage_c.get_raw(WEB_SESSION_PREFS_STORAGE_KEY).is_some()
                    && storage_c.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_some(),
                "expected all web storage keys populated before session switch"
            );

            // Switch to Session 2 -> clears chat_cache, outbox, and last_project, while KEEPING theme!
            let s2 = engine
                .auth_pair(&code_2, "Phone Session 2")
                .await
                .map_err(|e| anyhow::anyhow!("pair s2: {e}"))?;
            ensure!(s2.authenticated && s2.session_id.as_deref() != Some(s1_id.as_str()));
            let state_after_switch = engine
                .call_routed("utilities.state", json!({}))
                .await
                .map_err(|e| anyhow::anyhow!("state after switch: {e}"))?;
            ensure!(
                state_after_switch["preferences"]["theme"].as_str() == Some("dracula")
                    && state_after_switch["preferences"]["last_project"].is_null()
                    && engine.outbox_len() == 0
                    && storage_c.get_raw(WEB_CHAT_OUTBOX_STORAGE_KEY).is_none()
                    && storage_c.get_raw(WEB_CHAT_CACHE_STORAGE_KEY).is_none(),
                "session switch must clear last_project/outbox/chat_cache while preserving device theme: {state_after_switch}"
            );

            // Save new last_project in session 2, then trigger WS close `4401` -> clears session prefs, keeps theme!
            let _ = engine
                .call_routed("utilities.configure", json!({ "last_project": pid_c }))
                .await
                .map_err(|e| anyhow::anyhow!("save s2 last_project: {e}"))?;
            engine.connect_ws();
            let gen_s2 = engine.active_socket_gen();
            engine.on_ws_open(gen_s2);
            let _ = engine
                .on_ws_closed(gen_s2, Some(WS_CLOSE_SESSION_REVOKED))
                .await;
            ensure!(!engine.is_authenticated());
            let state_after_4401 = engine
                .call_routed("utilities.state", json!({}))
                .await
                .map_err(|e| anyhow::anyhow!("state after 4401: {e}"))?;
            ensure!(
                state_after_4401["preferences"]["theme"].as_str() == Some("dracula")
                    && state_after_4401["preferences"]["last_project"].is_null()
                    && storage_c.get_raw(WEB_SESSION_PREFS_STORAGE_KEY).is_none()
                    && storage_c.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_some(),
                "WS 4401 must clear session last_project while preserving device theme: {state_after_4401}"
            );

            // Pair Session 3, populate last_project + outbox + chat_cache before Desktop revokes it!
            let s3 = engine
                .auth_pair(&code_3, "Phone Session 3")
                .await
                .map_err(|e| anyhow::anyhow!("pair s3: {e}"))?;
            let s3_id = s3
                .session_id
                .clone()
                .context("expected session_id on pair s3")?;
            let _ = engine
                .call_routed("utilities.configure", json!({ "last_project": pid_c }))
                .await
                .map_err(|e| anyhow::anyhow!("save s3 last_project: {e}"))?;
            host_c.set_online(false);
            let _ = engine
                .enqueue_chat_send(
                    canban_bots::MAIN_THREAD_ID.to_owned(),
                    format!("Session 3 offline msg before HTTP 401 (seed={seed})"),
                    false,
                )
                .await;
            host_c.set_online(true);
            let _ = engine
                .sync_chat_thread(canban_bots::MAIN_THREAD_ID, seq1, false, false)
                .await;
            ensure!(
                storage_c.get_raw(WEB_CHAT_OUTBOX_STORAGE_KEY).is_some()
                    && storage_c.get_raw(WEB_CHAT_CACHE_STORAGE_KEY).is_some()
                    && storage_c.get_raw(WEB_SESSION_PREFS_STORAGE_KEY).is_some(),
                "expected session 3 keys populated before HTTP 401 test"
            );
            Ok(s3_id)
        })?
    };

    // Desktop revokes Session 3 via `MultiHostClient` (`world.client_call`).
    let revoke_s3 = desktop_local_call(world, "web.session.revoke", json!({ "id": s3_id }))?;
    ensure!(revoke_s3["revoked"].as_bool() == Some(true));

    // Authenticated POST /api/rpc over cross-host turmoil TCP -> HTTP 401 MUST clear session keys while keeping theme!
    {
        let storage_c = storage.clone();
        engine_actor.run(world, 15_000, move |engine| async move {
            let rpc_401 = engine
                .call_routed("app.state", json!({ "view": "mobile" }))
                .await;
            ensure!(
                matches!(rpc_401, Err(WebRpcError::Unauthorized(_))),
                "revoked session POST /api/rpc must return WebRpcError::Unauthorized, got {rpc_401:?}"
            );
            ensure!(!engine.is_authenticated());
            let state_after_http_401 = engine
                .call_routed("utilities.state", json!({}))
                .await
                .map_err(|e| anyhow::anyhow!("state after HTTP 401: {e}"))?;
            ensure!(
                state_after_http_401["preferences"]["theme"].as_str() == Some("dracula")
                    && state_after_http_401["preferences"]["last_project"].is_null()
                    && engine.outbox_len() == 0
                    && storage_c.get_raw(WEB_CHAT_OUTBOX_STORAGE_KEY).is_none()
                    && storage_c.get_raw(WEB_CHAT_CACHE_STORAGE_KEY).is_none()
                    && storage_c.get_raw(WEB_SESSION_PREFS_STORAGE_KEY).is_none()
                    && storage_c.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_some(),
                "HTTP 401 must clear chat_cache/outbox/last_project while preserving device theme: {state_after_http_401}"
            );
            Ok(())
        })?;
    }

    // Host `AppServer` preferences (`desktop.json`) MUST be completely untouched!
    let host_utilities_after = desktop_local_call(world, "utilities.state", json!({}))?;
    ensure!(
        host_utilities_after["preferences"] == host_utilities_before["preferences"],
        "WebUI preferences leaked into host AppServer preferences! before={host_utilities_before} after={host_utilities_after}"
    );
    ensure!(
        std::fs::read(&desktop_json_path).ok() == desktop_json_before,
        "WebUI preferences modified host config/desktop.json!"
    );

    world.hit("web_gateway.device_local_preferences_and_session_isolation");
    Ok(())
}

fn verify_web_ws_keepalive_revocation_and_503(world: &mut crate::world::SimWorld) -> Result<()> {
    let srv = world.server(HOST).context("server missing")?;
    let (session_id, session_token) = pair_new_session(world, "Live WS Keepalive Phone")?;
    let pair_code =
        desktop_local_call(world, "web.pair.create", json!({ "ttl_secs": 300 }))?["code"]
            .as_str()
            .context("pair_code")?
            .to_owned();

    let app = canban_web::router_with_ws_keepalive(
        GatewayBackend::InProcess(srv),
        None,
        Duration::from_millis(60),
    );
    let _aux_guard = world.spawn_web_router_on(HOST, AUX_KEEPALIVE_WEB_PORT, app)?;
    let authority = format!("{HOST}:{AUX_KEEPALIVE_WEB_PORT}");

    // 1. Transient backend failpoints on `web.session.verify` and `web.pair.exchange` MUST
    //    return HTTP 503 (NOT 401, NOT 500 with `authenticated: false`) over cross-host turmoil TCP.
    world.failpoints(HOST).arm(
        "web.session.verify",
        FailpointAction::FailOnce("injected transient sqlite busy".into()),
    );
    let req_503_sess = SimHttpRequest::get("/api/auth/session")
        .with_header("Host", &authority)
        .with_cookie_token(&session_token);
    let resp_503_sess =
        world.web_http_request_on_port(HOST, AUX_KEEPALIVE_WEB_PORT, req_503_sess)?;
    let body_503_sess = resp_503_sess.json()?;
    ensure!(
        resp_503_sess.status == 503 && body_503_sess.get("authenticated").is_none(),
        "GET /api/auth/session under transient backend fault must return 503 without authenticated:false, got {}: {body_503_sess}",
        resp_503_sess.status
    );

    world.failpoints(HOST).arm(
        "web.pair.exchange",
        FailpointAction::FailOnce("injected transient backend restart".into()),
    );
    let req_503_pair = SimHttpRequest::post_json(
        "/api/auth/pair",
        &json!({
            "code": pair_code,
            "device_label": "Retryable Phone",
        }),
    )?
    .with_header("Host", &authority)
    .with_header("Origin", format!("http://{authority}"));
    let resp_503_pair =
        world.web_http_request_on_port(HOST, AUX_KEEPALIVE_WEB_PORT, req_503_pair)?;
    let body_503_pair = resp_503_pair.json()?;
    ensure!(
        resp_503_pair.status == 503 && body_503_pair.get("authenticated").is_none(),
        "POST /api/auth/pair under transient backend fault must return 503 without authenticated:false, got {}: {body_503_pair}",
        resp_503_pair.status
    );

    // 2. Live WebSocket over cross-host `turmoil::net::TcpStream` (`"web-client"` -> `HOST:AUX_KEEPALIVE_WEB_PORT`):
    //    - Replies `{"type":"pong"}` to `{"type":"ping"}`.
    //    - Keepalive tick survives transient `web.session.verify` fault (does NOT close 4401!).
    //    - Session revocation promptly sends explicit close frame `4401`.
    let failpoints = world.failpoints(HOST);
    let mut ws = SimWsClient::connect(world, HOST, AUX_KEEPALIVE_WEB_PORT, &session_token)?;

    // App-level ping -> pong round-trip.
    ws.send_text(r#"{"type":"ping"}"#)?;
    let mut got_pong = false;
    for _ in 0..8 {
        match ws.recv_frame(world, Duration::from_secs(2))? {
            SimWsFrame::Text(txt) => {
                let parsed: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
                if parsed["type"].as_str() == Some("pong") {
                    got_pong = true;
                    break;
                }
            }
            SimWsFrame::Ping(p) => {
                let _ = ws.send_pong(&p);
            }
            other => bail!("unexpected WS frame waiting for pong: {other:?}"),
        }
    }
    ensure!(
        got_pong,
        "gateway WS did not reply with {{\"type\":\"pong\"}}"
    );

    // Arm transient failpoint on `web.session.verify` right before the 60ms virtual keepalive tick.
    // Snapshot the fired count first so any pre-armed Ping already in flight cannot vacuously
    // satisfy the check: we require BOTH `fired == fired_before + 1` AND a post-fault Ping!
    let fired_before = failpoints.stats_for("web.session.verify").fired;
    failpoints.arm(
        "web.session.verify",
        FailpointAction::FailOnce("transient verify blip".into()),
    );
    // Wait for the server's transport Ping frame emitted AFTER the failpoint actually fired.
    let mut saw_keepalive_ping = false;
    for _ in 0..24 {
        match ws.recv_frame(world, Duration::from_secs(2))? {
            SimWsFrame::Ping(p) => {
                ws.send_pong(&p)?;
                if failpoints.stats_for("web.session.verify").fired > fired_before {
                    saw_keepalive_ping = true;
                    break;
                }
            }
            SimWsFrame::Text(_) => {}
            SimWsFrame::Close(code, reason) => {
                bail!("WS falsely closed on transient verify error: code={code:?} reason={reason}");
            }
            other => bail!("unexpected frame during keepalive transient fault: {other:?}"),
        }
    }
    let fired_after = failpoints.stats_for("web.session.verify").fired;
    ensure!(
        saw_keepalive_ping && fired_after == fired_before + 1,
        "expected web.session.verify FailOnce to fire exactly once (before={fired_before}, after={fired_after}) and keepalive Ping to continue (saw_ping={saw_keepalive_ping})"
    );

    // Confirm socket is STILL alive by doing a second app-level ping -> pong!
    ws.send_text(r#"{"type":"ping"}"#)?;
    let mut got_second_pong = false;
    for _ in 0..8 {
        match ws.recv_frame(world, Duration::from_secs(2))? {
            SimWsFrame::Text(txt) => {
                let parsed: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
                if parsed["type"].as_str() == Some("pong") {
                    got_second_pong = true;
                    break;
                }
            }
            SimWsFrame::Ping(p) => {
                let _ = ws.send_pong(&p);
            }
            SimWsFrame::Close(code, reason) => {
                bail!("WS closed unexpectedly before revocation: code={code:?} reason={reason}");
            }
            other => bail!("unexpected frame waiting for second pong: {other:?}"),
        }
    }
    ensure!(
        got_second_pong,
        "WS did not stay alive after transient verify fault"
    );

    // Now Desktop revokes the session -> live WS MUST promptly receive explicit close code 4401!
    let revoke_res = desktop_local_call(world, "web.session.revoke", json!({ "id": session_id }))?;
    ensure!(revoke_res["revoked"].as_bool() == Some(true));

    let mut close_code: Option<u16> = None;
    for _ in 0..12 {
        match ws.recv_frame(world, Duration::from_secs(2))? {
            SimWsFrame::Close(code, _reason) => {
                close_code = code;
                break;
            }
            SimWsFrame::Ping(p) => {
                let _ = ws.send_pong(&p);
            }
            SimWsFrame::Text(_) => {}
            SimWsFrame::Eof => break,
            SimWsFrame::Pong(_) => {}
        }
    }
    ensure!(
        close_code == Some(WS_CLOSE_SESSION_REVOKED),
        "expected WS Close(4401) on session revocation, got {close_code:?}"
    );
    ws.close();
    world.web_http_pool().clear_host(HOST);

    world.hit("web_gateway.ws_keepalive_revocation_4401_and_503");
    Ok(())
}

fn pair_new_session(world: &mut crate::world::SimWorld, label: &str) -> Result<(String, String)> {
    world.web_pair_via_desktop(HOST, label)
}
