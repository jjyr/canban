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
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Method, Request, StatusCode, header},
};
use canban_app_server::{WebGatewayController as _, WebPushSendOutcome};
use canban_exec::{CommandRunner, CommandSpec, ExecOutput, ShellEnvSnapshot};
use canban_types::{GLOBAL_PROJECT_ID, WebPushMessage, WebServerStartConfig};
use canban_web::{
    GatewayBackend, LiveWebGatewayController, SESSION_COOKIE_NAME,
    controller::load_persisted_config,
};
use flate2::read::GzDecoder;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    web_push_fake::{TEST_AUTH_B64, TEST_P256DH_B64},
    world::{SimWorldConfig, run_with_world},
};

const HOST: &str = "local-server";

pub fn run(seed: u64) -> Result<u64> {
    let cfg = SimWorldConfig::desktop_default(seed, "web_gateway_lifecycle");
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        let web_push = world
            .web_push(HOST)
            .context("SimWebPushTransport missing on local-server")?;

        // 1. Pairing & Rate Limiting + Single-Use
        let pair_created =
            world.server_call(HOST, "web.pair.create", json!({ "ttl_secs": 300 }))?;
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
                .server_call(
                    HOST,
                    "web.pair.exchange",
                    json!({
                        "code": format!("ZZZZ{attempt:04}"),
                        "device_label": "Brute Force Probe",
                    }),
                )
                .expect_err("wrong pairing code must fail");
            let msg = format!("{err:#}");
            if attempt < 5 {
                ensure!(
                    msg.contains("Invalid or expired pairing code"),
                    "attempt {attempt}: expected invalid code error, got: {msg}"
                );
            } else {
                ensure!(
                    msg.contains("Too many failed pairing attempts"),
                    "attempt 5: expected 60s lockout rate-limit error, got: {msg}"
                );
            }
        }

        // Valid code must still be rejected during the 60s lockout window.
        let locked_err = world
            .server_call(
                HOST,
                "web.pair.exchange",
                json!({
                    "code": pair_code,
                    "device_label": "Locked Phone",
                }),
            )
            .expect_err("valid code must be rejected while rate-limited");
        ensure!(
            format!("{locked_err:#}").contains("Too many failed pairing attempts"),
            "expected lockout error during cooldown, got: {locked_err:#}"
        );

        // Advance simulated clock 61s to clear lockout; valid code must now succeed.
        world.advance(Duration::from_secs(61))?;
        let exchanged = world.server_call(
            HOST,
            "web.pair.exchange",
            json!({
                "code": pair_code,
                "device_label": "iPhone Safari",
            }),
        )?;
        let session_1_id = exchanged["session"]["id"]
            .as_str()
            .context("web.pair.exchange missing session.id")?
            .to_owned();
        let session_1_token = exchanged["token"]
            .as_str()
            .context("web.pair.exchange missing token")?
            .to_owned();
        ensure!(
            !session_1_token.is_empty(),
            "session token must be non-empty"
        );

        // Second replay of the same pairing code MUST fail (single-use).
        let replay_err = world
            .server_call(
                HOST,
                "web.pair.exchange",
                json!({
                    "code": pair_code,
                    "device_label": "Replay Attacker",
                }),
            )
            .expect_err("replayed pairing code must fail");
        ensure!(
            format!("{replay_err:#}").contains("Invalid or expired pairing code"),
            "expected invalid/expired error on code replay, got: {replay_err:#}"
        );
        world.hit("web_gateway.pairing_rate_limit_and_single_use");

        // 2. Session Verify, Presence & Revocation (with cascading push subscription deletion)
        let verified = world.server_call(
            HOST,
            "web.session.verify",
            json!({ "token": session_1_token }),
        )?;
        ensure!(
            verified["authenticated"].as_bool() == Some(true)
                && verified["session"]["id"].as_str() == Some(session_1_id.as_str()),
            "web.session.verify should authenticate active session: {verified}"
        );

        let presence_ok = world.server_call(
            HOST,
            "web.presence.set",
            json!({ "session_id": session_1_id, "foreground": true }),
        )?;
        ensure!(
            presence_ok["ok"].as_bool() == Some(true),
            "web.presence.set failed: {presence_ok}"
        );
        ensure!(
            world
                .server(HOST)
                .context("server missing")?
                .has_foreground_web_session_id(&session_1_id),
            "expected server to track session_1 as foreground"
        );

        // Attach a push subscription to session_1 so revocation proves cascading deletion.
        let _ = world.server_call(
            HOST,
            "web.push.subscribe",
            json!({
                "session_id": session_1_id,
                "endpoint": "https://fcm.googleapis.com/fcm/send/revoke-cascade-1",
                "p256dh": TEST_P256DH_B64,
                "auth": TEST_AUTH_B64,
                "user_agent": "CanbanSim/1.0",
            }),
        )?;
        let status_before_revoke = world.server_call(
            HOST,
            "web.push.status",
            json!({ "session_id": session_1_id }),
        )?;
        ensure!(
            status_before_revoke["subscribed_count"].as_u64() == Some(1),
            "expected 1 push subscription before revoke: {status_before_revoke}"
        );

        let listed = world.server_call(HOST, "web.session.list", json!({}))?;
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
            world.server_call(HOST, "web.session.revoke", json!({ "id": session_1_id }))?;
        ensure!(
            revoked["revoked"].as_bool() == Some(true),
            "web.session.revoke must return revoked=true: {revoked}"
        );

        // Revocation must delete the session's push subscriptions.
        let status_after_revoke = world.server_call(
            HOST,
            "web.push.status",
            json!({ "session_id": session_1_id }),
        )?;
        ensure!(
            status_after_revoke["subscribed_count"].as_u64() == Some(0),
            "revoking session must delete its push subscriptions: {status_after_revoke}"
        );

        // Subsequent verify & presence calls on the revoked session must fail.
        let verified_after = world.server_call(
            HOST,
            "web.session.verify",
            json!({ "token": session_1_token }),
        )?;
        ensure!(
            verified_after["authenticated"].as_bool() == Some(false),
            "revoked session must not verify as authenticated: {verified_after}"
        );
        let presence_after = world.server_call(
            HOST,
            "web.presence.set",
            json!({ "session_id": session_1_id, "foreground": true }),
        );
        ensure!(
            presence_after.is_err(),
            "web.presence.set on revoked session must fail"
        );
        world.hit("web_gateway.session_lifecycle_and_revocation");

        // 3. VAPID Public Key & SSRF / Key Validation
        let vapid_res = world.server_call(HOST, "web.push.vapid_public_key", json!({}))?;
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
            let err = world.server_call(
                HOST,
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
                .server_call(
                    HOST,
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
                .server_call(
                    HOST,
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

        // Pair two active sessions (A and B) and subscribe valid FCM endpoints.
        let (session_a_id, session_a_token) = pair_new_session(world, "Phone A")?;
        let (session_b_id, session_b_token) = pair_new_session(world, "Phone B")?;
        let endpoint_a = "https://fcm.googleapis.com/fcm/send/session-a";
        let endpoint_b = "https://fcm.googleapis.com/fcm/send/session-b";

        let _ = world.server_call(
            HOST,
            "web.push.subscribe",
            json!({
                "session_id": session_a_id,
                "endpoint": endpoint_a,
                "p256dh": TEST_P256DH_B64,
                "auth": TEST_AUTH_B64,
                "user_agent": "CanbanSim-A/1.0",
            }),
        )?;
        let _ = world.server_call(
            HOST,
            "web.push.subscribe",
            json!({
                "session_id": session_b_id,
                "endpoint": endpoint_b,
                "p256dh": TEST_P256DH_B64,
                "auth": TEST_AUTH_B64,
                "user_agent": "CanbanSim-B/1.0",
            }),
        )?;
        let status_ab = world.server_call(HOST, "web.push.status", json!({}))?;
        ensure!(
            status_ab["subscribed_count"].as_u64() == Some(2),
            "expected 2 valid subscriptions (A & B), got: {status_ab}"
        );

        // 4. Foreground Presence Suppression
        let _ = world.server_call(
            HOST,
            "web.presence.set",
            json!({ "session_id": session_a_id, "foreground": true }),
        )?;
        let _ = world.server_call(
            HOST,
            "web.presence.set",
            json!({ "session_id": session_b_id, "foreground": false }),
        )?;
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

        // 5. 410 Gone Auto-Pruning & 5x TransientError Pruning
        let (session_c_id, _session_c_token) = pair_new_session(world, "Phone C Pruning")?;
        let endpoint_gone = "https://fcm.googleapis.com/fcm/send/gone-1";
        let endpoint_flaky = "https://fcm.googleapis.com/fcm/send/flaky-2";
        let _ = world.server_call(
            HOST,
            "web.push.subscribe",
            json!({
                "session_id": session_c_id,
                "endpoint": endpoint_gone,
                "p256dh": TEST_P256DH_B64,
                "auth": TEST_AUTH_B64,
            }),
        )?;
        let _ = world.server_call(
            HOST,
            "web.push.subscribe",
            json!({
                "session_id": session_c_id,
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
        let stats_1 =
            world.server_call(HOST, "web.push.test", json!({ "session_id": session_c_id }))?;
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
        let status_c_1 = world.server_call(
            HOST,
            "web.push.status",
            json!({ "session_id": session_c_id }),
        )?;
        ensure!(
            status_c_1["subscribed_count"].as_u64() == Some(1)
                && status_c_1["subscriptions"][0]["endpoint"].as_str() == Some(endpoint_flaky),
            "endpoint_gone must be pruned immediately while endpoint_flaky remains: {status_c_1}"
        );

        // Failures #2, #3, #4 keep endpoint_flaky alive.
        for attempt in 2..=4u32 {
            let st =
                world.server_call(HOST, "web.push.test", json!({ "session_id": session_c_id }))?;
            ensure!(
                st["pruned"].as_u64() == Some(0) && st["failed"].as_u64() == Some(1),
                "attempt {attempt}: expected 0 pruned + 1 failed, got: {st}"
            );
            let status_mid = world.server_call(
                HOST,
                "web.push.status",
                json!({ "session_id": session_c_id }),
            )?;
            ensure!(
                status_mid["subscribed_count"].as_u64() == Some(1),
                "attempt {attempt}: endpoint_flaky must not be pruned before 5 consecutive failures"
            );
        }

        // Failure #5 reaches MAX_CONSECUTIVE_FAILURES (5) and prunes endpoint_flaky.
        let stats_5 =
            world.server_call(HOST, "web.push.test", json!({ "session_id": session_c_id }))?;
        ensure!(
            stats_5["pruned"].as_u64() == Some(1) && stats_5["failed"].as_u64() == Some(1),
            "attempt 5: expected endpoint_flaky to be pruned, got: {stats_5}"
        );
        let status_c_after = world.server_call(
            HOST,
            "web.push.status",
            json!({ "session_id": session_c_id }),
        )?;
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

        // VAPID key must be persisted on disk and identical across bounce.
        let vapid_after = world.server_call(HOST, "web.push.vapid_public_key", json!({}))?;
        let vapid_key_after = vapid_after["public_key"]
            .as_str()
            .context("post-bounce web.push.vapid_public_key missing public_key")?;
        ensure!(
            vapid_key_after == vapid_public_key,
            "VAPID public key changed across server bounce! before={vapid_public_key} after={vapid_key_after}"
        );
        world.hit("web_gateway.push_ssrf_and_vapid_persisted");

        // Surviving sessions A and B must still verify after bounce.
        for (label, tok, expected_id) in [
            ("session_a", &session_a_token, &session_a_id),
            ("session_b", &session_b_token, &session_b_id),
        ] {
            let v = world.server_call(HOST, "web.session.verify", json!({ "token": tok }))?;
            ensure!(
                v["authenticated"].as_bool() == Some(true)
                    && v["session"]["id"].as_str() == Some(expected_id.as_str()),
                "{label} failed to survive bounce: {v}"
            );
        }

        // Surviving push subscriptions (A & B) must remain in SQLite and deliver through the
        // re-attached SimWebPushTransport.
        let status_after_bounce = world.server_call(HOST, "web.push.status", json!({}))?;
        ensure!(
            status_after_bounce["subscribed_count"].as_u64() == Some(2),
            "expected 2 surviving push subscriptions after bounce, got: {status_after_bounce}"
        );
        web_push.clear_recorded();
        let test_after_bounce = world.server_call(HOST, "web.push.test", json!({}))?;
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
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("build tokio runtime for web asset verification")?;

    rt.block_on(async {
        // 1. Fresh sibling `.wasm.br` is preferred when client accepts `br`.
        let req = Request::builder()
            .uri("/canban_web.wasm")
            .header(header::ACCEPT_ENCODING, "gzip, br")
            .body(Body::empty())?;
        let resp = app.clone().oneshot(req).await?;
        ensure!(
            resp.status() == StatusCode::OK,
            "expected 200 OK for .wasm.br, got {}",
            resp.status()
        );
        ensure!(
            resp.headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok())
                == Some("br"),
            "expected Content-Encoding: br, got {:?}",
            resp.headers().get(header::CONTENT_ENCODING)
        );
        ensure!(
            resp.headers()
                .get(header::VARY)
                .and_then(|v| v.to_str().ok())
                == Some("Accept-Encoding"),
            "expected Vary: Accept-Encoding, got {:?}",
            resp.headers().get(header::VARY)
        );
        ensure!(
            resp.headers()
                .get("x-canban-raw-size")
                .and_then(|v| v.to_str().ok())
                == Some(raw_v1.len().to_string().as_str()),
            "expected X-Canban-Raw-Size={}, got {:?}",
            raw_v1.len(),
            resp.headers().get("x-canban-raw-size")
        );
        let etag_v1 = resp
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .context("missing ETag header on /canban_web.wasm")?
            .to_owned();
        let body = to_bytes(resp.into_body(), 1024 * 1024).await?;
        ensure!(
            body.as_ref() == br_v1.as_slice(),
            "expected sibling .wasm.br body bytes, got {} bytes",
            body.len()
        );

        // 2. Strong and weak `If-None-Match` return `304 Not Modified` with empty body.
        for candidate in [etag_v1.clone(), format!("W/{etag_v1}")] {
            let req = Request::builder()
                .uri("/canban_web.wasm")
                .header(header::ACCEPT_ENCODING, "br, gzip")
                .header(header::IF_NONE_MATCH, candidate.as_str())
                .body(Body::empty())?;
            let resp = app.clone().oneshot(req).await?;
            ensure!(
                resp.status() == StatusCode::NOT_MODIFIED,
                "expected 304 Not Modified for If-None-Match={candidate}, got {}",
                resp.status()
            );
            ensure!(
                resp.headers()
                    .get(header::ETAG)
                    .and_then(|v| v.to_str().ok())
                    == Some(etag_v1.as_str()),
                "304 response must echo ETag {etag_v1}, got {:?}",
                resp.headers().get(header::ETAG)
            );
            ensure!(
                resp.headers()
                    .get(header::VARY)
                    .and_then(|v| v.to_str().ok())
                    == Some("Accept-Encoding"),
                "304 response must include Vary: Accept-Encoding"
            );
            let body = to_bytes(resp.into_body(), 1024 * 1024).await?;
            ensure!(
                body.is_empty(),
                "304 Not Modified must have empty body, got {} bytes",
                body.len()
            );
        }

        // 3. Stale `.wasm.br` (`br_mtime < raw_mtime`) falls back to gzip (and raw without Accept-Encoding).
        write_asset_with_mtime(&br_path, &br_v1, 1_700_000_050)?;
        let req = Request::builder()
            .uri("/canban_web.wasm")
            .header(header::ACCEPT_ENCODING, "br, gzip")
            .body(Body::empty())?;
        let resp = app.clone().oneshot(req).await?;
        ensure!(
            resp.status() == StatusCode::OK,
            "expected 200 OK on stale .br fallback, got {}",
            resp.status()
        );
        ensure!(
            resp.headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok())
                == Some("gzip"),
            "stale .wasm.br must fall back to gzip, got {:?}",
            resp.headers().get(header::CONTENT_ENCODING)
        );
        let gz_body = to_bytes(resp.into_body(), 1024 * 1024).await?;
        let mut decoded = Vec::new();
        GzDecoder::new(gz_body.as_ref()).read_to_end(&mut decoded)?;
        ensure!(
            decoded == raw_v1,
            "gzip fallback body did not decompress to raw_v1"
        );

        let req_raw = Request::builder()
            .uri("/canban_web.wasm")
            .body(Body::empty())?;
        let resp_raw = app.clone().oneshot(req_raw).await?;
        ensure!(
            resp_raw.status() == StatusCode::OK
                && resp_raw.headers().get(header::CONTENT_ENCODING).is_none(),
            "request without Accept-Encoding must return raw uncompressed wasm"
        );
        let raw_body = to_bytes(resp_raw.into_body(), 1024 * 1024).await?;
        ensure!(
            raw_body.as_ref() == raw_v1.as_slice(),
            "raw fallback body did not match raw_v1"
        );

        // 4. Oversized `.wasm.br` (`len >= raw_len`) is rejected and falls back to gzip.
        let oversized_br = vec![b'X'; raw_v1.len() + 64];
        write_asset_with_mtime(&br_path, &oversized_br, 1_700_000_300)?;
        let req = Request::builder()
            .uri("/canban_web.wasm")
            .header(header::ACCEPT_ENCODING, "br, gzip")
            .body(Body::empty())?;
        let resp = app.clone().oneshot(req).await?;
        ensure!(
            resp.status() == StatusCode::OK
                && resp
                    .headers()
                    .get(header::CONTENT_ENCODING)
                    .and_then(|v| v.to_str().ok())
                    == Some("gzip"),
            "oversized .wasm.br must fall back to gzip, got status={} encoding={:?}",
            resp.status(),
            resp.headers().get(header::CONTENT_ENCODING)
        );

        // 5. Updating `.wasm` on disk invalidates cache and yields a new ETag (`200 OK` for old ETag).
        let mut raw_v2 = Vec::with_capacity(4224);
        raw_v2.extend_from_slice(b"\0asm\x01\0\0\0");
        raw_v2.extend(std::iter::repeat_n(b'B', 4216));
        let br_v2 = b"CANBAN-SIM-BROTLI-V2-UPDATED".to_vec();
        write_asset_with_mtime(&wasm_path, &raw_v2, 1_700_000_400)?;
        write_asset_with_mtime(&br_path, &br_v2, 1_700_000_500)?;

        let req = Request::builder()
            .uri("/canban_web.wasm")
            .header(header::ACCEPT_ENCODING, "br, gzip")
            .header(header::IF_NONE_MATCH, etag_v1.as_str())
            .body(Body::empty())?;
        let resp = app.clone().oneshot(req).await?;
        ensure!(
            resp.status() == StatusCode::OK,
            "updated .wasm with stale If-None-Match must return 200 OK, got {}",
            resp.status()
        );
        ensure!(
            resp.headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok())
                == Some("br"),
            "updated .wasm with fresh .wasm.br must serve br"
        );
        let etag_v2 = resp
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .context("missing ETag header on updated /canban_web.wasm")?
            .to_owned();
        ensure!(
            etag_v2 != etag_v1,
            "updated .wasm must produce a new ETag (still {etag_v1})"
        );
        ensure!(
            resp.headers()
                .get("x-canban-raw-size")
                .and_then(|v| v.to_str().ok())
                == Some(raw_v2.len().to_string().as_str()),
            "updated .wasm X-Canban-Raw-Size mismatch"
        );
        let body_v2 = to_bytes(resp.into_body(), 1024 * 1024).await?;
        ensure!(
            body_v2.as_ref() == br_v2.as_slice(),
            "updated .wasm did not serve updated .wasm.br payload"
        );

        let req_304_v2 = Request::builder()
            .uri("/canban_web.wasm")
            .header(header::ACCEPT_ENCODING, "br, gzip")
            .header(header::IF_NONE_MATCH, etag_v2.as_str())
            .body(Body::empty())?;
        let resp_304_v2 = app.clone().oneshot(req_304_v2).await?;
        ensure!(
            resp_304_v2.status() == StatusCode::NOT_MODIFIED,
            "new ETag {etag_v2} must yield 304 Not Modified"
        );
        Ok::<(), anyhow::Error>(())
    })?;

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

async fn post_authenticated_rpc(
    app: &axum::Router,
    session_token: &str,
    method: &str,
    params: Value,
) -> Result<Value> {
    let body_bytes = serde_json::to_vec(&json!({
        "method": method,
        "params": params,
    }))?;
    let mut req = Request::builder()
        .method(Method::POST)
        .uri("/api/rpc")
        .header(header::HOST, "127.0.0.1:7421")
        .header(header::ORIGIN, "http://127.0.0.1:7421")
        .header(header::CONTENT_TYPE, "application/json")
        .header(
            header::COOKIE,
            format!("{SESSION_COOKIE_NAME}={session_token}"),
        )
        .body(Body::from(body_bytes))?;
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 45_678))));
    let resp = app.clone().oneshot(req).await?;
    ensure!(
        resp.status() == StatusCode::OK,
        "POST /api/rpc {method} expected 200 OK, got {}",
        resp.status()
    );
    let raw = to_bytes(resp.into_body(), 4 * 1024 * 1024).await?;
    let parsed: Value =
        serde_json::from_slice(&raw).with_context(|| format!("invalid JSON from {method}"))?;
    ensure!(
        parsed.get("error").is_none(),
        "POST /api/rpc {method} returned error: {parsed}"
    );
    Ok(parsed["result"].clone())
}

fn verify_web_hashed_assets_and_chat_rpc(
    world: &mut crate::world::SimWorld,
    seed: u64,
    session_token: &str,
) -> Result<()> {
    let project_dir = world.project_dir(&format!("web-gateway-chat-{seed}"))?;
    let created_project = world.server_call(
        HOST,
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

    let srv = world
        .server(HOST)
        .context("server missing for hashed web asset & chat RPC verification")?;
    let app = canban_web::router(GatewayBackend::InProcess(srv), None);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("build tokio runtime for web hashed asset verification")?;

    rt.block_on(async {
        // 1. Unauthenticated GET / contains /assets/<hash>/ references and no raw template tokens.
        let resp_index = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty())?)
            .await?;
        ensure!(
            resp_index.status() == StatusCode::OK,
            "GET / expected 200 OK, got {}",
            resp_index.status()
        );
        ensure!(
            resp_index
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok())
                == Some("no-cache"),
            "GET / must send Cache-Control: no-cache, got {:?}",
            resp_index.headers().get(header::CACHE_CONTROL)
        );
        let index_html = String::from_utf8(
            to_bytes(resp_index.into_body(), 1024 * 1024)
                .await?
                .to_vec(),
        )?;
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
        let resp_sw = app
            .clone()
            .oneshot(Request::builder().uri("/sw.js").body(Body::empty())?)
            .await?;
        ensure!(
            resp_sw.status() == StatusCode::OK,
            "GET /sw.js expected 200 OK, got {}",
            resp_sw.status()
        );
        ensure!(
            resp_sw
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok())
                == Some("no-cache"),
            "GET /sw.js must send Cache-Control: no-cache"
        );
        let sw_js = String::from_utf8(to_bytes(resp_sw.into_body(), 1024 * 1024).await?.to_vec())?;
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

        // 3. Manifest at root /manifest.webmanifest (no-cache), /manifest.json (no-cache),
        //    and /assets/<hash>/manifest.webmanifest (immutable).
        for (uri, expect_immutable) in [
            ("/manifest.webmanifest".to_owned(), false),
            ("/manifest.json".to_owned(), false),
            (format!("{asset_base}/manifest.webmanifest"), true),
        ] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(&uri).body(Body::empty())?)
                .await?;
            ensure!(
                resp.status() == StatusCode::OK,
                "GET {uri} expected 200 OK, got {}",
                resp.status()
            );
            let ct = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            ensure!(
                ct.contains("application/manifest+json"),
                "GET {uri} expected application/manifest+json Content-Type, got '{ct}'"
            );
            let cc = resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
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
            let manifest_bytes = to_bytes(resp.into_body(), 1024 * 1024).await?;
            let manifest: Value = serde_json::from_slice(&manifest_bytes)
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
        let resp_nsh = app
            .clone()
            .oneshot(Request::builder().uri(&nsh_uri).body(Body::empty())?)
            .await?;
        ensure!(
            resp_nsh.status() == StatusCode::OK,
            "GET {nsh_uri} expected 200 OK, got {}",
            resp_nsh.status()
        );
        let nsh_cc = resp_nsh
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        ensure!(
            nsh_cc.contains("immutable"),
            "GET {nsh_uri} expected immutable Cache-Control, got '{nsh_cc}'"
        );
        let nsh_body = String::from_utf8(
            to_bytes(resp_nsh.into_body(), 2 * 1024 * 1024)
                .await?
                .to_vec(),
        )?;
        ensure!(
            nsh_body.contains("bindModalSwipeDismiss")
                && nsh_body.contains("attachSheetSwipeGesture")
                && nsh_body.contains(".canban-mobile-sheet"),
            "GET {nsh_uri} missing mobile sheet swipe-down-to-dismiss handlers"
        );

        // Versioned PWA icons: 200 OK + image/png + opaque RGB PNG (color_type == 2) + immutable.
        for (name, w, h) in [
            ("apple-touch-icon.png", 180u32, 180u32),
            ("icon-192.png", 192u32, 192u32),
            ("icon-512.png", 512u32, 512u32),
        ] {
            let uri = format!("{asset_base}/{name}");
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(&uri).body(Body::empty())?)
                .await?;
            ensure!(
                resp.status() == StatusCode::OK,
                "GET {uri} expected 200 OK, got {}",
                resp.status()
            );
            ensure!(
                resp.headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    == Some("image/png"),
                "GET {uri} expected Content-Type: image/png, got {:?}",
                resp.headers().get(header::CONTENT_TYPE)
            );
            let cc = resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            ensure!(
                cc.contains("immutable"),
                "GET {uri} expected immutable Cache-Control, got '{cc}'"
            );
            let png_bytes = to_bytes(resp.into_body(), 1024 * 1024).await?;
            assert_opaque_rgb_png(&png_bytes, w, h, &uri)?;
        }

        // 5. Root fallback routes return 200 OK; wrong hash or unknown asset returns 404.
        for fallback_uri in [
            "/apple-touch-icon.png",
            "/apple-touch-icon-precomposed.png",
            "/apple-touch-icon-180x180.png",
            "/apple-touch-icon-180x180-precomposed.png",
            "/favicon.ico",
        ] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(fallback_uri).body(Body::empty())?)
                .await?;
            ensure!(
                resp.status() == StatusCode::OK,
                "GET {fallback_uri} expected 200 OK, got {}",
                resp.status()
            );
        }
        for bad_uri in [
            "/assets/wronghash/apple-touch-icon.png".to_owned(),
            format!("{asset_base}/nonexistent.png"),
        ] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(&bad_uri).body(Body::empty())?)
                .await?;
            ensure!(
                resp.status() == StatusCode::NOT_FOUND,
                "GET {bad_uri} expected 404 Not Found, got {}",
                resp.status()
            );
        }

        // 6. Authenticated POST /api/rpc `chat.thread.create` + `chat.send` for both
        //    GLOBAL_PROJECT_ID ("__global") and a real project ID, plus verify
        //    standalone PWA safe-area CSS, non-blocking Web Push detection in index.html,
        //    initial `queryPushStatus()` after `player.runRust()`, and explicit `canban:*`
        //    host capabilities on the Mobile WebUI root.
        let web_root = canban_ui::configure_web_root(nsh_core::element::Root::of::<
            canban_ui::Canban,
        >());
        let web_caps = web_root
            .capabilities_ref()
            .context("Mobile WebUI root must explicitly declare capabilities")?;
        let web_access = nsh_core::access::Access {
            declared: web_caps.clone(),
            granted: None,
        };
        for host_fn in [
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
            index_html.contains("min-height: 100dvh")
                && index_html.contains("canban-mobile-bottom-safe")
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
            let created = post_authenticated_rpc(
                &app,
                session_token,
                "chat.thread.create",
                json!({
                    "title": format!("Web Gateway {label} chat {seed}"),
                    "project_id": project_id,
                }),
            )
            .await?;
            let thread_id = created["thread"]["id"]
                .as_str()
                .with_context(|| {
                    format!("chat.thread.create ({label}) missing thread.id: {created}")
                })?
                .to_owned();
            ensure!(
                !thread_id.is_empty(),
                "chat.thread.create ({label}) returned empty thread.id"
            );

            let sent = post_authenticated_rpc(
                &app,
                session_token,
                "chat.send",
                json!({
                    "thread_id": thread_id,
                    "client_request_key": format!("web-gw-{label}-{seed}"),
                    "text": format!("Hello from Web Gateway ({label})"),
                }),
            )
            .await?;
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

        Ok::<(), anyhow::Error>(())
    })?;

    world.hit("web.hashed_assets_and_chat_rpc_verified");
    Ok(())
}

fn verify_web_controller_autostart_and_tailscale_persistence(
    world: &mut crate::world::SimWorld,
) -> Result<()> {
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
                    stdout: br#"{"BackendState":"Running","Self":{"DNSName":"canban-sim.tailnet.ts.net."}}"#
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
                _ => anyhow::bail!("unexpected command in FakeTailscaleRunner: {} {:?}", spec.program, spec.args),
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

fn pair_new_session(world: &mut crate::world::SimWorld, label: &str) -> Result<(String, String)> {
    let created = world.server_call(HOST, "web.pair.create", json!({ "ttl_secs": 300 }))?;
    let code = created["code"]
        .as_str()
        .context("web.pair.create missing code")?;
    let exchanged = world.server_call(
        HOST,
        "web.pair.exchange",
        json!({ "code": code, "device_label": label }),
    )?;
    let id = exchanged["session"]["id"]
        .as_str()
        .context("web.pair.exchange missing session.id")?
        .to_owned();
    let token = exchanged["token"]
        .as_str()
        .context("web.pair.exchange missing token")?
        .to_owned();
    Ok((id, token))
}
