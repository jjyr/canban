//! Named DST scenario: `multi_host_web_payload`.
//!
//! Exercises realistic multi-machine (`local-server` + `remote-a` + `remote-b`) + WebUI/Mobile
//! workloads and measures exact wire payload budgets via per-world [`WirePayloadTracker`]:
//! 1. Multi-host topology with projects, cards, comments, terminals, workflow sources/templates,
//!    bot chat turns, and pending actions across multiple hosts.
//! 2. WebUI/Mobile `app.state` full vs `view: "mobile"` slimming (strictly smaller and zero
//!    leaked desktop-only fields: `terminals`, `terminal_contexts`, `reclaim_status`,
//!    `workflow_sources`, `workflow_templates`, etc.).
//! 3. `if_none_match` ETag/hash unchanged resync (`unchanged == true`, `<= 160` raw bytes)
//!    plus cache invalidation after state mutation.
//! 4. Gzip wire compression (`flate2`) and on-demand paginated RPCs (`chat.messages.list`,
//!    `timeline.list`, `web.presence.set`, `web.push.status`).
//! 5. Multi-host server crash + bounce + reconnect resync under `InvariantOracle`.
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use canban_bots::{MAIN_BOT_ID, MAIN_THREAD_ID};
use canban_mcp::{
    JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpSourceTrust, McpTokenClaims,
};
use serde_json::{Value, json};

use crate::{
    acp_fake::SimAcpScriptedTurn,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    web_push_fake::{TEST_AUTH_B64, TEST_P256DH_B64},
    webui_sim::SimWebWsClient,
    wire_telemetry::{RpcPayloadSample, WireChannel},
    world::{SimWorld, SimWorldConfig, run_with_world},
};

const PAYLOAD_WORKFLOW_YAML: &str = r#"schema: 12
id: payload-flow
name: Payload Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  start:
    event: manual
    start_at: plan
steps:
  - id: plan
    uses: agent
    with:
      profile: codex
      instruction: Plan multi-host payload task with detailed checklist and acceptance criteria.
    next: review
  - id: review
    uses: approval
    with:
      title: Payload Review Gate
    next: finish
  - id: finish
    uses: complete
"#;

/// Desktop-only `Snapshot` fields that `Snapshot::strip_for_mobile()` MUST omit.
pub(crate) const MOBILE_FORBIDDEN_SNAPSHOT_FIELDS: &[&str] = &[
    "terminals",
    "terminal_contexts",
    "reclaim_status",
    "workflow_sources",
    "workflow_templates",
    "workflow_revisions",
    "configuration_sessions",
    "event_subscriptions",
    "merge_batches",
    "github_issues",
    "worktrees",
    "reports",
    "notes",
    "notices",
    "artifacts",
    "conversations",
    "questions",
    "note_events",
    "review_drafts",
    "card_reads",
    "github_sync",
    "global_env",
    "scoped_env",
];

/// Verifies that no stripped desktop-only field is non-empty/present in a `view: "mobile"` snapshot.
pub(crate) fn assert_mobile_snapshot_stripped(
    mobile_resp: &Value,
    context_label: &str,
) -> Result<()> {
    let snap = mobile_resp
        .get("snapshot")
        .and_then(Value::as_object)
        .with_context(|| format!("[{context_label}] mobile app.state missing snapshot object"))?;
    for &field in MOBILE_FORBIDDEN_SNAPSHOT_FIELDS {
        if let Some(val) = snap.get(field) {
            let is_empty = match val {
                Value::Null => true,
                Value::Array(a) => a.is_empty(),
                Value::Object(m) => m.is_empty(),
                _ => false,
            };
            ensure!(
                is_empty,
                "[{context_label}] mobile app.state leaked stripped field '{field}': {val}"
            );
        }
    }
    Ok(())
}

fn tracked_web_rpc(
    world: &mut SimWorld,
    host: &str,
    session_token: &str,
    method: &str,
    params: Value,
) -> Result<(Value, RpcPayloadSample)> {
    let resp = world.web_rpc(host, session_token, method, params.clone())?;
    let sample = world.record_wire_rpc(WireChannel::WebMobile, method, &params, &resp);
    Ok((resp, sample))
}

fn tracked_client_call(
    world: &mut SimWorld,
    channel: WireChannel,
    method: &str,
    params: Value,
    project_scope: Option<&str>,
) -> Result<(Value, RpcPayloadSample)> {
    let resp = world.client_call(method, params.clone(), project_scope)?;
    let sample = world.record_wire_rpc(channel, method, &params, &resp);
    Ok((resp, sample))
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "multi_host_web_payload");
    cfg.remote_hosts = vec!["remote-a".into(), "remote-b".into()];
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        world.heal_and_quiesce(15_000)?;

        // Verify all 3 hosts independently keep their own enabled `main` bot in the merged snapshot.
        world.wait_until(10_000, |w| {
            let merged = w.client_merged_snapshot()?;
            let enabled_mains = merged
                .bots
                .iter()
                .filter(|b| {
                    canban_types::unqualified_entity_id(&b.id) == canban_bots::MAIN_BOT_ID
                        && b.enabled
                })
                .count();
            Ok(enabled_mains == 3)
        })?;

        // 1. Pair a WebUI/Mobile session on local-server via Desktop `web.pair.create` +
        //    real cross-host `turmoil` HTTP `POST /api/auth/pair`, then configure Web Push + WS presence.
        let (pair_res, _) = tracked_client_call(
            world,
            WireChannel::NodeSync,
            "web.pair.create",
            json!({ "host_id": "local", "ttl_secs": 300 }),
            None,
        )?;
        let code = pair_res["code"]
            .as_str()
            .context("web.pair.create missing code")?
            .to_owned();
        let (session_id, session_token) =
            world.web_pair_exchange("local-server", &code, "Mobile Safari Payload Probe")?;
        let _ = tracked_web_rpc(
            world,
            "local-server",
            &session_token,
            "web.push.subscribe",
            json!({
                "endpoint": "https://fcm.googleapis.com/fcm/send/payload-probe-1",
                "p256dh": TEST_P256DH_B64,
                "auth": TEST_AUTH_B64,
                "user_agent": "CanbanMobileSim/1.0",
            }),
        )?;
        let mut mobile_ws = SimWebWsClient::connect(world, "local-server", &session_token)?;
        mobile_ws.set_presence(true)?;
        world.wait_until(5_000, |w| {
            Ok(w.server("local-server")
                .is_some_and(|s| s.has_foreground_web_session_id(&session_id)))
        })?;
        let (push_status, _) = tracked_web_rpc(
            world,
            "local-server",
            &session_token,
            "web.push.status",
            json!({}),
        )?;
        ensure!(
            push_status["subscribed_count"].as_u64() == Some(1),
            "expected 1 web push subscription: {push_status}"
        );

        // 1b. Verify host-routed `web.pair.create` & `web.server.status` targeting `remote-a`
        //     via `MultiHostClient`, and exchange the pairing code via real cross-host `turmoil`
        //     HTTP `POST /api/auth/pair` from `"web-client"` to `remote-a:SIM_WEB_PORT`.
        let remote_a_web_status =
            world.client_call("web.server.status", json!({ "host_id": "remote-a" }), None)?;
        ensure!(
            remote_a_web_status.get("running").is_some(),
            "host-routed web.server.status on remote-a must return status object: {remote_a_web_status}"
        );
        let remote_a_pair = world.client_call(
            "web.pair.create",
            json!({ "host_id": "remote-a", "ttl_secs": 300 }),
            None,
        )?;
        let remote_a_pair_code = remote_a_pair["code"]
            .as_str()
            .context("host-routed web.pair.create on remote-a missing code")?
            .to_owned();
        let (remote_a_sid, remote_a_tok) =
            world.web_pair_exchange("remote-a", &remote_a_pair_code, "Phone Paired to Remote A")?;
        ensure!(
            !remote_a_sid.is_empty() && !remote_a_tok.is_empty(),
            "pairing code created via host_id=remote-a must exchange over turmoil HTTP on remote-a"
        );

        // 2. Populate realistic multi-machine state: projects, workflows, cards, comments, terminals.
        let mut local_card_id = String::new();
        let mut local_pid = String::new();
        for (idx, (client_host, server_host, proj_name)) in [
            ("local", "local-server", "Primary Mobile App"),
            ("remote-a", "remote-a", "Remote Build Cluster A"),
            ("remote-b", "remote-b", "Remote GPU Worker B"),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = world.project_dir(&format!("payload-proj-{idx}"))?;
            let (proj, _) = tracked_client_call(
                world,
                WireChannel::NodeSync,
                "project.create",
                json!({ "host_id": client_host, "name": proj_name, "directory": dir }),
                None,
            )?;
            let pid_qual = proj["id"].as_str().context("project id")?.to_owned();
            let pid_raw = canban_types::unqualified_entity_id(&pid_qual).to_owned();
            if server_host == "local-server" {
                local_pid = pid_raw.clone();
            }

            // Apply workflow via MultiHostClient so `workflow_sources` and `workflow_templates` are populated on server.
            let (wf_sources, _) = tracked_client_call(
                world,
                WireChannel::NodeSync,
                "workflow.sources",
                json!({ "project_id": pid_qual }),
                Some(&pid_qual),
            )?;
            let _ = tracked_client_call(
                world,
                WireChannel::NodeSync,
                "workflow.apply",
                json!({
                    "project_id": pid_qual,
                    "revision": wf_sources["revision"],
                    "sources": [{ "filename": "payload.yaml", "source": PAYLOAD_WORKFLOW_YAML }],
                }),
                Some(&pid_qual),
            )?;

            // Create cards + comments on each host.
            for c_idx in 0..4 {
                let (card, _) = tracked_client_call(
                    world,
                    WireChannel::NodeSync,
                    "card.create",
                    json!({
                        "project_id": pid_qual,
                        "title": format!("{proj_name} Task #{c_idx}"),
                        "body": format!(
                            "Detailed multi-host engineering specification for {proj_name} card #{c_idx} (seed={seed})."
                        ),
                    }),
                    Some(&pid_qual),
                )?;
                let cid_qual = card["id"].as_str().context("card id")?.to_owned();
                let cid_raw = canban_types::unqualified_entity_id(&cid_qual).to_owned();
                if server_host == "local-server" && c_idx == 0 {
                    local_card_id = cid_raw.clone();
                }
                for m_idx in 0..2 {
                    let _ = tracked_client_call(
                        world,
                        WireChannel::NodeSync,
                        "comment.add",
                        json!({
                            "card_id": cid_qual,
                            "body": format!("Progress update {m_idx} on {proj_name} card #{c_idx}."),
                        }),
                        Some(&pid_qual),
                    )?;
                }
            }

            // Create terminals on local-server & remote-a via MultiHostClient so `terminals` /
            // `terminal_contexts` are populated in full `app.state` and stripped in `view: "mobile"`.
            if server_host != "remote-b" {
                let _ = tracked_client_call(
                    world,
                    WireChannel::NodeSync,
                    "terminal.create",
                    json!({
                        "project_id": pid_qual,
                        "title": format!("{proj_name} Dev Shell"),
                    }),
                    Some(&pid_qual),
                )?;
            }
        }

        // 3. Populate bot chat turns + a PendingAction on local-server.
        if let Some(acp) = world.acp("local-server") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": {
                        "type": "text",
                        "text": "Multi-host status summary: all 3 hosts healthy, 12 cards synced."
                    }
                })],
                ..SimAcpScriptedTurn::default()
            });
        }
        let _ = tracked_web_rpc(
            world,
            "local-server",
            &session_token,
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "client_request_key": format!("payload-chat-{seed}"),
                "text": "Summarize multi-host build status for mobile dashboard.",
                "trigger_turn": true,
            }),
        )?;
        world.advance(Duration::from_millis(400))?;

        let srv_local = world.server("local-server").context("local-server")?;
        let mcp_tok = srv_local.mcp_registry().issue_token(
            "sess-payload-probe",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(MAIN_BOT_ID.to_owned()),
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into()],
                issued_at: srv_local.now_ms() as i64,
                expires_at: srv_local.now_ms() as i64 + 600_000,
            },
        )?;
        let ask_resp = srv_local
            .mcp_call_in_process(
                &mcp_tok,
                JsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION.to_owned(),
                    id: Some(JsonRpcId::Number(1)),
                    method: "tools/call".to_owned(),
                    params: json!({
                        "name": "canban_ask_user",
                        "arguments": {
                            "title": "Approve Mobile Release Payload Budget?",
                            "body": "Confirm mobile app.state stays lean across multi-host sync.",
                        }
                    }),
                },
            )
            .context("canban_ask_user returned None")?;
        ensure!(
            ask_resp.error.is_none(),
            "canban_ask_user failed: {ask_resp:?}"
        );

        world.heal_and_quiesce(15_000)?;

        // Measure node_sync `app.state` + `runtime.state` across remote hosts via MultiHostClient.
        for remote in ["remote-a", "remote-b"] {
            let _ = tracked_client_call(
                world,
                WireChannel::NodeSync,
                "app.state",
                json!({ "host_id": remote }),
                None,
            )?;
            let _ = tracked_client_call(
                world,
                WireChannel::NodeSync,
                "runtime.state",
                json!({ "host_id": remote }),
                None,
            )?;
        }

        // 4. WebUI/Mobile `app.state` full vs `view: "mobile"` + `if_none_match` + gzip invariants
        //    over real cross-host `turmoil` HTTP `POST /api/rpc`.
        let (full_resp, full_sample) = tracked_web_rpc(
            world,
            "local-server",
            &session_token,
            "app.state",
            json!({ "view": "full" }),
        )?;
        let (mobile_resp, mobile_sample) = tracked_web_rpc(
            world,
            "local-server",
            &session_token,
            "app.state",
            json!({ "view": "mobile" }),
        )?;

        assert_mobile_snapshot_stripped(&mobile_resp, "local-server initial")?;
        ensure!(
            mobile_sample.resp_raw_bytes < full_sample.resp_raw_bytes,
            "view=mobile ({}B) must be strictly smaller than full app.state ({}B)",
            mobile_sample.resp_raw_bytes,
            full_sample.resp_raw_bytes,
        );
        ensure!(
            mobile_sample.resp_raw_bytes < 512 * 1024,
            "mobile app.state raw payload exceeded 512KB bound: {}B",
            mobile_sample.resp_raw_bytes,
        );
        ensure!(
            mobile_sample.resp_gzip_bytes < mobile_sample.resp_raw_bytes,
            "gzip must compress mobile app.state (raw={}B, gzip={}B)",
            mobile_sample.resp_raw_bytes,
            mobile_sample.resp_gzip_bytes,
        );
        ensure!(
            mobile_sample.resp_zstd_bytes < mobile_sample.resp_raw_bytes,
            "zstd must compress mobile app.state (raw={}B, zstd={}B)",
            mobile_sample.resp_raw_bytes,
            mobile_sample.resp_zstd_bytes,
        );
        // Verify full snapshot actually had desktop-only fields that mobile stripped!
        let full_snap = full_resp["snapshot"]
            .as_object()
            .context("full app.state missing snapshot")?;
        ensure!(
            !full_snap
                .get("workflow_sources")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
                || !full_snap
                    .get("terminals")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty),
            "expected full snapshot to contain non-empty desktop-only fields to prove stripping"
        );
        // Verify mobile snapshot kept mobile-essential fields.
        let mobile_snap = mobile_resp["snapshot"]
            .as_object()
            .context("mobile app.state missing snapshot")?;
        ensure!(
            mobile_snap
                .get("cards")
                .and_then(Value::as_array)
                .map_or(0, Vec::len)
                >= 4,
            "mobile snapshot must retain cards"
        );
        ensure!(
            mobile_snap
                .get("pending_actions")
                .and_then(Value::as_array)
                .map_or(0, Vec::len)
                >= 1,
            "mobile snapshot must retain pending_actions"
        );
        world.hit("multi_host_web_payload.mobile_strip_verified");
        world.hit("multi_host_web_payload.gzip_compression_verified");

        let state_hash = mobile_resp["state_hash"]
            .as_str()
            .context("mobile app.state missing state_hash")?
            .to_owned();
        ensure!(
            mobile_resp["snapshot"]["state_hash"].as_str() == Some(state_hash.as_str()),
            "snapshot.state_hash must match response state_hash"
        );

        // Unchanged resync via `if_none_match`.
        let (unchanged_resp, unchanged_sample) = tracked_web_rpc(
            world,
            "local-server",
            &session_token,
            "app.state",
            json!({ "view": "mobile", "if_none_match": state_hash }),
        )?;
        ensure!(
            unchanged_resp["unchanged"].as_bool() == Some(true),
            "expected unchanged=true on matching if_none_match, got: {unchanged_resp}"
        );
        ensure!(
            unchanged_resp["state_hash"].as_str() == Some(state_hash.as_str()),
            "unchanged response state_hash mismatch"
        );
        ensure!(
            unchanged_sample.resp_raw_bytes <= 160,
            "if_none_match unchanged response exceeded 160B budget: {}B ({unchanged_resp})",
            unchanged_sample.resp_raw_bytes,
        );
        world.hit("multi_host_web_payload.if_none_match_verified");

        // On-demand paginated WebUI/Mobile RPCs (`chat.messages.list`, `timeline.list`).
        let (chat_list, _) = tracked_web_rpc(
            world,
            "local-server",
            &session_token,
            "chat.messages.list",
            json!({ "thread_id": MAIN_THREAD_ID, "limit": 50 }),
        )?;
        ensure!(
            chat_list["messages"].is_array(),
            "chat.messages.list must return messages array"
        );

        // 4a-large. Large chat history + slow WAN bandwidth + byte-budgeted pagination +
        // adaptive shrink-on-timeout recovery via real mounted `WebUiSimSession`.
        {
            use crate::webui_sim::WebUiSimSession;
            let large_tid = WebUiSimSession::seed_large_chat_history_thread(
                world,
                "local-server",
                &session_token,
                "Large History Remote Session",
                "LargeHistMsg",
                60,
                16 * 1024,
            )?;
            let bounded_page = world.web_rpc(
                "local-server",
                &session_token,
                "chat.messages.list",
                json!({
                    "thread_id": &large_tid,
                    "limit": 30,
                    "max_bytes": 128 * 1024,
                }),
            )?;
            let bounded_raw_bytes = serde_json::to_vec(&bounded_page)?.len();
            ensure!(
                bounded_page["has_more_before"].as_bool() == Some(true),
                "byte-bounded chat.messages.list must report has_more_before=true: {bounded_page}"
            );
            ensure!(
                bounded_page["truncated_by_bytes"].as_bool() == Some(true),
                "byte-bounded chat.messages.list must report truncated_by_bytes=true: {bounded_page}"
            );
            ensure!(
                bounded_page["oldest_sequence"].as_u64().is_some(),
                "byte-bounded chat.messages.list must report oldest_sequence"
            );
            ensure!(
                bounded_raw_bytes < 256 * 1024,
                "byte-bounded chat.messages.list raw wire size ({bounded_raw_bytes}B) should stay well under 256 KiB",
            );

            // Mount real Mobile WebUI on a slow WAN (1500ms/2000ms latency + 40 KB/s downlink).
            let mut slow_web = WebUiSimSession::new(world, "local-server", seed ^ 0x4A7E, 20, 20)?;
            slow_web.refresh_server_snapshot_world(world)?;
            slow_web.pump_until(world, 5_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending())
            })?;
            slow_web.set_wan_latency(world, 1_500, 2_000);
            slow_web.set_wan_bandwidth_bps(Some(40_000));
            {
                let tid = large_tid.clone();
                slow_web.act(move |_, st| st.push_chat(tid))?;
            }
            {
                let tid = large_tid.clone();
                slow_web.pump_until(world, 30_000, true, move |sess, _| {
                    let loaded = sess.read({
                        let tid = tid.clone();
                        move |ui, _| {
                            ui.chats.threads.with_untracked(|m| {
                                m.get(&tid)
                                    .is_some_and(|st| st.initialized && !st.messages.is_empty())
                            })
                        }
                    })?;
                    Ok(loaded && sess.mounted.text("LargeHistMsg-60 assistant reply"))
                })?;
            }
            ensure!(
                slow_web.http_timeouts_triggered == 0,
                "slow WAN large-history cold open must succeed with 0 HTTP timeouts, got {}",
                slow_web.http_timeouts_triggered
            );
            let initial_loaded_count = slow_web.read({
                let tid = large_tid.clone();
                move |ui, _| {
                    ui.chats.threads.with_untracked(|m| {
                        m.get(&tid)
                            .map(|st| (st.messages.len(), st.has_more_before))
                    })
                }
            })?;
            let (init_len, init_has_more) =
                initial_loaded_count.context("large_tid missing from ui.chats.threads")?;
            ensure!(
                init_has_more && init_len < 60,
                "initial byte-bounded page should load partial tail with has_more_before=true (len={init_len}, has_more={init_has_more})"
            );
            ensure!(
                slow_web.mounted.node("Load earlier").is_some(),
                "Load earlier button must be visible when has_more_before=true"
            );

            // Press "Load earlier" until an older `before_sequence` page is fetched over slow WAN.
            for _ in 0..3 {
                if slow_web.mounted.node("Load earlier").is_some() {
                    slow_web.press("Load earlier")?;
                    slow_web.pump_until(world, 25_000, true, |sess, _| {
                        Ok(!sess.has_in_flight_or_pending())
                    })?;
                }
            }
            let after_older = slow_web
                .read({
                    let tid = large_tid.clone();
                    move |ui, _| {
                        ui.chats.threads.with_untracked(|m| {
                            m.get(&tid).map(|st| {
                                st.messages
                                    .iter()
                                    .map(|msg| msg.sequence)
                                    .collect::<Vec<_>>()
                            })
                        })
                    }
                })?
                .context("large_tid missing after Load earlier")?;
            ensure!(
                after_older.len() > init_len,
                "pressing Load earlier must fetch older messages ({} -> {})",
                init_len,
                after_older.len()
            );
            ensure!(
                after_older.windows(2).all(|w| w[0] < w[1]),
                "loaded chat messages must remain strictly ascending with zero duplicates: {after_older:?}"
            );
            ensure!(
                slow_web.http_timeouts_triggered == 0,
                "Load earlier pagination over slow WAN must incur 0 HTTP timeouts, got {}",
                slow_web.http_timeouts_triggered
            );
            world.hit("multi_host_web_payload.large_history_slow_wan_verified");

            // Adaptive shrink-on-timeout proof: seed a second large thread and inject a tight
            // 2.5s timeout on a 40 KB/s link so the initial 256 KiB page times out and the UI
            // automatically shrinks (limit, max_bytes) to recover cleanly without an error banner.
            slow_web.set_wan_latency(world, 20, 20);
            slow_web.set_wan_bandwidth_bps(None);
            let shrink_tid = WebUiSimSession::seed_large_chat_history_thread(
                world,
                "local-server",
                &session_token,
                "Large History Shrink Recovery",
                "ShrinkMsg",
                40,
                24 * 1024,
            )?;
            slow_web.refresh_server_snapshot_world(world)?;
            slow_web.set_wan_latency(world, 250, 250);
            slow_web.set_wan_bandwidth_bps(Some(35_000));
            slow_web.set_http_timeout_override_ms(Some(2_500));
            {
                let tid = shrink_tid.clone();
                slow_web.act(move |_, st| {
                    st.pop();
                    st.push_chat(tid);
                })?;
            }
            {
                let tid = shrink_tid.clone();
                slow_web.pump_until(world, 30_000, true, move |sess, _| {
                    let loaded = sess.read({
                        let tid = tid.clone();
                        move |ui, _| {
                            ui.chats.threads.with_untracked(|m| {
                                m.get(&tid)
                                    .is_some_and(|st| st.initialized && !st.messages.is_empty())
                            })
                        }
                    })?;
                    Ok(loaded && sess.mounted.text("ShrinkMsg-40 assistant reply"))
                })?;
            }
            ensure!(
                slow_web.http_timeouts_triggered >= 1,
                "tight timeout injection should trigger >= 1 HTTP timeout before adaptive shrink recovers"
            );
            ensure!(
                slow_web.mounted.node("Retry").is_none(),
                "adaptive shrink-on-timeout recovery must open the thread cleanly without showing Retry error banner"
            );
            world.hit("multi_host_web_payload.adaptive_shrink_recovery_verified");
            slow_web.set_http_timeout_override_ms(None);
            slow_web.set_wan_bandwidth_bps(None);
            slow_web.set_wan_latency(world, 20, 20);
            drop(slow_web);
        }

        let (timeline, _) = tracked_web_rpc(
            world,
            "local-server",
            &session_token,
            "timeline.list",
            json!({ "card_id": local_card_id, "limit": 50 }),
        )?;
        ensure!(
            timeline["events"].is_array(),
            "timeline.list must return events array"
        );

        // Mutate state and confirm stale `if_none_match` returns fresh snapshot with new hash.
        let _ = tracked_web_rpc(
            world,
            "local-server",
            &session_token,
            "card.create",
            json!({
                "project_id": local_pid,
                "title": "Post-Hash Churn Card",
                "body": "Invalidates previous state_hash cleanly.",
            }),
        )?;
        let (refreshed_resp, refreshed_sample) = tracked_web_rpc(
            world,
            "local-server",
            &session_token,
            "app.state",
            json!({ "view": "mobile", "if_none_match": state_hash }),
        )?;
        ensure!(
            refreshed_resp["unchanged"].as_bool() != Some(true),
            "stale if_none_match must not return unchanged=true after mutation"
        );
        assert_mobile_snapshot_stripped(&refreshed_resp, "local-server post-mutation")?;
        let new_hash = refreshed_resp["state_hash"]
            .as_str()
            .context("refreshed mobile app.state missing state_hash")?
            .to_owned();
        ensure!(
            new_hash != state_hash,
            "state_hash must change after card.create mutation"
        );
        ensure!(
            refreshed_sample.resp_gzip_bytes < refreshed_sample.resp_raw_bytes,
            "gzip must compress refreshed mobile app.state"
        );

        // 4b. Verify real `crates/transport` `Noise_XX + yamux/1` zstd negotiation & wire savings
        // across all remote host links before bounce.
        let pre_bounce_transport = world.sample_remote_transport_wire_stats();
        for expected_remote in ["remote-a", "remote-b"] {
            let (_, snap) = pre_bounce_transport
                .iter()
                .find(|(_, s)| s.host_id == expected_remote)
                .with_context(|| {
                    format!(
                        "missing connected remote transport stats for '{expected_remote}' (found: {pre_bounce_transport:?})"
                    )
                })?;
            ensure!(
                snap.zstd_enabled,
                "remote host '{expected_remote}' failed to negotiate transport zstd compression"
            );
            ensure!(
                snap.stats.compressed_frames > 0,
                "remote host '{expected_remote}' had 0 zstd-compressed frames (stats={:?})",
                snap.stats,
            );
            ensure!(
                snap.stats.wire_bytes < snap.stats.raw_bytes,
                "remote host '{expected_remote}' zstd transport wire_bytes ({}) did not beat raw_bytes ({})",
                snap.stats.wire_bytes,
                snap.stats.raw_bytes,
            );
        }
        world.hit("multi_host_web_payload.transport_zstd_verified");

        // 5. Server crash + bounce + reconnect resync across hosts.
        mobile_ws.close();
        world.crash_server("remote-a")?;
        world.advance(Duration::from_millis(200))?;
        world.bounce_server("remote-a")?;
        InvariantOracle::check_post_bounce_recovery(world, "remote-a")?;

        world.crash_server("local-server")?;
        world.advance(Duration::from_millis(200))?;
        world.bounce_server("local-server")?;
        InvariantOracle::check_post_bounce_recovery(world, "local-server")?;

        world.heal_and_quiesce(20_000)?;

        // Post-bounce WebUI/Mobile resync + unchanged check over real cross-host `turmoil` HTTP.
        let (post_bounce_mobile, post_bounce_sample) = tracked_web_rpc(
            world,
            "local-server",
            &session_token,
            "app.state",
            json!({ "view": "mobile" }),
        )?;
        assert_mobile_snapshot_stripped(&post_bounce_mobile, "local-server post-bounce")?;
        let post_bounce_hash = post_bounce_mobile["state_hash"]
            .as_str()
            .context("post-bounce mobile app.state missing state_hash")?
            .to_owned();
        let (post_bounce_304, post_bounce_304_sample) = tracked_web_rpc(
            world,
            "local-server",
            &session_token,
            "app.state",
            json!({ "view": "mobile", "if_none_match": post_bounce_hash }),
        )?;
        ensure!(
            post_bounce_304["unchanged"].as_bool() == Some(true)
                && post_bounce_304_sample.resp_raw_bytes <= 160,
            "post-bounce if_none_match failed: {}B ({post_bounce_304})",
            post_bounce_304_sample.resp_raw_bytes,
        );
        ensure!(
            post_bounce_sample.resp_raw_bytes < 512 * 1024,
            "post-bounce mobile app.state exceeded 512KB bound: {}B",
            post_bounce_sample.resp_raw_bytes,
        );
        world.hit("multi_host_web_payload.bounce_resync_verified");

        // Capture post-bounce transport wire stats and confirm reconnected links still negotiate zstd.
        let post_bounce_transport = world.sample_remote_transport_wire_stats();
        for expected_remote in ["remote-a", "remote-b"] {
            let (_, snap) = post_bounce_transport
                .iter()
                .find(|(_, s)| s.host_id == expected_remote)
                .with_context(|| {
                    format!("post-bounce missing connected remote transport stats for '{expected_remote}'")
                })?;
            ensure!(
                snap.zstd_enabled,
                "post-bounce remote host '{expected_remote}' failed to re-negotiate transport zstd"
            );
        }

        oracle.check_quiescent_invariants(world)?;

        // 6. Enforce deterministic peak-per-RPC and total network transfer regression budgets.
        let web_totals = world.wire_channel_totals(WireChannel::WebMobile);
        ensure!(
            web_totals.calls > 0,
            "expected recorded WebMobile RPC telemetry samples"
        );
        ensure!(
            web_totals.peak_resp_raw_bytes <= 32 * 1024,
            "WebMobile peak single-RPC raw payload regressed past 32 KiB budget: {}B",
            web_totals.peak_resp_raw_bytes,
        );
        ensure!(
            web_totals.peak_resp_gzip_bytes <= 8 * 1024,
            "WebMobile peak single-RPC gzip payload regressed past 8 KiB budget: {}B",
            web_totals.peak_resp_gzip_bytes,
        );
        ensure!(
            web_totals.total_resp_raw_bytes <= 128 * 1024,
            "WebMobile total raw response transfer regressed past 128 KiB budget: {}B",
            web_totals.total_resp_raw_bytes,
        );
        ensure!(
            web_totals.total_resp_gzip_bytes <= 32 * 1024,
            "WebMobile total gzip response transfer regressed past 32 KiB budget: {}B",
            web_totals.total_resp_gzip_bytes,
        );
        let transport_totals = world.wire_transport_totals();
        ensure!(
            transport_totals.wire_bytes > 0 && transport_totals.wire_bytes <= 256 * 1024,
            "Multi-host Noise_XX+zstd total wire transfer regressed past 256 KiB budget: {}B (raw {}B)",
            transport_totals.wire_bytes,
            transport_totals.raw_bytes,
        );
        ensure!(
            transport_totals.wire_bytes * 100 <= transport_totals.raw_bytes * 60,
            "Multi-host zstd transport compression ratio regressed past 60%: wire={}B raw={}B",
            transport_totals.wire_bytes,
            transport_totals.raw_bytes,
        );

        // Print structured WirePayloadTracker ASCII report to stdout for operator inspection.
        print!("{}", world.wire_telemetry_report());

        Ok(finalize_digest(world))
    })
}
