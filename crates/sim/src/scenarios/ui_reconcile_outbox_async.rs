//! Async refresh/mutation decoupling, committed-writes & settled-turns reconciliation,
//! and deferred outbox wakeup isolation DST regressions (extracted by domain ownership
//! from `ui_perf_async`).

use super::ui_harness::PerfDesktopSession as PerfSession;
use super::ui_perf_async::build_fixture;
use crate::{exec::SimGitRepo, world::SimWorld};
use anyhow::{Context, Result, anyhow, ensure};
use canban_types::{
    ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, ChatThreadSummary,
    HostConnectionState, PendingActionStatus, Project, ResourceRef, Snapshot, TerminalEntry,
    ThreadOwner,
};
use canban_ui::{chats::state as chats_state, presenter::submission::CommittedWrites};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::oneshot;

pub(super) fn transient_refresh_and_mutation_decoupling_regressions(
    world: &mut SimWorld,
    now_ms: u64,
    seed: u64,
) -> Result<()> {
    use canban_ui::{
        mobile::chrome::{host_connection_status_for_target, offline_banner_hosts},
        presenter::{self, is_transient_connectivity_error},
    };
    use canban_ui_kit::Tone;

    // 1a. Verify `is_transient_connectivity_error` classification across transient vs permanent errors.
    for msg in [
        "Network request failed: fetch error",
        "HTTP 500: internal server error",
        "HTTP 502 Bad Gateway",
        "HTTP 502: upstream not found",
        "HTTP 503 Service Unavailable",
        "Could not refresh: HTTP 503: route not found",
        "HTTP 504 Gateway Timeout",
        "HTTP 504: upstream conflict",
        "HTTP 408 Request Timeout",
        "HTTP 429 Too Many Requests",
        "Could not refresh: request timed out",
        "Host is offline",
        "WebSocket disconnected",
    ] {
        ensure!(
            is_transient_connectivity_error(msg),
            "expected transient connectivity classification for {msg:?}"
        );
    }
    for msg in [
        "",
        "HTTP 400 Bad Request: invalid stage",
        "HTTP 401 Unauthorized",
        "HTTP 403 Forbidden",
        "HTTP 404 Not Found",
        "HTTP 404: card not found",
        "HTTP 409 Conflict: revision conflict",
        "Session expired",
        "Card revision conflict (expected 3, got 2)",
    ] {
        ensure!(
            !is_transient_connectivity_error(msg),
            "expected permanent/domain classification for {msg:?}"
        );
    }

    // 1b. Mount headless presenter with deterministic snapshot_fetcher + rpc_dispatcher.
    let snap = build_fixture(1, now_ms);
    let mut s = PerfSession::new(now_ms, seed ^ 0x51A0_0001, snap.clone(), "board", true)?;
    let _ = s.requests();

    let snap_queue: Arc<Mutex<VecDeque<Result<Option<Snapshot>>>>> =
        Arc::new(Mutex::new(VecDeque::new()));
    let fetcher_q = snap_queue.clone();
    s.act(move |ui| {
        ui.set_snapshot_fetcher(move || {
            let next = fetcher_q
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(None));
            async move { next }
        });
    })?;

    // Transient refresh error must keep `ui.operation_error` empty and leave `reconnect_epoch` at 0.
    snap_queue
        .lock()
        .unwrap()
        .push_back(Err(anyhow!("Network request failed: connection reset")));
    s.act(presenter::refresh)?;
    let (err_after_transient, transient_flag, epoch_after_transient) = s.read(|ui| {
        (
            ui.operation_error.get_untracked(),
            ui.operation_error_transient.get_untracked(),
            ui.reconnect_epoch.get_untracked(),
        )
    })?;
    ensure!(
        err_after_transient.is_empty() && !transient_flag && epoch_after_transient == 0,
        "transient refresh error must stay quiet: err={err_after_transient:?} transient={transient_flag} epoch={epoch_after_transient}"
    );

    // Subsequent successful refresh recovers and bumps `reconnect_epoch`.
    snap_queue.lock().unwrap().push_back(Ok(None));
    s.act(presenter::refresh)?;
    let epoch_after_recover = s.read(|ui| ui.reconnect_epoch.get_untracked())?;
    ensure!(
        epoch_after_recover == 1,
        "successful refresh after transient failure must bump reconnect_epoch to 1, got {epoch_after_recover}"
    );

    // Pre-existing transient `operation_error` is auto-cleared on successful refresh + bumps epoch.
    s.act(|ui| ui.set_operation_error("HTTP 503 Service Unavailable"))?;
    let (pre_err, pre_transient) = s.read(|ui| {
        (
            ui.operation_error.get_untracked(),
            ui.operation_error_transient.get_untracked(),
        )
    })?;
    ensure!(
        pre_err.contains("503") && pre_transient,
        "expected transient flag true for 503 error: err={pre_err:?} transient={pre_transient}"
    );
    snap_queue.lock().unwrap().push_back(Ok(Some(snap.clone())));
    s.act(presenter::refresh)?;
    let (cleared_err, cleared_transient, epoch_after_clear) = s.read(|ui| {
        (
            ui.operation_error.get_untracked(),
            ui.operation_error_transient.get_untracked(),
            ui.reconnect_epoch.get_untracked(),
        )
    })?;
    ensure!(
        cleared_err.is_empty() && !cleared_transient && epoch_after_clear == 2,
        "successful refresh must auto-clear transient error and bump reconnect_epoch: err={cleared_err:?} transient={cleared_transient} epoch={epoch_after_clear}"
    );

    // Permanent domain refresh error populates `ui.operation_error` with transient=false,
    // and is NOT auto-cleared by a subsequent successful refresh.
    snap_queue
        .lock()
        .unwrap()
        .push_back(Err(anyhow!("HTTP 403 Forbidden: token revoked")));
    s.act(presenter::refresh)?;
    let (dom_err, dom_transient) = s.read(|ui| {
        (
            ui.operation_error.get_untracked(),
            ui.operation_error_transient.get_untracked(),
        )
    })?;
    ensure!(
        dom_err.contains("403") && !dom_transient,
        "domain refresh error must populate operation_error with transient=false: err={dom_err:?} transient={dom_transient}"
    );
    snap_queue.lock().unwrap().push_back(Ok(None));
    s.act(presenter::refresh)?;
    let (dom_err_still, epoch_unchanged) = s.read(|ui| {
        (
            ui.operation_error.get_untracked(),
            ui.reconnect_epoch.get_untracked(),
        )
    })?;
    ensure!(
        dom_err_still.contains("403") && epoch_unchanged == 2,
        "successful refresh must not auto-clear permanent domain error or spuriously bump epoch: err={dom_err_still:?} epoch={epoch_unchanged}"
    );
    s.act(|ui| ui.clear_operation_error())?;

    // 2a. `card.move` succeeds on server while follow-up `app.state` fails transiently ->
    //     mutation stays committed (no rollback, no red failure banner).
    let mut moved_card = snap
        .cards
        .iter()
        .find(|c| c.id == "card-000")
        .context("fixture missing card-000")?
        .clone();
    moved_card.stage = "in_progress".into();
    moved_card.revision += 1;

    snap_queue
        .lock()
        .unwrap()
        .push_back(Err(anyhow!("HTTP 503 Service Unavailable")));
    s.act(|ui| presenter::move_card(ui, "card-000", "in_progress"))?;
    let move_req = s.request("card.move")?;
    s.respond(move_req, Ok(json!(moved_card)))?;
    let (card_stage, op_err_move, in_flight_move) = s.read(|ui| {
        let stage = ui.snapshot.with_untracked(|sn| {
            sn.cards
                .iter()
                .find(|c| c.id == "card-000")
                .map(|c| c.stage.clone())
                .unwrap_or_default()
        });
        (
            stage,
            ui.operation_error.get_untracked(),
            ui.in_flight_mutation_count(),
        )
    })?;
    ensure!(
        card_stage == "in_progress" && op_err_move.is_empty() && in_flight_move == 0,
        "card.move must stay committed when follow-up app.state fails transiently: stage={card_stage:?} err={op_err_move:?} in_flight={in_flight_move}"
    );
    ensure!(
        snap_queue.lock().unwrap().is_empty(),
        "follow-up refresh must have consumed the queued transient snapshot failure"
    );

    // 2b. Non-immediate mutation (`tag.create`) succeeds while inline post-mutation snapshot
    //     fetch fails transiently -> callback receives Ok, operation_error stays empty, and
    //     follow-up refresh runs and bumps reconnect_epoch.
    snap_queue
        .lock()
        .unwrap()
        .push_back(Err(anyhow!("HTTP 502 Bad Gateway")));
    snap_queue.lock().unwrap().push_back(Ok(None));
    let non_imm_outcome: Arc<Mutex<Option<Result<Value, String>>>> = Arc::new(Mutex::new(None));
    let non_imm_slot = non_imm_outcome.clone();
    s.act(move |ui| {
        presenter::dispatch_complete(
            ui,
            "tag.create",
            json!({ "name": "resilient" }),
            move |res| {
                non_imm_slot.lock().unwrap().replace(res);
            },
        );
    })?;
    let tag_req = s.request("tag.create")?;
    s.respond(tag_req, Ok(json!({ "name": "resilient" })))?;
    ensure!(
        matches!(non_imm_outcome.lock().unwrap().as_ref(), Some(Ok(_))),
        "non-immediate mutation must succeed even if inline post-mutation app.state fails transiently"
    );
    let (op_err_tag, epoch_after_tag) = s.read(|ui| {
        (
            ui.operation_error.get_untracked(),
            ui.reconnect_epoch.get_untracked(),
        )
    })?;
    ensure!(
        op_err_tag.is_empty() && epoch_after_tag == 3,
        "decoupled post-mutation refresh must keep operation_error empty and recover cleanly: err={op_err_tag:?} epoch={epoch_after_tag}"
    );
    ensure!(
        snap_queue.lock().unwrap().is_empty(),
        "follow-up refresh after transient inline snapshot failure must have drained queue"
    );

    // 3. `host_connection_status_for_target` & `offline_banner_hosts` checks (WebUI vs native).
    let local_base = snap
        .client
        .host_summaries
        .get("local")
        .cloned()
        .context("fixture missing local host")?;
    let mut local_offline = local_base.clone();
    local_offline.connection = HostConnectionState::Offline {
        error: "ws closed".into(),
        cached_at: Some(now_ms),
    };
    let mut local_reconnecting = local_base.clone();
    local_reconnecting.connection = HostConnectionState::Reconnecting {
        attempt: 2,
        error: "ws closed".into(),
    };
    let mut remote_offline = local_offline.clone();
    remote_offline.id = "devpc".into();
    remote_offline.name = "devpc".into();
    remote_offline.is_local = false;

    ensure!(
        host_connection_status_for_target(&local_offline, true)
            == ("Offline · Cached".to_owned(), Tone::Attention),
        "wasm32 local host when offline (cached) must report Offline · Cached/Attention, not Connected"
    );
    let mut local_offline_uncached = local_offline.clone();
    local_offline_uncached.connection = HostConnectionState::Offline {
        error: "ws closed".into(),
        cached_at: None,
    };
    ensure!(
        host_connection_status_for_target(&local_offline_uncached, true)
            == ("Offline".to_owned(), Tone::Attention),
        "wasm32 local host when offline (uncached) must report Offline/Attention, not Connected"
    );
    ensure!(
        host_connection_status_for_target(&local_reconnecting, true)
            == ("Reconnecting (#2)…".to_owned(), Tone::Info),
        "wasm32 local host when reconnecting must report Reconnecting (#2)…/Info"
    );
    let (conn_label, conn_tone) = host_connection_status_for_target(&local_base, true);
    ensure!(
        conn_label.starts_with("Connected") && conn_tone == Tone::Success,
        "wasm32 local host when connected must report Connected/Success, got ({conn_label:?}, {conn_tone:?})"
    );
    ensure!(
        host_connection_status_for_target(&local_offline, false)
            == ("Connected".to_owned(), Tone::Success),
        "native local host keeps Connected/Success"
    );

    ensure!(
        offline_banner_hosts(std::slice::from_ref(&local_offline), true).is_empty(),
        "wasm32 offline_sync_banner must omit local host so only ws_reconnect_banner displays"
    );
    let mixed_hosts = [local_offline, remote_offline];
    let web_mixed = offline_banner_hosts(&mixed_hosts, true);
    ensure!(
        web_mixed.len() == 1 && web_mixed[0].id == "devpc",
        "wasm32 offline_sync_banner must still display offline remote hosts, got {:?}",
        web_mixed.iter().map(|h| &h.id).collect::<Vec<_>>()
    );
    let native_mixed = offline_banner_hosts(&mixed_hosts, false);
    ensure!(
        native_mixed.len() == 1 && native_mixed[0].id == "devpc",
        "native offline_sync_banner must retain offline remote hosts, got {:?}",
        native_mixed.iter().map(|h| &h.id).collect::<Vec<_>>()
    );

    world.hit("ui_perf_async.transient_refresh_and_mutation_decoupled");
    Ok(())
}

pub(super) fn committed_writes_and_settled_turns_reconcile_regressions(
    world: &mut SimWorld,
    now_ms: u64,
    seed: u64,
) -> Result<()> {
    use canban_types::{AcpSessionRecord, AcpSessionState, EnvEntryMeta, ProjectAgentOverride};
    use canban_ui::{chats::state::SettledTurnMarker, presenter};
    use std::collections::BTreeMap;

    let make_thread = |id: &str, title: &str, last_seq: u64| ChatThreadSummary {
        id: id.into(),
        owner: ThreadOwner::Resource(ResourceRef::new(
            "conversation",
            format!("conv-{id}"),
            Some("proj-1".into()),
        )),
        scope_id: Some("proj-1".into()),
        bot_id: None,
        title: title.into(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms,
        last_sequence: last_seq,
        last_read_sequence: last_seq,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        archived: false,
        active_acp_state: None,
        active_orchestration: None,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms,
    };

    // -------------------------------------------------------------------------
    // 1. Direct `CommittedWrites::reconcile_at` across all 5 equality-reconciled
    //    maps + `chat_activity` on brand-new threads + remote-host cache safety.
    // -------------------------------------------------------------------------
    let mut base_snap = build_fixture(1, now_ms);
    base_snap.default_acp_agent = Some("default-orig".into());
    base_snap.chat_threads = vec![
        make_thread("t-rename", "Original Title", 2),
        make_thread("t-delete", "Original Delete", 2),
    ];

    let mut cw = CommittedWrites::default();
    let pre_epoch = cw.write_epoch();

    // Client A records updates across all 5 equality-reconciled maps + brand-new thread & message.
    let mut thread_a = make_thread("t-rename", "Title A", 2);
    thread_a.pinned = true;
    cw.record(
        "chat.thread.update",
        &json!({ "thread": thread_a }),
        "local",
    );

    let thread_del_a = make_thread("t-delete", "ToDelete A", 2);
    cw.record(
        "chat.thread.update",
        &json!({ "thread": thread_del_a }),
        "local",
    );

    let thread_new = make_thread("t-brand-new", "Brand New Thread", 0);
    cw.record(
        "chat.thread.create",
        &json!({ "thread": thread_new }),
        "local",
    );
    let first_msg = ChatMessage {
        id: "msg-brand-new-1".into(),
        thread_id: "t-brand-new".into(),
        sequence: 1,
        client_request_key: Some("rk-new-1".into()),
        sender_kind: ChatSenderKind::User,
        sender_id: "user".into(),
        profile_id: None,
        external_sender: None,
        status: ChatMessageStatus::Completed,
        parts: vec![ChatContentPart::Text {
            text: "First message".into(),
        }],
        created_at: now_ms + 10,
        updated_at: now_ms + 10,
    };
    cw.record(
        "chat.send",
        &json!({
            "message": first_msg,
            "assistant_message_id": "msg-brand-new-2"
        }),
        "local",
    );

    let mut proj_a = base_snap.projects[0].clone();
    proj_a.agent_overrides.insert(
        "default".into(),
        ProjectAgentOverride {
            agent: Some("codex".into()),
            model: Some("model-a".into()),
            ..Default::default()
        },
    );
    cw.record("project.agents", &json!(proj_a), "local");

    let mut env_a: BTreeMap<String, EnvEntryMeta> = BTreeMap::new();
    env_a.insert(
        "API_KEY".into(),
        EnvEntryMeta::Plain {
            value: "val-a".into(),
        },
    );
    cw.record(
        "env.save",
        &json!({ "scope": "global", "target_id": "", "snapshot_key": "global", "env": env_a }),
        "local",
    );

    let mut term_a = base_snap.terminals[0].clone();
    term_a.name = Some("Shell A".into());
    cw.record("terminal.rename", &json!(term_a), "local");

    cw.record(
        "acp.runtimes.set_default",
        &json!({ "default_acp_agent": "codex" }),
        "local",
    );

    let post_epoch = cw.write_epoch();
    ensure!(
        post_epoch > pre_epoch,
        "CommittedWrites::write_epoch must advance on equality-reconciled writes"
    );

    // 1a. Stale pre-write snapshot (`Some(pre_epoch)`) MUST preserve all committed overlays,
    //     including `chat_activity` on `t-brand-new` even though `stale_snap` omits `t-brand-new`!
    let mut stale_snap = base_snap.clone();
    cw.reconcile_at(&mut stale_snap, Some(pre_epoch));
    ensure!(
        stale_snap
            .chat_threads
            .iter()
            .find(|t| t.id == "t-rename")
            .is_some_and(|t| t.title == "Title A" && t.pinned),
        "stale pre-write snapshot must preserve committed chat_thread overlay 'Title A'"
    );
    ensure!(
        stale_snap
            .chat_threads
            .iter()
            .find(|t| t.id == "t-delete")
            .is_some_and(|t| t.title == "ToDelete A"),
        "stale pre-write snapshot must preserve committed chat_thread overlay 'ToDelete A'"
    );
    let stale_new = stale_snap
        .chat_threads
        .iter()
        .find(|t| t.id == "t-brand-new")
        .context("stale pre-write snapshot must overlay newly created t-brand-new")?;
    ensure!(
        stale_new.last_sequence == 1
            && stale_new.last_preview.as_deref() == Some("First message")
            && stale_new.active_acp_state == Some(AcpSessionState::Starting),
        "stale pre-write snapshot must NOT prematurely drop chat_activity for brand-new thread: got seq={} preview={:?} state={:?}",
        stale_new.last_sequence,
        stale_new.last_preview,
        stale_new.active_acp_state
    );
    ensure!(
        stale_snap.projects[0]
            .agent_overrides
            .get("default")
            .and_then(|o| o.model.as_deref())
            == Some("model-a"),
        "stale pre-write snapshot must preserve committed project.agents overlay"
    );
    ensure!(
        stale_snap.global_env.contains_key("API_KEY"),
        "stale pre-write snapshot must preserve committed env.save overlay"
    );
    ensure!(
        stale_snap.terminals[0].name.as_deref() == Some("Shell A"),
        "stale pre-write snapshot must preserve committed terminal.rename overlay"
    );
    ensure!(
        stale_snap.default_acp_agent.as_deref() == Some("codex"),
        "stale pre-write snapshot must preserve committed default_acp_agent overlay"
    );
    ensure!(
        cw.pending_chat_thread_count() >= 4
            && cw.pending_project_count() == 1
            && cw.pending_env_update_count() == 1
            && cw.pending_terminal_rename_count() == 1
            && cw.pending_default_acp_agent() == Some("codex"),
        "stale pre-write snapshot must retain pending receipts until a post-write snapshot arrives"
    );

    // 1b. Authoritative post-write snapshot (`Some(post_epoch)`) where Client B concurrently
    //     edited/deleted every entity MUST reconcile CommittedWrites cleanly to 0 with zero
    //     clobbering and zero resurrection!
    let mut fresh_snap = base_snap.clone();
    fresh_snap.chat_threads = vec![
        make_thread("t-rename", "Title B", 3),
        make_thread("t-brand-new", "Brand New Thread", 1),
    ]; // t-delete was concurrently deleted by Client B!
    fresh_snap.projects[0].agent_overrides.insert(
        "default".into(),
        ProjectAgentOverride {
            agent: Some("claude".into()),
            model: Some("model-b".into()),
            ..Default::default()
        },
    );
    fresh_snap.global_env.insert(
        "OTHER_KEY".into(),
        EnvEntryMeta::Plain {
            value: "val-b".into(),
        },
    );
    fresh_snap.terminals[0].name = Some("Shell B".into());
    fresh_snap.default_acp_agent = Some("claude".into());

    cw.reconcile_at(&mut fresh_snap, Some(post_epoch));
    ensure!(
        fresh_snap
            .chat_threads
            .iter()
            .find(|t| t.id == "t-rename")
            .is_some_and(|t| t.title == "Title B" && !t.pinned),
        "post-write snapshot must NOT clobber Client B's concurrent rename 'Title B' back to 'Title A'"
    );
    ensure!(
        !fresh_snap.chat_threads.iter().any(|t| t.id == "t-delete"),
        "post-write snapshot must NOT resurrect concurrently deleted thread 't-delete'"
    );
    ensure!(
        fresh_snap.projects[0]
            .agent_overrides
            .get("default")
            .and_then(|o| o.model.as_deref())
            == Some("model-b"),
        "post-write snapshot must NOT clobber Client B's project.agents override 'model-b'"
    );
    ensure!(
        fresh_snap.global_env.contains_key("OTHER_KEY")
            && !fresh_snap.global_env.contains_key("API_KEY"),
        "post-write snapshot must NOT clobber Client B's global_env back to 'API_KEY'"
    );
    ensure!(
        fresh_snap.terminals[0].name.as_deref() == Some("Shell B"),
        "post-write snapshot must NOT clobber Client B's terminal rename 'Shell B'"
    );
    ensure!(
        fresh_snap.default_acp_agent.as_deref() == Some("claude"),
        "post-write snapshot must NOT clobber Client B's default_acp_agent 'claude'"
    );
    ensure!(
        cw.pending_chat_thread_count() == 0
            && cw.pending_project_count() == 0
            && cw.pending_env_update_count() == 0
            && cw.pending_terminal_rename_count() == 0
            && cw.pending_default_acp_agent().is_none(),
        "CommittedWrites must drain cleanly to 0 after post-write snapshot: threads={} projects={} env={} term_renames={} default_agent={:?}",
        cw.pending_chat_thread_count(),
        cw.pending_project_count(),
        cw.pending_env_update_count(),
        cw.pending_terminal_rename_count(),
        cw.pending_default_acp_agent()
    );

    // 1c. Fail-closed RYW safety across real `MultiHostClient` remote hosts, heartbeat-bumped
    //     `last_synced_at`, `None` `last_synced_at`, missing `host_summaries`, and offline local
    //     snapshots: non-local hosts and disconnected/missing local hosts MUST NEVER drop a
    //     committed receipt via epoch causality!
    let mut live_merged = world.client_merged_snapshot()?;
    ensure!(
        live_merged
            .client
            .host_summaries
            .get("local")
            .is_some_and(|h| h.is_local && h.connection.is_connected())
            && live_merged
                .client
                .host_summaries
                .get("remote-a")
                .is_some_and(|h| !h.is_local && h.connection.is_connected()),
        "expected real SimWorld MultiHostClient snapshot with connected local + remote-a hosts"
    );
    live_merged
        .chat_threads
        .push(make_thread("t-remote", "Remote Orig", 1));
    live_merged
        .client
        .entity_hosts
        .insert("t-remote".into(), "remote-a".into());

    let mut remote_cw = CommittedWrites::default();
    remote_cw.record(
        "chat.thread.update",
        &json!({ "thread": make_thread("t-remote", "Remote A", 1) }),
        "remote-a",
    );
    let after_remote_epoch = remote_cw.write_epoch();

    // Case i: Real MultiHostClient snapshot where `remote-a.last_synced_at` advanced (e.g. from
    // `PushFrame::Heartbeat` or `refresh_host_runtime_now_async`), while `slot.cached.snapshot`
    // is still stale ("Remote Orig") -> MUST preserve "Remote A"!
    let mut remote_heartbeat_snap = live_merged.clone();
    remote_heartbeat_snap
        .client
        .host_summaries
        .get_mut("remote-a")
        .unwrap()
        .last_synced_at = Some(now_ms + 500);
    remote_cw.reconcile_at(&mut remote_heartbeat_snap, Some(after_remote_epoch));
    ensure!(
        remote_heartbeat_snap
            .chat_threads
            .iter()
            .find(|t| t.id == "t-remote")
            .is_some_and(|t| t.title == "Remote A")
            && remote_cw.pending_chat_thread_count() == 1,
        "remote-a write must fail closed and survive heartbeat/runtime last_synced_at bump"
    );

    // Case ii: `remote-a.last_synced_at == None` -> MUST preserve "Remote A"!
    let mut remote_none_sync = live_merged.clone();
    remote_none_sync
        .client
        .host_summaries
        .get_mut("remote-a")
        .unwrap()
        .last_synced_at = None;
    remote_cw.reconcile_at(&mut remote_none_sync, Some(after_remote_epoch));
    ensure!(
        remote_none_sync
            .chat_threads
            .iter()
            .find(|t| t.id == "t-remote")
            .is_some_and(|t| t.title == "Remote A")
            && remote_cw.pending_chat_thread_count() == 1,
        "remote-a write must fail closed when last_synced_at is None"
    );

    // Case iii: `remote-a` absent from `host_summaries` -> MUST preserve "Remote A"!
    let mut remote_missing_summary = live_merged.clone();
    remote_missing_summary
        .client
        .host_summaries
        .remove("remote-a");
    remote_cw.reconcile_at(&mut remote_missing_summary, Some(after_remote_epoch));
    ensure!(
        remote_missing_summary
            .chat_threads
            .iter()
            .find(|t| t.id == "t-remote")
            .is_some_and(|t| t.title == "Remote A")
            && remote_cw.pending_chat_thread_count() == 1,
        "remote-a write must fail closed when host_summaries omits remote-a"
    );

    // Case iv: Remote-host receipt still drains cleanly once remote snapshot actually converges.
    let mut remote_converged = live_merged.clone();
    remote_converged
        .chat_threads
        .iter_mut()
        .find(|t| t.id == "t-remote")
        .unwrap()
        .title = "Remote A".into();
    remote_cw.reconcile_at(&mut remote_converged, Some(after_remote_epoch));
    ensure!(
        remote_cw.pending_chat_thread_count() == 0,
        "remote-a write must drain cleanly via field convergence once remote snapshot catches up"
    );

    // Case v: Local host offline or remote-only client (no "local" in non-empty `host_summaries`)
    // MUST fail closed and preserve committed local writes!
    let mut offline_cw = CommittedWrites::default();
    offline_cw.record(
        "chat.thread.update",
        &json!({ "thread": make_thread("t-rename", "Offline Local A", 2) }),
        "local",
    );
    let after_offline_epoch = offline_cw.write_epoch();
    let mut offline_local_snap = base_snap.clone();
    offline_local_snap
        .client
        .host_summaries
        .get_mut("local")
        .unwrap()
        .connection = HostConnectionState::Offline {
        error: "ws closed".into(),
        cached_at: Some(now_ms),
    };
    offline_cw.reconcile_at(&mut offline_local_snap, Some(after_offline_epoch));
    ensure!(
        offline_local_snap
            .chat_threads
            .iter()
            .find(|t| t.id == "t-rename")
            .is_some_and(|t| t.title == "Offline Local A")
            && offline_cw.pending_chat_thread_count() == 1,
        "offline local snapshot must fail closed and preserve committed write"
    );
    let mut remote_only_snap = live_merged.clone();
    remote_only_snap.client.host_summaries.remove("local");
    remote_only_snap
        .chat_threads
        .push(make_thread("t-rename", "Original Title", 2));
    offline_cw.reconcile_at(&mut remote_only_snap, Some(after_offline_epoch));
    ensure!(
        remote_only_snap
            .chat_threads
            .iter()
            .find(|t| t.id == "t-rename")
            .is_some_and(|t| t.title == "Offline Local A")
            && offline_cw.pending_chat_thread_count() == 1,
        "remote-only snapshot (non-empty host_summaries without local) must fail closed"
    );

    // -------------------------------------------------------------------------
    // 1d. Exact Remote-Host Full-Snapshot Causality Watermark against REAL
    //     `SimWorld` + `MultiHostClient` + `remote-a` `AppServer`:
    //     (a) Real `PushFrame::Heartbeat` AND real `refresh_host_runtime_async`
    //         do NOT drop a freshly committed remote write.
    //     (b) Real in-flight pre-write `refresh_host_now_async` (which applies a
    //         newer pre-write snapshot to `slot.cached.snapshot`) does NOT drop
    //         a freshly committed remote write.
    //     (c) Real post-write `refresh_host_now_async` DOES reconcile
    //         `CommittedWrites` cleanly to 0 even when Client B concurrently
    //         renamed the remote thread (and also works end-to-end through
    //         `PerfSession` + `ClientBackend(world.client())`).
    //     (d) Fail-closed when `HostSummary` is missing/offline, watermark is
    //         missing, or `reconcile_runtime_at` runs.
    // -------------------------------------------------------------------------
    {
        use crate::world::PRIMARY_CLIENT;
        use canban_types::FailpointAction;
        use canban_ui::backend::ClientBackend;

        let remote_repo_dir = world.project_dir("remote-wm-repo")?;
        std::fs::create_dir_all(format!("{remote_repo_dir}/.git"))?;
        if let Some(exec) = world.exec_runner("remote-a") {
            exec.register_git_repo(&remote_repo_dir, SimGitRepo::default());
        }
        // [B-SETUP] Seed remote-a fixture directly so `remote_write_gen("remote-a")` starts at 0.
        let remote_proj: Project = serde_json::from_value(world.server_call(
            // [B-SETUP]
            "remote-a",
            "project.create",
            json!({
                "directory": remote_repo_dir,
                "name": "Remote Watermark Project",
                "target_branch": "main"
            }),
        )?)?;
        let created_wm_thread = world.server_call(
            // [B-SETUP]
            "remote-a",
            "chat.thread.create",
            json!({
                "scope_id": remote_proj.id,
                "title": "Remote Orig",
            }),
        )?;
        let raw_wm_thread_id = created_wm_thread["thread"]["id"]
            .as_str()
            .context("remote-a chat.thread.create missing thread.id")?
            .to_owned();
        let created_remote_term = world.server_call(
            // [B-SETUP]
            "remote-a",
            "terminal.create",
            json!({
                "project_id": remote_proj.id,
                "name": "Runtime Refresh Probe",
            }),
        )?;
        let raw_term_id = created_remote_term["id"]
            .as_str()
            .context("remote-a terminal.create missing id")?
            .to_owned();
        let raw_pty_addr = created_remote_term["runtime"]["terminal"]
            .as_str()
            .context("remote-a terminal.create missing runtime.terminal")?
            .to_owned();
        world.heal_and_quiesce(5_000)?;

        let client = world.client();
        let initial_remote_snap = world.client_merged_snapshot()?;
        let merged_wm_thread_id = initial_remote_snap
            .chat_threads
            .iter()
            .find(|t| {
                canban_types::unqualified_entity_id(&t.id) == raw_wm_thread_id
                    && initial_remote_snap.host_of(&t.id) == "remote-a"
            })
            .map(|t| t.id.clone())
            .context("remote-a initial merged snapshot missing created thread")?;
        let w0 = client
            .remote_write_gen("remote-a")
            .context("expected remote-a remote_write_gen")?;
        let covered0 = initial_remote_snap
            .client
            .snapshot_watermark("remote-a")
            .context("connected remote-a must expose host_snapshot_watermarks")?;
        ensure!(
            covered0 == w0,
            "quiescent remote-a watermark must equal remote_write_gen: covered0={covered0} w0={w0}"
        );

        let client_fp = world.client_failpoints(PRIMARY_CLIENT);

        // (b) Trigger a REAL pre-write `refresh_host_now_async` on `remote-a` by creating an
        //     unrelated thread on `remote-a` server directly, and hold its commit in flight via
        //     `client.refresh_host_now.delay_before_commit` (500ms virtual time) while Client A
        //     commits `chat.thread.update` ("Remote A") on `remote-a`!
        client_fp.arm(
            "client.refresh_host_now.delay_before_commit",
            FailpointAction::FailOnce("500".into()),
        );
        let benign_other = world.server_call(
            // [B-PEER-FAULT] external peer write triggers pre-write push refresh
            "remote-a",
            "chat.thread.create",
            json!({
                "scope_id": remote_proj.id,
                "title": "Pre-Write Benign Sibling",
            }),
        )?;
        let raw_other_id = benign_other["thread"]["id"]
            .as_str()
            .context("benign sibling missing thread.id")?
            .to_owned();

        // Advance 100ms so push debounce (30ms) fires Refresh #1, `app.state` returns the
        // pre-write snapshot (containing `raw_other_id` and `Remote Orig`), and Refresh #1 is
        // now parked inside `delay_before_commit` before committing to `slot.cached.snapshot`.
        world.advance(Duration::from_millis(100))?;

        // Client A commits `chat.thread.update` ("Remote A") via REAL `MultiHostClient` while
        // Refresh #1 is in flight!
        let update_receipt = world.client_call(
            "chat.thread.update",
            json!({
                "host_id": "remote-a",
                "thread_id": merged_wm_thread_id,
                "title": "Remote A",
            }),
            Some(&remote_proj.id),
        )?;
        let w1 = client
            .remote_write_gen("remote-a")
            .context("missing remote_write_gen after remote chat.thread.update")?;
        ensure!(
            w1 > w0,
            "online remote mutation must advance remote_write_gen: w0={w0} w1={w1}"
        );

        // Pause any NEW full `app.state` RPCs (post-write Refresh #2) while we verify (b) the
        // completing in-flight pre-write Refresh #1 and (a) real Heartbeat + runtime refresh.
        client_fp.arm(
            "client.refresh_host_now.before_rpc",
            FailpointAction::FailAlways("pause-post-write-full-refresh".into()),
        );

        // Record Client A's receipt in BOTH a direct `CommittedWrites` AND a headless
        // `PerfSession` wired to real `ClientBackend(world.client())`.
        let mut real_remote_cw = CommittedWrites::default();
        real_remote_cw.record_with_remote_gen(
            "chat.thread.update",
            &update_receipt,
            "remote-a",
            Some(w1),
        );
        let post_remote_write_epoch = real_remote_cw.write_epoch();

        let mut remote_ui = PerfSession::new(
            now_ms,
            seed ^ 0xC0AA_0002,
            initial_remote_snap.clone(),
            "board",
            true,
        )?;
        let _ = remote_ui.requests();
        let backend_for_ui = Arc::new(ClientBackend::new(Arc::clone(&client)));
        let receipt_for_ui = update_receipt.clone();
        remote_ui.act(move |ui| {
            ui.set_backend(backend_for_ui);
            ui.record_committed_write("chat.thread.update", &receipt_for_ui, "remote-a");
        })?;

        // Advance 600ms virtual time so in-flight pre-write Refresh #1 wakes up and APPLIES
        // its pre-write snapshot (`raw_other_id` present, `raw_wm_thread_id` still `"Remote Orig"`).
        world.advance(Duration::from_millis(600))?;

        let mut snap_after_inflight = world.client_merged_snapshot()?;
        ensure!(
            snap_after_inflight
                .chat_threads
                .iter()
                .any(|t| canban_types::unqualified_entity_id(&t.id) == raw_other_id),
            "in-flight pre-write Refresh #1 must have actually applied to remote-a cached snapshot"
        );
        ensure!(
            snap_after_inflight
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote Orig"),
            "raw cached snapshot after pre-write Refresh #1 must still hold 'Remote Orig'"
        );
        let covered_after_inflight = snap_after_inflight
            .client
            .snapshot_watermark("remote-a")
            .unwrap_or(u64::MAX);
        ensure!(
            covered_after_inflight < w1,
            "in-flight pre-write Refresh #1 must NOT advance full_snapshot_covered_write_gen to w1: covered={covered_after_inflight} w1={w1}"
        );

        let snap_for_ui_inflight = snap_after_inflight.clone();
        real_remote_cw.reconcile_at(&mut snap_after_inflight, Some(post_remote_write_epoch));
        ensure!(
            snap_after_inflight
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote A")
                && real_remote_cw.pending_chat_thread_count() == 1,
            "REMOTE WATERMARK VIOLATION (b): in-flight pre-write full refresh must NOT drop committed remote write 'Remote A'"
        );
        remote_ui.act(move |ui| {
            ui.accept_snapshot_at(snap_for_ui_inflight, Some(post_remote_write_epoch));
        })?;
        let ui_title_inflight = remote_ui.read({
            let tid = merged_wm_thread_id.clone();
            move |ui| {
                ui.snapshot.with_untracked(|s| {
                    s.chat_threads
                        .iter()
                        .find(|t| t.id == tid)
                        .map(|t| t.title.clone())
                })
            }
        })?;
        ensure!(
            ui_title_inflight.as_deref() == Some("Remote A"),
            "PerfSession+ClientBackend must preserve 'Remote A' across in-flight pre-write refresh, got {ui_title_inflight:?}"
        );

        // (a) Real `PushFrame::Heartbeat` AND real `refresh_host_runtime_async`:
        //     Advance 16s virtual time so:
        //     - any queued full-refresh retries exhaust while `before_rpc` is armed (without
        //       disconnecting `remote-a`), AND
        //     - remote-a sends a real `PushFrame::Heartbeat` (15s interval), advancing
        //       `HostSummary.last_synced_at`.
        let last_synced_before_hb = snap_after_inflight
            .client
            .host_summaries
            .get("remote-a")
            .and_then(|h| h.last_synced_at)
            .unwrap_or(0);
        world.advance(Duration::from_millis(16_000))?;
        let mut snap_after_hb = world.client_merged_snapshot()?;
        let last_synced_after_hb = snap_after_hb
            .client
            .host_summaries
            .get("remote-a")
            .and_then(|h| h.last_synced_at)
            .unwrap_or(0);
        ensure!(
            snap_after_hb
                .client
                .host_summaries
                .get("remote-a")
                .is_some_and(|h| h.connection.is_connected())
                && last_synced_after_hb > last_synced_before_hb,
            "real PushFrame::Heartbeat must advance remote-a last_synced_at while connected: before={last_synced_before_hb} after={last_synced_after_hb}"
        );
        ensure!(
            snap_after_hb
                .client
                .snapshot_watermark("remote-a")
                .unwrap_or(u64::MAX)
                < w1,
            "real PushFrame::Heartbeat must NOT advance host_snapshot_watermarks"
        );
        real_remote_cw.reconcile_at(&mut snap_after_hb, Some(post_remote_write_epoch));
        ensure!(
            snap_after_hb
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote A")
                && real_remote_cw.pending_chat_thread_count() == 1,
            "REMOTE WATERMARK VIOLATION (a-heartbeat): real PushFrame::Heartbeat must NOT drop committed remote write 'Remote A'"
        );

        // Now trigger a REAL `refresh_host_runtime_async` on `remote-a` via a pure `"terminals"`
        // push (Herdr terminal exit on `remote-a` -> `AppServer` emits ONLY topic `"terminals"`)
        // while `before_rpc` still blocks full `app.state`!
        world
            .herdr("remote-a")
            .context("missing SimHerdr for remote-a")?
            .finish_terminal(&raw_pty_addr, 0, "exited");
        world.advance(Duration::from_millis(600))?;
        let mut snap_after_runtime = world.client_merged_snapshot()?;
        let last_synced_after_rt = snap_after_runtime
            .client
            .host_summaries
            .get("remote-a")
            .and_then(|h| h.last_synced_at)
            .unwrap_or(0);
        ensure!(
            snap_after_runtime.terminals.iter().any(|t| {
                canban_types::unqualified_entity_id(&t.id) == raw_term_id
                    && t.runtime.as_ref().is_some_and(|r| r.state == "finished")
            }) && last_synced_after_rt > last_synced_after_hb,
            "real refresh_host_runtime_async must have synced remote-a terminal {raw_term_id} state='finished' and bumped last_synced_at without running full app.state (hb={last_synced_after_hb} rt={last_synced_after_rt})"
        );
        ensure!(
            snap_after_runtime
                .client
                .snapshot_watermark("remote-a")
                .unwrap_or(u64::MAX)
                < w1,
            "real refresh_host_runtime_async must NOT advance host_snapshot_watermarks"
        );
        real_remote_cw.reconcile_at(&mut snap_after_runtime, Some(post_remote_write_epoch));
        ensure!(
            snap_after_runtime
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote A")
                && real_remote_cw.pending_chat_thread_count() == 1,
            "REMOTE WATERMARK VIOLATION (a-runtime): real refresh_host_runtime_async must NOT drop committed remote write 'Remote A'"
        );

        // (c) Concurrent Client B rename on `remote-a` ("Remote B") followed by a REAL post-write
        //     full `app.state` refresh -> watermark advances to >= w1 and `CommittedWrites` MUST
        //     reconcile cleanly to 0 with `"Remote B"` winning!
        world.server_call(
            // [B-PEER-FAULT] concurrent Client B rename on remote-a
            "remote-a",
            "chat.thread.update",
            json!({
                "thread_id": raw_wm_thread_id,
                "title": "Remote B",
            }),
        )?;
        client_fp.disarm("client.refresh_host_now.before_rpc");
        world.heal_and_quiesce(5_000)?;

        let post_write_snap = world.client_merged_snapshot()?;
        let covered_after_post = post_write_snap
            .client
            .snapshot_watermark("remote-a")
            .unwrap_or(0);
        ensure!(
            covered_after_post >= w1,
            "post-write full app.state refresh must advance remote-a watermark to >= w1: covered={covered_after_post} w1={w1}"
        );

        // (d) Fail-closed checks BEFORE running the real post-write reconcile:
        //     - Offline remote `HostSummary` (even with covered watermark) MUST NOT drop write.
        //     - Missing remote `HostSummary` MUST NOT drop write.
        //     - Missing `host_snapshot_watermarks["remote-a"]` MUST NOT drop write.
        let mut offline_remote_snap = post_write_snap.clone();
        offline_remote_snap
            .client
            .host_summaries
            .get_mut("remote-a")
            .unwrap()
            .connection = HostConnectionState::Offline {
            error: "disconnected".into(),
            cached_at: Some(now_ms),
        };
        real_remote_cw.reconcile_at(&mut offline_remote_snap, Some(post_remote_write_epoch));
        ensure!(
            offline_remote_snap
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote A")
                && real_remote_cw.pending_chat_thread_count() == 1,
            "offline remote-a HostSummary must fail closed even when watermark >= w1"
        );

        let mut missing_summary_snap = post_write_snap.clone();
        missing_summary_snap
            .client
            .host_summaries
            .remove("remote-a");
        real_remote_cw.reconcile_at(&mut missing_summary_snap, Some(post_remote_write_epoch));
        ensure!(
            missing_summary_snap
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote A")
                && real_remote_cw.pending_chat_thread_count() == 1,
            "missing remote-a HostSummary must fail closed even when watermark >= w1"
        );

        let mut missing_wm_snap = post_write_snap.clone();
        missing_wm_snap
            .client
            .host_snapshot_watermarks
            .remove("remote-a");
        real_remote_cw.reconcile_at(&mut missing_wm_snap, Some(post_remote_write_epoch));
        ensure!(
            missing_wm_snap
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote A")
                && real_remote_cw.pending_chat_thread_count() == 1,
            "missing host_snapshot_watermarks entry for remote-a must fail closed"
        );

        // Runtime-only reconcile (`reconcile_runtime_at`) must NEVER drop a remote terminal rename
        // via full-snapshot watermark!
        let mut rt_rename_cw = CommittedWrites::default();
        let mut renamed_remote_term: TerminalEntry =
            serde_json::from_value(created_remote_term.clone())?;
        renamed_remote_term.id = post_write_snap
            .terminals
            .iter()
            .find(|t| canban_types::unqualified_entity_id(&t.id) == raw_term_id)
            .map(|t| t.id.clone())
            .unwrap_or_else(|| raw_term_id.clone());
        renamed_remote_term.name = Some("Remote Shell A".into());
        rt_rename_cw.record_with_remote_gen(
            "terminal.rename",
            &json!(renamed_remote_term),
            "remote-a",
            Some(w1),
        );
        let rt_epoch = rt_rename_cw.write_epoch();
        let mut rt_only_snap = post_write_snap.clone();
        rt_rename_cw.reconcile_runtime_at(&mut rt_only_snap, Some(rt_epoch));
        ensure!(
            rt_rename_cw.pending_terminal_rename_count() == 1,
            "reconcile_runtime_at must NOT drop remote terminal.rename via full-snapshot watermark"
        );

        // Now run the REAL connected post-write reconcile (both direct & `PerfSession+ClientBackend`)!
        let mut reconciled_post = post_write_snap.clone();
        real_remote_cw.reconcile_at(&mut reconciled_post, Some(post_remote_write_epoch));
        ensure!(
            reconciled_post
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote B")
                && real_remote_cw.pending_chat_thread_count() == 0,
            "REMOTE WATERMARK VIOLATION (c): post-write remote full refresh must reconcile CommittedWrites cleanly to 0 with Client B's 'Remote B' winning (pending={}, title={:?})",
            real_remote_cw.pending_chat_thread_count(),
            reconciled_post
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .map(|t| t.title.as_str())
        );

        remote_ui.act(move |ui| {
            ui.accept_snapshot_at(post_write_snap, Some(post_remote_write_epoch));
        })?;
        let ui_title_post = remote_ui.read({
            let tid = merged_wm_thread_id.clone();
            move |ui| {
                ui.snapshot.with_untracked(|s| {
                    s.chat_threads
                        .iter()
                        .find(|t| t.id == tid)
                        .map(|t| t.title.clone())
                })
            }
        })?;
        ensure!(
            ui_title_post.as_deref() == Some("Remote B"),
            "REMOTE WATERMARK VIOLATION (c-ui): PerfSession+ClientBackend must reconcile remote write to Client B's 'Remote B', got {ui_title_post:?}"
        );
    }

    // -------------------------------------------------------------------------
    // 2. End-to-end headless `PerfSession` (`presenter::refresh` + mid-RTT race)
    //    verifying stale pre-write refresh preserves write and post-write refresh
    //    quiesces cleanly under concurrent Client B rename/delete.
    // -------------------------------------------------------------------------
    let mut s = PerfSession::new(now_ms, seed ^ 0xC0AA_0001, base_snap.clone(), "board", true)?;
    let _ = s.requests();

    type FetchReply = oneshot::Sender<Result<Option<Snapshot>>>;
    let pending_fetches: Arc<Mutex<VecDeque<FetchReply>>> = Arc::new(Mutex::new(VecDeque::new()));
    let fetches_for_ui = pending_fetches.clone();
    s.act(move |ui| {
        ui.set_snapshot_fetcher(move || {
            let (tx, rx) = oneshot::channel();
            fetches_for_ui.lock().unwrap().push_back(tx);
            async move { rx.await? }
        });
    })?;

    // Start Refresh 1 BEFORE Client A's writes complete (captures pre-write epoch).
    s.act(presenter::refresh)?;
    let refresh1_tx = pending_fetches
        .lock()
        .unwrap()
        .pop_front()
        .context("expected in-flight refresh 1")?;

    // While Refresh 1 is in flight, Client A commits two thread updates directly.
    let ta_ui = make_thread("t-rename", "Title A", 2);
    let td_ui = make_thread("t-delete", "ToDelete A", 2);
    s.act(move |ui| {
        ui.record_committed_write("chat.thread.update", &json!({ "thread": ta_ui }), "local");
        ui.record_committed_write("chat.thread.update", &json!({ "thread": td_ui }), "local");
    })?;

    // Resolve Refresh 1 with the stale pre-write snapshot -> Client A's writes MUST survive!
    let _ = refresh1_tx.send(Ok(Some(base_snap.clone())));
    s.pump()?;
    let (after_stale_rename, after_stale_del) = s.read(|ui| {
        let snap = ui.snapshot.get_untracked();
        (
            snap.chat_threads
                .iter()
                .find(|t| t.id == "t-rename")
                .map(|t| t.title.clone()),
            snap.chat_threads
                .iter()
                .find(|t| t.id == "t-delete")
                .map(|t| t.title.clone()),
        )
    })?;
    ensure!(
        after_stale_rename.as_deref() == Some("Title A")
            && after_stale_del.as_deref() == Some("ToDelete A"),
        "presenter::refresh started before write must preserve committed overlays: rename={after_stale_rename:?} del={after_stale_del:?}"
    );

    // Start Refresh 2 AFTER Client A's writes -> resolves with Client B's rename & delete.
    s.act(presenter::refresh)?;
    let refresh2_tx = pending_fetches
        .lock()
        .unwrap()
        .pop_front()
        .context("expected in-flight refresh 2")?;
    let mut client_b_snap = base_snap.clone();
    client_b_snap.state_hash = Some("hash-client-b".into());
    client_b_snap.chat_threads = vec![make_thread("t-rename", "Title B", 3)];
    let _ = refresh2_tx.send(Ok(Some(client_b_snap)));
    s.pump()?;
    let (after_fresh_rename, after_fresh_has_del) = s.read(|ui| {
        let snap = ui.snapshot.get_untracked();
        (
            snap.chat_threads
                .iter()
                .find(|t| t.id == "t-rename")
                .map(|t| t.title.clone()),
            snap.chat_threads.iter().any(|t| t.id == "t-delete"),
        )
    })?;
    ensure!(
        after_fresh_rename.as_deref() == Some("Title B") && !after_fresh_has_del,
        "post-write presenter::refresh must let Client B rename/delete win cleanly: rename={after_fresh_rename:?} has_del={after_fresh_has_del}"
    );

    // -------------------------------------------------------------------------
    // 3. P1-3: `reconcile_settled_turns_with_snapshot` must prune deleted thread
    //    IDs from `ui.chats.settled_turns` while keeping catching-up live threads
    //    and strictly preserving `schedule:`/`System` non-suppression.
    // -------------------------------------------------------------------------
    let mut settled_base = base_snap.clone();
    settled_base.chat_threads = vec![
        make_thread("t-settled-del", "Soon Deleted", 5),
        make_thread("t-settled-live", "Catching Up", 4),
        make_thread("t-settled-sched", "Scheduled Thread", 5),
    ];
    s.apply_snapshot(settled_base.clone())?;
    s.act(|ui| {
        ui.chats.settled_turns.update(|m| {
            m.insert(
                "t-settled-del".into(),
                SettledTurnMarker {
                    message_id: "m-del-5".into(),
                    sequence: 5,
                },
            );
            m.insert(
                "t-settled-live".into(),
                SettledTurnMarker {
                    message_id: "m-live-5".into(),
                    sequence: 5,
                },
            );
            m.insert(
                "t-settled-sched".into(),
                SettledTurnMarker {
                    message_id: "m-sched-5".into(),
                    sequence: 5,
                },
            );
            m.insert(
                "t-settled-del-active".into(),
                SettledTurnMarker {
                    message_id: "m-del-act-5".into(),
                    sequence: 5,
                },
            );
        });
    })?;

    // Apply snapshot where:
    // - `t-settled-del` is DELETED (absent from `chat_threads` & `acp_sessions`) -> MUST be pruned!
    // - `t-settled-live` is present with `last_sequence = 4 < 5` -> MUST stay retained!
    // - `t-settled-sched` advanced to `last_sequence = 6 > 5` with active schedule turn -> MUST
    //   clear marker and report `thread_is_streaming_reactive == true`!
    // - `t-settled-del-active` is absent from `chat_threads` yet still has an active `acp_sessions`
    //   entry -> MUST stay retained until `acp_sessions` settles, then prune!
    let mut after_delete_snap = settled_base.clone();
    let mut sched_running = make_thread("t-settled-sched", "Scheduled Thread", 6);
    sched_running.active_acp_state = Some(AcpSessionState::Running);
    after_delete_snap.chat_threads = vec![
        make_thread("t-settled-live", "Catching Up", 4),
        sched_running,
    ];
    after_delete_snap.acp_sessions = vec![AcpSessionRecord {
        id: "sess-del-active".into(),
        thread_id: "t-settled-del-active".into(),
        profile_id: "codex".into(),
        backend_kind: "acp".into(),
        provider_session_id: None,
        cwd: "/tmp/sim-repo-a".into(),
        state: AcpSessionState::Running,
        owner: ThreadOwner::Resource(ResourceRef::new(
            "conversation",
            "conv-t-settled-del-active",
            Some("proj-1".into()),
        )),
        generation: 1,
        last_error: None,
        created_at: now_ms,
        updated_at: now_ms,
    }];
    s.apply_snapshot(after_delete_snap.clone())?;

    let (has_del, has_live, has_sched, sched_streaming, has_del_active) = s.read(|ui| {
        ui.chats.settled_turns.with_untracked(|m| {
            (
                m.contains_key("t-settled-del"),
                m.contains_key("t-settled-live"),
                m.contains_key("t-settled-sched"),
                chats_state::thread_is_streaming_reactive(ui, "t-settled-sched"),
                m.contains_key("t-settled-del-active"),
            )
        })
    })?;
    ensure!(
        !has_del,
        "P1-3 VIOLATION: deleted thread 't-settled-del' leaked in ui.chats.settled_turns after reconcile_settled_turns_with_snapshot"
    );
    ensure!(
        has_live,
        "live catching-up thread 't-settled-live' (snap_seq=4 < marker=5) must stay in settled_turns"
    );
    ensure!(
        !has_sched && sched_streaming,
        "schedule/System post-settlement turn on 't-settled-sched' must clear marker and remain streaming (has_sched={has_sched}, streaming={sched_streaming})"
    );
    ensure!(
        has_del_active,
        "deleted thread with stale active acp_sessions must stay suppressed until session clears"
    );

    // Once `acp_sessions` clears for `t-settled-del-active`, it must be pruned too.
    after_delete_snap.acp_sessions.clear();
    s.apply_snapshot(after_delete_snap)?;
    let has_del_active_after = s.read(|ui| {
        ui.chats
            .settled_turns
            .with_untracked(|m| m.contains_key("t-settled-del-active"))
    })?;
    ensure!(
        !has_del_active_after,
        "P1-3 VIOLATION: 't-settled-del-active' must be pruned once stale acp_sessions entry clears"
    );

    world.hit("ui_perf_async.committed_writes_and_settled_turns_reconcile");
    Ok(())
}

/// Real-Turmoil DST contract for `DrainReport.deferred`, `RemoteHostSlot.refresh_requested`,
/// and `wake_host_for_outbox_drain` on a connected remote host with an active push stream:
///
/// 1. Deferred busy `chat.send` outbox retries (`100 -> 200 -> 400 -> 800 -> 1600 -> 2000ms`)
///    execute multiple retry attempts via `wake_host_for_outbox_drain` while triggering ZERO
///    redundant `app.state` RPCs on `remote-a`.
/// 2. An explicit `MultiHostClient::wake_host("remote-a")` while the outbox item is STILL
///    deferred (`Queued`) is NEVER swallowed and executes an `app.state` refresh.
/// 3. Resolving the blocking ACP permission allows Turn 1 to finish and Turn 2's deferred
///    outbox `chat.send` to drain automatically (`outbox` count == 0), with both turns
///    present on both client and server and `WireDedupAudit::assert_all_clean()` passing.
pub(super) fn deferred_outbox_wakeup_isolation_regressions(
    world: &mut SimWorld,
    seed: u64,
) -> Result<()> {
    use crate::{
        acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn},
        world::PRIMARY_CLIENT,
    };
    use canban_sync::outbox::{MutationKind, MutationState, Outbox};
    use canban_types::{AcpSessionState, SyncItemState, unqualified_entity_id};

    const TARGET_HOST: &str = "remote-a";

    world.heal_and_quiesce(10_000)?;

    let repo_dir = world.project_dir("remote-outbox-wakeup-repo")?;
    std::fs::create_dir_all(format!("{repo_dir}/.git"))?;
    if let Some(exec) = world.exec_runner(TARGET_HOST) {
        exec.register_git_repo(&repo_dir, SimGitRepo::default());
    }

    // Create project & chat thread on `remote-a` through the real `MultiHostClient` over Turmoil TCP.
    let remote_proj: Project = serde_json::from_value(world.client_call(
        "project.create",
        json!({
            "host_id": TARGET_HOST,
            "directory": repo_dir,
            "name": "Deferred Outbox Wakeup Project",
            "target_branch": "main",
        }),
        None,
    )?)?;
    let created_thread = world.client_call(
        "chat.thread.create",
        json!({
            "host_id": TARGET_HOST,
            "project_id": remote_proj.id,
            "title": "Deferred Outbox Wakeup Thread",
        }),
        Some(&remote_proj.id),
    )?;
    let merged_thread_id = created_thread["thread"]["id"]
        .as_str()
        .context("remote-a chat.thread.create missing thread.id")?
        .to_owned();
    let raw_thread_id = unqualified_entity_id(&merged_thread_id).to_owned();

    // Script Turn 1 to pause in `WaitingPermission` (keeping the thread legitimately busy),
    // and Turn 2 to complete cleanly once the deferred outbox `chat.send` drains.
    let acp = world
        .acp(TARGET_HOST)
        .context("remote-a SimAcpTransport missing")?;
    acp.enqueue_turn(SimAcpScriptedTurn {
        updates: vec![
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Turn 1 waiting on permission. " }
            }),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Turn 1 completed after approval." }
            }),
        ],
        permission_request: Some(SimAcpPermissionSpec {
            tool_call: json!({
                "toolCallId": format!("tc-outbox-wakeup-{seed}"),
                "title": "Hold remote-a turn in WaitingPermission",
                "kind": "execute",
            }),
            ..SimAcpPermissionSpec::default()
        }),
        stop_reason: "end_turn".to_owned(),
        inter_chunk_delay_ms: 40,
        ..SimAcpScriptedTurn::default()
    });
    acp.enqueue_turn(SimAcpScriptedTurn {
        updates: vec![json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "Turn 2 deferred outbox reply completed." }
        })],
        stop_reason: "end_turn".to_owned(),
        ..SimAcpScriptedTurn::default()
    });

    // Start Turn 1 via real `MultiHostClient` and wait until `WaitingPermission` + open PendingAction.
    let send1_text = format!("Turn 1 permission gate {seed}");
    let _ = world.client_call(
        "chat.send",
        json!({
            "host_id": TARGET_HOST,
            "thread_id": merged_thread_id,
            "text": send1_text,
            "client_request_key": format!("outbox-wakeup-send1-{seed}"),
        }),
        Some(&remote_proj.id),
    )?;
    world.wait_until(10_000, |w| {
        let snap = w.client_merged_snapshot()?;
        let waiting = snap.chat_threads.iter().any(|t| {
            t.id == merged_thread_id
                && t.active_acp_state == Some(AcpSessionState::WaitingPermission)
        });
        let has_open_perm = snap.pending_actions.iter().any(|a| {
            a.status == PendingActionStatus::Open
                && snap.host_of(&a.id) == TARGET_HOST
                && unqualified_entity_id(&a.thread_id) == raw_thread_id
        });
        Ok(waiting && has_open_perm)
    })?;
    let open_perm_id = world
        .client_merged_snapshot()?
        .pending_actions
        .into_iter()
        .find(|a| {
            a.status == PendingActionStatus::Open
                && unqualified_entity_id(&a.thread_id) == raw_thread_id
        })
        .map(|a| a.id)
        .context("expected open permission PendingAction on remote-a")?;

    // Partition `remote-a` briefly so the second `chat.send` enters the client outbox cleanly.
    world.partition(PRIMARY_CLIENT, TARGET_HOST);
    world.client_reconnect(Some(TARGET_HOST))?;
    world.wait_until(10_000, |w| {
        Ok(w.client_host_summaries()
            .into_iter()
            .any(|h| h.id == TARGET_HOST && !h.is_connected()))
    })?;

    let send2_text = format!("Turn 2 queued while offline {seed}");
    let send2_key = format!("outbox-wakeup-send2-{seed}");
    let send2_receipt = world.client_call(
        "chat.send",
        json!({
            "host_id": TARGET_HOST,
            "thread_id": merged_thread_id,
            "text": send2_text,
            "client_request_key": send2_key,
        }),
        Some(&remote_proj.id),
    )?;
    ensure!(
        send2_receipt.get("offline_queued").and_then(Value::as_bool) == Some(true),
        "chat.send while remote-a is partitioned must return offline_queued=true: {send2_receipt}"
    );

    // Repair the link and wait for natural reconnect (push stream active, refresh_requested=false)
    // and for the initial deferred replay attempt to settle back to `Queued`.
    world.repair(PRIMARY_CLIENT, TARGET_HOST);
    world.wait_until(10_000, |w| {
        Ok(w.client_host_summaries()
            .into_iter()
            .any(|h| h.id == TARGET_HOST && h.is_connected()))
    })?;

    let read_send2_outbox_entry = |w: &SimWorld| -> Result<(MutationState, u32)> {
        let data_dir = w
            .client_data_dir_named(PRIMARY_CLIENT)
            .context("missing primary client data_dir")?;
        let outbox = Outbox::load(
            data_dir
                .join("cache/hosts")
                .join(format!("{TARGET_HOST}.outbox.json")),
        );
        let op = outbox
            .ops
            .iter()
            .find(|op| {
                op.kind == MutationKind::ChatSend
                    && op.params.get("client_request_key").and_then(Value::as_str)
                        == Some(send2_key.as_str())
            })
            .context("expected deferred chat.send mutation in remote-a outbox")?;
        Ok((op.state.clone(), op.attempts))
    };

    // Wait until initial connect/handshake sync AND at least one deferred busy retry settle
    // cleanly back to `Queued` (past the 100ms + 200ms initial retries so connect sync is quiet).
    world.advance(Duration::from_millis(350))?;
    world.wait_until(2_000, |w| {
        let queued_in_view = w.client_sync_items().iter().any(|it| {
            it.host_id == TARGET_HOST
                && it.mutation_id == send2_key
                && it.state == SyncItemState::Queued
        });
        if !queued_in_view {
            return Ok(false);
        }
        let (state, attempts) = read_send2_outbox_entry(w)?;
        Ok(matches!(state, MutationState::Queued) && attempts >= 1)
    })?;
    let (state_before, attempts_before) = read_send2_outbox_entry(world)?;
    ensure!(
        matches!(state_before, MutationState::Queued) && attempts_before >= 1,
        "expected queued deferred chat.send with attempts >= 1 before window, got state={state_before:?} attempts={attempts_before}"
    );

    // [B-ORACLE] Read server RPC counters to verify live push stream and zero poll storm.
    let srv = world
        .server(TARGET_HOST)
        .context("missing remote-a server handle")?;
    ensure!(
        srv.subscribe_rejection_count() == 0,
        "expected active push stream on remote-a (subscribe_rejections={})",
        srv.subscribe_rejection_count()
    );
    let app_state_before = srv.app_state_call_count();

    // -------------------------------------------------------------------------
    // Invariant 1: Zero redundant `app.state` poll storm across multiple deferred
    //              outbox retry cycles (covering 100/200/400/800/1600/2000ms backoff).
    // -------------------------------------------------------------------------
    world.advance(Duration::from_millis(6_000))?;
    // If a deferred retry RPC happened to be mid-flight at the exact 6_000ms tick, wait briefly
    // for that RPC to return to `Queued` without failing or conflicting.
    world.wait_until(1_000, |w| {
        Ok(w.client_sync_items().iter().any(|it| {
            it.host_id == TARGET_HOST
                && it.mutation_id == send2_key
                && it.state == SyncItemState::Queued
        }))
    })?;

    ensure!(
        world
            .client_host_summaries()
            .into_iter()
            .any(|h| h.id == TARGET_HOST && h.is_connected()),
        "remote-a must remain Connected during deferred busy outbox retries"
    );
    let (state_after, attempts_after) = read_send2_outbox_entry(world)?;
    ensure!(
        matches!(state_after, MutationState::Queued),
        "deferred chat.send must remain Queued while Turn 1 holds WaitingPermission, got {state_after:?}"
    );
    ensure!(
        attempts_after >= attempts_before + 3,
        "expected >= 3 additional deferred retry cycles via wake_host_for_outbox_drain over 6000ms (before={attempts_before}, after={attempts_after})"
    );
    let app_state_after_deferred = srv.app_state_call_count();
    ensure!(
        app_state_after_deferred == app_state_before,
        "DEFERRED OUTBOX POLL STORM VIOLATION: deferred busy chat.send retries ({attempts_before} -> {attempts_after} attempts over 6000ms) triggered redundant app.state polls while push stream is live (before={app_state_before}, after={app_state_after_deferred})"
    );

    // -------------------------------------------------------------------------
    // Invariant 2: Explicit `wake_host("remote-a")` refresh is NEVER swallowed
    //              while an outbox mutation is deferred (`rep.deferred > 0`).
    // -------------------------------------------------------------------------
    world.client().wake_host(TARGET_HOST);
    world.advance(Duration::from_millis(1_000))?;
    world.wait_until(1_000, |w| {
        Ok(w.client_sync_items().iter().any(|it| {
            it.host_id == TARGET_HOST
                && it.mutation_id == send2_key
                && it.state == SyncItemState::Queued
        }))
    })?;
    let app_state_after_explicit_wake = srv.app_state_call_count();
    ensure!(
        app_state_after_explicit_wake > app_state_before,
        "EXPLICIT REFRESH SWALLOWED VIOLATION: wake_host(\"{TARGET_HOST}\") while outbox op is deferred must execute an app.state refresh (before={app_state_before}, after={app_state_after_explicit_wake})"
    );

    // -------------------------------------------------------------------------
    // Invariant 3: Resolve blocking permission -> automatic outbox drain ->
    //              both turns converge on client & server + WireDedupAudit clean.
    // -------------------------------------------------------------------------
    let _ = world.client_call(
        "action.resolve",
        json!({
            "host_id": TARGET_HOST,
            "action_id": open_perm_id,
            "resolution": { "option_id": "allow_once", "approved": true },
            "request_key": format!("outbox-wakeup-resolve-perm-{seed}"),
        }),
        Some(&remote_proj.id),
    )?;

    world.wait_until(15_000, |w| {
        let outbox_empty = !w
            .client_sync_items()
            .iter()
            .any(|it| it.host_id == TARGET_HOST);
        if !outbox_empty {
            return Ok(false);
        }
        let snap = w.client_merged_snapshot()?;
        let thread_settled = snap.chat_threads.iter().any(|t| {
            t.id == merged_thread_id
                && t.last_sequence >= 4
                && !t.active_acp_state.is_some_and(|s| s.is_active())
        });
        let perm_closed = !snap.pending_actions.iter().any(|a| {
            a.status == PendingActionStatus::Open
                && snap.host_of(&a.id) == TARGET_HOST
                && unqualified_entity_id(&a.thread_id) == raw_thread_id
        });
        Ok(thread_settled && perm_closed)
    })?;

    world.heal_and_quiesce(10_000)?;
    ensure!(
        world.client_sync_items().is_empty(),
        "expected client outbox empty after deferred chat.send drained, got {:?}",
        world.client_sync_items()
    );

    let msg_text = |m: &ChatMessage| -> String {
        m.parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>()
    };
    let assert_both_turns_present = |label: &str, msgs: &[ChatMessage]| -> Result<()> {
        ensure!(
            msgs.iter()
                .any(|m| m.sender_kind == ChatSenderKind::User && msg_text(m).contains(&send1_text)),
            "{label} missing Turn 1 user message"
        );
        ensure!(
            msgs.iter()
                .any(|m| m.sender_kind == ChatSenderKind::User && msg_text(m).contains(&send2_text)),
            "{label} missing Turn 2 deferred user message"
        );
        ensure!(
            msgs.iter().any(|m| {
                m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains("Turn 1 completed after approval.")
            }),
            "{label} missing completed Turn 1 assistant reply"
        );
        ensure!(
            msgs.iter().any(|m| {
                m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains("Turn 2 deferred outbox reply completed.")
            }),
            "{label} missing completed Turn 2 assistant reply"
        );
        Ok(())
    };

    let client_msgs_val = world.client_call(
        "chat.messages.list",
        json!({
            "host_id": TARGET_HOST,
            "thread_id": merged_thread_id,
            "limit": 50,
        }),
        Some(&remote_proj.id),
    )?;
    let client_msgs: Vec<ChatMessage> = serde_json::from_value(
        client_msgs_val
            .get("messages")
            .cloned()
            .unwrap_or_else(|| json!([])),
    )?;
    assert_both_turns_present("client", &client_msgs)?;

    // [B-ORACLE] Cross-check authoritative server transcript on `remote-a`.
    let server_msgs_val = world.server_call(
        TARGET_HOST,
        "chat.messages.list",
        json!({
            "thread_id": raw_thread_id,
            "limit": 50,
        }),
    )?;
    let server_msgs: Vec<ChatMessage> = serde_json::from_value(
        server_msgs_val
            .get("messages")
            .cloned()
            .unwrap_or_else(|| json!([])),
    )?;
    assert_both_turns_present("server", &server_msgs)?;

    world
        .wire_dedup_audit()
        .assert_all_clean()
        .map_err(|msg| anyhow!("deferred outbox wakeup WireDedupAudit violation: {msg}"))?;

    world.hit("ui_perf_async.deferred_outbox_wakeup_isolation_verified");
    Ok(())
}
