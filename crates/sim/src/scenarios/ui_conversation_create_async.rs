//! Multi-host conversation creation (Desktop + Mobile), desktop chat cache-gap/reload,
//! and workbench tasks UX async DST regressions (extracted by domain ownership from `ui_perf_async`).

use super::ui_harness::{
    PerfDesktopSession as PerfSession, PerfMobileSession as MobilePerfSession,
    StandaloneRpcRequest as RpcRequest,
};
use super::ui_perf_async::build_fixture;
use crate::world::SimWorld;
use anyhow::{Context, Result, anyhow, bail, ensure};
use canban_types::{
    Bot, BotScope, Card, ChatContentPart, ChatDeltaPatch, ChatMessage, ChatMessageStatus,
    ChatSenderKind, ChatThread, ChatThreadSummary, GLOBAL_PROJECT_ID, HostConnectionState,
    HostSummary, MergeBatch, MergeStrategy, PermissionPolicy, ResourceRef, ThreadOwner,
    qualify_host_id,
};
use canban_ui::{
    card_actions,
    chats::state as chats_state,
    files::sidebar::{self as files_sidebar, WorkbenchTab},
    mobile::{self, MobileTab},
};
use serde_json::{Value, json};

pub(super) fn make_chat_msg(
    thread_id: &str,
    seq: u64,
    text: &str,
    status: ChatMessageStatus,
    now_ms: u64,
) -> ChatMessage {
    ChatMessage {
        id: format!("{thread_id}-msg-{seq}"),
        thread_id: thread_id.to_owned(),
        sequence: seq,
        client_request_key: None,
        sender_kind: if seq % 2 == 1 {
            ChatSenderKind::User
        } else {
            ChatSenderKind::Bot
        },
        sender_id: if seq % 2 == 1 {
            "user".into()
        } else {
            "main".into()
        },
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Text {
            text: text.to_owned(),
        }],
        status,
        created_at: now_ms + seq * 10,
        updated_at: now_ms + seq * 10,
    }
}

pub(super) fn desktop_chat_cache_gap_and_reload_regressions(
    world: &mut SimWorld,
    now_ms: u64,
    seed: u64,
) -> Result<()> {
    let mut snap = build_fixture(1, now_ms);
    snap.bots.push(Bot {
        id: "main".into(),
        slug: "main".into(),
        name: "Chief".into(),
        scope: BotScope::Global,
        scope_id: None,
        profile_id: "codex".into(),
        acp_agent: "codex".into(),
        model: None,
        mode: None,
        reasoning_effort: None,
        orchestrator: None,
        role_instruction: String::new(),
        enabled_toolsets: vec!["core".into()],
        permission_policy: PermissionPolicy::default(),
        external_bindings: Default::default(),
        enabled: true,
        builtin: true,
        created_at: now_ms,
        updated_at: now_ms,
    });
    let total_lru_threads = chats_state::DESKTOP_CHAT_CACHE_MAX_THREADS + 6;
    for i in 0..total_lru_threads {
        let tid = format!("thread-lru-{i:02}");
        snap.chat_threads.push(ChatThreadSummary {
            id: tid.clone(),
            owner: ThreadOwner::Bot {
                bot_id: "main".into(),
            },
            scope_id: None,
            bot_id: Some("main".into()),
            title: format!("LRU Thread {i:02}"),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms + i as u64,
            last_sequence: 1,
            last_read_sequence: 0,
            unread_count: 1,
            has_unread_error: false,
            last_error: None,
            last_preview: None,
            active_acp_state: None,
            active_orchestration: None,
            archived: false,
            external_channel: None,
            selected_worktree_path: None,
            created_at: now_ms,
        });
    }
    for (tid, title) in [
        ("thread-gap", "Gap Recovery Thread"),
        ("thread-reload", "Concurrent Reload Thread"),
    ] {
        snap.chat_threads.push(ChatThreadSummary {
            id: tid.into(),
            owner: ThreadOwner::Bot {
                bot_id: "main".into(),
            },
            scope_id: None,
            bot_id: Some("main".into()),
            title: title.into(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms,
            last_sequence: 5,
            last_read_sequence: 0,
            unread_count: 1,
            has_unread_error: false,
            last_error: None,
            last_preview: None,
            active_acp_state: None,
            active_orchestration: None,
            archived: false,
            external_channel: None,
            selected_worktree_path: None,
            created_at: now_ms,
        });
    }

    let mut s = PerfSession::new(now_ms, seed + 17, snap, "chats", true)?;
    // Drain any initial bootstrap RPCs triggered by mounting Chats.
    for req in s.requests() {
        let reply = match req.method {
            "chat.messages.list" => json!({ "messages": [] }),
            "bot.acp.runtimes" => json!({ "default_acp_agent": "codex", "runtimes": [] }),
            "bot.commands" => json!({ "commands": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }

    // -------------------------------------------------------------------------
    // 1. Desktop Chat Memory / LRU Bound + Selected Thread Pinning
    // -------------------------------------------------------------------------
    let pinned_tid = "thread-lru-00".to_owned();
    let pinned_for_select = pinned_tid.clone();
    s.act(move |ui| {
        ui.chats.selected_thread.set(pinned_for_select.clone());
        chats_state::load_thread_messages(ui, pinned_for_select, false);
    })?;
    for req in s.requests() {
        let reply = if req.method == "chat.messages.list" {
            let tid = req.params["thread_id"].as_str().unwrap_or("");
            json!({
                "messages": [make_chat_msg(tid, 1, "Pinned thread msg 1", ChatMessageStatus::Completed, now_ms)]
            })
        } else {
            json!({ "ok": true })
        };
        s.respond(req, Ok(reply))?;
    }
    // Drain any follow-up mark_read RPC.
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    // Load 29 additional threads (> DESKTOP_CHAT_CACHE_MAX_THREADS = 24) while `thread-lru-00` stays selected.
    for i in 1..total_lru_threads {
        let tid = format!("thread-lru-{i:02}");
        let tid_load = tid.clone();
        s.act(move |ui| {
            chats_state::load_thread_messages(ui, tid_load, false);
        })?;
        for req in s.requests() {
            let reply = if req.method == "chat.messages.list" {
                let req_tid = req.params["thread_id"].as_str().unwrap_or("");
                json!({
                    "messages": [make_chat_msg(req_tid, 1, "Loaded thread msg 1", ChatMessageStatus::Completed, now_ms)]
                })
            } else {
                json!({ "ok": true })
            };
            s.respond(req, Ok(reply))?;
        }
        for req in s.requests() {
            s.respond(req, Ok(json!({ "ok": true })))?;
        }
        // Also exercise `apply_chat_delta_event` on the newest thread so both LRU paths are verified.
        let delta_tid = tid.clone();
        let delta_msg = make_chat_msg(
            &delta_tid,
            2,
            "Delta msg 2",
            ChatMessageStatus::Completed,
            now_ms,
        );
        s.act(move |ui| {
            chats_state::apply_chat_delta_event(
                ui,
                "local",
                &delta_tid,
                Some(
                    serde_json::to_value(ChatDeltaPatch::FullMessage { message: delta_msg })
                        .unwrap(),
                ),
                None,
            );
        })?;
        for req in s.requests() {
            s.respond(req, Ok(json!({ "ok": true })))?;
        }
    }

    let (cached_len, has_pinned, has_latest) = s.read(move |ui| {
        ui.chats.threads.with_untracked(|map| {
            let latest_tid = format!("thread-lru-{:02}", total_lru_threads - 1);
            (
                map.len(),
                map.contains_key(&pinned_tid),
                map.contains_key(&latest_tid),
            )
        })
    })?;
    ensure!(
        cached_len <= chats_state::DESKTOP_CHAT_CACHE_MAX_THREADS,
        "Desktop chat cache exceeded LRU ceiling: {cached_len} > {}",
        chats_state::DESKTOP_CHAT_CACHE_MAX_THREADS
    );
    ensure!(
        cached_len == chats_state::DESKTOP_CHAT_CACHE_MAX_THREADS,
        "expected Desktop chat cache to fill up to LRU ceiling {}, got {cached_len}",
        chats_state::DESKTOP_CHAT_CACHE_MAX_THREADS
    );
    ensure!(
        has_pinned,
        "selected thread `thread-lru-00` was evicted by LRU instead of staying pinned"
    );
    ensure!(
        has_latest,
        "most recently touched thread was unexpectedly evicted by LRU"
    );
    world.hit("desktop_ui.chat_cache_lru_bounded");

    // -------------------------------------------------------------------------
    // 2. ChatDelta Gap Recovery (Regression Lock for P0 #1)
    // -------------------------------------------------------------------------
    s.act(|ui| {
        ui.chats.selected_thread.set("thread-gap".into());
        chats_state::load_thread_messages(ui, "thread-gap".into(), false);
    })?;
    for req in s.requests() {
        let reply = if req.method == "chat.messages.list" {
            json!({
                "messages": [
                    make_chat_msg("thread-gap", 1, "msg-1", ChatMessageStatus::Completed, now_ms),
                    make_chat_msg("thread-gap", 2, "msg-2", ChatMessageStatus::Completed, now_ms),
                ]
            })
        } else {
            json!({ "ok": true })
        };
        s.respond(req, Ok(reply))?;
    }
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    // Deliver a ChatDelta FullMessage at sequence = 5 (skipping 3 and 4).
    let gap_msg_5 = make_chat_msg(
        "thread-gap",
        5,
        "msg-5",
        ChatMessageStatus::Completed,
        now_ms,
    );
    s.act(move |ui| {
        chats_state::apply_chat_delta_event(
            ui,
            "local",
            "thread-gap",
            Some(serde_json::to_value(ChatDeltaPatch::FullMessage { message: gap_msg_5 }).unwrap()),
            None,
        );
    })?;

    // Immediately verify highwater_sequence stayed at 2 (NOT 5!).
    let highwater_before_reload = s.read(|ui| {
        ui.chats
            .threads
            .with_untracked(|map| map.get("thread-gap").map(|st| st.highwater_sequence))
    })?;
    ensure!(
        highwater_before_reload == Some(2),
        "ChatDelta gap regression: highwater_sequence advanced to {:?} instead of staying 2",
        highwater_before_reload
    );

    // Find the triggered incremental reload RPC and assert after_sequence == 2
    // (terminal highwater cursor: `msg-2` is Completed, so `sequence > 2` fetches 3..=5
    // without needlessly re-fetching a potentially large completed turn).
    let gap_reqs = s.requests();
    let mut reload_req = None;
    for req in gap_reqs {
        if req.method == "chat.messages.list" && req.params["thread_id"] == "thread-gap" {
            reload_req = Some(req);
        } else {
            s.respond(req, Ok(json!({ "ok": true })))?;
        }
    }
    let reload_req = reload_req
        .context("ChatDelta gap did not trigger incremental chat.messages.list reload")?;
    ensure!(
        reload_req.params["after_sequence"] == json!(2),
        "ChatDelta gap reload requested after_sequence={}, expected 2",
        reload_req.params["after_sequence"]
    );
    s.respond(
        reload_req,
        Ok(json!({
            "messages": [
                make_chat_msg("thread-gap", 3, "msg-3", ChatMessageStatus::Completed, now_ms),
                make_chat_msg("thread-gap", 4, "msg-4", ChatMessageStatus::Completed, now_ms),
                make_chat_msg("thread-gap", 5, "msg-5", ChatMessageStatus::Completed, now_ms),
            ]
        })),
    )?;
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    let (recovered_seqs, recovered_hw) = s.read(|ui| {
        ui.chats.threads.with_untracked(|map| {
            let st = map.get("thread-gap").expect("thread-gap present");
            (
                st.messages.iter().map(|m| m.sequence).collect::<Vec<_>>(),
                st.highwater_sequence,
            )
        })
    })?;
    ensure!(
        recovered_seqs == vec![1, 2, 3, 4, 5] && recovered_hw == 5,
        "ChatDelta gap recovery failed: seqs={recovered_seqs:?} highwater={recovered_hw}"
    );
    world.hit("desktop_ui.chat_delta_gap_recovered");

    // -------------------------------------------------------------------------
    // 3. Concurrent Reload Queue (`pending_thread_reloads`)
    // -------------------------------------------------------------------------
    s.act(|ui| {
        ui.chats.selected_thread.set("thread-reload".into());
        chats_state::load_thread_messages(ui, "thread-reload".into(), false);
    })?;
    for req in s.requests() {
        let reply = if req.method == "chat.messages.list" {
            json!({
                "messages": [
                    make_chat_msg("thread-reload", 1, "seed-1", ChatMessageStatus::Completed, now_ms),
                ]
            })
        } else {
            json!({ "ok": true })
        };
        s.respond(req, Ok(reply))?;
    }
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    // Fire RPC #1 and hold it in flight.
    s.act(|ui| {
        chats_state::load_thread_messages(ui, "thread-reload".into(), true);
    })?;
    let mut rpc1 = None;
    for req in s.requests() {
        if req.method == "chat.messages.list" && req.params["thread_id"] == "thread-reload" {
            rpc1 = Some(req);
        } else {
            s.respond(req, Ok(json!({ "ok": true })))?;
        }
    }
    let rpc1 = rpc1.context("expected first chat.messages.list RPC #1")?;

    // Invoke load_thread_messages #2 while RPC #1 is still in flight.
    s.act(|ui| {
        chats_state::load_thread_messages(ui, "thread-reload".into(), true);
    })?;
    let mid_reqs = s.requests();
    ensure!(
        !mid_reqs.iter().any(|r| r.method == "chat.messages.list"),
        "concurrent load_thread_messages fired overlapping chat.messages.list instead of queueing in pending_thread_reloads"
    );
    for req in mid_reqs {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    // Resolve RPC #1 with [1, 2]; RPC #2 must fire automatically with after_sequence == 2
    // (terminal highwater cursor: `reply-2` is Completed).
    s.respond(
        rpc1,
        Ok(json!({
            "messages": [
                make_chat_msg("thread-reload", 1, "seed-1", ChatMessageStatus::Completed, now_ms),
                make_chat_msg("thread-reload", 2, "reply-2", ChatMessageStatus::Completed, now_ms),
            ]
        })),
    )?;
    let mut rpc2 = None;
    for req in s.requests() {
        if req.method == "chat.messages.list" && req.params["thread_id"] == "thread-reload" {
            rpc2 = Some(req);
        } else {
            s.respond(req, Ok(json!({ "ok": true })))?;
        }
    }
    let rpc2 = rpc2.context(
        "queued pending_thread_reloads RPC #2 did not automatically fire on RPC #1 settle",
    )?;
    ensure!(
        rpc2.params["after_sequence"] == json!(2),
        "queued follow-up reload #2 expected after_sequence=2, got {}",
        rpc2.params["after_sequence"]
    );
    s.respond(
        rpc2,
        Ok(json!({
            "messages": [
                make_chat_msg("thread-reload", 3, "queued-reply-3", ChatMessageStatus::Completed, now_ms),
            ]
        })),
    )?;
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    let (reload_seqs, has_reply_3) = s.read(|ui| {
        ui.chats.threads.with_untracked(|map| {
            let st = map.get("thread-reload").expect("thread-reload present");
            let seqs = st.messages.iter().map(|m| m.sequence).collect::<Vec<_>>();
            let found_3 = st.messages.iter().any(|m| {
                m.sequence == 3
                    && m.parts.iter().any(
                        |p| matches!(p, ChatContentPart::Text { text } if text == "queued-reply-3"),
                    )
            });
            (seqs, found_3)
        })
    })?;
    ensure!(
        reload_seqs == vec![1, 2, 3] && has_reply_3,
        "concurrent reload queue dropped reply-3: seqs={reload_seqs:?} has_reply_3={has_reply_3}"
    );
    world.hit("desktop_ui.concurrent_reload_queued");
    Ok(())
}

pub(super) fn desktop_workbench_tasks_ux_regressions(
    world: &mut SimWorld,
    now_ms: u64,
    seed: u64,
) -> Result<()> {
    let viewport_w = 1360.0_f32;
    let viewport_h = 900.0_f32;
    let long_title = "Implement deterministic right workbench task title overflow protection across bot tasks and mini board rows without pushing badges or actions off screen 0123456789";
    ensure!(
        long_title.len() >= 140,
        "fixture task title must be >= 140 chars"
    );
    let long_branch = "feature/extremely-long-workbench-branch-name-that-must-truncate-cleanly-without-pushing-diff-or-open-task-off-screen-9876543210";

    let mut snap = build_fixture(1, now_ms);
    snap.bots.push(Bot {
        id: "main".into(),
        slug: "main".into(),
        name: "Chief".into(),
        scope: BotScope::Global,
        scope_id: None,
        profile_id: "codex".into(),
        acp_agent: "codex".into(),
        model: None,
        mode: None,
        reasoning_effort: None,
        orchestrator: None,
        role_instruction: String::new(),
        enabled_toolsets: vec!["core".into()],
        permission_policy: PermissionPolicy::default(),
        external_bindings: Default::default(),
        enabled: true,
        builtin: true,
        created_at: now_ms,
        updated_at: now_ms,
    });
    snap.chat_threads.push(ChatThreadSummary {
        id: "thread:bot:main".into(),
        owner: ThreadOwner::Bot {
            bot_id: "main".into(),
        },
        scope_id: None,
        bot_id: Some("main".into()),
        title: "Chief".into(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: true,
        last_message_at: now_ms,
        last_sequence: 1,
        last_read_sequence: 1,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        active_acp_state: None,
        active_orchestration: None,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms,
    });
    let long_card: Card = serde_json::from_value(json!({
        "id": "card-workbench-overflow",
        "project_id": "proj-1",
        "number": 404_u64,
        "title": long_title,
        "body": "Regression fixture for Right Workbench Tasks overflow.",
        "board_order": 500_i64,
        "stage": "in_progress",
        "revision": 1_u64,
        "created_by": "main",
        "branch": long_branch,
        "attention": Value::Null,
        "archived_at": Value::Null,
        "archive": Value::Null,
        "archive_error": Value::Null,
        "worktree": "/tmp/sim-repo-a-wt-404",
        "created_at": now_ms.saturating_sub(60_000),
        "updated_at": now_ms.saturating_sub(1_000),
    }))
    .expect("long workbench card fixture");
    snap.cards.insert(0, long_card);

    let mut s = PerfSession::new_with_size(
        now_ms,
        seed + 29,
        snap,
        "chats",
        true,
        (viewport_w, viewport_h),
    )?;
    for req in s.requests() {
        let reply = match req.method {
            "chat.messages.list" => json!({ "messages": [] }),
            "bot.acp.runtimes" => json!({ "default_acp_agent": "codex", "runtimes": [] }),
            "bot.commands" => json!({ "commands": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }

    s.act(|ui| {
        ui.chats.selected_thread.set("thread:bot:main".into());
        ui.chats.sidebar_collapsed.set(false);
    })?;
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    // Open Right Workbench (`Tasks` tab) on a 1360x900 window:
    // Left pane shrinks to ~907px (< 950px), but full window width is still 1360px,
    // so `ui.narrow` and `ui.chats.sidebar_collapsed` MUST remain false.
    s.act(|ui| {
        files_sidebar::open_tab(ui, WorkbenchTab::Board);
    })?;
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    let (win_size, narrow, collapsed) = s.read(|ui| {
        (
            ui.window_size.get_untracked(),
            ui.narrow.get_untracked(),
            ui.chats.sidebar_collapsed.get_untracked(),
        )
    })?;
    ensure!(
        (win_size.0 - viewport_w).abs() <= 1.0,
        "opening Right Workbench overwrote ui.window_size width: got {:.1}, expected {viewport_w:.1}",
        win_size.0
    );
    ensure!(
        !narrow && !collapsed,
        "opening Right Workbench on {viewport_w}x{viewport_h} window collapsed left sidebar: narrow={narrow} sidebar_collapsed={collapsed}"
    );

    // Verify Tasks copy & Command Center micro-toolbar (no Cards / Open Task Bot copy).
    let panel_min_x = 800.0_f32;
    ensure!(
        s.mounted
            .visible_text_node_in_x_range("Tasks", panel_min_x)
            .is_some(),
        "expected 'Tasks' tab label inside Right Workbench"
    );
    for pill in ["All", "Active", "Needs"] {
        ensure!(
            s.mounted
                .visible_text_node_in_x_range(pill, panel_min_x)
                .is_some(),
            "expected '{pill}' filter pill in Right Workbench Tasks toolbar"
        );
    }
    ensure!(
        s.mounted
            .visible_text_node_in_x_range("Open Task Bot", panel_min_x)
            .is_none(),
        "unexpected legacy 'Open Task Bot' label inside Right Workbench"
    );

    // Verify long 140-char task title, long branch, and inline actions stay strictly within panel_right
    // (redundant 'Task ↗' row button removed; inline Diff & >_ bind task worktree in-place).
    let panel_right = viewport_w;
    for (desc, needle) in [
        ("long task title", "Implement deterministic right workbench"),
        ("long branch", "feature/extremely-long-workbench-branch"),
        ("Diff action", "Diff"),
        ("Shell action", ">_"),
    ] {
        let node = s
            .mounted
            .visible_text_node_in_x_range(needle, panel_min_x)
            .with_context(|| format!("missing {desc} ({needle:?}) inside Right Workbench"))?;
        let (x, _y, w, h) = s
            .mounted
            .abs_rect(node)
            .with_context(|| format!("missing layout frame for {desc}"))?;
        ensure!(
            w > 0.0 && h > 0.0,
            "Right Workbench {desc} has degenerate frame w={w:.1} h={h:.1}"
        );
        ensure!(
            x + w <= panel_right + 1.0,
            "Right Workbench {desc} overflowed panel right edge: x={x:.1} w={w:.1} right={:.1} > {panel_right:.1}",
            x + w
        );
    }

    // Also verify Project Tasks list (MiniCardRow) on Board page with Right Workbench open.
    s.navigate("board")?;
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }
    let mini_title_node = s
        .mounted
        .visible_text_node_in_x_range("Implement deterministic right workbench", panel_min_x)
        .context("missing long task title in Right Workbench MiniCardRow")?;
    let (mx, _my, mw, mh) = s
        .mounted
        .abs_rect(mini_title_node)
        .context("missing layout frame for MiniCardRow long title")?;
    ensure!(
        mw > 0.0 && mh > 0.0 && mx + mw <= panel_right + 1.0,
        "Right Workbench MiniCardRow title overflowed panel right edge: x={mx:.1} w={mw:.1} right={:.1} > {panel_right:.1}",
        mx + mw
    );

    world.hit("desktop_ui.workbench_tasks_no_collapse_or_overflow");

    // Unified Right Workbench Task Detail checks:
    // (a) Clicking/opening a Task on Board opens Right Workbench `Task` tab directly
    //     (zero stacked second slide-over Card drawer, Left Sidebar stays uncollapsed on 1360px).
    s.act(|ui| {
        files_sidebar::close(ui);
    })?;
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }
    s.act(|ui| {
        ui.open_card("card-workbench-overflow".into());
    })?;
    for req in s.requests() {
        let reply = match req.method {
            "card.timeline" => json!({ "events": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }
    let (board_page, board_card, board_standalone, wb_open, wb_tab, board_narrow, board_collapsed) =
        s.read(|ui| {
            (
                ui.page.get_untracked(),
                ui.card.get_untracked(),
                ui.card_standalone.get_untracked(),
                files_sidebar::is_open(ui),
                files_sidebar::active_tab(ui),
                ui.narrow.get_untracked(),
                ui.chats.sidebar_collapsed.get_untracked(),
            )
        })?;
    ensure!(
        board_page == "board"
            && board_card == "card-workbench-overflow"
            && !board_standalone
            && wb_open
            && wb_tab == WorkbenchTab::Board
            && !board_narrow
            && !board_collapsed,
        "opening Task on Board must unify into Right Workbench Task tab without stacked drawer or sidebar collapse: page={board_page:?} card={board_card:?} standalone={board_standalone} wb_open={wb_open} tab={wb_tab:?} narrow={board_narrow} collapsed={board_collapsed}"
    );
    for (desc, needle) in [
        ("Task tab label", "Task"),
        ("back to Tasks button", "← Tasks"),
        ("Task number", "#404"),
        ("Task title", "Implement deterministic right workbench"),
        ("Open Conversation button", "Open Conversation →"),
    ] {
        let node = s
            .mounted
            .visible_text_node_in_x_range(needle, panel_min_x)
            .with_context(|| {
                format!("missing {desc} ({needle:?}) inside Right Workbench Task tab")
            })?;
        let (x, _y, w, h) = s
            .mounted
            .abs_rect(node)
            .with_context(|| format!("missing layout frame for {desc}"))?;
        ensure!(
            w > 0.0 && h > 0.0 && x + w <= panel_right + 1.0,
            "Right Workbench Task tab {desc} overflowed panel right edge: x={x:.1} w={w:.1} right={:.1} > {panel_right:.1}",
            x + w
        );
    }
    let duplicate_drawer_node = s.mounted.order.iter().copied().find(|id| {
        s.mounted
            .text_of(*id)
            .is_some_and(|t| t.contains("Open Conversation →"))
            && s.mounted
                .abs_rect(*id)
                .is_some_and(|(x, _, w, h)| w > 0.0 && h > 0.0 && x < panel_min_x)
    });
    ensure!(
        duplicate_drawer_node.is_none(),
        "detected stacked duplicate Card drawer outside Right Workbench on Board"
    );

    // (b) On a `#N` Task conversation in Chats, opening Right Workbench displays `#N`'s
    //     Task detail in the `Task` tab right beside the conversation (and targets its worktree).
    s.act(|ui| {
        files_sidebar::close(ui);
        chats_state::open_card_conversation(ui, "card-workbench-overflow".into());
    })?;
    for req in s.requests() {
        let reply = match req.method {
            "chat.messages.list" => json!({ "messages": [] }),
            "card.timeline" => json!({ "events": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }
    s.act(|ui| {
        files_sidebar::toggle(ui);
    })?;
    for req in s.requests() {
        let reply = match req.method {
            "card.timeline" => json!({ "events": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }
    let (chat_page, chat_wb_open, chat_wb_tab, chat_wt, chat_narrow, chat_collapsed) =
        s.read(|ui| {
            (
                ui.page.get_untracked(),
                files_sidebar::is_open(ui),
                files_sidebar::active_tab(ui),
                files_sidebar::active_worktree_path(ui),
                ui.narrow.get_untracked(),
                ui.chats.sidebar_collapsed.get_untracked(),
            )
        })?;
    ensure!(
        chat_page == "chats"
            && chat_wb_open
            && chat_wb_tab == WorkbenchTab::Board
            && chat_wt.as_deref() == Some("/tmp/sim-repo-a-wt-404")
            && !chat_narrow
            && !chat_collapsed,
        "opening Right Workbench on #404 Task conversation must show Task tab and target its worktree: page={chat_page:?} wb_open={chat_wb_open} tab={chat_wb_tab:?} wt={chat_wt:?} narrow={chat_narrow} collapsed={chat_collapsed}"
    );
    for (desc, needle) in [
        ("Chats Task tab label", "Task"),
        ("Chats Task number", "#404"),
        (
            "Chats Task title",
            "Implement deterministic right workbench",
        ),
    ] {
        let node = s
            .mounted
            .visible_text_node_in_x_range(needle, panel_min_x)
            .with_context(|| {
                format!("missing {desc} ({needle:?}) inside Right Workbench on #404 conversation")
            })?;
        let (x, _y, w, h) = s
            .mounted
            .abs_rect(node)
            .with_context(|| format!("missing layout frame for {desc}"))?;
        ensure!(
            w > 0.0 && h > 0.0 && x + w <= panel_right + 1.0,
            "Right Workbench {desc} overflowed panel right edge: x={x:.1} w={w:.1} right={:.1} > {panel_right:.1}",
            x + w
        );
    }
    ensure!(
        s.mounted
            .visible_text_node_in_x_range("Open Conversation →", panel_min_x)
            .is_none(),
        "Open Conversation button should be hidden when already viewing that Task's conversation"
    );

    world.hit("desktop_ui.unified_workbench_task_verified");

    // (c) Archiving a Task from Chats (Right Workbench) and then clicking another conversation
    //     while `card.archive` is in flight MUST stay on Chats with the newly clicked conversation
    //     (never jump to the Archive / Archived Conversations page).
    let target_card = s
        .read(|ui| {
            ui.snapshot.with_untracked(|snap| {
                snap.cards
                    .iter()
                    .find(|c| c.id == "card-workbench-overflow")
                    .cloned()
            })
        })?
        .context("missing card-workbench-overflow before archive regression check")?;
    let archive_card_arg = target_card.clone();
    s.act(move |ui| {
        card_actions::apply(ui, archive_card_arg, card_actions::Action::Archive);
    })?;
    let mut pending_archive_req = None;
    for req in s.requests() {
        if req.method == "card.archive" {
            pending_archive_req = Some(req);
        } else {
            s.respond(req, Ok(json!({ "ok": true })))?;
        }
    }
    let archive_req = pending_archive_req
        .context("card_actions::apply(Archive) did not dispatch card.archive")?;
    let (page_mid, archived_mid) = s.read(|ui| {
        (
            ui.page.get_untracked(),
            ui.snapshot.with_untracked(|snap| {
                snap.cards
                    .iter()
                    .find(|c| c.id == "card-workbench-overflow")
                    .is_some_and(|c| c.archived_at.is_some())
            }),
        )
    })?;
    ensure!(
        page_mid == "chats" && archived_mid,
        "archiving task in Chats must stay on chats optimistically: page={page_mid:?} archived={archived_mid}"
    );

    // Click another conversation before `card.archive` completes.
    s.act(|ui| {
        chats_state::open_thread(ui, "thread:bot:main".into());
    })?;
    for req in s.requests() {
        let reply = match req.method {
            "chat.messages.list" => json!({ "messages": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }

    // Complete the in-flight `card.archive` RPC.
    let mut archived_receipt = target_card.clone();
    archived_receipt.archived_at = Some(now_ms + 50);
    archived_receipt.revision += 1;
    s.respond(archive_req, Ok(json!(archived_receipt)))?;
    for req in s.requests() {
        let reply = match req.method {
            "chat.messages.list" => json!({ "messages": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }
    let (page_after_chats_archive, thread_after_chats_archive, archived_after) = s.read(|ui| {
        (
            ui.page.get_untracked(),
            ui.chats.selected_thread.get_untracked(),
            ui.snapshot.with_untracked(|snap| {
                snap.cards
                    .iter()
                    .find(|c| c.id == "card-workbench-overflow")
                    .is_some_and(|c| c.archived_at.is_some())
            }),
        )
    })?;
    ensure!(
        page_after_chats_archive == "chats"
            && thread_after_chats_archive == "thread:bot:main"
            && archived_after,
        "completing card.archive after switching conversation must stay on Chats/target thread instead of jumping to Archive: page={page_after_chats_archive:?} thread={thread_after_chats_archive:?} archived={archived_after}"
    );

    // Also verify archiving from a standalone Card page stays on the current page without jumping.
    let restore_card_arg = archived_receipt.clone();
    s.act(move |ui| {
        card_actions::apply(ui, restore_card_arg, card_actions::Action::Restore);
    })?;
    let mut restored_receipt = archived_receipt.clone();
    restored_receipt.archived_at = None;
    restored_receipt.revision += 1;
    for req in s.requests() {
        let reply = if req.method == "card.restore" {
            json!(restored_receipt)
        } else {
            json!({ "ok": true })
        };
        s.respond(req, Ok(reply))?;
    }
    s.act(|ui| {
        ui.card.set("card-workbench-overflow".into());
        ui.card_standalone.set(true);
        ui.page.set("card".into());
    })?;
    for req in s.requests() {
        let reply = match req.method {
            "card.timeline" => json!({ "events": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }
    let standalone_archive_card = restored_receipt.clone();
    s.act(move |ui| {
        card_actions::apply(ui, standalone_archive_card, card_actions::Action::Archive);
    })?;
    let mut standalone_archived_receipt = restored_receipt;
    standalone_archived_receipt.archived_at = Some(now_ms + 100);
    standalone_archived_receipt.revision += 1;
    for req in s.requests() {
        let reply = if req.method == "card.archive" {
            json!(standalone_archived_receipt)
        } else {
            json!({ "ok": true })
        };
        s.respond(req, Ok(reply))?;
    }
    let (standalone_page_after, standalone_card_after) =
        s.read(|ui| (ui.page.get_untracked(), ui.card.get_untracked()))?;
    ensure!(
        standalone_page_after == "card" && standalone_card_after == "card-workbench-overflow",
        "archiving a standalone Card must stay on the current Card page: page={standalone_page_after:?} card={standalone_card_after:?}"
    );

    world.hit("desktop_ui.card_archive_stays_on_current_page");
    Ok(())
}

pub(super) fn conversation_create_multihost_feedback_and_concurrency(
    world: &mut SimWorld,
    now_ms: u64,
    seed: u64,
) -> Result<()> {
    let mut snap = build_fixture(1, now_ms);
    let local_proj = snap
        .projects
        .first()
        .context("fixture missing local project")?
        .clone();
    let local_proj_id = local_proj.id.clone();
    let local_proj_name = local_proj.name.clone();
    let remote_proj_id = "proj-remote-devpc".to_owned();
    let mut remote_proj = local_proj;
    remote_proj.id = remote_proj_id.clone();
    remote_proj.name = "RemoteApp".into();
    snap.projects.push(remote_proj);
    snap.client
        .entity_hosts
        .insert(local_proj_id.clone(), "local".into());
    snap.client
        .entity_hosts
        .insert(remote_proj_id.clone(), "devpc".into());

    let local_host = snap
        .client
        .host_summaries
        .get("local")
        .cloned()
        .context("fixture missing local host")?;
    let devpc_host_online = HostSummary {
        id: "devpc".into(),
        name: "devpc".into(),
        is_local: false,
        transport_label: "tailscale".into(),
        endpoint_label: "devpc.ts.net:9443".into(),
        ssh_target: None,
        server_id: Some("srv-devpc".into()),
        server_pubkey_fingerprint: Some("fp-devpc".into()),
        connection: HostConnectionState::Connected {
            rtt_ms: 850,
            api_version: 1,
            version: "0.1.0".into(),
            platform: "linux".into(),
        },
        active_agents: 0,
        max_agents: 4,
        project_count: 1,
        reconnect_count: 0,
        last_synced_at: Some(now_ms),
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    };
    snap.client
        .host_summaries
        .insert("devpc".into(), devpc_host_online.clone());

    let make_thread = |thread_id: &str, conv_id: &str, project_id: &str, title: &str| ChatThread {
        id: thread_id.to_owned(),
        owner: ThreadOwner::conversation(conv_id.to_owned(), project_id.to_owned()),
        scope_id: Some(project_id.to_owned()),
        bot_id: Some("main".to_owned()),
        title: title.to_owned(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms,
        last_sequence: 0,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms,
    };

    let stale_snap = snap.clone();
    let mut s = PerfSession::new(now_ms, seed ^ 0xC047_C4E8, snap, "chats", true)?;
    {
        let hosts = vec![local_host.clone(), devpc_host_online.clone()];
        s.act(move |ui| {
            ui.hosts.set(hosts);
            ui.chats.sidebar_collapsed.set(false);
        })?;
    }
    let _ = s.requests();

    // -------------------------------------------------------------------------
    // 1. Immediate creating state + silent duplicate no-op on slow remote host
    //    Triggered via real mounted sidebar button press (`rail.rs` wiring).
    // -------------------------------------------------------------------------
    s.press("New RemoteApp conversation")?;
    let (creating_remote, pending_after_first, op_err_first) = {
        let pid = remote_proj_id.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(&pid),
                ui.pending.get_untracked(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        creating_remote,
        "remote project must enter creating state immediately before RPC resolves"
    );
    ensure!(
        pending_after_first,
        "ui.pending must be true while remote chat.thread.create is in flight"
    );
    ensure!(
        op_err_first.is_empty(),
        "operation_error must stay empty on initial create_conversation, got {op_err_first:?}"
    );
    ensure!(
        s.mounted.text("Creating…"),
        "sidebar rail must immediately render 'Creating…' placeholder while in flight"
    );
    let creating_btn = s
        .mounted
        .node("Creating RemoteApp conversation…")
        .context("sidebar must mount 'Creating RemoteApp conversation…' button while in flight")?;
    ensure!(
        s.mounted.is_disabled(creating_btn),
        "sidebar create button for RemoteApp must be disabled while creating"
    );
    let local_btn_label = format!("New {local_proj_name} conversation");
    let local_btn = s
        .mounted
        .node(&local_btn_label)
        .with_context(|| format!("sibling local button {local_btn_label:?} must stay mounted"))?;
    ensure!(
        !s.mounted.is_disabled(local_btn),
        "sibling local button {local_btn_label:?} must remain enabled while devpc is creating"
    );

    let mut devpc_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        devpc_reqs.len() == 1,
        "expected exactly 1 chat.thread.create RPC for devpc, got {}",
        devpc_reqs.len()
    );
    let devpc_req = devpc_reqs.remove(0);
    ensure!(
        devpc_req.params["project_id"].as_str() == Some(remote_proj_id.as_str()),
        "devpc RPC project_id mismatch: {:?}",
        devpc_req.params
    );
    ensure!(
        devpc_req.params["host_id"].as_str() == Some("devpc"),
        "devpc RPC must route to host_id='devpc': {:?}",
        devpc_req.params
    );

    // Duplicate click on the SAME scope while still in flight must be a silent no-op.
    {
        let pid = remote_proj_id.clone();
        s.act(move |ui| {
            chats_state::create_conversation(ui, pid);
        })?;
    }
    let (creating_after_dup, op_err_dup) = {
        let pid = remote_proj_id.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(&pid),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        creating_after_dup,
        "duplicate click must keep creating state active for {remote_proj_id}"
    );
    ensure!(
        op_err_dup.is_empty(),
        "duplicate click must be a silent no-op without operation_error, got {op_err_dup:?}"
    );
    let dup_rpcs: Vec<_> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        dup_rpcs.is_empty(),
        "duplicate click while in flight must NOT dispatch a second chat.thread.create RPC (got {})",
        dup_rpcs.len()
    );
    world.hit("ui_perf_async.conv_create_immediate_feedback_and_dedup");

    // -------------------------------------------------------------------------
    // 2. Cross-host / cross-scope non-blocking concurrency (via real sibling press)
    // -------------------------------------------------------------------------
    s.press(&local_btn_label)?;
    let (creating_remote_both, creating_local_both, pending_both, op_err_both) = {
        let rpid = remote_proj_id.clone();
        let lpid = local_proj_id.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(&rpid),
                ui.is_creating_conversation(&lpid),
                ui.pending.get_untracked(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        creating_remote_both && creating_local_both,
        "both remote and local scopes must concurrently report creating=true"
    );
    ensure!(
        pending_both,
        "ui.pending must be true with 2 in-flight creates"
    );
    ensure!(
        op_err_both.is_empty(),
        "concurrent cross-host create must not produce operation_error, got {op_err_both:?}"
    );

    let mut local_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        local_reqs.len() == 1,
        "expected exactly 1 concurrent chat.thread.create RPC for local project, got {}",
        local_reqs.len()
    );
    let local_req = local_reqs.remove(0);
    ensure!(
        local_req.params["project_id"].as_str() == Some(local_proj_id.as_str()),
        "local RPC project_id mismatch: {:?}",
        local_req.params
    );
    ensure!(
        local_req.params.get("host_id").and_then(Value::as_str) == Some("local"),
        "local RPC must explicitly target host_id='local': {:?}",
        local_req.params
    );

    // Resolve local RPC while devpc RPC is STILL held in flight.
    let local_thread = make_thread(
        "thread-local-concurrent",
        "conv-local-concurrent",
        &local_proj_id,
        "Local Concurrent Chat",
    );
    let _ = local_req
        .response
        .send(Ok(json!({ "thread": local_thread })));
    s.pump()?;

    let (
        creating_local_done,
        creating_remote_still,
        pending_still,
        selected_after_local,
        has_local_thread,
        op_err_after_local,
    ) = {
        let rpid = remote_proj_id.clone();
        let lpid = local_proj_id.clone();
        s.read(move |ui| {
            let snap = ui.snapshot.get_untracked();
            (
                ui.is_creating_conversation(&lpid),
                ui.is_creating_conversation(&rpid),
                ui.pending.get_untracked(),
                ui.chats.selected_thread.get_untracked(),
                snap.chat_threads
                    .iter()
                    .any(|t| t.id == "thread-local-concurrent"),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_local_done,
        "local scope creating state must clear once local RPC finishes"
    );
    ensure!(
        creating_remote_still,
        "local create finishing must NOT clear devpc's in-flight creating state"
    );
    ensure!(
        pending_still,
        "ui.pending must stay true while devpc's create is still in flight"
    );
    ensure!(
        has_local_thread && selected_after_local == "thread-local-concurrent",
        "local create must succeed and open without waiting for devpc (has={has_local_thread}, selected={selected_after_local:?})"
    );
    ensure!(
        op_err_after_local.is_empty(),
        "unexpected operation_error after local create: {op_err_after_local:?}"
    );
    world.hit("ui_perf_async.conv_create_cross_host_concurrency");

    // -------------------------------------------------------------------------
    // 3. Completion & cleanup of delayed devpc RPC
    // -------------------------------------------------------------------------
    let devpc_thread = make_thread(
        "thread-devpc-1",
        "conv-devpc-1",
        &remote_proj_id,
        "Devpc Remote Chat",
    );
    let _ = devpc_req
        .response
        .send(Ok(json!({ "thread": devpc_thread })));
    s.pump()?;

    let (
        creating_remote_done,
        creating_scopes_empty,
        pending_all_done,
        selected_after_devpc,
        has_devpc_thread,
        devpc_entity_host,
        op_err_after_devpc,
    ) = {
        let rpid = remote_proj_id.clone();
        s.read(move |ui| {
            let snap = ui.snapshot.get_untracked();
            (
                ui.is_creating_conversation(&rpid),
                ui.creating_conversation_scopes().is_empty(),
                ui.pending.get_untracked(),
                ui.chats.selected_thread.get_untracked(),
                snap.chat_threads.iter().any(|t| t.id == "thread-devpc-1"),
                snap.client.entity_hosts.get("thread-devpc-1").cloned(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_remote_done && creating_scopes_empty,
        "devpc creating state must clear once RPC resolves"
    );
    ensure!(
        !pending_all_done,
        "ui.pending must return to false once all concurrent creates finish"
    );
    ensure!(
        has_devpc_thread && selected_after_devpc == "thread-devpc-1",
        "devpc thread must be inserted into snapshot and opened (has={has_devpc_thread}, selected={selected_after_devpc:?})"
    );
    ensure!(
        devpc_entity_host.as_deref() == Some("devpc"),
        "devpc thread must be mapped to entity_hosts['thread-devpc-1'] = 'devpc', got {devpc_entity_host:?}"
    );
    ensure!(
        op_err_after_devpc.is_empty(),
        "operation_error must stay empty after successful devpc create, got {op_err_after_devpc:?}"
    );
    ensure!(
        !s.mounted.text("Creating…"),
        "'Creating…' placeholder must be removed after all creates finish"
    );

    // Apply a stale snapshot (omitting thread-devpc-1) to verify committed_writes
    // overlay retains BOTH the thread AND its 'devpc' host attribution (catches
    // resolve_target_host falling back to 'local').
    s.apply_snapshot(stale_snap)?;
    let (survived_stale, stale_entity_host) = s.read(|ui| {
        let snap = ui.snapshot.get_untracked();
        (
            snap.chat_threads.iter().any(|t| t.id == "thread-devpc-1"),
            snap.client.entity_hosts.get("thread-devpc-1").cloned(),
        )
    })?;
    ensure!(
        survived_stale,
        "thread-devpc-1 must survive stale snapshot via committed_writes overlay"
    );
    ensure!(
        stale_entity_host.as_deref() == Some("devpc"),
        "committed_writes stale-snapshot overlay must preserve entity_hosts['thread-devpc-1'] = 'devpc', got {stale_entity_host:?}"
    );
    world.hit("ui_perf_async.conv_create_completion_and_cleanup");

    // -------------------------------------------------------------------------
    // 3b. Per-machine Local General (GLOBAL_PROJECT_ID / "") scope normalization & dedup
    // -------------------------------------------------------------------------
    ensure!(
        chats_state::general_scope_for_host("") == GLOBAL_PROJECT_ID
            && chats_state::general_scope_for_host("local") == GLOBAL_PROJECT_ID
            && chats_state::general_scope_for_host("devpc")
                == qualify_host_id("devpc", GLOBAL_PROJECT_ID)
            && chats_state::normalize_conversation_scope("") == GLOBAL_PROJECT_ID
            && chats_state::normalize_conversation_scope("__global__") == GLOBAL_PROJECT_ID
            && chats_state::normalize_conversation_scope("local::__global") == GLOBAL_PROJECT_ID
            && chats_state::normalize_conversation_scope(&qualify_host_id("local", "__global__"))
                == GLOBAL_PROJECT_ID
            && chats_state::normalize_conversation_scope(&qualify_host_id("devpc", "__global__"))
                == qualify_host_id("devpc", GLOBAL_PROJECT_ID),
        "per-host General scope normalization invariants failed"
    );

    // No legacy top-level GENERAL section or Open All-Projects Board button in Desktop sidebar.
    ensure!(
        s.mounted.node("Open All-Projects Board").is_none(),
        "Desktop sidebar must not mount removed 'Open All-Projects Board' button"
    );
    ensure!(
        !s.mounted
            .order
            .iter()
            .any(|id| s.mounted.visible(*id) && s.mounted.text_of(*id) == Some("GENERAL")),
        "Desktop sidebar must not render legacy top-level 'GENERAL' heading"
    );

    let local_gen_btn = chats_state::general_create_button_label(&local_host.name);
    let local_gen_creating_btn = chats_state::general_creating_button_label(&local_host.name, true);
    let devpc_gen_btn = chats_state::general_create_button_label(&devpc_host_online.name);
    let devpc_gen_scope = chats_state::general_scope_for_host("devpc");

    // Even when the active project belongs to remote `devpc`, pressing Local General `[+]`
    // must explicitly target `host_id: "local"` with `project_id: "__global"`.
    {
        let rpid = remote_proj_id.clone();
        s.act(move |ui| {
            ui.project.set(rpid);
        })?;
    }
    let _ = s.requests();
    s.press(&local_gen_btn)?;
    let (creating_global, creating_empty, creating_devpc_gen, op_err_general) = {
        let dgs = devpc_gen_scope.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(GLOBAL_PROJECT_ID),
                ui.is_creating_conversation(""),
                ui.is_creating_conversation(&dgs),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        creating_global && creating_empty && !creating_devpc_gen,
        "Local General create must mark GLOBAL_PROJECT_ID and '' as creating without affecting devpc General"
    );
    ensure!(
        op_err_general.is_empty(),
        "General create must not set operation_error, got {op_err_general:?}"
    );
    let general_creating_btn = s.mounted.node(&local_gen_creating_btn).with_context(|| {
        format!("sidebar must mount '{local_gen_creating_btn}' button while in flight")
    })?;
    ensure!(
        s.mounted.is_disabled(general_creating_btn),
        "General create button must be disabled while creating"
    );
    ensure!(
        s.mounted.text("Creating…"),
        "General section must render 'Creating…' placeholder while in flight"
    );
    let mut general_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        general_reqs.len() == 1,
        "expected 1 chat.thread.create RPC for General, got {}",
        general_reqs.len()
    );
    let general_req = general_reqs.remove(0);
    ensure!(
        general_req.params["project_id"] == json!(GLOBAL_PROJECT_ID)
            && general_req.params["host_id"] == json!("local"),
        "Local General create must send project_id={GLOBAL_PROJECT_ID} + host_id='local', got {}",
        general_req.params
    );

    // Calling create_conversation with "" while GLOBAL_PROJECT_ID is in flight must dedup silently.
    s.act(|ui| {
        chats_state::create_conversation(ui, String::new());
    })?;
    let dup_general_rpcs: Vec<_> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        dup_general_rpcs.is_empty(),
        "empty-string scope must dedup against in-flight GLOBAL_PROJECT_ID (got {} extra RPCs)",
        dup_general_rpcs.len()
    );
    let general_thread = make_thread(
        "thread-general-1",
        "conv-general-1",
        GLOBAL_PROJECT_ID,
        "General Chat",
    );
    let _ = general_req
        .response
        .send(Ok(json!({ "thread": general_thread })));
    s.pump()?;
    let (creating_global_done, selected_general) = s.read(|ui| {
        (
            ui.is_creating_conversation(GLOBAL_PROJECT_ID),
            ui.chats.selected_thread.get_untracked(),
        )
    })?;
    ensure!(
        !creating_global_done && selected_general == "thread-general-1",
        "General create must clear creating state and open thread-general-1 (creating={creating_global_done}, selected={selected_general:?})"
    );
    ensure!(
        s.mounted.text("General / General Chat"),
        "Local General thread header must display 'General / General Chat'"
    );
    world.hit("ui_perf_async.conv_create_general_scope_and_dedup");

    // -------------------------------------------------------------------------
    // 3c. Multi-host per-machine General isolation, empty remote machine, independent spinners,
    //     and remote General thread header attribution
    // -------------------------------------------------------------------------
    let empty_box_host = HostSummary {
        id: "empty-box".into(),
        name: "Empty Box".into(),
        is_local: false,
        transport_label: "tailscale".into(),
        endpoint_label: "empty.ts.net:9443".into(),
        ssh_target: None,
        server_id: Some("srv-empty-box".into()),
        server_pubkey_fingerprint: Some("fp-empty-box".into()),
        connection: HostConnectionState::Connected {
            rtt_ms: 420,
            api_version: 1,
            version: "0.1.0".into(),
            platform: "linux".into(),
        },
        active_agents: 0,
        max_agents: 2,
        project_count: 0,
        reconnect_count: 0,
        last_synced_at: Some(now_ms),
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    };
    // Use an UNQUALIFIED remote General thread ID so sidebar placement relies strictly on `entity_hosts`.
    let devpc_general_tid = "thread-devpc-general-seed".to_owned();
    let devpc_general_summary = ChatThreadSummary {
        id: devpc_general_tid.clone(),
        owner: ThreadOwner::conversation("conv-devpc-general-seed", GLOBAL_PROJECT_ID),
        scope_id: Some(GLOBAL_PROJECT_ID.to_owned()),
        bot_id: Some("main".to_owned()),
        title: "Devpc General Seed".to_owned(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms,
        last_sequence: 1,
        last_read_sequence: 1,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        active_acp_state: None,
        active_orchestration: None,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms,
    };
    // Seed an UNQUALIFIED remote General card thread (host attribution on card.id only -> tests card_host fallback)
    // and an UNQUALIFIED remote General merge-batch thread (host attribution on batch.id only -> tests batch fallback).
    let devpc_gen_card_id = "card-devpc-general-1".to_owned();
    let devpc_gen_card_tid = format!("thread:card:{devpc_gen_card_id}");
    let mut devpc_gen_card = s
        .read(|ui| {
            ui.snapshot
                .with_untracked(|snap| snap.cards.first().cloned())
        })?
        .context("fixture missing template card")?;
    devpc_gen_card.id = devpc_gen_card_id.clone();
    devpc_gen_card.project_id = GLOBAL_PROJECT_ID.to_owned();
    devpc_gen_card.number = 901;
    devpc_gen_card.title = "Devpc General Card Task".to_owned();
    devpc_gen_card.stage = "develop".to_owned();
    devpc_gen_card.archived_at = None;
    devpc_gen_card.removed_at = None;
    devpc_gen_card.resolution = None;
    devpc_gen_card.created_at = now_ms;
    let devpc_gen_card_thread = ChatThreadSummary {
        id: devpc_gen_card_tid,
        owner: ThreadOwner::Resource(ResourceRef::new(
            "card",
            devpc_gen_card_id.clone(),
            Some(GLOBAL_PROJECT_ID.to_owned()),
        )),
        scope_id: Some(GLOBAL_PROJECT_ID.to_owned()),
        bot_id: None,
        title: "Devpc General Card Task".to_owned(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms.saturating_sub(5_000),
        last_sequence: 1,
        last_read_sequence: 0,
        unread_count: 1,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        active_acp_state: None,
        active_orchestration: None,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms.saturating_sub(5_000),
    };
    let devpc_gen_batch_id = "batch-devpc-general-1".to_owned();
    let devpc_gen_batch_tid = format!("thread:merge_batch:{devpc_gen_batch_id}");
    let devpc_gen_batch = MergeBatch {
        id: devpc_gen_batch_id.clone(),
        project_id: GLOBAL_PROJECT_ID.to_owned(),
        profile_id: "default".to_owned(),
        provider_session_id: None,
        thread_id: Some(devpc_gen_batch_tid.clone()),
        target_branch: "main".to_owned(),
        target_head: "deadbeef".to_owned(),
        strategy: MergeStrategy::default(),
        sync_upstream: false,
        test_command: None,
        worktree: "/tmp/batch".to_owned(),
        state: "running".to_owned(),
        failure_kind: None,
        conflict_card_number: None,
        conflict_files: Vec::new(),
        test_output: None,
        items: Vec::new(),
        prompt: String::new(),
        error: None,
        queued_at: Some(now_ms),
        started_at: Some(now_ms),
        crash_retry_count: 0,
        created_at: now_ms.saturating_sub(10_000),
        updated_at: now_ms,
    };
    let devpc_gen_batch_thread = ChatThreadSummary {
        id: devpc_gen_batch_tid,
        owner: ThreadOwner::Resource(ResourceRef::new(
            "merge_batch",
            devpc_gen_batch_id.clone(),
            Some(GLOBAL_PROJECT_ID.to_owned()),
        )),
        scope_id: Some(GLOBAL_PROJECT_ID.to_owned()),
        bot_id: None,
        title: "Devpc General Merge Batch".to_owned(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms.saturating_sub(10_000),
        last_sequence: 1,
        last_read_sequence: 1,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        active_acp_state: None,
        active_orchestration: None,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms.saturating_sub(10_000),
    };
    // Include a disabled remote host in `ui.hosts` (absent from `snap.client.host_summaries`) to prove
    // Desktop sidebar omits disabled hosts instead of leaking a dead machine / Retry / General row.
    let disabled_box_host = HostSummary {
        id: "disabled-box".into(),
        name: "Disabled Box".into(),
        is_local: false,
        transport_label: "tailscale".into(),
        endpoint_label: "disabled.ts.net:9443".into(),
        ssh_target: None,
        server_id: None,
        server_pubkey_fingerprint: None,
        connection: HostConnectionState::Offline {
            error: "Disabled".into(),
            cached_at: None,
        },
        active_agents: 0,
        max_agents: 2,
        project_count: 0,
        reconnect_count: 0,
        last_synced_at: None,
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    };
    {
        let hosts = vec![
            local_host.clone(),
            devpc_host_online.clone(),
            empty_box_host.clone(),
            disabled_box_host,
        ];
        let eb_summary = empty_box_host.clone();
        let dgs_tid = devpc_general_tid.clone();
        let dgs_row = devpc_general_summary;
        let card_id = devpc_gen_card_id.clone();
        let batch_id = devpc_gen_batch_id.clone();
        s.act(move |ui| {
            ui.hosts.set(hosts);
            ui.snapshot.update(|snap| {
                snap.client
                    .host_summaries
                    .insert("empty-box".into(), eb_summary);
                snap.client.entity_hosts.insert(dgs_tid, "devpc".into());
                snap.client.entity_hosts.insert(card_id, "devpc".into());
                snap.client.entity_hosts.insert(batch_id, "devpc".into());
                snap.cards.push(devpc_gen_card);
                snap.merge_batches.push(devpc_gen_batch);
                snap.chat_threads.push(dgs_row);
                snap.chat_threads.push(devpc_gen_card_thread);
                snap.chat_threads.push(devpc_gen_batch_thread);
            });
        })?;
    }

    // Disabled remote host must NOT render a machine heading or General `[+]` button.
    ensure!(
        !s.mounted.text("DISABLED BOX")
            && s.mounted
                .node(&chats_state::general_create_button_label("Disabled Box"))
                .is_none(),
        "Desktop sidebar must omit disabled remote hosts"
    );

    // Verify strict sidebar ordering including per-machine "General" sub-headings,
    // remote General card thread, and remote General merge-batch thread.
    let local_heading_upper = local_host.name.to_uppercase();
    let sidebar_y = |s: &PerfSession, needle: &str| -> Result<f32> {
        let rect = s
            .mounted
            .order
            .iter()
            .copied()
            .filter(|id| s.mounted.visible(*id) && s.mounted.text_of(*id) == Some(needle))
            .filter_map(|id| s.mounted.abs_rect(id))
            .find(|rect| rect.0 < canban_ui::rail::WORKSPACE_SIDEBAR_WIDTH)
            .with_context(|| format!("missing Desktop sidebar text {needle:?}"))?;
        Ok(rect.1)
    };
    let mut sidebar_general_hdr_ys: Vec<f32> = s
        .mounted
        .order
        .iter()
        .copied()
        .filter(|id| s.mounted.visible(*id) && s.mounted.text_of(*id) == Some("General"))
        .filter_map(|id| s.mounted.abs_rect(id))
        .filter(|rect| rect.0 < canban_ui::rail::WORKSPACE_SIDEBAR_WIDTH)
        .map(|rect| rect.1)
        .collect();
    sidebar_general_hdr_ys.sort_by(f32::total_cmp);
    ensure!(
        sidebar_general_hdr_ys.len() == 3,
        "Desktop sidebar must render exactly 3 'General' sub-headings (Local, DEVPC, EMPTY BOX), got {sidebar_general_hdr_ys:?}"
    );
    let y_local_hdr = sidebar_y(&s, &local_heading_upper)?;
    let y_local_gen = sidebar_y(&s, "General Chat")?;
    let y_devpc_hdr = sidebar_y(&s, "DEVPC")?;
    let y_devpc_gen = sidebar_y(&s, "Devpc General Seed")?;
    let y_devpc_card = sidebar_y(&s, "Devpc General Card Task")?;
    let y_devpc_batch = sidebar_y(&s, "Devpc General Merge Batch")?;
    let y_empty_hdr = sidebar_y(&s, "EMPTY BOX")?;
    ensure!(
        sidebar_general_hdr_ys.iter().all(|&y| y > y_local_hdr)
            && y_local_hdr < sidebar_general_hdr_ys[0]
            && sidebar_general_hdr_ys[0] < y_local_gen
            && y_local_gen < y_devpc_hdr
            && y_devpc_hdr < sidebar_general_hdr_ys[1]
            && sidebar_general_hdr_ys[1] < y_devpc_gen
            && y_devpc_gen < y_devpc_card
            && y_devpc_card < y_devpc_batch
            && y_devpc_batch < y_empty_hdr
            && y_empty_hdr < sidebar_general_hdr_ys[2],
        "Desktop sidebar must isolate General convs/cards/merge-batches strictly under their owning machine's General heading: hdrs={sidebar_general_hdr_ys:?}, local_hdr={y_local_hdr}, local_gen={y_local_gen}, devpc_hdr={y_devpc_hdr}, devpc_gen={y_devpc_gen}, devpc_card={y_devpc_card}, devpc_batch={y_devpc_batch}, empty_hdr={y_empty_hdr}"
    );

    // Archive model + blank-name host fallback check for remote General threads.
    {
        let mut archive_snap = s.read(|ui| ui.snapshot.get_untracked())?;
        archive_snap.client.host_summaries.insert(
            "blank-host".into(),
            HostSummary {
                id: "blank-host".into(),
                name: "   ".into(),
                is_local: false,
                transport_label: "tailscale".into(),
                endpoint_label: String::new(),
                ssh_target: None,
                server_id: None,
                server_pubkey_fingerprint: None,
                connection: devpc_host_online.connection.clone(),
                active_agents: 0,
                max_agents: 2,
                project_count: 0,
                reconnect_count: 0,
                last_synced_at: Some(now_ms),
                pending_mutations: 0,
                sync_conflicts: 0,
                next_retry_at: None,
            },
        );
        archive_snap
            .client
            .entity_hosts
            .insert("thread-arch-local".into(), "local".into());
        archive_snap
            .client
            .entity_hosts
            .insert("thread-arch-devpc".into(), "devpc".into());
        archive_snap
            .client
            .entity_hosts
            .insert("thread-arch-blank".into(), "blank-host".into());
        let mk_arch = |tid: &str, cid: &str, title: &str| ChatThreadSummary {
            id: tid.to_owned(),
            owner: ThreadOwner::conversation(cid, GLOBAL_PROJECT_ID),
            scope_id: Some(GLOBAL_PROJECT_ID.to_owned()),
            bot_id: Some("main".to_owned()),
            title: title.to_owned(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms,
            last_sequence: 1,
            last_read_sequence: 1,
            unread_count: 0,
            has_unread_error: false,
            last_error: None,
            last_preview: None,
            active_acp_state: None,
            active_orchestration: None,
            archived: true,
            external_channel: None,
            selected_worktree_path: None,
            created_at: now_ms,
        };
        archive_snap.chat_threads.extend([
            mk_arch("thread-arch-local", "c-arch-local", "Archived Local Gen"),
            mk_arch("thread-arch-devpc", "c-arch-devpc", "Archived Devpc Gen"),
            mk_arch("thread-arch-blank", "c-arch-blank", "Archived Blank Gen"),
        ]);
        let entries = canban_ui::archive::model::conversation_entries(&archive_snap, "");
        let label_of = |tid: &str| {
            entries
                .iter()
                .find(|e| e.thread_id == tid)
                .map(|e| e.scope_label.as_str())
        };
        ensure!(
            label_of("thread-arch-local") == Some("General")
                && label_of("thread-arch-devpc") == Some("General · devpc")
                && label_of("thread-arch-blank") == Some("General · blank-host"),
            "archive conversation_entries must format local/remote/blank-name General scope_label cleanly: local={:?} devpc={:?} blank={:?}",
            label_of("thread-arch-local"),
            label_of("thread-arch-devpc"),
            label_of("thread-arch-blank"),
        );
    }

    // Empty remote machine (`empty-box`, 0 projects) renders its General `[+]` button and
    // tracks in-flight creation independently from Local General and devpc General.
    let empty_gen_btn = chats_state::general_create_button_label(&empty_box_host.name);
    let empty_gen_creating_btn =
        chats_state::general_creating_button_label(&empty_box_host.name, true);
    let empty_gen_scope = chats_state::general_scope_for_host("empty-box");
    let _ = s.requests();
    s.press(&empty_gen_btn)?;
    let (creating_empty_box, creating_local_still_false, creating_devpc_still_false) = {
        let egs = empty_gen_scope.clone();
        let dgs = devpc_gen_scope.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(&egs),
                ui.is_creating_conversation(GLOBAL_PROJECT_ID),
                ui.is_creating_conversation(&dgs),
            )
        })?
    };
    ensure!(
        creating_empty_box && !creating_local_still_false && !creating_devpc_still_false,
        "starting General create on empty-box must NOT spin Local or devpc General"
    );
    ensure!(
        s.mounted.node(&empty_gen_creating_btn).is_some()
            && s.mounted.node(&local_gen_btn).is_some()
            && s.mounted.node(&devpc_gen_btn).is_some(),
        "empty-box General button must show creating state while Local and devpc General buttons stay idle"
    );
    let mut empty_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        empty_reqs.len() == 1,
        "expected 1 chat.thread.create RPC for empty-box General, got {}",
        empty_reqs.len()
    );
    let empty_req = empty_reqs.remove(0);
    ensure!(
        empty_req.params["project_id"] == json!(GLOBAL_PROJECT_ID)
            && empty_req.params["host_id"] == json!("empty-box"),
        "empty-box General create must send project_id={GLOBAL_PROJECT_ID} + host_id='empty-box', got {}",
        empty_req.params
    );

    // Concurrently start Local General while empty-box General is still in flight.
    s.press(&local_gen_btn)?;
    let mut conc_local_gen_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        conc_local_gen_reqs.len() == 1,
        "expected concurrent Local General create while empty-box General is in flight, got {}",
        conc_local_gen_reqs.len()
    );
    let conc_local_gen_req = conc_local_gen_reqs.remove(0);
    let conc_local_thread = make_thread(
        "thread-general-local-2",
        "conv-general-local-2",
        GLOBAL_PROJECT_ID,
        "Local Concurrent General",
    );
    let _ = conc_local_gen_req
        .response
        .send(Ok(json!({ "thread": conc_local_thread })));
    s.pump()?;
    let (local_gen_cleared, empty_box_still_creating) = {
        let egs = empty_gen_scope.clone();
        s.read(move |ui| {
            (
                !ui.is_creating_conversation(GLOBAL_PROJECT_ID),
                ui.is_creating_conversation(&egs),
            )
        })?
    };
    ensure!(
        local_gen_cleared && empty_box_still_creating,
        "completing Local General must NOT clear in-flight empty-box General spinner"
    );

    // Capture a stale snapshot (omitting the upcoming remote General thread) to verify
    // `CommittedWrites` overlay preserves BOTH the unqualified thread and `entity_hosts["..."] = "empty-box"`.
    let stale_empty_snap = s.read(|ui| ui.snapshot.get_untracked())?;

    // Now resolve empty-box General create with an UNQUALIFIED thread ID and verify host attribution.
    let empty_box_tid = "thread-empty-box-general-1".to_owned();
    let empty_box_thread = make_thread(
        &empty_box_tid,
        "conv-empty-box-general-1",
        GLOBAL_PROJECT_ID,
        "Empty Box General Chat",
    );
    let _ = empty_req
        .response
        .send(Ok(json!({ "thread": empty_box_thread })));
    s.pump()?;
    let (empty_box_done, selected_empty_box, empty_box_entity_host) = {
        let egs = empty_gen_scope.clone();
        let tid = empty_box_tid.clone();
        s.read(move |ui| {
            let snap = ui.snapshot.get_untracked();
            (
                !ui.is_creating_conversation(&egs),
                ui.chats.selected_thread.get_untracked(),
                snap.client.entity_hosts.get(&tid).cloned(),
            )
        })?
    };
    ensure!(
        empty_box_done
            && selected_empty_box == empty_box_tid
            && empty_box_entity_host.as_deref() == Some("empty-box"),
        "empty-box General completion must clear spinner, select thread, and stamp entity_hosts='empty-box' (done={empty_box_done}, selected={selected_empty_box:?}, host={empty_box_entity_host:?})"
    );
    ensure!(
        s.mounted
            .text("General · Empty Box / Empty Box General Chat"),
        "Remote General thread header must display 'General · Empty Box / Empty Box General Chat'"
    );

    // Apply stale snapshot omitting `empty_box_tid` and prove `CommittedWrites` retains both
    // the unqualified thread and its `empty-box` host affinity under `EMPTY BOX`.
    s.apply_snapshot(stale_empty_snap)?;
    let (empty_survived_stale, empty_stale_host) = {
        let tid = empty_box_tid.clone();
        s.read(move |ui| {
            let snap = ui.snapshot.get_untracked();
            (
                snap.chat_threads.iter().any(|t| t.id == tid),
                snap.client.entity_hosts.get(&tid).cloned(),
            )
        })?
    };
    ensure!(
        empty_survived_stale && empty_stale_host.as_deref() == Some("empty-box"),
        "CommittedWrites must preserve unqualified remote General thread & entity_hosts='empty-box' across stale snapshot (survived={empty_survived_stale}, host={empty_stale_host:?})"
    );
    let y_empty_hdr_after_stale = sidebar_y(&s, "EMPTY BOX")?;
    let y_empty_gen_after_stale = sidebar_y(&s, "Empty Box General Chat")?;
    ensure!(
        y_empty_hdr_after_stale < y_empty_gen_after_stale,
        "Empty Box General thread must stay under EMPTY BOX after stale snapshot (hdr={y_empty_hdr_after_stale}, thread={y_empty_gen_after_stale})"
    );
    ensure!(
        s.mounted
            .text("General · Empty Box / Empty Box General Chat"),
        "Remote General thread header must still display 'General · Empty Box / Empty Box General Chat' after stale snapshot"
    );
    world.hit("ui_perf_async.per_machine_general_multihost");

    // -------------------------------------------------------------------------
    // 4. Mid-flight failure/disconnect rollback + subsequent retry recovery
    // -------------------------------------------------------------------------
    let _ = s.requests();
    {
        let pid = remote_proj_id.clone();
        s.act(move |ui| {
            chats_state::create_conversation(ui, pid);
        })?;
    }
    let mut fail_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        fail_reqs.len() == 1,
        "expected 1 chat.thread.create RPC before injecting failure, got {}",
        fail_reqs.len()
    );
    let fail_req = fail_reqs.remove(0);
    let _ = fail_req
        .response
        .send(Err(anyhow!("devpc disconnected mid-flight")));
    s.pump()?;

    let (creating_after_fail, pending_after_fail, op_err_after_fail) = {
        let rpid = remote_proj_id.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(&rpid),
                ui.pending.get_untracked(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_after_fail,
        "mid-flight RPC failure must immediately clear creating state (no stuck spinner)"
    );
    ensure!(
        !pending_after_fail,
        "ui.pending must return to false after mid-flight failure"
    );
    ensure!(
        op_err_after_fail.contains("devpc disconnected mid-flight"),
        "operation_error must report mid-flight failure, got {op_err_after_fail:?}"
    );
    ensure!(
        !s.mounted.text("Creating…"),
        "'Creating…' placeholder must clear after mid-flight failure"
    );

    // Retry after recovery must succeed cleanly.
    {
        let pid = remote_proj_id.clone();
        s.act(move |ui| {
            chats_state::create_conversation(ui, pid);
        })?;
    }
    let mut retry_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        retry_reqs.len() == 1,
        "expected 1 retry chat.thread.create RPC after failure rollback, got {}",
        retry_reqs.len()
    );
    let retry_req = retry_reqs.remove(0);
    let retry_thread = make_thread(
        "thread-devpc-retry",
        "conv-devpc-retry",
        &remote_proj_id,
        "Devpc Retry Chat",
    );
    let _ = retry_req
        .response
        .send(Ok(json!({ "thread": retry_thread })));
    s.pump()?;

    let (creating_after_retry, pending_after_retry, selected_after_retry, op_err_after_retry) = {
        let rpid = remote_proj_id.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(&rpid),
                ui.pending.get_untracked(),
                ui.chats.selected_thread.get_untracked(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_after_retry && !pending_after_retry,
        "retry completion must leave creating=false and pending=false"
    );
    ensure!(
        selected_after_retry == "thread-devpc-retry",
        "retry create must open 'thread-devpc-retry', got {selected_after_retry:?}"
    );
    ensure!(
        op_err_after_retry.is_empty(),
        "retry create must clear previous operation_error, got {op_err_after_retry:?}"
    );
    world.hit("ui_perf_async.conv_create_failure_rollback_and_retry");

    // -------------------------------------------------------------------------
    // 5. Offline local-intent queuing for `chat.thread.create` (no hard offline rejection)
    //    + clean rollback on backend AuthFailed error
    // -------------------------------------------------------------------------
    let mut devpc_host_offline = devpc_host_online.clone();
    devpc_host_offline.connection = HostConnectionState::Offline {
        error: "connection refused".into(),
        cached_at: Some(now_ms),
    };
    {
        let hosts = vec![local_host.clone(), devpc_host_offline.clone()];
        s.act(move |ui| {
            ui.hosts.set(hosts);
            ui.snapshot.update(|snap| {
                snap.client
                    .host_summaries
                    .insert("devpc".into(), devpc_host_offline);
            });
            ui.operation_error.set(String::new());
        })?;
    }
    let _ = s.requests();

    s.press("New RemoteApp conversation")?;
    let mut offline_rpcs: Vec<_> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        offline_rpcs.len() == 1,
        "offline local-intent queuing must dispatch 1 chat.thread.create RPC to MultiHostClient outbox (got {})",
        offline_rpcs.len()
    );
    let offline_req = offline_rpcs.remove(0);
    ensure!(
        offline_req.params["host_id"].as_str() == Some("devpc")
            && offline_req.params["project_id"].as_str() == Some(remote_proj_id.as_str()),
        "offline chat.thread.create params mismatch: {:?}",
        offline_req.params
    );
    let offline_thread = make_thread(
        "thread:conv-devpc-offline-1",
        "conv-devpc-offline-1",
        &remote_proj_id,
        "New conversation",
    );
    let _ = offline_req.response.send(Ok(json!({
        "offline_queued": true,
        "thread": offline_thread,
    })));
    s.pump()?;

    let (creating_offline, pending_offline, selected_offline, has_offline_thread, op_err_offline) = {
        let rpid = remote_proj_id.clone();
        s.read(move |ui| {
            let snap = ui.snapshot.get_untracked();
            (
                ui.is_creating_conversation(&rpid),
                ui.pending.get_untracked(),
                ui.chats.selected_thread.get_untracked(),
                snap.chat_threads
                    .iter()
                    .any(|t| t.id == "thread:conv-devpc-offline-1"),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_offline && !pending_offline,
        "offline-queued create must clear creating & pending once receipt returns"
    );
    ensure!(
        op_err_offline.is_empty(),
        "offline-queued create must NOT set operation_error, got {op_err_offline:?}"
    );
    ensure!(
        has_offline_thread && selected_offline == "thread:conv-devpc-offline-1",
        "offline-queued create must insert synthetic thread and open it immediately (has={has_offline_thread}, selected={selected_offline:?})"
    );
    ensure!(
        !s.mounted.text("Creating…"),
        "offline-queued create must clear 'Creating…' placeholder once receipt returns"
    );

    // Offline local-intent queuing on remote machine's General `[+]` dispatches
    // project_id=__global + host_id=devpc, opens the synthetic offline thread on devpc,
    // and leaves Local General `[+]` working cleanly while remote devpc is offline.
    s.act(|ui| {
        ui.operation_error.set(String::new());
    })?;
    let _ = s.requests();
    s.press(&devpc_gen_btn)?;
    let mut offline_gen_rpcs: Vec<_> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        offline_gen_rpcs.len() == 1
            && offline_gen_rpcs[0].params["host_id"].as_str() == Some("devpc")
            && offline_gen_rpcs[0].params["project_id"].as_str() == Some(GLOBAL_PROJECT_ID),
        "offline remote General (+) must dispatch 1 chat.thread.create with host_id=devpc + project_id=__global (got {:?})",
        offline_gen_rpcs
            .iter()
            .map(|r| &r.params)
            .collect::<Vec<_>>()
    );
    let offline_gen_thread = make_thread(
        "thread:conv-devpc-general-offline-1",
        "conv-devpc-general-offline-1",
        GLOBAL_PROJECT_ID,
        "New conversation",
    );
    let _ = offline_gen_rpcs.remove(0).response.send(Ok(json!({
        "offline_queued": true,
        "thread": offline_gen_thread,
    })));
    s.pump()?;
    let (
        creating_devpc_gen_offline,
        selected_devpc_gen_offline,
        host_devpc_gen_offline,
        op_err_devpc_gen_offline,
    ) = {
        let dgs = devpc_gen_scope.clone();
        s.read(move |ui| {
            let snap = ui.snapshot.get_untracked();
            (
                ui.is_creating_conversation(&dgs),
                ui.chats.selected_thread.get_untracked(),
                snap.client
                    .entity_hosts
                    .get("thread:conv-devpc-general-offline-1")
                    .cloned(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_devpc_gen_offline
            && selected_devpc_gen_offline == "thread:conv-devpc-general-offline-1"
            && host_devpc_gen_offline.as_deref() == Some("devpc")
            && op_err_devpc_gen_offline.is_empty(),
        "offline remote General (+) must open offline-queued thread on devpc without error (creating={creating_devpc_gen_offline}, selected={selected_devpc_gen_offline:?}, host={host_devpc_gen_offline:?}, err={op_err_devpc_gen_offline:?})"
    );
    // Local General `[+]` still works while remote devpc is offline.
    s.press(&local_gen_btn)?;
    let mut local_while_remote_offline_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        local_while_remote_offline_reqs.len() == 1,
        "Local General (+) must still dispatch while devpc is offline (got {})",
        local_while_remote_offline_reqs.len()
    );
    let local_offline_req = local_while_remote_offline_reqs.remove(0);
    let local_offline_thread = make_thread(
        "thread-general-local-while-offline",
        "conv-general-local-while-offline",
        GLOBAL_PROJECT_ID,
        "Local While Remote Offline",
    );
    let _ = local_offline_req
        .response
        .send(Ok(json!({ "thread": local_offline_thread })));
    s.pump()?;

    // Non-queueable backend error (e.g. AuthFailed) must roll back creating/pending and report error cleanly.
    let mut devpc_host_auth_failed = devpc_host_online;
    devpc_host_auth_failed.connection = HostConnectionState::AuthFailed {
        error: "token expired".into(),
    };
    {
        let hosts = vec![local_host, devpc_host_auth_failed.clone()];
        s.act(move |ui| {
            ui.hosts.set(hosts);
            ui.snapshot.update(|snap| {
                snap.client
                    .host_summaries
                    .insert("devpc".into(), devpc_host_auth_failed);
            });
            ui.operation_error.set(String::new());
        })?;
    }
    let _ = s.requests();
    s.press("New RemoteApp conversation")?;
    let mut auth_failed_rpcs: Vec<_> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        auth_failed_rpcs.len() == 1,
        "AuthFailed host must still delegate policy check to backend RPC (got {})",
        auth_failed_rpcs.len()
    );
    let _ = auth_failed_rpcs
        .remove(0)
        .response
        .send(Err(anyhow!("devpc authentication failed: token expired")));
    s.pump()?;
    let (creating_auth_failed, pending_auth_failed, op_err_auth_failed) = {
        let rpid = remote_proj_id.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(&rpid),
                ui.pending.get_untracked(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_auth_failed && !pending_auth_failed,
        "AuthFailed backend rejection must leave creating=false and pending=false"
    );
    ensure!(
        op_err_auth_failed.contains("authentication failed")
            && op_err_auth_failed.contains("devpc"),
        "AuthFailed backend rejection must populate operation_error for devpc, got {op_err_auth_failed:?}"
    );
    world.hit("ui_perf_async.conv_create_offline_local_intent_queue");

    Ok(())
}

pub(super) fn mobile_conversation_create_feedback_and_concurrency(
    world: &mut SimWorld,
    now_ms: u64,
    seed: u64,
) -> Result<()> {
    let mut snap = build_fixture(1, now_ms);
    let local_proj = snap
        .projects
        .first()
        .context("fixture missing local project")?
        .clone();
    let local_proj_id = local_proj.id.clone();
    let local_proj_name = local_proj.name.clone();
    let remote_proj_id = "proj-mobile-devpc".to_owned();
    let mut remote_proj = local_proj;
    remote_proj.id = remote_proj_id.clone();
    remote_proj.name = "MobileRemote".into();
    snap.projects.push(remote_proj);
    snap.client
        .entity_hosts
        .insert(local_proj_id.clone(), "local".into());
    snap.client
        .entity_hosts
        .insert(remote_proj_id.clone(), "devpc".into());

    let local_host = snap
        .client
        .host_summaries
        .get("local")
        .cloned()
        .context("fixture missing local host")?;
    let devpc_host_online = HostSummary {
        id: "devpc".into(),
        name: "devpc".into(),
        is_local: false,
        transport_label: "tailscale".into(),
        endpoint_label: "devpc.ts.net:9443".into(),
        ssh_target: None,
        server_id: Some("srv-devpc".into()),
        server_pubkey_fingerprint: Some("fp-devpc".into()),
        connection: HostConnectionState::Connected {
            rtt_ms: 900,
            api_version: 1,
            version: "0.1.0".into(),
            platform: "linux".into(),
        },
        active_agents: 0,
        max_agents: 4,
        project_count: 1,
        reconnect_count: 0,
        last_synced_at: Some(now_ms),
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    };
    snap.client
        .host_summaries
        .insert("devpc".into(), devpc_host_online.clone());

    let make_thread = |thread_id: &str, conv_id: &str, project_id: &str, title: &str| ChatThread {
        id: thread_id.to_owned(),
        owner: ThreadOwner::conversation(conv_id.to_owned(), project_id.to_owned()),
        scope_id: Some(project_id.to_owned()),
        bot_id: Some("main".to_owned()),
        title: title.to_owned(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms,
        last_sequence: 0,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms,
    };

    let mut ms = MobilePerfSession::new(now_ms, seed ^ 0xA0B1_1E01, snap)?;
    let _ = ms.requests();

    // 1. Mobile remote create via real mounted `+` button press -> instant t=0ms optimistic
    //    navigation into `MobileRoute::Chat { thread_id: "...thread:conv-..." }` with ZERO
    //    `"Creating…"` spinner lock, and `"thread_id"` param passed to `chat.thread.create`.
    ms.press("New MobileRemote conversation")?;
    let (creating_remote, op_err_remote, route_remote_t0, has_opt_remote, opt_remote_host) = {
        let rpid = remote_proj_id.clone();
        ms.read(move |ui, st| {
            let snap = ui.snapshot.get_untracked();
            let route = st.stack.get_untracked().last().cloned();
            let (has_opt, host) = match &route {
                Some(mobile::MobileRoute::Chat { thread_id }) => (
                    snap.chat_threads.iter().any(|t| t.id == *thread_id),
                    snap.client.entity_hosts.get(thread_id).cloned(),
                ),
                _ => (false, None),
            };
            (
                ui.is_creating_conversation(&rpid),
                ui.operation_error.get_untracked(),
                route,
                has_opt,
                host,
            )
        })?
    };
    let opt_remote_tid = match route_remote_t0 {
        Some(mobile::MobileRoute::Chat { thread_id })
            if canban_types::unqualified_entity_id(&thread_id).starts_with("thread:conv-") =>
        {
            thread_id
        }
        other => bail!(
            "mobile remote create must immediately navigate at t=0ms to MobileRoute::Chat {{ thread_id: '...thread:conv-...' }}, got {other:?}"
        ),
    };
    ensure!(
        !creating_remote
            && op_err_remote.is_empty()
            && has_opt_remote
            && opt_remote_host.as_deref() == Some("devpc"),
        "mobile remote optimistic create must not spinner-lock and must seed snapshot+devpc host (creating={creating_remote}, err={op_err_remote:?}, has={has_opt_remote}, host={opt_remote_host:?})"
    );
    ensure!(
        !ms.mounted.text("Creating…")
            && ms
                .mounted
                .node("Creating MobileRemote conversation")
                .is_none(),
        "mobile create must NOT render 'Creating…' spinner lock"
    );
    let mut mobile_devpc_reqs: Vec<RpcRequest> = ms
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        mobile_devpc_reqs.len() == 1,
        "expected 1 mobile chat.thread.create RPC for devpc, got {}",
        mobile_devpc_reqs.len()
    );
    let mobile_devpc_req = mobile_devpc_reqs.remove(0);
    let remote_bare_tid = mobile_devpc_req.params["thread_id"]
        .as_str()
        .context("mobile remote chat.thread.create must pass 'thread_id' param")?
        .to_owned();
    ensure!(
        remote_bare_tid.starts_with("thread:conv-")
            && mobile_devpc_req.params["project_id"] == json!(remote_proj_id)
            && mobile_devpc_req.params["host_id"] == json!("devpc")
            && canban_types::qualify_host_id("devpc", &remote_bare_tid) == opt_remote_tid,
        "mobile remote chat.thread.create params mismatch: params={} opt_tid={opt_remote_tid}",
        mobile_devpc_req.params
    );

    // 2. Concurrent local create on Mobile while devpc RPC is still in flight.
    ms.act(|_, st| {
        st.pop();
        st.select_tab(MobileTab::Chats);
    })?;
    let _ = ms.requests();
    let local_mobile_label = format!("New {local_proj_name} conversation");
    let local_mobile_btn = ms.mounted.node(&local_mobile_label).with_context(|| {
        format!("mobile sibling button {local_mobile_label:?} must stay mounted")
    })?;
    ensure!(
        !ms.mounted.is_disabled(local_mobile_btn),
        "mobile sibling local button must remain enabled while devpc is in flight"
    );
    ms.press(&local_mobile_label)?;
    let route_local_t0 = ms.read(|_, st| st.stack.get_untracked().last().cloned())?;
    let opt_local_tid = match route_local_t0 {
        Some(mobile::MobileRoute::Chat { thread_id }) if thread_id.starts_with("thread:conv-") => {
            thread_id
        }
        other => bail!(
            "mobile local create must immediately navigate at t=0ms to MobileRoute::Chat {{ thread_id: 'thread:conv-...' }}, got {other:?}"
        ),
    };
    let mut mobile_local_reqs: Vec<RpcRequest> = ms
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        mobile_local_reqs.len() == 1,
        "expected 1 concurrent mobile chat.thread.create RPC for local, got {}",
        mobile_local_reqs.len()
    );
    let mobile_local_req = mobile_local_reqs.remove(0);
    ensure!(
        mobile_local_req.params["thread_id"].as_str() == Some(opt_local_tid.as_str())
            && mobile_local_req.params["project_id"] == json!(local_proj_id)
            && mobile_local_req.params["host_id"] == json!("local"),
        "mobile local chat.thread.create must pass matching client thread_id={opt_local_tid}: {}",
        mobile_local_req.params
    );
    let local_conv_id = opt_local_tid
        .strip_prefix("thread:")
        .unwrap_or("conv-mobile-local");
    let local_thread = make_thread(
        &opt_local_tid,
        local_conv_id,
        &local_proj_id,
        "Mobile Local Chat",
    );
    let _ = mobile_local_req
        .response
        .send(Ok(json!({ "thread": local_thread })));
    ms.pump()?;
    let (local_committed_count, remote_still_in_snap, route_after_local) = {
        let ltid = opt_local_tid.clone();
        let rtid = opt_remote_tid.clone();
        ms.read(move |ui, st| {
            let snap = ui.snapshot.get_untracked();
            (
                snap.chat_threads
                    .iter()
                    .filter(|t| t.id == ltid && t.title == "Mobile Local Chat")
                    .count(),
                snap.chat_threads.iter().any(|t| t.id == rtid),
                st.stack.get_untracked().last().cloned(),
            )
        })?
    };
    ensure!(
        local_committed_count == 1
            && remote_still_in_snap
            && matches!(
                route_after_local,
                Some(mobile::MobileRoute::Chat { ref thread_id }) if thread_id == &opt_local_tid
            ),
        "mobile local commit must update thread in place without disturbing in-flight remote thread (count={local_committed_count}, remote={remote_still_in_snap}, route={route_after_local:?})"
    );

    // 3. Resolve devpc RPC on Mobile (server echoes client-chosen ID -> updates in place with devpc host).
    let remote_conv_id = remote_bare_tid
        .strip_prefix("thread:")
        .unwrap_or("conv-mobile-devpc");
    let devpc_thread = make_thread(
        &opt_remote_tid,
        remote_conv_id,
        &remote_proj_id,
        "Mobile Devpc Chat",
    );
    let _ = mobile_devpc_req
        .response
        .send(Ok(json!({ "thread": devpc_thread })));
    ms.pump()?;
    let (creating_done, devpc_count, devpc_host) = {
        let rpid = remote_proj_id.clone();
        let rtid = opt_remote_tid.clone();
        ms.read(move |ui, _| {
            let snap = ui.snapshot.get_untracked();
            (
                ui.is_creating_conversation(&rpid),
                snap.chat_threads
                    .iter()
                    .filter(|t| t.id == rtid && t.title == "Mobile Devpc Chat")
                    .count(),
                snap.client.entity_hosts.get(&rtid).cloned(),
            )
        })?
    };
    ensure!(
        !creating_done && devpc_count == 1 && devpc_host.as_deref() == Some("devpc"),
        "mobile devpc create must complete cleanly with devpc entity_host (creating={creating_done}, count={devpc_count}, host={devpc_host:?})"
    );

    // Return to Mobile Chats list for failure rollback & offline fast-fail checks.
    ms.act(|_, st| {
        st.pop();
        st.pop();
        st.select_tab(MobileTab::Chats);
    })?;
    let _ = ms.requests();

    // 4. Mobile mid-flight genuine server `Err` rolls back empty optimistic thread + pops Chat route.
    ms.press("New MobileRemote conversation")?;
    let fail_route_t0 = ms.read(|_, st| st.stack.get_untracked().last().cloned())?;
    let fail_opt_tid = match fail_route_t0 {
        Some(mobile::MobileRoute::Chat { thread_id })
            if canban_types::unqualified_entity_id(&thread_id).starts_with("thread:conv-") =>
        {
            thread_id
        }
        other => bail!(
            "mobile create before failure must optimistically navigate into Chat, got {other:?}"
        ),
    };
    let mut mobile_fail_reqs: Vec<RpcRequest> = ms
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        mobile_fail_reqs.len() == 1
            && mobile_fail_reqs[0].params["thread_id"]
                .as_str()
                .is_some_and(|s| s.starts_with("thread:conv-")),
        "expected 1 mobile chat.thread.create RPC with thread_id before failure, got {}",
        mobile_fail_reqs.len()
    );
    let _ = mobile_fail_reqs
        .remove(0)
        .response
        .send(Err(anyhow!("mobile devpc stream reset")));
    ms.pump()?;
    let (still_in_snap, still_in_hosts, stack_after_fail, err_after_fail) = {
        let ftid = fail_opt_tid.clone();
        ms.read(move |ui, st| {
            let snap = ui.snapshot.get_untracked();
            (
                snap.chat_threads.iter().any(|t| t.id == ftid),
                snap.client.entity_hosts.contains_key(&ftid),
                st.stack.get_untracked(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !still_in_snap
            && !still_in_hosts
            && stack_after_fail.is_empty()
            && err_after_fail.contains("mobile devpc stream reset"),
        "mobile mid-flight failure must roll back empty optimistic thread, pop Chat route, and set operation_error (in_snap={still_in_snap}, in_hosts={still_in_hosts}, stack={stack_after_fail:?}, err={err_after_fail:?})"
    );
    ensure!(
        !ms.mounted.text("Creating…"),
        "mobile must never show 'Creating…' row"
    );

    // 4b. Mobile per-machine General concurrency & mid-flight failure rollback.
    ms.act(|ui, _| ui.operation_error.set(String::new()))?;
    let mobile_devpc_gen_btn = chats_state::general_create_button_label(&devpc_host_online.name);
    let mobile_local_gen_btn = chats_state::general_create_button_label(&local_host.name);
    let mobile_devpc_gen_scope = chats_state::general_scope_for_host("devpc");

    let _ = ms.requests();
    ms.press(&mobile_devpc_gen_btn)?;
    let m_devpc_gen_route = ms.read(|_, st| st.stack.get_untracked().last().cloned())?;
    let m_devpc_gen_opt_tid = match m_devpc_gen_route {
        Some(mobile::MobileRoute::Chat { thread_id })
            if canban_types::unqualified_entity_id(&thread_id).starts_with("thread:conv-") =>
        {
            thread_id
        }
        other => {
            bail!("mobile devpc General (+) must optimistically open Chat at t=0ms, got {other:?}")
        }
    };
    ensure!(
        !ms.mounted.text("Creating…"),
        "mobile devpc General (+) must NOT render 'Creating…' spinner lock"
    );
    let mut m_devpc_gen_reqs: Vec<RpcRequest> = ms
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        m_devpc_gen_reqs.len() == 1
            && m_devpc_gen_reqs[0].params["project_id"] == json!(GLOBAL_PROJECT_ID)
            && m_devpc_gen_reqs[0].params["host_id"] == json!("devpc")
            && m_devpc_gen_reqs[0].params["thread_id"]
                .as_str()
                .is_some_and(|s| s.starts_with("thread:conv-")),
        "mobile devpc General create must dispatch project_id=__global + host_id=devpc + thread_id, got {:?}",
        m_devpc_gen_reqs
            .iter()
            .map(|r| &r.params)
            .collect::<Vec<_>>()
    );
    let m_devpc_gen_req = m_devpc_gen_reqs.remove(0);

    // Pop back to Chats and concurrently tap local General on Mobile while devpc General is in flight.
    ms.act(|_, st| {
        st.pop();
        st.select_tab(MobileTab::Chats);
    })?;
    let _ = ms.requests();
    ms.press(&mobile_local_gen_btn)?;
    let m_local_gen_route = ms.read(|_, st| st.stack.get_untracked().last().cloned())?;
    let m_local_gen_opt_tid = match m_local_gen_route {
        Some(mobile::MobileRoute::Chat { thread_id }) if thread_id.starts_with("thread:conv-") => {
            thread_id
        }
        other => {
            bail!("mobile local General (+) must optimistically open Chat at t=0ms, got {other:?}")
        }
    };
    let mut m_local_gen_reqs: Vec<RpcRequest> = ms
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        m_local_gen_reqs.len() == 1
            && m_local_gen_reqs[0].params["project_id"] == json!(GLOBAL_PROJECT_ID)
            && m_local_gen_reqs[0].params["host_id"] == json!("local")
            && m_local_gen_reqs[0].params["thread_id"].as_str()
                == Some(m_local_gen_opt_tid.as_str()),
        "mobile concurrent local General create must dispatch project_id=__global + host_id=local + thread_id"
    );
    let m_local_gen_req = m_local_gen_reqs.remove(0);
    let m_local_gen_conv = m_local_gen_opt_tid
        .strip_prefix("thread:")
        .unwrap_or("conv-mobile-local-gen-1");
    let m_local_gen_thread = make_thread(
        &m_local_gen_opt_tid,
        m_local_gen_conv,
        GLOBAL_PROJECT_ID,
        "Mobile Local General",
    );
    let _ = m_local_gen_req
        .response
        .send(Ok(json!({ "thread": m_local_gen_thread })));
    ms.pump()?;
    let (m_local_gen_present, m_devpc_gen_present) = {
        let ltid = m_local_gen_opt_tid.clone();
        let rtid = m_devpc_gen_opt_tid.clone();
        ms.read(move |ui, _| {
            let snap = ui.snapshot.get_untracked();
            (
                snap.chat_threads
                    .iter()
                    .any(|t| t.id == ltid && t.title == "Mobile Local General"),
                snap.chat_threads.iter().any(|t| t.id == rtid),
            )
        })?
    };
    ensure!(
        m_local_gen_present && m_devpc_gen_present,
        "mobile local General completion must preserve both local General and in-flight devpc General threads"
    );

    // Inject mid-flight failure on mobile devpc General -> rolls back devpc optimistic thread
    // without touching local General thread (which stays open on stack), and reports error.
    let _ = m_devpc_gen_req
        .response
        .send(Err(anyhow!("mobile devpc general timeout")));
    ms.pump()?;
    let (m_devpc_gen_removed, m_local_still_open, m_devpc_gen_err) = {
        let rtid = m_devpc_gen_opt_tid.clone();
        let ltid = m_local_gen_opt_tid.clone();
        ms.read(move |ui, st| {
            let snap = ui.snapshot.get_untracked();
            (
                !snap.chat_threads.iter().any(|t| t.id == rtid)
                    && !snap.client.entity_hosts.contains_key(&rtid),
                matches!(
                    st.stack.get_untracked().last(),
                    Some(mobile::MobileRoute::Chat { thread_id }) if thread_id == &ltid
                ),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        m_devpc_gen_removed
            && m_local_still_open
            && m_devpc_gen_err.contains("mobile devpc general timeout"),
        "mobile devpc General mid-flight failure must roll back devpc optimistic thread, keep local chat open, and report error (removed={m_devpc_gen_removed}, local_open={m_local_still_open}, err={m_devpc_gen_err:?})"
    );
    ms.act(|_, st| {
        st.pop();
        st.select_tab(MobileTab::Chats);
    })?;

    // 5. Mobile offline local-intent queuing (no hard offline rejection)
    let mut devpc_offline = devpc_host_online;
    devpc_offline.connection = HostConnectionState::Offline {
        error: "unreachable".into(),
        cached_at: Some(now_ms),
    };
    {
        let hosts = vec![local_host, devpc_offline.clone()];
        ms.act(move |ui, _| {
            ui.hosts.set(hosts);
            ui.snapshot.update(|snap| {
                snap.client
                    .host_summaries
                    .insert("devpc".into(), devpc_offline);
            });
            ui.operation_error.set(String::new());
        })?;
    }
    let _ = ms.requests();
    ms.press("New MobileRemote conversation")?;
    let mut mobile_offline_rpcs: Vec<_> = ms
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        mobile_offline_rpcs.len() == 1,
        "mobile offline local-intent queuing must dispatch 1 chat.thread.create RPC (got {})",
        mobile_offline_rpcs.len()
    );
    let mobile_offline_thread = make_thread(
        "thread:conv-mobile-offline-1",
        "conv-mobile-offline-1",
        &remote_proj_id,
        "New conversation",
    );
    let _ = mobile_offline_rpcs.remove(0).response.send(Ok(json!({
        "offline_queued": true,
        "thread": mobile_offline_thread,
    })));
    ms.pump()?;
    let (
        creating_offline,
        pending_offline,
        has_mobile_offline,
        offline_host,
        pushed_route,
        err_offline,
    ) = {
        let rpid = remote_proj_id.clone();
        ms.read(move |ui, st| {
            let snap = ui.snapshot.get_untracked();
            (
                ui.is_creating_conversation(&rpid),
                ui.pending.get_untracked(),
                snap.chat_threads
                    .iter()
                    .any(|t| t.id == "thread:conv-mobile-offline-1"),
                snap.client
                    .entity_hosts
                    .get("thread:conv-mobile-offline-1")
                    .cloned(),
                st.stack.get_untracked().last().cloned(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_offline
            && !pending_offline
            && has_mobile_offline
            && offline_host.as_deref() == Some("devpc")
            && matches!(
                pushed_route,
                Some(mobile::MobileRoute::Chat { ref thread_id })
                    if thread_id == "thread:conv-mobile-offline-1"
            )
            && err_offline.is_empty(),
        "mobile offline-queued create must clear creating & pending, push Chat route with devpc entity_host, and leave operation_error empty (got creating={creating_offline}, pending={pending_offline}, has={has_mobile_offline}, host={offline_host:?}, route={pushed_route:?}, err={err_offline:?})"
    );

    // Mobile offline local-intent queuing on devpc General `[+]` also dispatches
    // project_id=__global + host_id=devpc, opens the synthetic thread on devpc, and clears spinner.
    ms.act(|ui, st| {
        st.pop();
        ui.operation_error.set(String::new());
    })?;
    let _ = ms.requests();
    ms.press(&mobile_devpc_gen_btn)?;
    let mut m_offline_gen_rpcs: Vec<_> = ms
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        m_offline_gen_rpcs.len() == 1
            && m_offline_gen_rpcs[0].params["project_id"] == json!(GLOBAL_PROJECT_ID)
            && m_offline_gen_rpcs[0].params["host_id"] == json!("devpc"),
        "mobile offline devpc General (+) must dispatch 1 chat.thread.create with host_id=devpc + project_id=__global (got {:?})",
        m_offline_gen_rpcs
            .iter()
            .map(|r| &r.params)
            .collect::<Vec<_>>()
    );
    let m_offline_gen_thread = make_thread(
        "thread:conv-mobile-devpc-general-offline-1",
        "conv-mobile-devpc-general-offline-1",
        GLOBAL_PROJECT_ID,
        "New conversation",
    );
    let _ = m_offline_gen_rpcs.remove(0).response.send(Ok(json!({
        "offline_queued": true,
        "thread": m_offline_gen_thread,
    })));
    ms.pump()?;
    let (creating_gen_off, host_gen_off, route_gen_off, err_gen_off) = {
        let dgs = mobile_devpc_gen_scope;
        ms.read(move |ui, st| {
            let snap = ui.snapshot.get_untracked();
            (
                ui.is_creating_conversation(&dgs),
                snap.client
                    .entity_hosts
                    .get("thread:conv-mobile-devpc-general-offline-1")
                    .cloned(),
                st.stack.get_untracked().last().cloned(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_gen_off
            && host_gen_off.as_deref() == Some("devpc")
            && matches!(
                route_gen_off,
                Some(mobile::MobileRoute::Chat { ref thread_id })
                    if thread_id == "thread:conv-mobile-devpc-general-offline-1"
            )
            && err_gen_off.is_empty(),
        "mobile offline devpc General (+) must open offline-queued thread on devpc without error (creating={creating_gen_off}, host={host_gen_off:?}, route={route_gen_off:?}, err={err_gen_off:?})"
    );
    world.hit("ui_perf_async.mobile_conv_create_feedback_and_concurrency");
    Ok(())
}
