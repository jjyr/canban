//! Desktop Workspace Sidebar Rail, Top Chrome Bar, and Workbench Diff geometry & interaction
//! DST verifiers (extracted by domain ownership from `ui_hover_stability`).
use super::ui_harness::{MountedProbeSession, ProbeMountOptions};
use super::ui_hover_stability::{
    APPLY, CARD, HELPER_BOT_ID, HELPER_THREAD_ID, PROJECT, fixture_card, host, project, snapshot,
};
use crate::{
    trace::{EventTrace, record_coverage_hit},
    ui_probe::{SimMountedTree, SimPropHandle},
};
use anyhow::{Context, Result, ensure};
use canban_types::{
    Bot, BotScope, ChatContentPart, ChatDeltaPatch, ChatMessage, ChatMessageStatus, ChatSenderKind,
    ChatThreadSummary, DiffFileStat, GLOBAL_PROJECT_ID, HostConnectionState, MAIN_BOT_ID,
    MAIN_THREAD_ID, PermissionPolicy, ResourceRef, Snapshot, ThreadOwner,
};
use canban_ui::{chats, frame, presenter::Ui, review};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, NodeId, element::Root, prelude::*,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use tokio::sync::oneshot;

type Mounted = SimMountedTree;

macro_rules! fixture {
    ($($tokens:tt)*) => {
        serde_json::from_value(json!($($tokens)*)).expect("desktop fixture")
    };
}

const RAIL_LONG_TITLE_COVERAGE: &str = "desktop_ui.rail_long_title_pinned_icons_verified";

fn long_title_120(prefix: &str, fill: char) -> String {
    let mut s = prefix.to_owned();
    while s.len() < 120 {
        s.push(fill);
    }
    s.truncate(120);
    s
}

#[derive(Clone, PartialEq, Props)]
struct RailLongTitleProps {
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn RailLongTitleProbe(props: RailLongTitleProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let long_bot_name = long_title_120("AutonomousReleaseEngineeringCoordinatorBot-", 'B');
    let long_project_name = long_title_120("DistributedDeterministicSimulationWorkspace-", 'P');
    let long_conv_title = long_title_120("InvestigateLongTitleSidebarOverflowRegression-", 'C');
    let long_bot_id = "long-title-bot";
    let long_bot_thread_id = "thread:bot:long-title-bot";
    let long_project_id = "long-title-project";
    let long_conv_thread_id = "thread:conv:long-title";

    let ui = Ui::with_clock(move || now_ms);
    ui.page.set("chats".into());
    ui.project.set(long_project_id.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);

    let mut snap = snapshot(now_ms);
    snap.projects
        .push(project(long_project_id, &long_project_name));
    snap.bots.push(Bot {
        id: long_bot_id.into(),
        slug: long_bot_id.into(),
        name: long_bot_name.clone(),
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
        builtin: false,
        created_at: now_ms - 86_400_000,
        updated_at: now_ms - 5_000,
    });
    snap.chat_threads.push(ChatThreadSummary {
        id: long_bot_thread_id.into(),
        owner: ThreadOwner::Bot {
            bot_id: long_bot_id.into(),
        },
        scope_id: None,
        bot_id: Some(long_bot_id.into()),
        title: long_bot_name,
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms - 4_000,
        last_sequence: 2,
        last_read_sequence: 1,
        unread_count: 2,
        has_unread_error: false,
        last_error: None,
        last_preview: Some("Long bot status".into()),
        active_acp_state: Some(canban_types::AcpSessionState::Running),
        active_orchestration: None,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms - 86_400_000,
    });
    snap.chat_threads.push(ChatThreadSummary {
        id: long_conv_thread_id.into(),
        owner: ThreadOwner::conversation(long_conv_thread_id, long_project_id),
        scope_id: None,
        bot_id: None,
        title: long_conv_title,
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms - 3_000,
        last_sequence: 4,
        last_read_sequence: 1,
        unread_count: 3,
        has_unread_error: false,
        last_error: None,
        last_preview: Some("Long conversation preview".into()),
        active_acp_state: Some(canban_types::AcpSessionState::Running),
        active_orchestration: None,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms - 86_400_000,
    });
    ui.snapshot.set(snap);
    ui.chats.selected_thread.set(MAIN_THREAD_ID.into());

    view().size_full().child(canban_ui::sidebar(ui))
}

pub(super) fn verify_rail_long_title_geometry(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    let long_bot_name = long_title_120("AutonomousReleaseEngineeringCoordinatorBot-", 'B');
    let long_project_name = long_title_120("DistributedDeterministicSimulationWorkspace-", 'P');
    let long_conv_title = long_title_120("InvestigateLongTitleSidebarOverflowRegression-", 'C');
    ensure!(long_bot_name.len() == 120);
    ensure!(long_project_name.len() == 120);
    ensure!(long_conv_title.len() == 120);

    let (mut core, mut mounted, clock) = MountedProbeSession::mount(
        1440.,
        1800.,
        now_ms,
        &Root::new::<RailLongTitleProbe>(move || RailLongTitleProps {
            now_ms: now_ms.into(),
        }),
        "initial mount of RailLongTitleProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

    let sidebar_width = canban_ui::rail::WORKSPACE_SIDEBAR_WIDTH;
    let sidebar_rect = mounted
        .nodes
        .keys()
        .filter_map(|&id| mounted.abs_rect(id))
        .find(|&(_, _, w, h)| (w - sidebar_width).abs() < 0.5 && h > 100.0)
        .context("could not locate 240px workspace sidebar frame")?;
    let sidebar_left = sidebar_rect.0;
    let sidebar_right = sidebar_rect.0 + sidebar_rect.2;

    let project_board_label = format!("Open {long_project_name} Board");
    let project_diff_label = format!("Open {long_project_name} Git Diff");
    let project_new_conv_label = format!("New {long_project_name} conversation");
    let required_buttons: [(&str, usize); 6] = [
        ("Bot Settings", 2),
        ("Rename conversation", 1),
        ("Archive conversation", 1),
        (project_board_label.as_str(), 1),
        (project_diff_label.as_str(), 1),
        (project_new_conv_label.as_str(), 1),
    ];

    let assert_buttons_inside_rail = |mounted: &Mounted, phase: &str| -> Result<()> {
        for &(btn_label, min_count) in &required_buttons {
            let matching_ids: Vec<NodeId> = mounted
                .nodes
                .iter()
                .filter_map(|(&id, node)| (node.label.as_deref() == Some(btn_label)).then_some(id))
                .collect();
            ensure!(
                matching_ids.len() >= min_count,
                "[{phase}] expected at least {min_count} button(s) labelled {btn_label:?}, found {}",
                matching_ids.len()
            );
            for id in matching_ids {
                let (x, _y, w, _h) = mounted
                    .abs_rect(id)
                    .with_context(|| format!("[{phase}] missing frame for {btn_label:?} ({id})"))?;
                ensure!(
                    w > 0.0,
                    "[{phase}] button {btn_label:?} ({id}) has non-positive width {w}"
                );
                ensure!(
                    x >= sidebar_left && x + w <= sidebar_right + 1.0,
                    "[{phase}] button {btn_label:?} ({id}) rect x={x}..{} escaped 240px sidebar [{sidebar_left}, {sidebar_right}]",
                    x + w
                );
            }
        }
        Ok(())
    };

    assert_buttons_inside_rail(&mounted, "unhovered")?;

    // Hover the 120-char Bot row and 120-char Conversation row and verify 0px layout shift.
    for (row_kind, target_text) in [
        ("long-title bot row", long_bot_name.as_str()),
        ("long-title conversation row", long_conv_title.as_str()),
    ] {
        let text_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, node)| (node.text == target_text).then_some(id))
            .with_context(|| format!("missing rendered text node for {row_kind}"))?;
        let mut cur = mounted.nodes[&text_id].parent;
        let mut hover_row_id = None;
        while let Some(pid) = cur {
            if let Some(pnode) = mounted.nodes.get(&pid) {
                if pnode.events.contains(EventKind::MouseEnter) {
                    hover_row_id = Some(pid);
                    break;
                }
                cur = pnode.parent;
            } else {
                break;
            }
        }
        let hover_row_id = hover_row_id
            .with_context(|| format!("missing MouseEnter outer row ancestor for {row_kind}"))?;

        let row_before = mounted
            .abs_rect(hover_row_id)
            .with_context(|| format!("missing frame before hover for {row_kind}"))?;
        let text_before = mounted
            .abs_rect(text_id)
            .with_context(|| format!("missing text frame before hover for {row_kind}"))?;
        let mouse = EventPayload::Mouse(nsh_core::MouseEvent::new(
            nsh_core::geometry::point(px(12.0), px(12.0)),
            nsh_core::geometry::point(px(row_before.0 + 12.0), px(row_before.1 + 12.0)),
            nsh_core::keymap::Modifiers::default(),
            None,
        ));
        ensure!(
            core.component_event(hover_row_id, EventKind::MouseEnter, &mouse),
            "MouseEnter was not handled on {row_kind} ({hover_row_id})"
        );
        mounted
            .pump_changes(&mut core, &clock)
            .with_context(|| format!("pump after MouseEnter on {row_kind}"))?;

        let row_after = mounted
            .abs_rect(hover_row_id)
            .with_context(|| format!("missing frame after hover for {row_kind}"))?;
        let text_after = mounted
            .abs_rect(text_id)
            .with_context(|| format!("missing text frame after hover for {row_kind}"))?;
        let same_rect = |a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)| {
            (a.0 - b.0).abs() < 0.01
                && (a.1 - b.1).abs() < 0.01
                && (a.2 - b.2).abs() < 0.01
                && (a.3 - b.3).abs() < 0.01
        };
        ensure!(
            same_rect(row_before, row_after),
            "hovering {row_kind} caused outer row layout shift: before={row_before:?} after={row_after:?}"
        );
        ensure!(
            same_rect(text_before, text_after),
            "hovering {row_kind} caused title text layout shift: before={text_before:?} after={text_after:?}"
        );
        assert_buttons_inside_rail(&mounted, row_kind)?;
    }

    trace.record_actor(
        99,
        now_ms,
        "Rail",
        "long-title geometry",
        json!({
            "sidebar_left": sidebar_left,
            "sidebar_right": sidebar_right,
            "verified_buttons": required_buttons.len(),
        })
        .to_string(),
    );
    record_coverage_hit(RAIL_LONG_TITLE_COVERAGE);
    Ok(())
}

const CHROME_BAR_LONG_TITLE_COVERAGE: &str = "desktop_ui.chrome_bar_long_title_bounded_verified";

fn long_task_title_160() -> String {
    let mut s =
        "Eliminate top chrome bar horizontal overflow when rendering ultra-long task titles alongside badges and right-aligned actions ".to_owned();
    while s.len() < 160 {
        s.push('T');
    }
    s.truncate(160);
    s
}

#[derive(Clone, PartialEq, Props)]
struct ChromeBarLongTitleProps {
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn ChromeBarLongTitleProbe(props: ChromeBarLongTitleProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let long_title = long_task_title_160();
    let task_card_id = "long-title-task-card";
    let task_thread_id = "thread:card:long-title-task-card";

    let ui = Ui::with_clock(move || now_ms);
    ui.page.set("chats".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![
        host("local", "Desktop", now_ms),
        host("remote", "Build host", now_ms),
    ]);

    let mut snap = snapshot(now_ms);
    snap.cards.push(fixture_card(
        task_card_id,
        PROJECT,
        99,
        &long_title,
        "review",
        now_ms - 12_000,
    ));
    snap.chat_threads.push(ChatThreadSummary {
        id: task_thread_id.into(),
        owner: ThreadOwner::Resource(ResourceRef::new("card", task_card_id, Some(PROJECT.into()))),
        scope_id: Some(PROJECT.into()),
        bot_id: None,
        title: long_title,
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms - 5_000,
        last_sequence: 1,
        last_read_sequence: 1,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: Some("Working on chrome bar layout".into()),
        active_acp_state: None,
        active_orchestration: None,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms - 12_000,
    });
    ui.snapshot.set(snap);
    ui.chats.selected_thread.set(task_thread_id.into());
    ui.chats.threads.update(|map| {
        map.insert(
            task_thread_id.into(),
            chats::state::ThreadMessagesState {
                messages: vec![ChatMessage {
                    id: "task-msg-1".into(),
                    thread_id: task_thread_id.into(),
                    sequence: 1,
                    client_request_key: None,
                    sender_kind: ChatSenderKind::User,
                    sender_id: "user".into(),
                    profile_id: None,
                    external_sender: None,
                    parts: vec![ChatContentPart::Text {
                        text: "Verify chrome bar truncation".into(),
                    }],
                    status: ChatMessageStatus::Completed,
                    created_at: now_ms - 5_000,
                    updated_at: now_ms - 5_000,
                }],
                loading: false,
                initialized: true,
                highwater_sequence: 1,
                has_more_before: false,
                loading_older: false,
                history_expanded: false,
                error: String::new(),
            },
        );
    });

    view().w(px(1024.)).h(px(768.)).child(frame::screen(ui))
}

pub(super) fn verify_chrome_bar_long_title_geometry(
    now_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    let long_title = long_task_title_160();
    ensure!(long_title.len() == 160);
    let viewport_w = 1024.0_f32;
    let viewport_h = 768.0_f32;

    let (_core, mounted, clock) = MountedProbeSession::mount_with_layout(
        viewport_w,
        viewport_h,
        now_ms,
        &Root::new::<ChromeBarLongTitleProbe>(move || ChromeBarLongTitleProps {
            now_ms: now_ms.into(),
        }),
        "initial mount of ChromeBarLongTitleProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

    let title_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            if node.text == long_title
                && let Some((_, y, _, _)) = mounted.abs_rect(id)
                && y < 42.0
            {
                Some(id)
            } else {
                None
            }
        })
        .context("missing chrome bar Task title text node for 160-char title")?;

    let open_task_text_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            if node.text == "Task ↗"
                && let Some((_, y, _, _)) = mounted.abs_rect(id)
                && y < 42.0
            {
                Some(id)
            } else {
                None
            }
        })
        .context("missing 'Task ↗' text node in chrome bar")?;

    let mut cur = mounted.nodes[&open_task_text_id].parent;
    let mut open_task_btn_id = None;
    while let Some(pid) = cur {
        if let Some(pnode) = mounted.nodes.get(&pid) {
            if pnode.interactive_excluding(Some(APPLY)) {
                open_task_btn_id = Some(pid);
                break;
            }
            cur = pnode.parent;
        } else {
            break;
        }
    }
    let open_task_btn_id =
        open_task_btn_id.context("missing interactive button ancestor for 'Task ↗'")?;

    let workbench_btn_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            if node
                .label
                .as_deref()
                .is_some_and(|l| l.starts_with("Toggle Workbench"))
                && let Some((_, y, _, _)) = mounted.abs_rect(id)
                && y < 42.0
            {
                Some(id)
            } else {
                None
            }
        })
        .context("missing right-side Workbench toggle button in chrome bar")?;

    let title_rect = mounted
        .abs_rect(title_id)
        .context("missing frame for chrome bar Task title")?;
    let open_task_rect = mounted
        .abs_rect(open_task_btn_id)
        .context("missing frame for 'Task ↗' button")?;
    let workbench_rect = mounted
        .abs_rect(workbench_btn_id)
        .context("missing frame for Workbench toggle button")?;

    let title_right = title_rect.0 + title_rect.2;
    let open_task_left = open_task_rect.0;
    let open_task_right = open_task_rect.0 + open_task_rect.2;
    let workbench_btn_left = workbench_rect.0;
    let workbench_btn_right = workbench_rect.0 + workbench_rect.2;

    ensure!(
        title_rect.2 > 0.0,
        "chrome bar Task title collapsed to non-positive width {}; title={title_rect:?}, open_task={open_task_rect:?}, workbench={workbench_rect:?}",
        title_rect.2
    );
    ensure!(
        open_task_rect.2 > 0.0,
        "'Task ↗' button collapsed to non-positive width {}",
        open_task_rect.2
    );
    ensure!(
        workbench_rect.2 > 0.0,
        "Workbench toggle button collapsed to non-positive width {}",
        workbench_rect.2
    );
    ensure!(
        title_right <= open_task_left + 1.0,
        "chrome bar Task title overflowed into 'Task ↗': title_right={title_right}, open_task_left={open_task_left}"
    );
    ensure!(
        open_task_right <= workbench_btn_left + 1.0,
        "'Task ↗' overflowed into Workbench toggle button: open_task_right={open_task_right}, workbench_btn_left={workbench_btn_left}"
    );
    ensure!(
        workbench_btn_right <= viewport_w + 1.0,
        "Workbench toggle button escaped 1024px viewport: workbench_btn_right={workbench_btn_right}, viewport_w={viewport_w}"
    );

    trace.record_actor(
        101,
        now_ms,
        "Chrome",
        "long-title geometry",
        json!({
            "viewport_w": viewport_w,
            "title_right": title_right,
            "open_task_left": open_task_left,
            "open_task_right": open_task_right,
            "workbench_btn_left": workbench_btn_left,
            "workbench_btn_right": workbench_btn_right,
        })
        .to_string(),
    );
    record_coverage_hit(CHROME_BAR_LONG_TITLE_COVERAGE);
    Ok(())
}

const CHROME_BAR_GIT_SYNC_TASK_BTN_COVERAGE: &str =
    "desktop_ui.chrome_bar_git_sync_and_task_btn_verified";
const SWITCH_TO_GENERAL_CONV: &str = "__sim_switch_to_general_conv";

struct ChromeSyncRpcRequest {
    method: &'static str,
    response: oneshot::Sender<Result<Value>>,
}

type ChromeSyncRpcHarness = SimPropHandle<VecDeque<ChromeSyncRpcRequest>>;

#[derive(Clone, PartialEq, Props)]
struct ChromeBarGitSyncProps {
    #[prop(default)]
    seed: Prop<u64>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    rpc: Prop<ChromeSyncRpcHarness>,
}

#[component]
fn ChromeBarGitSyncProbe(props: ChromeBarGitSyncProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let seed = props.seed.get_untracked();
    let now_ms = props.now_ms.get_untracked();
    let rpc = props.rpc.get_untracked();
    let long_title = long_title_120("QuickSyncAndTaskChromeBarVerificationWithLongTitle-", 'S');
    let task_card_id = "sync-task-card";
    let task_thread_id = "thread:card:sync-task-card";
    let general_thread_id = "thread:conv-general-sync-check";

    let ui = Ui::with_clock(move || now_ms);
    let dispatcher = rpc.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(seed ^ 0x51a0),
        move |method, _params, _project| {
            let (response, receive) = oneshot::channel();
            dispatcher
                .0
                .lock()
                .unwrap()
                .push_back(ChromeSyncRpcRequest { method, response });
            async move { receive.await? }
        },
    );
    ui.page.set("chats".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);

    let mut snap = snapshot(now_ms);
    let mut sync_card = fixture_card(
        task_card_id,
        PROJECT,
        77,
        &long_title,
        "develop",
        now_ms - 10_000,
    );
    sync_card.worktree = Some("/sim/desktop-sync-wt".into());
    sync_card.branch = Some("feat/quick-sync".into());
    snap.cards.push(sync_card);
    snap.chat_threads.push(ChatThreadSummary {
        id: task_thread_id.into(),
        owner: ThreadOwner::Resource(ResourceRef::new("card", task_card_id, Some(PROJECT.into()))),
        scope_id: Some(PROJECT.into()),
        bot_id: None,
        title: long_title,
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms - 4_000,
        last_sequence: 1,
        last_read_sequence: 1,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: Some("Sync check".into()),
        active_acp_state: None,
        active_orchestration: None,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms - 10_000,
    });
    snap.chat_threads.push(ChatThreadSummary {
        id: general_thread_id.into(),
        owner: ThreadOwner::conversation("general-sync-check", canban_types::GLOBAL_PROJECT_ID),
        scope_id: Some(canban_types::GLOBAL_PROJECT_ID.into()),
        bot_id: None,
        title: "General brainstorming".into(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms - 3_000,
        last_sequence: 1,
        last_read_sequence: 1,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: Some("General chat".into()),
        active_acp_state: None,
        active_orchestration: None,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms - 9_000,
    });
    ui.snapshot.set(snap);
    ui.chats.selected_thread.set(task_thread_id.into());
    ui.chats.threads.update(|map| {
        for tid in [task_thread_id, general_thread_id] {
            map.insert(
                tid.into(),
                chats::state::ThreadMessagesState {
                    messages: vec![ChatMessage {
                        id: format!("msg-{tid}"),
                        thread_id: tid.into(),
                        sequence: 1,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::User,
                        sender_id: "user".into(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::Text {
                            text: "Verify quick git sync".into(),
                        }],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms - 3_000,
                        updated_at: now_ms - 3_000,
                    }],
                    loading: false,
                    initialized: true,
                    highwater_sequence: 1,
                    has_more_before: false,
                    loading_older: false,
                    history_expanded: false,
                    error: String::new(),
                },
            );
        }
    });

    view()
        .w(px(1024.))
        .h(px(768.))
        .child(
            view()
                .absolute()
                .label(SWITCH_TO_GENERAL_CONV)
                .on_press(move |_: &()| {
                    ui.chats.selected_thread.set(general_thread_id.into());
                }),
        )
        .child(frame::screen(ui))
}

pub(super) fn verify_chrome_bar_git_sync_and_task_btn(
    seed: u64,
    now_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    let long_title = long_title_120("QuickSyncAndTaskChromeBarVerificationWithLongTitle-", 'S');
    ensure!(long_title.len() == 120);
    let viewport_w = 1024.0_f32;
    let viewport_h = 768.0_f32;
    let rpc = ChromeSyncRpcHarness::default();
    let rpc_prop = rpc.clone();

    let (mut core, mut mounted, clock) = MountedProbeSession::mount_with_layout(
        viewport_w,
        viewport_h,
        now_ms,
        &Root::new::<ChromeBarGitSyncProbe>(move || ChromeBarGitSyncProps {
            seed: seed.into(),
            now_ms: now_ms.into(),
            rpc: rpc_prop.clone().into(),
        }),
        "initial mount of ChromeBarGitSyncProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

    // Drain initial RPC requests; answer `git.refs` with ahead=2, behind=1.
    let mut saw_git_refs = false;
    while let Some(req) = rpc.0.lock().unwrap().pop_front() {
        if req.method == "git.refs" {
            saw_git_refs = true;
            let _ = req.response.send(Ok(json!({
                "current_branch": "feat/quick-sync",
                "head_sha": "abcdef123456",
                "has_sync_remote": true,
                "ahead": 2,
                "behind": 1,
                "dirty": false,
                "dirty_count": 0,
            })));
        } else {
            let _ = req.response.send(Ok(json!({})));
        }
    }
    ensure!(
        saw_git_refs,
        "expected chrome_bar to request git.refs for Task conversation with git worktree"
    );
    mounted
        .pump_with_layout(&mut core, &clock)
        .context("pump after git.refs response")?;

    // Must show concise `Task ↗` and never legacy `"Open Task"`.
    ensure!(
        !mounted
            .nodes
            .values()
            .any(|node| node.text.contains("Open Task")),
        "unexpected legacy 'Open Task' copy in chrome bar"
    );

    let find_interactive_ancestor = |mounted: &Mounted, child_id: NodeId| -> Option<NodeId> {
        let mut cur = mounted.nodes.get(&child_id)?.parent;
        while let Some(pid) = cur {
            let pnode = mounted.nodes.get(&pid)?;
            if pnode.interactive_excluding(Some(APPLY)) {
                return Some(pid);
            }
            cur = pnode.parent;
        }
        None
    };

    let title_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            if node.text == long_title
                && let Some((_, y, _, _)) = mounted.abs_rect(id)
                && y < 42.0
            {
                Some(id)
            } else {
                None
            }
        })
        .context("missing 120-char task title in chrome bar")?;

    let sync_text_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            if node.text == "↑2 ↓1"
                && let Some((_, y, _, _)) = mounted.abs_rect(id)
                && y < 42.0
            {
                Some(id)
            } else {
                None
            }
        })
        .context("missing quick git sync '↑2 ↓1' text in chrome bar")?;
    let sync_btn_id = find_interactive_ancestor(&mounted, sync_text_id)
        .context("missing interactive button ancestor for quick git sync '↑2 ↓1'")?;

    let task_text_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            if node.text == "Task ↗"
                && let Some((_, y, _, _)) = mounted.abs_rect(id)
                && y < 42.0
            {
                Some(id)
            } else {
                None
            }
        })
        .context("missing 'Task ↗' text in chrome bar")?;
    let task_btn_id = find_interactive_ancestor(&mounted, task_text_id)
        .context("missing interactive button ancestor for 'Task ↗'")?;

    let workbench_btn_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            if node
                .label
                .as_deref()
                .is_some_and(|l| l.starts_with("Toggle Workbench"))
                && let Some((_, y, _, _)) = mounted.abs_rect(id)
                && y < 42.0
            {
                Some(id)
            } else {
                None
            }
        })
        .context("missing Workbench toggle button in chrome bar")?;

    let title_rect = mounted.abs_rect(title_id).context("missing title frame")?;
    let sync_rect = mounted
        .abs_rect(sync_btn_id)
        .context("missing sync button frame")?;
    let task_rect = mounted
        .abs_rect(task_btn_id)
        .context("missing Task button frame")?;
    let workbench_rect = mounted
        .abs_rect(workbench_btn_id)
        .context("missing Workbench button frame")?;

    ensure!(
        title_rect.2 > 0.0 && sync_rect.2 > 0.0 && task_rect.2 > 0.0 && workbench_rect.2 > 0.0,
        "chrome bar controls must have positive width: title={title_rect:?} sync={sync_rect:?} task={task_rect:?} workbench={workbench_rect:?}"
    );
    ensure!(
        title_rect.0 + title_rect.2 <= sync_rect.0 + 1.0,
        "120-char task title overflowed into quick git sync button: title_right={} sync_left={}",
        title_rect.0 + title_rect.2,
        sync_rect.0
    );
    ensure!(
        sync_rect.0 + sync_rect.2 <= task_rect.0 + 1.0,
        "quick git sync button overflowed into 'Task ↗' button: sync_right={} task_left={}",
        sync_rect.0 + sync_rect.2,
        task_rect.0
    );
    ensure!(
        task_rect.0 + task_rect.2 <= workbench_rect.0 + 1.0,
        "'Task ↗' button overflowed into Workbench toggle: task_right={} workbench_left={}",
        task_rect.0 + task_rect.2,
        workbench_rect.0
    );
    ensure!(
        workbench_rect.0 + workbench_rect.2 <= viewport_w + 1.0,
        "chrome bar controls escaped viewport width {viewport_w}: workbench_right={}",
        workbench_rect.0 + workbench_rect.2
    );

    // Click quick git sync -> must emit `git.sync` and show `Syncing…` without freezing unrelated controls.
    ensure!(
        core.component_event(sync_btn_id, EventKind::Press, &EventPayload::None),
        "quick git sync button did not handle press"
    );
    mounted
        .pump_with_layout(&mut core, &clock)
        .context("pump after pressing quick git sync")?;

    let mut sync_req = None;
    while let Some(req) = rpc.0.lock().unwrap().pop_front() {
        if req.method == "git.sync" {
            sync_req = Some(req);
        } else {
            let _ = req.response.send(Ok(json!({})));
        }
    }
    let sync_req = sync_req.context("pressing quick git sync did not dispatch git.sync RPC")?;

    ensure!(
        mounted.nodes.iter().any(|(&id, node)| {
            node.text == "Syncing…" && mounted.abs_rect(id).is_some_and(|(_, y, _, _)| y < 42.0)
        }),
        "expected 'Syncing…' label in chrome bar while git.sync is in flight"
    );

    // Verify unrelated controls remain live (not frozen) while git.sync is in flight.
    ensure!(
        mounted.nodes.contains_key(&task_btn_id)
            && mounted.nodes[&task_btn_id].interactive_excluding(Some(APPLY)),
        "'Task ↗' button must remain interactive while git.sync is in flight"
    );
    ensure!(
        core.component_event(workbench_btn_id, EventKind::Press, &EventPayload::None),
        "Workbench toggle must remain responsive while git.sync is in flight"
    );
    mounted
        .pump_with_layout(&mut core, &clock)
        .context("pump after toggling Workbench while syncing")?;
    // Toggle Workbench back closed so chrome bar layout stays clean.
    let _ = core.component_event(workbench_btn_id, EventKind::Press, &EventPayload::None);
    mounted
        .pump_with_layout(&mut core, &clock)
        .context("pump after closing Workbench while syncing")?;

    // Complete `git.sync` and answer the refreshed `git.refs` as up-to-date.
    let _ = sync_req.response.send(Ok(json!({
        "branch": "feat/quick-sync",
        "fast_forwarded": true,
        "pulled_commits": 1,
        "pushed": true,
        "pushed_commits": 2,
    })));
    mounted
        .pump_with_layout(&mut core, &clock)
        .context("pump after git.sync completion")?;

    while let Some(req) = rpc.0.lock().unwrap().pop_front() {
        if req.method == "git.refs" {
            let _ = req.response.send(Ok(json!({
                "current_branch": "feat/quick-sync",
                "head_sha": "fedcba654321",
                "has_sync_remote": true,
                "ahead": 0,
                "behind": 0,
                "dirty": false,
                "dirty_count": 0,
            })));
        } else {
            let _ = req.response.send(Ok(json!({})));
        }
    }
    mounted
        .pump_with_layout(&mut core, &clock)
        .context("pump after refreshed git.refs")?;

    ensure!(
        !mounted.has_text("Syncing…"),
        "'Syncing…' must clear once git.sync finishes"
    );
    ensure!(
        mounted.nodes.iter().any(|(&id, node)| {
            node.label
                .as_deref()
                .is_some_and(|l| l == "Sync feat/quick-sync (up to date)")
                && mounted.abs_rect(id).is_some_and(|(_, y, _, _)| y < 42.0)
        }),
        "expected up-to-date quick git sync button with tooltip/label 'Sync feat/quick-sync (up to date)'"
    );

    // Switch to a General conversation (no associated project/branch) -> sync button must be omitted.
    let switch_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.label.as_deref() == Some(SWITCH_TO_GENERAL_CONV)).then_some(id)
        })
        .context("missing switch-to-general-conv trigger")?;
    ensure!(
        core.component_event(switch_id, EventKind::Press, &EventPayload::None),
        "switch-to-general-conv trigger did not handle press"
    );
    mounted
        .pump_with_layout(&mut core, &clock)
        .context("pump after switching to General conversation")?;

    let has_sync_in_general = mounted.nodes.iter().any(|(&id, node)| {
        let in_chrome = mounted.abs_rect(id).is_some_and(|(_, y, _, _)| y < 42.0);
        in_chrome
            && (node.text == "↑2 ↓1"
                || node.text == "Syncing…"
                || node.label.as_deref().is_some_and(|l| {
                    l.starts_with("Sync ") || l.starts_with("Git sync unavailable")
                }))
    });
    ensure!(
        !has_sync_in_general,
        "General conversation without project/branch must omit the quick git sync button"
    );

    trace.record_actor(
        103,
        now_ms,
        "Chrome",
        "git-sync-and-task-btn",
        json!({
            "viewport_w": viewport_w,
            "title_right": title_rect.0 + title_rect.2,
            "sync_left": sync_rect.0,
            "sync_right": sync_rect.0 + sync_rect.2,
            "task_left": task_rect.0,
            "task_right": task_rect.0 + task_rect.2,
            "workbench_left": workbench_rect.0,
            "workbench_right": workbench_rect.0 + workbench_rect.2,
        })
        .to_string(),
    );
    record_coverage_hit(CHROME_BAR_GIT_SYNC_TASK_BTN_COVERAGE);
    Ok(())
}

const RAIL_STABLE_ORDER_AND_TASK_ARCHIVE_COVERAGE: &str =
    "desktop_ui.rail_stable_order_and_task_archive_verified";
const RAIL_BUMP_OLDER_APPLY: &str = "__sim_rail_bump_older";

struct RailArchiveRpcRequest {
    method: &'static str,
    params: Value,
    response: oneshot::Sender<Result<Value>>,
}

type RailArchiveRpcQueue = SimPropHandle<VecDeque<RailArchiveRpcRequest>>;

#[derive(Clone, PartialEq, Props)]
struct RailOrderArchiveProps {
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    rpc: Prop<RailArchiveRpcQueue>,
}

#[component]
fn RailOrderArchiveProbe(props: RailOrderArchiveProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let rpc = props.rpc.get_untracked();
    let long_task_title = long_title_120("LongTaskConversationTitleForPinnedArchiveCheck-", 'T');
    let task_card_id = "rail-archive-task-card";
    let task_thread_id = "thread:card:rail-archive-task-card";
    let older_gen_id = "thread:conv:gen-older";
    let newer_gen_id = "thread:conv:gen-newer";
    let older_proj_id = "thread:conv:proj-older";
    let newer_proj_id = "thread:conv:proj-newer";

    let ui = Ui::with_clock(move || now_ms);
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(now_ms),
        move |method, params, _| {
            let queue = rpc.0.clone();
            async move {
                if method == "card.archive" {
                    let (response, receive) = oneshot::channel();
                    queue.lock().unwrap().push_back(RailArchiveRpcRequest {
                        method,
                        params,
                        response,
                    });
                    receive.await?
                } else {
                    Ok(json!({ "ok": true }))
                }
            }
        },
    );
    ui.page.set("chats".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);

    let mut snap = snapshot(now_ms);
    snap.cards.push(fixture_card(
        task_card_id,
        PROJECT,
        77,
        &long_task_title,
        "develop",
        now_ms - 80_000,
    ));
    snap.chat_threads.extend([
        ChatThreadSummary {
            id: older_gen_id.into(),
            owner: ThreadOwner::conversation(older_gen_id, GLOBAL_PROJECT_ID),
            scope_id: None,
            bot_id: None,
            title: "Older General Thread".into(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms - 120_000,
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
            created_at: now_ms - 120_000,
        },
        ChatThreadSummary {
            id: newer_gen_id.into(),
            owner: ThreadOwner::conversation(newer_gen_id, GLOBAL_PROJECT_ID),
            scope_id: None,
            bot_id: None,
            title: "Newer General Thread".into(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms - 60_000,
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
            created_at: now_ms - 60_000,
        },
        ChatThreadSummary {
            id: older_proj_id.into(),
            owner: ThreadOwner::conversation(older_proj_id, PROJECT),
            scope_id: None,
            bot_id: None,
            title: "Older Project Thread".into(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms - 100_000,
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
            created_at: now_ms - 100_000,
        },
        ChatThreadSummary {
            id: task_thread_id.into(),
            owner: ThreadOwner::Resource(ResourceRef::new(
                "card",
                task_card_id,
                Some(PROJECT.into()),
            )),
            scope_id: Some(PROJECT.into()),
            bot_id: None,
            title: long_task_title,
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms - 10_000,
            last_sequence: 2,
            last_read_sequence: 1,
            unread_count: 1,
            has_unread_error: false,
            last_error: None,
            last_preview: Some("Working on task".into()),
            active_acp_state: Some(canban_types::AcpSessionState::Running),
            active_orchestration: None,
            archived: false,
            external_channel: None,
            selected_worktree_path: None,
            created_at: now_ms - 80_000,
        },
        ChatThreadSummary {
            id: newer_proj_id.into(),
            owner: ThreadOwner::conversation(newer_proj_id, PROJECT),
            scope_id: None,
            bot_id: None,
            title: "Newer Project Thread".into(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms - 40_000,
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
            created_at: now_ms - 40_000,
        },
    ]);
    ui.snapshot.set(snap);
    ui.chats.selected_thread.set(task_thread_id.into());

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .label(RAIL_BUMP_OLDER_APPLY)
                .on_press(move |_: &()| {
                    ui.snapshot.update(|s| {
                        for th in &mut s.chat_threads {
                            if th.id == older_gen_id || th.id == older_proj_id {
                                th.last_message_at = now_ms + 5_000;
                                th.unread_count = 3;
                                th.active_acp_state = Some(canban_types::AcpSessionState::Running);
                            }
                        }
                    });
                }),
        )
        .child(view().absolute().child(canban_ui_kit::label(move || {
            format!(
                "__sel:{}|page:{}",
                ui.chats.selected_thread.get(),
                ui.page.get()
            )
        })))
        .child(canban_ui::sidebar(ui))
}

pub(super) fn verify_rail_stable_order_and_task_archive(
    now_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    let long_task_title = long_title_120("LongTaskConversationTitleForPinnedArchiveCheck-", 'T');
    ensure!(long_task_title.len() == 120);
    let task_card_id = "rail-archive-task-card";
    let task_thread_id = "thread:card:rail-archive-task-card";
    let rpc = RailArchiveRpcQueue::default();
    let rpc_prop = rpc.clone();

    let (mut core, mut mounted, clock) = MountedProbeSession::mount(
        1440.,
        1800.,
        now_ms,
        &Root::new::<RailOrderArchiveProbe>(move || RailOrderArchiveProps {
            now_ms: now_ms.into(),
            rpc: rpc_prop.clone().into(),
        }),
        "initial mount of RailOrderArchiveProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

    let sidebar_width = canban_ui::rail::WORKSPACE_SIDEBAR_WIDTH;
    let sidebar_rect = mounted
        .nodes
        .keys()
        .filter_map(|&id| mounted.abs_rect(id))
        .find(|&(_, _, w, h)| (w - sidebar_width).abs() < 0.5 && h > 100.0)
        .context("could not locate 240px workspace sidebar frame")?;
    let sidebar_left = sidebar_rect.0;
    let sidebar_right = sidebar_rect.0 + sidebar_rect.2;

    let text_y = |mounted: &Mounted, expected: &str| -> Result<f32> {
        let id = mounted
            .nodes
            .iter()
            .find_map(|(&id, node)| (node.text == expected).then_some(id))
            .with_context(|| format!("missing sidebar text {expected:?}"))?;
        let rect = mounted
            .abs_rect(id)
            .with_context(|| format!("missing frame for sidebar text {expected:?}"))?;
        Ok(rect.1)
    };

    let assert_stable_order = |mounted: &Mounted, phase: &str| -> Result<()> {
        let newer_gen_y = text_y(mounted, "Newer General Thread")?;
        let older_gen_y = text_y(mounted, "Older General Thread")?;
        ensure!(
            newer_gen_y < older_gen_y,
            "[{phase}] General conversations must stay in created_at DESC order: newer_y={newer_gen_y}, older_y={older_gen_y}"
        );
        let newer_proj_y = text_y(mounted, "Newer Project Thread")?;
        let task_y = text_y(mounted, &long_task_title)?;
        let older_proj_y = text_y(mounted, "Older Project Thread")?;
        ensure!(
            newer_proj_y < task_y && task_y < older_proj_y,
            "[{phase}] Project conversations must stay in created_at DESC order: newer_y={newer_proj_y}, task_y={task_y}, older_y={older_proj_y}"
        );
        Ok(())
    };

    assert_stable_order(&mounted, "initial")?;

    // Incoming message / last_message_at bump on older threads must NOT reshuffle sidebar order.
    let bump_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.label.as_deref() == Some(RAIL_BUMP_OLDER_APPLY)).then_some(id)
        })
        .context("missing rail bump trigger")?;
    ensure!(
        core.component_event(bump_id, EventKind::Press, &EventPayload::None),
        "rail bump trigger did not handle press"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after older thread last_message_at bump")?;
    assert_stable_order(&mounted, "after-last-message-bump")?;

    // Hover the #77 Task conversation row and verify pinned 'Archive task' button stays inside rail bounds with 0px shift.
    let task_text_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == long_task_title).then_some(id))
        .context("missing rendered text node for #77 task conversation")?;
    let mut cur = mounted.nodes[&task_text_id].parent;
    let mut hover_row_id = None;
    while let Some(pid) = cur {
        if let Some(pnode) = mounted.nodes.get(&pid) {
            if pnode.events.contains(EventKind::MouseEnter) {
                hover_row_id = Some(pid);
                break;
            }
            cur = pnode.parent;
        } else {
            break;
        }
    }
    let hover_row_id =
        hover_row_id.context("missing MouseEnter outer row ancestor for #77 task conversation")?;
    let row_before = mounted
        .abs_rect(hover_row_id)
        .context("missing frame before hover for #77 task conversation")?;
    let text_before = mounted
        .abs_rect(task_text_id)
        .context("missing text frame before hover for #77 task conversation")?;

    let mouse = EventPayload::Mouse(nsh_core::MouseEvent::new(
        nsh_core::geometry::point(px(12.0), px(12.0)),
        nsh_core::geometry::point(px(row_before.0 + 12.0), px(row_before.1 + 12.0)),
        nsh_core::keymap::Modifiers::default(),
        None,
    ));
    ensure!(
        core.component_event(hover_row_id, EventKind::MouseEnter, &mouse),
        "task row did not handle MouseEnter"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after task row hover")?;

    let text_after = mounted
        .abs_rect(task_text_id)
        .context("missing text frame after hover for #77 task conversation")?;
    ensure!(
        (text_after.0 - text_before.0).abs() < 0.5 && (text_after.1 - text_before.1).abs() < 0.5,
        "hovering #77 task row shifted title geometry: before={text_before:?}, after={text_after:?}"
    );

    let archive_btn_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.label.as_deref() == Some("Archive task")).then_some(id))
        .context("missing pinned 'Archive task' button on #77 task row")?;
    let archive_btn_rect = mounted
        .abs_rect(archive_btn_id)
        .context("missing frame for 'Archive task' button")?;
    ensure!(
        archive_btn_rect.2 > 0.0
            && archive_btn_rect.0 >= sidebar_left
            && archive_btn_rect.0 + archive_btn_rect.2 <= sidebar_right + 1.0,
        "'Archive task' button rect {archive_btn_rect:?} escaped 240px sidebar [{sidebar_left}, {sidebar_right}]"
    );

    // Click 'Archive task' -> connected InFlightMutationKind::CardArchive removes #77 at t=0ms
    // while the RPC is still in-flight, and falls back selection to main thread on chats.
    ensure!(
        core.component_event(archive_btn_id, EventKind::Press, &EventPayload::None),
        "'Archive task' button did not handle press"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after clicking 'Archive task' (in-flight)")?;

    let req1 = rpc
        .0
        .lock()
        .unwrap()
        .pop_front()
        .context("clicking 'Archive task' must dispatch connected card.archive RPC")?;
    ensure!(
        req1.method == "card.archive" && req1.params["card_id"].as_str() == Some(task_card_id),
        "unexpected card.archive RPC params: method={}, params={}",
        req1.method,
        req1.params
    );

    ensure!(
        !mounted.has_text("#77") && !mounted.has_text(&long_task_title),
        "archived task #77 must disappear immediately from sidebar at t=0ms while RPC is in-flight"
    );
    let expected_fallback_state = format!("__sel:{MAIN_THREAD_ID}|page:chats");
    ensure!(
        mounted.has_text(&expected_fallback_state),
        "archiving selected task conversation must fall back to main thread on chats page at t=0ms (expected {expected_fallback_state:?})"
    );

    // Simulate card.archive RPC failure -> rolls back BOTH the #77 row AND chats.selected_thread.
    let _ = req1
        .response
        .send(Err(anyhow::anyhow!("simulated card.archive failure")));
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after card.archive RPC error rollback")?;

    ensure!(
        mounted.has_text("#77") && mounted.has_text(&long_task_title),
        "failed card.archive RPC must restore task #77 in the sidebar"
    );
    let expected_restored_state = format!("__sel:{task_thread_id}|page:chats");
    ensure!(
        mounted.has_text(&expected_restored_state),
        "failed card.archive RPC must roll back chats.selected_thread to task thread (expected {expected_restored_state:?})"
    );
    assert_stable_order(&mounted, "after-archive-error-rollback")?;

    // Second click -> connected optimistic archive -> RPC Ok handoff keeps #77 archived.
    let archive_btn_id_2 = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.label.as_deref() == Some("Archive task")).then_some(id))
        .context("missing 'Archive task' button after rollback")?;
    ensure!(
        core.component_event(archive_btn_id_2, EventKind::Press, &EventPayload::None),
        "'Archive task' button did not handle second press"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after second 'Archive task' press")?;

    let req2 = rpc
        .0
        .lock()
        .unwrap()
        .pop_front()
        .context("second 'Archive task' click must dispatch card.archive RPC")?;
    ensure!(
        !mounted.has_text("#77") && !mounted.has_text(&long_task_title),
        "archived task #77 must disappear immediately on second press"
    );
    let mut archived_card = fixture_card(
        task_card_id,
        PROJECT,
        77,
        &long_task_title,
        "develop",
        now_ms - 80_000,
    );
    archived_card.archived_at = Some(now_ms);
    archived_card.revision = 3;
    let _ = req2
        .response
        .send(Ok(serde_json::to_value(&archived_card)?));
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after card.archive RPC Ok completion")?;

    ensure!(
        !mounted.has_text("#77") && !mounted.has_text(&long_task_title),
        "archived task #77 must remain removed after card.archive RPC Ok"
    );
    ensure!(
        mounted.has_text(&expected_fallback_state),
        "selected thread must remain on main thread on chats page after card.archive RPC Ok"
    );
    let newer_proj_y = text_y(&mounted, "Newer Project Thread")?;
    let older_proj_y = text_y(&mounted, "Older Project Thread")?;
    ensure!(
        newer_proj_y < older_proj_y,
        "remaining project conversations must stay in created_at DESC order after task archive"
    );

    trace.record_actor(
        103,
        now_ms,
        "Rail",
        "stable-order-and-task-archive",
        json!({
            "sidebar_right": sidebar_right,
            "archive_btn_rect": [
                archive_btn_rect.0,
                archive_btn_rect.1,
                archive_btn_rect.2,
                archive_btn_rect.3,
            ],
            "fallback_state": expected_fallback_state,
            "restored_state": expected_restored_state,
        })
        .to_string(),
    );
    record_coverage_hit(RAIL_STABLE_ORDER_AND_TASK_ARCHIVE_COVERAGE);
    Ok(())
}

const REMOTE_SIDEBAR_PASSIVE_READ_COVERAGE: &str =
    "desktop_ui.remote_sidebar_task_passive_read_and_in_flight_guard_verified";
const REMOTE_DROP_READ_GUARD_TRIGGER: &str = "Drop Remote NotificationsRead InFlightGuard";
const REMOTE_RAII_MUTATING_GUARD_CHECK_TRIGGER: &str = "Verify Mutating InFlightGuard RAII Drop";

#[derive(Clone, PartialEq, Props)]
struct RemoteSidebarTaskPassiveReadProps {
    now_ms: Prop<u64>,
    rpc: Prop<RailArchiveRpcQueue>,
}

#[component]
fn RemoteSidebarTaskPassiveReadProbe(props: RemoteSidebarTaskPassiveReadProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let rpc = props.rpc.get_untracked();
    let remote_proj_id = "host::devpc::proj-remote";
    let remote_card_id = "host::devpc::card-remote-88";
    let remote_thread_id = "host::devpc::thread:card:card-remote-88";
    let remote_task_title = long_title_120("RemoteHostTaskPassiveReadClickabilityCheck-", 'R');

    let ui = Ui::with_clock(move || now_ms);
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(now_ms + 7),
        move |method, params, _| {
            let queue = rpc.0.clone();
            async move {
                if method == "card.archive" {
                    let (response, receive) = oneshot::channel();
                    queue.lock().unwrap().push_back(RailArchiveRpcRequest {
                        method,
                        params,
                        response,
                    });
                    receive.await?
                } else {
                    Ok(json!({ "ok": true }))
                }
            }
        },
    );
    ui.page.set("board".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![
        host("local", "Desktop", now_ms),
        host("devpc", "devpc", now_ms),
    ]);

    let mut snap = snapshot(now_ms);
    snap.projects.push(project(remote_proj_id, "Remote Repo"));
    snap.cards.push(fixture_card(
        remote_card_id,
        remote_proj_id,
        88,
        &remote_task_title,
        "develop",
        now_ms - 50_000,
    ));
    snap.chat_threads.push(ChatThreadSummary {
        id: remote_thread_id.into(),
        owner: ThreadOwner::Resource(ResourceRef::new(
            "card",
            remote_card_id,
            Some(remote_proj_id.into()),
        )),
        scope_id: Some(remote_proj_id.into()),
        bot_id: None,
        title: remote_task_title,
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms - 10_000,
        last_sequence: 2,
        last_read_sequence: 1,
        unread_count: 1,
        has_unread_error: false,
        last_error: None,
        last_preview: Some("Remote worker running".into()),
        active_acp_state: Some(canban_types::AcpSessionState::Running),
        active_orchestration: None,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms - 50_000,
    });
    ui.snapshot.set(snap);
    ui.chats.selected_thread.set(MAIN_THREAD_ID.into());

    // Simulate an in-flight passive NotificationsRead RPC (e.g. remote WAN RTT)
    // held by an RAII InFlightGuard on the remote task card.
    let read_guard = stored(Some(ui.begin_in_flight_guard(
        remote_card_id,
        canban_ui::presenter::InFlightMutationKind::NotificationsRead {
            project_id: remote_proj_id.into(),
            sequence: 2,
        },
    )));
    let raii_mutating_result = signal(String::from("pending"));

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .label(REMOTE_DROP_READ_GUARD_TRIGGER)
                .on_press(move |_: &()| {
                    // Drop the InFlightGuard WITHOUT calling .finish(...) to verify RAII cleanup.
                    let _ = read_guard.replace(None);
                }),
        )
        .child(
            view()
                .absolute()
                .label(REMOTE_RAII_MUTATING_GUARD_CHECK_TRIGGER)
                .on_press(move |_: &()| {
                    let sentinel_id = "host::devpc::card-raii-drop-check";
                    let guard = ui.begin_in_flight_guard(
                        sentinel_id,
                        canban_ui::presenter::InFlightMutationKind::CardArchive {
                            archived_at: now_ms,
                        },
                    );
                    let active_pending = ui.is_entity_pending_untracked(sentinel_id);
                    let active_mutating = ui.is_entity_mutating_untracked(sentinel_id);
                    drop(guard);
                    let after_pending = ui.is_entity_pending_untracked(sentinel_id);
                    let after_mutating = ui.is_entity_mutating_untracked(sentinel_id);
                    raii_mutating_result.set(format!(
                        "active={active_pending}/{active_mutating}|after={after_pending}/{after_mutating}"
                    ));
                }),
        )
        .child(view().absolute().child(canban_ui_kit::label(move || {
            format!(
                "__remote_state__:sel={}|page={}|pending={}|mutating={}|count={}|raii={}",
                ui.chats.selected_thread.get(),
                ui.page.get(),
                ui.is_entity_pending(remote_card_id),
                ui.is_entity_mutating(remote_card_id),
                ui.in_flight_mutation_count(),
                raii_mutating_result.get(),
            )
        })))
        .child(canban_ui::sidebar(ui))
}

pub(super) fn verify_remote_sidebar_task_passive_read_and_in_flight_guard(
    now_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    let remote_card_id = "host::devpc::card-remote-88";
    let remote_thread_id = "host::devpc::thread:card:card-remote-88";
    let remote_task_title = long_title_120("RemoteHostTaskPassiveReadClickabilityCheck-", 'R');
    ensure!(remote_task_title.len() == 120);

    let rpc = RailArchiveRpcQueue::default();
    let rpc_prop = rpc.clone();

    let (mut core, mut mounted, clock) = MountedProbeSession::mount(
        1440.,
        1800.,
        now_ms,
        &Root::new::<RemoteSidebarTaskPassiveReadProbe>(move || {
            RemoteSidebarTaskPassiveReadProps {
                now_ms: now_ms.into(),
                rpc: rpc_prop.clone().into(),
            }
        }),
        "initial mount of RemoteSidebarTaskPassiveReadProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

    let sidebar_width = canban_ui::rail::WORKSPACE_SIDEBAR_WIDTH;
    let sidebar_rect = mounted
        .nodes
        .keys()
        .filter_map(|&id| mounted.abs_rect(id))
        .find(|&(_, _, w, h)| (w - sidebar_width).abs() < 0.5 && h > 100.0)
        .context("could not locate 240px workspace sidebar frame in remote task probe")?;
    let sidebar_left = sidebar_rect.0;
    let sidebar_right = sidebar_rect.0 + sidebar_rect.2;

    // 1. Passive NotificationsRead is in flight: pending=true, mutating=false, count=1.
    let initial_state = format!(
        "__remote_state__:sel={MAIN_THREAD_ID}|page=board|pending=true|mutating=false|count=1|raii=pending"
    );
    ensure!(
        mounted.has_text(&initial_state),
        "expected remote card NotificationsRead in-flight state {initial_state:?}"
    );

    // 2. Locate the remote Task row (#88) and verify its press_target is NOT disabled and NOT dimmed.
    let task_text_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == remote_task_title).then_some(id))
        .context("missing rendered text node for remote #88 task conversation")?;
    let mut press_row_id = None;
    let mut hover_row_id = None;
    let mut cur = mounted.nodes[&task_text_id].parent;
    while let Some(pid) = cur {
        if let Some(pnode) = mounted.nodes.get(&pid) {
            if press_row_id.is_none() && pnode.events.contains(EventKind::Press) {
                press_row_id = Some(pid);
            }
            if hover_row_id.is_none() && pnode.events.contains(EventKind::MouseEnter) {
                hover_row_id = Some(pid);
            }
            if let Some(op) = pnode.opacity {
                ensure!(
                    op >= 0.99,
                    "remote task row ancestor {pid:?} must NOT be dimmed while NotificationsRead is in flight (opacity={op})"
                );
            }
            if press_row_id.is_some() && hover_row_id.is_some() {
                break;
            }
            cur = pnode.parent;
        } else {
            break;
        }
    }
    let press_row_id =
        press_row_id.context("missing Press target ancestor for remote #88 task conversation")?;
    let _hover_row_id =
        hover_row_id.context("missing MouseEnter outer row ancestor for remote #88 task")?;
    ensure!(
        !mounted.nodes[&press_row_id].disabled,
        "remote task row press_target must NOT be disabled while NotificationsRead is in flight"
    );

    // 3. Clicking the remote Task row while NotificationsRead is in flight dispatches open_thread
    //    and switches selected_thread to the remote Task thread + page == "chats".
    ensure!(
        core.component_event(press_row_id, EventKind::Press, &EventPayload::None),
        "remote task row press_target did not handle Press while NotificationsRead is in flight"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after clicking remote task row during NotificationsRead")?;

    let opened_state = format!(
        "__remote_state__:sel={remote_thread_id}|page=chats|pending=true|mutating=false|count=1|raii=pending"
    );
    ensure!(
        mounted.has_text(&opened_state),
        "clicking remote task row while NotificationsRead is in flight must open remote thread on chats page (expected {opened_state:?})"
    );

    // 4. Hovering the remote Task row while NotificationsRead is in flight still reveals
    //    'Archive task' inside 240px rail bounds with 0px text shift.
    let task_text_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == remote_task_title).then_some(id))
        .context("missing rendered text node for remote #88 task after selection")?;
    let mut cur = mounted.nodes[&task_text_id].parent;
    let mut hover_row_id = None;
    while let Some(pid) = cur {
        if let Some(pnode) = mounted.nodes.get(&pid) {
            if pnode.events.contains(EventKind::MouseEnter) {
                hover_row_id = Some(pid);
                break;
            }
            cur = pnode.parent;
        } else {
            break;
        }
    }
    let hover_row_id =
        hover_row_id.context("missing MouseEnter outer row ancestor for remote #88 after click")?;
    let row_before = mounted
        .abs_rect(hover_row_id)
        .context("missing frame before hover for remote #88 task")?;
    let text_before = mounted
        .abs_rect(task_text_id)
        .context("missing text frame before hover for remote #88 task")?;

    let mouse = EventPayload::Mouse(nsh_core::MouseEvent::new(
        nsh_core::geometry::point(px(12.0), px(12.0)),
        nsh_core::geometry::point(px(row_before.0 + 12.0), px(row_before.1 + 12.0)),
        nsh_core::keymap::Modifiers::default(),
        None,
    ));
    ensure!(
        core.component_event(hover_row_id, EventKind::MouseEnter, &mouse),
        "remote task row did not handle MouseEnter while NotificationsRead is in flight"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after remote task row hover")?;

    let text_after = mounted
        .abs_rect(task_text_id)
        .context("missing text frame after hover for remote #88 task")?;
    ensure!(
        (text_after.0 - text_before.0).abs() < 0.5 && (text_after.1 - text_before.1).abs() < 0.5,
        "hovering remote #88 task row shifted title geometry: before={text_before:?}, after={text_after:?}"
    );

    let is_descendant_of = |mounted: &Mounted, mut id: NodeId, ancestor: NodeId| -> bool {
        while let Some(pid) = mounted.nodes.get(&id).and_then(|n| n.parent) {
            if pid == ancestor {
                return true;
            }
            id = pid;
        }
        false
    };
    let archive_btn_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.label.as_deref() == Some("Archive task")
                && is_descendant_of(&mounted, id, hover_row_id))
            .then_some(id)
        })
        .context("missing pinned 'Archive task' button on remote #88 task row")?;
    ensure!(
        !mounted.nodes[&archive_btn_id].disabled,
        "'Archive task' button must NOT be disabled while only NotificationsRead is in flight"
    );
    let archive_btn_rect = mounted
        .abs_rect(archive_btn_id)
        .context("missing frame for remote 'Archive task' button")?;
    ensure!(
        archive_btn_rect.2 > 0.0
            && archive_btn_rect.0 >= sidebar_left
            && archive_btn_rect.0 + archive_btn_rect.2 <= sidebar_right + 1.0,
        "remote 'Archive task' button rect {archive_btn_rect:?} escaped 240px sidebar [{sidebar_left}, {sidebar_right}]"
    );

    // 5. Clicking 'Archive task' while NotificationsRead is in flight is NOT dropped:
    //    it dispatches card.archive and optimistically removes #88 at t=0ms.
    ensure!(
        core.component_event(archive_btn_id, EventKind::Press, &EventPayload::None),
        "remote 'Archive task' button did not handle Press while NotificationsRead is in flight"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after clicking remote 'Archive task' during NotificationsRead")?;

    let req = rpc
        .0
        .lock()
        .unwrap()
        .pop_front()
        .context("clicking remote 'Archive task' while NotificationsRead is in flight must dispatch card.archive RPC")?;
    ensure!(
        req.method == "card.archive" && req.params["card_id"].as_str() == Some(remote_card_id),
        "unexpected remote card.archive RPC params: method={}, params={}",
        req.method,
        req.params
    );
    ensure!(
        !mounted.has_text("#88") && !mounted.has_text(&remote_task_title),
        "remote task #88 must disappear immediately from sidebar at t=0ms while card.archive is in flight"
    );

    // Finish card.archive RPC Ok so only the passive NotificationsRead guard remains.
    let mut archived_card = fixture_card(
        remote_card_id,
        "host::devpc::proj-remote",
        88,
        &remote_task_title,
        "develop",
        now_ms - 50_000,
    );
    archived_card.archived_at = Some(now_ms);
    archived_card.revision = 3;
    let _ = req.response.send(Ok(serde_json::to_value(&archived_card)?));
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after remote card.archive RPC Ok completion")?;
    ensure!(
        !mounted.has_text("#88") && !mounted.has_text(&remote_task_title),
        "remote task #88 must remain removed after card.archive RPC Ok"
    );

    // 6. Verify InFlightGuard RAII drop releases both passive and mutating entries without .finish().
    let drop_read_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.label.as_deref() == Some(REMOTE_DROP_READ_GUARD_TRIGGER)).then_some(id)
        })
        .context("missing REMOTE_DROP_READ_GUARD_TRIGGER")?;
    ensure!(
        core.component_event(drop_read_id, EventKind::Press, &EventPayload::None),
        "REMOTE_DROP_READ_GUARD_TRIGGER did not handle Press"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after dropping NotificationsRead InFlightGuard")?;
    ensure!(
        mounted.nodes.values().any(|n| n
            .text
            .contains("pending=false|mutating=false|count=0|raii=pending")),
        "dropping NotificationsRead InFlightGuard without .finish() must immediately clear in_flight_entities and count"
    );

    let raii_mut_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.label.as_deref() == Some(REMOTE_RAII_MUTATING_GUARD_CHECK_TRIGGER)).then_some(id)
        })
        .context("missing REMOTE_RAII_MUTATING_GUARD_CHECK_TRIGGER")?;
    ensure!(
        core.component_event(raii_mut_id, EventKind::Press, &EventPayload::None),
        "REMOTE_RAII_MUTATING_GUARD_CHECK_TRIGGER did not handle Press"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after verifying mutating InFlightGuard RAII drop")?;
    ensure!(
        mounted.nodes.values().any(|n| n
            .text
            .contains("count=0|raii=active=true/true|after=false/false")),
        "dropping mutating InFlightGuard without .finish() must immediately clear both in_flight_entities and in_flight_mutating_entities"
    );

    trace.record_actor(
        103,
        now_ms,
        "Rail",
        "remote-task-passive-read-and-in-flight-guard",
        json!({
            "remote_card_id": remote_card_id,
            "remote_thread_id": remote_thread_id,
            "archive_btn_rect": [
                archive_btn_rect.0,
                archive_btn_rect.1,
                archive_btn_rect.2,
                archive_btn_rect.3,
            ],
        })
        .to_string(),
    );
    record_coverage_hit(REMOTE_SIDEBAR_PASSIVE_READ_COVERAGE);
    Ok(())
}

const BRANCH_DIFF_SUMMARY_COVERAGE: &str = "desktop_ui.branch_diff_summary_verified";

const DIFF_WB_INSPECT: &str = "Inspect branch diff workbench state";
const DIFF_FOCUS_CHECK: &str = "Verify section-prefixed focus_file";

#[derive(Clone, PartialEq, Props)]
struct BranchDiffSummaryProps {
    now_ms: Prop<u64>,
}

#[component]
fn BranchDiffSummaryProbe(props: BranchDiffSummaryProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    let wb_status = signal(String::new());
    let focus_status = signal(String::new());
    ui.page.set("chats".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);
    ui.snapshot.set(snapshot(now_ms));
    ui.chats.selected_thread.set(MAIN_THREAD_ID.into());

    let diff_files = vec![
        DiffFileStat {
            path: "crates/very/deeply/nested/workspace/architecture/components/handlers/new_transport_handler.rs".into(),
            insertions: 48,
            deletions: 0,
        },
        DiffFileStat {
            path: "crates/ui/src/chats/view.rs".into(),
            insertions: 35,
            deletions: 12,
        },
        DiffFileStat {
            path: "crates/ui/src/legacy/old_diff_strip.rs".into(),
            insertions: 0,
            deletions: 18,
        },
        DiffFileStat {
            path: "crates/ui/src/mobile/chats.rs".into(),
            insertions: 24,
            deletions: 4,
        },
        DiffFileStat {
            path: "crates/ui/src/files/sidebar.rs".into(),
            insertions: 15,
            deletions: 2,
        },
        DiffFileStat {
            path: "crates/ui/src/chats/diff_summary.rs".into(),
            insertions: 12,
            deletions: 0,
        },
        DiffFileStat {
            path: "crates/sim/src/scenarios/ui_hover_stability.rs".into(),
            insertions: 8,
            deletions: 2,
        },
    ];

    ui.chats.threads.update(|map| {
        map.insert(
            MAIN_THREAD_ID.into(),
            chats::state::ThreadMessagesState {
                messages: vec![ChatMessage {
                    id: "diff-summary-msg-1".into(),
                    thread_id: MAIN_THREAD_ID.into(),
                    sequence: 1,
                    client_request_key: None,
                    sender_kind: ChatSenderKind::Agent,
                    sender_id: MAIN_BOT_ID.into(),
                    profile_id: None,
                    external_sender: None,
                    parts: vec![ChatContentPart::DiffSummary {
                        summary: "feat/branch-diff-ui-compact-strip-and-semantic-file-ledger-with-very-long-summary-title-for-truncation-check".into(),
                        files_changed: 7,
                        insertions: 142,
                        deletions: 38,
                        files: diff_files,
                    }],
                    status: ChatMessageStatus::Completed,
                    created_at: now_ms - 1_000,
                    updated_at: now_ms - 1_000,
                }],
                loading: false,
                initialized: true,
                highwater_sequence: 1,
                has_more_before: false,
                loading_older: false,
                history_expanded: false,
                error: String::new(),
            },
        );
    });

    view()
        .w(px(640.))
        .h(px(900.))
        .child(
            view()
                .absolute()
                .label(DIFF_WB_INSPECT)
                .on_press(move |_: &()| {
                    let open = canban_ui::files::sidebar::is_open(ui);
                    let tab = canban_ui::files::sidebar::active_tab(ui);
                    let file = canban_ui::files::sidebar::pending_diff_file(ui).unwrap_or_default();
                    wb_status.set(format!("__wb__:open={open}:tab={tab:?}:file={file}"));
                })
                .child(text(move || wb_status.get()).text_size(px(1.))),
        )
        .child(
            view()
                .absolute()
                .label(DIFF_FOCUS_CHECK)
                .on_press(move |_: &()| {
                    let section_files: Vec<Value> = (0..5)
                        .map(|i| {
                            json!({
                                "section": "unstaged",
                                "filename": format!("crates/ui/src/dummy_{i}.rs"),
                                "status": "modified"
                            })
                        })
                        .chain(std::iter::once(json!({
                            "section": "staged",
                            "filename": "crates/ui/src/chats/view.rs",
                            "status": "modified"
                        })))
                        .collect();
                    ui.review_state
                        .compare_data
                        .set(json!({ "files": section_files }));
                    ui.review_state.visible_file_limit.set(4);
                    ui.review_state.collapsed_files.update(|set| {
                        set.insert("staged\0crates/ui/src/chats/view.rs".into());
                    });
                    review::focus_file(ui, "crates/ui/src/chats/view.rs".into());
                    let sel = ui.review_state.selected_file.get_untracked();
                    let still_collapsed = ui
                        .review_state
                        .collapsed_files
                        .with_untracked(|s| s.contains("staged\0crates/ui/src/chats/view.rs"));
                    let limit = ui.review_state.visible_file_limit.get_untracked();
                    focus_status.set(format!(
                        "__focus__:sel={sel}:collapsed={still_collapsed}:limit={limit}"
                    ));
                })
                .child(text(move || focus_status.get()).text_size(px(1.))),
        )
        .child(chats::screen(ui))
}

fn find_pressable_ancestor(mounted: &Mounted, start: NodeId) -> Option<NodeId> {
    let mut cur = Some(start);
    while let Some(id) = cur {
        let node = mounted.nodes.get(&id)?;
        if node.events.contains(EventKind::Press) {
            return Some(id);
        }
        cur = node.parent;
    }
    None
}

pub(super) fn verify_branch_diff_summary_geometry(
    now_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    let chat_width = 640.0_f32;
    let chat_left = 0.0_f32;
    let chat_right = chat_width;

    let (mut core, mut mounted, clock) = MountedProbeSession::mount(
        chat_width,
        900.,
        now_ms,
        &Root::new::<BranchDiffSummaryProbe>(move || BranchDiffSummaryProps {
            now_ms: now_ms.into(),
        }),
        "initial mount of BranchDiffSummaryProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

    let check_bounded = |mounted: &Mounted,
                         id: NodeId,
                         what: &str|
     -> Result<(f32, f32, f32, f32)> {
        let rect = mounted
            .abs_rect(id)
            .with_context(|| format!("missing frame for {what} ({id})"))?;
        ensure!(
            rect.2 > 0.0,
            "{what} ({id}) has non-positive width {}",
            rect.2
        );
        ensure!(
            rect.0 >= chat_left && rect.0 + rect.2 <= chat_right + 1.0,
            "{what} ({id}) rect x={}..{} escaped bounded chat column [{chat_left}, {chat_right}]",
            rect.0,
            rect.0 + rect.2
        );
        Ok(rect)
    };

    // 1. Default collapsed state: compact strip visible, file rows hidden, zero horizontal overflow.
    let toggle_text_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "7 files ▸").then_some(id))
        .context("missing collapsed '7 files ▸' toggle on DiffSummary strip")?;
    let toggle_rect = check_bounded(&mounted, toggle_text_id, "collapsed files toggle")?;

    let open_diff_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "Open Diff").then_some(id))
        .context("missing 'Open Diff' button on DiffSummary strip")?;
    let open_diff_rect = check_bounded(&mounted, open_diff_id, "Open Diff button")?;

    let ins_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "+142").then_some(id))
        .context("missing '+142' stat on DiffSummary strip")?;
    let _ = check_bounded(&mounted, ins_id, "header +142 stat")?;

    let del_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "-38").then_some(id))
        .context("missing '-38' stat on DiffSummary strip")?;
    let _ = check_bounded(&mounted, del_id, "header -38 stat")?;

    // Compact strip height must stay single-row compact when collapsed.
    let toggle_press_id = find_pressable_ancestor(&mounted, toggle_text_id)
        .context("missing pressable ancestor for '7 files ▸'")?;
    let collapsed_strip_h = toggle_rect.3.max(open_diff_rect.3);
    ensure!(
        collapsed_strip_h <= 44.0,
        "collapsed DiffSummary strip control height {collapsed_strip_h} exceeded compact bound"
    );
    for hidden_file in [
        "new_transport_handler.rs",
        "view.rs",
        "old_diff_strip.rs",
        "diff_summary.rs",
        "Show 2 more files ▸",
    ] {
        ensure!(
            !mounted.nodes.values().any(|node| node.text == hidden_file),
            "DiffSummary must hide '{hidden_file}' by default when collapsed"
        );
    }

    // 2. Click toggle -> expands Semantic File Ledger (first 5 files + Show 2 more files ▸).
    ensure!(
        core.component_event(toggle_press_id, EventKind::Press, &EventPayload::None),
        "DiffSummary expand toggle did not handle Press"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after expanding DiffSummary")?;

    let expanded_toggle_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "7 files ▾").then_some(id))
        .context("missing expanded '7 files ▾' toggle after click")?;
    let _ = check_bounded(&mounted, expanded_toggle_id, "expanded files toggle")?;

    for (file_name, ins_text, del_text) in [
        ("new_transport_handler.rs", "+48", "-0"),
        ("view.rs", "+35", "-12"),
        ("old_diff_strip.rs", "+0", "-18"),
        ("chats.rs", "+24", "-4"),
        ("sidebar.rs", "+15", "-2"),
    ] {
        let name_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, node)| (node.text == file_name).then_some(id))
            .with_context(|| format!("missing expanded file row '{file_name}'"))?;
        let _ = check_bounded(&mounted, name_id, file_name)?;

        let ins_node = mounted
            .nodes
            .iter()
            .find_map(|(&id, node)| (node.text == ins_text).then_some(id))
            .with_context(|| format!("missing '{ins_text}' for '{file_name}'"))?;
        let _ = check_bounded(&mounted, ins_node, ins_text)?;

        let del_node = mounted
            .nodes
            .iter()
            .find_map(|(&id, node)| (node.text == del_text).then_some(id))
            .with_context(|| format!("missing '{del_text}' for '{file_name}'"))?;
        let _ = check_bounded(&mounted, del_node, del_text)?;
    }

    for hidden_extra in ["diff_summary.rs", "ui_hover_stability.rs"] {
        ensure!(
            !mounted.nodes.values().any(|node| node.text == hidden_extra),
            "file '{hidden_extra}' must stay hidden before clicking 'Show 2 more files ▸'"
        );
    }

    let show_more_text_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "Show 2 more files ▸").then_some(id))
        .context("missing 'Show 2 more files ▸' row in expanded DiffSummary")?;
    let _ = check_bounded(&mounted, show_more_text_id, "Show 2 more files row")?;
    let show_more_press_id = find_pressable_ancestor(&mounted, show_more_text_id)
        .context("missing pressable ancestor for 'Show 2 more files ▸'")?;

    // 3. Click 'Show 2 more files ▸' -> reveals remaining 2 files.
    ensure!(
        core.component_event(show_more_press_id, EventKind::Press, &EventPayload::None),
        "'Show 2 more files ▸' row did not handle Press"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after clicking Show 2 more files")?;

    for extra_file in ["diff_summary.rs", "ui_hover_stability.rs"] {
        let id = mounted
            .nodes
            .iter()
            .find_map(|(&id, node)| (node.text == extra_file).then_some(id))
            .with_context(|| format!("missing revealed file '{extra_file}' after Show more"))?;
        let _ = check_bounded(&mounted, id, extra_file)?;
    }
    ensure!(
        !mounted
            .nodes
            .values()
            .any(|node| node.text == "Show 2 more files ▸"),
        "'Show 2 more files ▸' row must disappear once all files are shown"
    );

    // 3b. Click a file row ('view.rs') -> opens Right Workbench Diff targeting that file.
    let wb_inspect_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.label.as_deref() == Some(DIFF_WB_INSPECT)).then_some(id))
        .context("missing DIFF_WB_INSPECT probe node")?;
    let focus_check_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.label.as_deref() == Some(DIFF_FOCUS_CHECK)).then_some(id))
        .context("missing DIFF_FOCUS_CHECK probe node")?;

    let view_rs_text_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "view.rs").then_some(id))
        .context("missing 'view.rs' row before clicking to open Diff")?;
    let view_rs_press_id = find_pressable_ancestor(&mounted, view_rs_text_id)
        .context("missing pressable ancestor for 'view.rs' file row")?;
    ensure!(
        core.component_event(view_rs_press_id, EventKind::Press, &EventPayload::None),
        "'view.rs' file row did not handle Press"
    );
    ensure!(
        core.component_event(wb_inspect_id, EventKind::Press, &EventPayload::None),
        "DIFF_WB_INSPECT probe did not handle Press"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after clicking 'view.rs' file row")?;

    ensure!(
        mounted
            .nodes
            .values()
            .any(|node| node.text == "__wb__:open=true:tab=Diff:file=crates/ui/src/chats/view.rs"),
        "clicking 'view.rs' row must open Workbench Diff with pending file 'crates/ui/src/chats/view.rs'"
    );

    // Clicking 'Open Diff' clears any stale pending file target.
    let open_diff_now_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "Open Diff").then_some(id))
        .context("missing 'Open Diff' button before clear check")?;
    let open_diff_press_id = find_pressable_ancestor(&mounted, open_diff_now_id)
        .context("missing pressable ancestor for 'Open Diff' button")?;
    ensure!(
        core.component_event(open_diff_press_id, EventKind::Press, &EventPayload::None),
        "'Open Diff' button did not handle Press"
    );
    ensure!(
        core.component_event(wb_inspect_id, EventKind::Press, &EventPayload::None),
        "DIFF_WB_INSPECT probe did not handle Press after Open Diff"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after clicking 'Open Diff'")?;
    ensure!(
        mounted
            .nodes
            .values()
            .any(|node| node.text == "__wb__:open=true:tab=Diff:file="),
        "clicking 'Open Diff' must clear any previous pending file focus target"
    );

    // Verify review::focus_file resolves raw DiffFileStat path to section-prefixed HEAD..UNCOMMITTED file_key,
    // uncollapses it, and bumps visible_file_limit beyond the default 4.
    ensure!(
        core.component_event(focus_check_id, EventKind::Press, &EventPayload::None),
        "DIFF_FOCUS_CHECK probe did not handle Press"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after DIFF_FOCUS_CHECK")?;
    ensure!(
        mounted.nodes.values().any(|node| {
            node.text == "__focus__:sel=staged\0crates/ui/src/chats/view.rs:collapsed=false:limit=6"
        }),
        "review::focus_file must resolve raw path to section-prefixed file_key, uncollapse it, and bump visible_file_limit to 6"
    );

    // 4. Click toggle again -> collapses cleanly.
    let collapse_text_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "7 files ▾").then_some(id))
        .context("missing '7 files ▾' toggle before collapse")?;
    let collapse_press_id = find_pressable_ancestor(&mounted, collapse_text_id)
        .context("missing pressable ancestor for '7 files ▾'")?;
    ensure!(
        core.component_event(collapse_press_id, EventKind::Press, &EventPayload::None),
        "DiffSummary collapse toggle did not handle Press"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after collapsing DiffSummary")?;

    ensure!(
        mounted.nodes.values().any(|node| node.text == "7 files ▸"),
        "DiffSummary toggle must return to '7 files ▸' after collapse"
    );
    for hidden_file in [
        "new_transport_handler.rs",
        "view.rs",
        "diff_summary.rs",
        "ui_hover_stability.rs",
    ] {
        ensure!(
            !mounted.nodes.values().any(|node| node.text == hidden_file),
            "file '{hidden_file}' must be hidden again after collapsing DiffSummary"
        );
    }

    trace.record_actor(
        103,
        now_ms,
        "Chats",
        "branch_diff_summary_verified",
        json!({
            "chat_right": chat_right,
            "toggle_right": toggle_rect.0 + toggle_rect.2,
            "open_diff_right": open_diff_rect.0 + open_diff_rect.2,
            "collapsed_strip_h": collapsed_strip_h,
        })
        .to_string(),
    );
    record_coverage_hit(BRANCH_DIFF_SUMMARY_COVERAGE);
    Ok(())
}

const WORKBENCH_DIFF_STATUS_AND_ICONS_COVERAGE: &str =
    "desktop_ui.workbench_diff_status_and_icons_verified";

const LONG_DIFF_LINE: &str = "pub fn execute_deterministic_workbench_diff_horizontal_scroll_verification_with_extremely_long_identifier_name_that_exceeds_380px_narrow_right_workbench_viewport_width() -> bool { true }";

#[derive(Clone, PartialEq, Props)]
struct WorkbenchNarrowProps {
    now_ms: Prop<u64>,
}

#[component]
fn WorkbenchNarrowProbe(props: WorkbenchNarrowProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    ui.page.set("board".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);
    let mut snap = snapshot(now_ms);
    snap.terminal_contexts.push(fixture!({
        "terminal_id": "active-terminal",
        "core_id": "sim-core",
        "terminal": "active-terminal",
        "cwd": "/sim/desktop",
        "directory_root": "/sim/desktop",
        "project_id": PROJECT,
        "card_id": null,
        "branch": "main",
        "dirty": true,
        "ahead": 2,
        "behind": 1,
        "git": {
            "root": "/sim/desktop",
            "sync": "ready"
        }
    }));
    ui.snapshot.set(snap);
    ui.review.set(Some(fixture!({
        "card_id": CARD,
        "revision": 2,
        "target_branch": "main",
        "target_head": "base",
        "card_head": "head",
        "source_branch": "worker-changes",
        "worktree": "/sim/desktop-review",
        "files": ["crates/ui/src/files/very_long_workbench_diff_file_name.rs"],
        "patch": format!(
            "diff --git a/crates/ui/src/files/very_long_workbench_diff_file_name.rs b/crates/ui/src/files/very_long_workbench_diff_file_name.rs\n--- a/crates/ui/src/files/very_long_workbench_diff_file_name.rs\n+++ b/crates/ui/src/files/very_long_workbench_diff_file_name.rs\n@@ -1 +1 @@\n-fn old_fn() -> bool {{ false }}\n+{LONG_DIFF_LINE}\n"
        ),
        "truncated": false,
        "dirty": false,
        "conflicts": [],
        "token": "review-token",
        "merge_allowed": true,
    })));
    canban_ui::files::sidebar::open_tab(ui, canban_ui::files::sidebar::WorkbenchTab::Board);

    view()
        .w(px(380.))
        .h(px(900.))
        .overflow_hidden()
        .child(canban_ui::files::sidebar::workbench_panel(ui))
}

pub(super) fn verify_workbench_diff_status_and_icons(
    now_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    let wb_width = 380.0_f32;
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_with_layout(
        wb_width,
        900.,
        now_ms,
        &Root::new::<WorkbenchNarrowProbe>(move || WorkbenchNarrowProps {
            now_ms: now_ms.into(),
        }),
        "initial mount of WorkbenchNarrowProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

    let check_bounded =
        |mounted: &Mounted, id: NodeId, what: &str| -> Result<(f32, f32, f32, f32)> {
            let rect = mounted
                .abs_rect(id)
                .with_context(|| format!("missing frame for {what} ({id})"))?;
            ensure!(
                rect.2 > 0.0 && rect.3 > 0.0,
                "{what} ({id}) collapsed to non-positive size {}x{}",
                rect.2,
                rect.3
            );
            ensure!(
                rect.0 >= -1.0 && rect.0 + rect.2 <= wb_width + 1.0,
                "{what} ({id}) rect x={}..{} escaped 380px Right Workbench",
                rect.0,
                rect.0 + rect.2
            );
            Ok(rect)
        };

    // 1. Tasks tab: icon-only Full Board & Branch Sync buttons (zero text buttons) + status icons.
    ensure!(
        !mounted.has_text("Full Board") && !mounted.has_text("Full board"),
        "Tasks tab must not render a 'Full board' text button"
    );
    ensure!(
        !mounted.has_text("Sync"),
        "Tasks tab must not render a 'Sync' text button"
    );

    let full_board_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.label.as_deref() == Some("Open full board")).then_some(id))
        .context("missing icon-only 'Open full board' button in Tasks tab")?;
    let full_board_rect = check_bounded(&mounted, full_board_id, "Open full board icon button")?;

    // Task live status icons (Running & Review) present with tooltips/a11y labels and NO text badges.
    ensure!(
        !mounted.has_text("Running") && !mounted.has_text("develop"),
        "Tasks list rows must use compact status icons instead of text badges"
    );
    let running_icon_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.label.as_deref() == Some("Running")).then_some(id))
        .context("missing compact 'Running' status icon in Tasks list")?;
    let _ = check_bounded(&mounted, running_icon_id, "Running task status icon")?;

    let review_icon_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.label.as_deref() == Some("Review · Review required")).then_some(id)
        })
        .context("missing compact 'Review · Review required' status icon in Tasks list")?;
    let _ = check_bounded(&mounted, review_icon_id, "Review task status icon")?;

    // 2. Switch to Diff tab at 380px -> verify Branch Sync (`main`, `↑2 ↓1`), narrow toolbar controls, & long diff line.
    let diff_tab_text_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "Diff").then_some(id))
        .context("missing 'Diff' segment tab in Workbench header")?;
    let diff_tab_press = find_pressable_ancestor(&mounted, diff_tab_text_id)
        .context("missing pressable ancestor for 'Diff' tab")?;
    ensure!(
        core.component_event(diff_tab_press, EventKind::Press, &EventPayload::None),
        "'Diff' tab did not handle Press"
    );
    mounted
        .pump_with_layout(&mut core, &clock)
        .context("pump after switching Workbench to Diff tab")?;

    let sync_btn_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            node.label
                .as_deref()
                .is_some_and(|l| l.contains("main") && l.contains("Sync"))
                .then_some(id)
        })
        .context("missing icon-only Branch Sync button in Diff tab ribbon")?;
    let sync_btn_rect = check_bounded(&mounted, sync_btn_id, "Branch Sync icon button")?;

    let ahead_behind_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "↑2 ↓1").then_some(id))
        .context("missing compact '↑2 ↓1' tabular badge beside Branch Sync icon")?;
    let _ = check_bounded(&mounted, ahead_behind_id, "Branch Sync ↑2 ↓1 badge")?;

    for (label_name, desc) in [
        ("Toggle changed files", "Diff compact toolbar Files toggle"),
        ("Compare refs", "Diff compact toolbar Compare toggle"),
        (
            "Refresh Git refs, log & diff",
            "Diff compact toolbar Refresh button",
        ),
    ] {
        let ctrl_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, node)| (node.label.as_deref() == Some(label_name)).then_some(id))
            .with_context(|| format!("missing {desc} ('{label_name}') in narrow Diff tab"))?;
        let _ = check_bounded(&mounted, ctrl_id, desc)?;
    }

    let diff_scroll_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.label.as_deref() == Some("Git diff code")).then_some(id))
        .context("missing 'Git diff code' scroll container in narrow Diff tab")?;
    let diff_scroll_rect = check_bounded(&mounted, diff_scroll_id, "Git diff code viewport")?;
    ensure!(
        diff_scroll_rect.2 >= 340.0,
        "Diff code viewport width {} was squeezed by sidebars inside 380px Right Workbench",
        diff_scroll_rect.2
    );

    let expected_long_line = format!("+ {LONG_DIFF_LINE}");
    let long_line_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == expected_long_line).then_some(id))
        .context("missing long diff line in narrow Workbench Diff tab")?;
    let long_line_rect = mounted
        .abs_rect(long_line_id)
        .context("missing frame for long diff line")?;
    ensure!(
        long_line_rect.2 > wb_width,
        "long diff line width {} should exceed 380px inside horizontal scroll container instead of clipping/squashing",
        long_line_rect.2
    );

    // 3. Switch back to Tasks tab (keep-alive) and click a Task row -> embedded Task detail header shows status icon bounded in 380px.
    let tasks_tab_text_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "Tasks").then_some(id))
        .context("missing 'Tasks' segment tab in Workbench header")?;
    let tasks_tab_press = find_pressable_ancestor(&mounted, tasks_tab_text_id)
        .context("missing pressable ancestor for 'Tasks' tab")?;
    ensure!(
        core.component_event(tasks_tab_press, EventKind::Press, &EventPayload::None),
        "'Tasks' tab did not handle Press"
    );
    mounted
        .pump_with_layout(&mut core, &clock)
        .context("pump after switching Workbench back to Tasks tab")?;

    let review_title_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "Review worker changes").then_some(id))
        .context("missing 'Review worker changes' row in Tasks list")?;
    let review_row_press = find_pressable_ancestor(&mounted, review_title_id)
        .context("missing pressable ancestor for 'Review worker changes' row")?;
    ensure!(
        core.component_event(review_row_press, EventKind::Press, &EventPayload::None),
        "Task row did not handle Press"
    );
    mounted
        .pump_with_layout(&mut core, &clock)
        .context("pump after opening embedded Task detail")?;

    let detail_status_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.label.as_deref() == Some("Review · Review required")).then_some(id)
        })
        .context("missing compact status icon in embedded Task detail header")?;
    let _ = check_bounded(
        &mounted,
        detail_status_id,
        "Embedded Task detail status icon",
    )?;

    trace.record_actor(
        104,
        now_ms,
        "Workbench",
        "workbench_diff_status_and_icons_verified",
        json!({
            "wb_width": wb_width,
            "full_board_right": full_board_rect.0 + full_board_rect.2,
            "sync_btn_right": sync_btn_rect.0 + sync_btn_rect.2,
            "diff_viewport_w": diff_scroll_rect.2,
            "long_line_w": long_line_rect.2,
        })
        .to_string(),
    );
    record_coverage_hit(WORKBENCH_DIFF_STATUS_AND_ICONS_COVERAGE);
    Ok(())
}

const RAIL_SINGLE_SLOT_STATUS_COVERAGE: &str =
    "desktop_ui.rail_single_slot_status_indicators_verified";
const RAIL_STATUS_SEND_STREAMING_DELTA: &str = "__sim_rail_status_send_streaming_delta";
const RAIL_STATUS_SETTLE_COMPLETED_DELTA: &str = "__sim_rail_status_settle_completed_delta";

#[derive(Clone, PartialEq, Props)]
struct RailStatusProbeProps {
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    rpc: Prop<RailArchiveRpcQueue>,
}

#[component]
fn RailStatusIndicatorProbe(props: RailStatusProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let rpc = props.rpc.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(now_ms),
        move |method, params, _| {
            let queue = rpc.0.clone();
            async move {
                if method == "chat.messages.list" {
                    let tid = params["thread_id"].as_str().unwrap_or_default().to_owned();
                    let status = if tid == "thread:conv:failed" {
                        ChatMessageStatus::Failed
                    } else {
                        ChatMessageStatus::Completed
                    };
                    let msg = ChatMessage {
                        id: format!("msg-{tid}-2"),
                        thread_id: tid,
                        sequence: 2,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::Bot,
                        sender_id: MAIN_BOT_ID.into(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::Text {
                            text: "Settled message".into(),
                        }],
                        status,
                        created_at: now_ms - 5_000,
                        updated_at: now_ms - 5_000,
                    };
                    return Ok(json!({ "messages": [msg], "has_more": false }));
                }
                if method == "chat.mark_read" {
                    let (response, receive) = oneshot::channel();
                    queue.lock().unwrap().push_back(RailArchiveRpcRequest {
                        method,
                        params,
                        response,
                    });
                    return receive
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("sim rpc cancelled")));
                }
                Ok(json!({}))
            }
        },
    );
    ui.page.set("chats".into());
    ui.project.set(PROJECT.into());
    ui.hosts.set(vec![host("local", "Local", now_ms)]);

    let mut snap = Snapshot {
        projects: vec![project(PROJECT, "Canban")],
        bots: vec![
            Bot {
                id: MAIN_BOT_ID.into(),
                slug: "bot".into(),
                name: "Chief".into(),
                scope: BotScope::Global,
                scope_id: None,
                profile_id: "agy".into(),
                acp_agent: "agy".into(),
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
                created_at: now_ms - 86_400_000,
                updated_at: now_ms - 10_000,
            },
            Bot {
                id: HELPER_BOT_ID.into(),
                slug: "helper".into(),
                name: "Reviewer Bot".into(),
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
                builtin: false,
                created_at: now_ms - 86_400_000,
                updated_at: now_ms - 10_000,
            },
        ],
        chat_threads: vec![
            // Main Bot: Thinking + unread_count=4 -> Priority keeps ONLY Thinking (no "4").
            ChatThreadSummary {
                id: MAIN_THREAD_ID.into(),
                owner: ThreadOwner::Bot {
                    bot_id: MAIN_BOT_ID.into(),
                },
                scope_id: None,
                bot_id: Some(MAIN_BOT_ID.into()),
                title: "Chief".into(),
                acp_agent: None,
                acp_model: None,
                reasoning_effort: None,
                orchestrator: None,
                pinned: false,
                last_message_at: now_ms - 1_000,
                last_sequence: 5,
                last_read_sequence: 1,
                unread_count: 4,
                has_unread_error: false,
                last_error: None,
                last_preview: Some("Thinking...".into()),
                active_acp_state: Some(canban_types::AcpSessionState::Running),
                active_orchestration: None,
                archived: false,
                external_channel: None,
                selected_worktree_path: None,
                created_at: now_ms - 100_000,
            },
            // Custom Bot: Replied (unread_count=3) -> ONLY "New reply" dot (no "3").
            ChatThreadSummary {
                id: HELPER_THREAD_ID.into(),
                owner: ThreadOwner::Bot {
                    bot_id: HELPER_BOT_ID.into(),
                },
                scope_id: None,
                bot_id: Some(HELPER_BOT_ID.into()),
                title: "Reviewer Bot".into(),
                acp_agent: None,
                acp_model: None,
                reasoning_effort: None,
                orchestrator: None,
                pinned: false,
                last_message_at: now_ms - 2_000,
                last_sequence: 4,
                last_read_sequence: 1,
                unread_count: 3,
                has_unread_error: false,
                last_error: None,
                last_preview: Some("Review complete".into()),
                active_acp_state: None,
                active_orchestration: None,
                archived: false,
                external_channel: None,
                selected_worktree_path: None,
                created_at: now_ms - 95_000,
            },
            // Idle conversation (currently selected)
            ChatThreadSummary {
                id: "thread:conv:idle".into(),
                owner: ThreadOwner::conversation("conv-idle", PROJECT),
                scope_id: Some(PROJECT.into()),
                bot_id: None,
                title: "Conv Idle".into(),
                acp_agent: None,
                acp_model: None,
                reasoning_effort: None,
                orchestrator: None,
                pinned: false,
                last_message_at: now_ms - 20_000,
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
                created_at: now_ms - 90_000,
            },
            // Thinking conversation (even with unread_count=1 -> ONLY Thinking, no "1")
            ChatThreadSummary {
                id: "thread:conv:thinking".into(),
                owner: ThreadOwner::conversation("conv-thinking", PROJECT),
                scope_id: Some(PROJECT.into()),
                bot_id: None,
                title: "Conv Thinking".into(),
                acp_agent: None,
                acp_model: None,
                reasoning_effort: None,
                orchestrator: None,
                pinned: false,
                last_message_at: now_ms - 15_000,
                last_sequence: 2,
                last_read_sequence: 1,
                unread_count: 1,
                has_unread_error: false,
                last_error: None,
                last_preview: None,
                active_acp_state: Some(canban_types::AcpSessionState::Running),
                active_orchestration: None,
                archived: false,
                external_channel: None,
                selected_worktree_path: None,
                created_at: now_ms - 85_000,
            },
            // Replied conversation (unread_count=2 -> ONLY "New reply" dot, no "2")
            ChatThreadSummary {
                id: "thread:conv:replied".into(),
                owner: ThreadOwner::conversation("conv-replied", PROJECT),
                scope_id: Some(PROJECT.into()),
                bot_id: None,
                title: "Conv Replied".into(),
                acp_agent: None,
                acp_model: None,
                reasoning_effort: None,
                orchestrator: None,
                pinned: false,
                last_message_at: now_ms - 10_000,
                last_sequence: 2,
                last_read_sequence: 0,
                unread_count: 2,
                has_unread_error: false,
                last_error: None,
                last_preview: Some("Here is the patch".into()),
                active_acp_state: None,
                active_orchestration: None,
                archived: false,
                external_channel: None,
                selected_worktree_path: None,
                created_at: now_ms - 80_000,
            },
            // Permission conversation (WaitingPermission + open action + unread_count=2 -> ONLY Permission)
            ChatThreadSummary {
                id: "thread:conv:permission".into(),
                owner: ThreadOwner::conversation("conv-permission", PROJECT),
                scope_id: Some(PROJECT.into()),
                bot_id: None,
                title: "Conv Permission".into(),
                acp_agent: None,
                acp_model: None,
                reasoning_effort: None,
                orchestrator: None,
                pinned: false,
                last_message_at: now_ms - 8_000,
                last_sequence: 2,
                last_read_sequence: 0,
                unread_count: 2,
                has_unread_error: false,
                last_error: None,
                last_preview: None,
                active_acp_state: Some(canban_types::AcpSessionState::WaitingPermission),
                active_orchestration: None,
                archived: false,
                external_channel: None,
                selected_worktree_path: None,
                created_at: now_ms - 75_000,
            },
            // Failed conversation (has_unread_error=true + Running + unread_count=5 -> ONLY Failed)
            ChatThreadSummary {
                id: "thread:conv:failed".into(),
                owner: ThreadOwner::conversation("conv-failed", PROJECT),
                scope_id: Some(PROJECT.into()),
                bot_id: None,
                title: "Conv Failed".into(),
                acp_agent: None,
                acp_model: None,
                reasoning_effort: None,
                orchestrator: None,
                pinned: false,
                last_message_at: now_ms - 6_000,
                last_sequence: 2,
                last_read_sequence: 1,
                unread_count: 5,
                has_unread_error: true,
                last_error: Some("Provider rate limited".into()),
                last_preview: Some("Provider rate limited".into()),
                active_acp_state: Some(canban_types::AcpSessionState::Running),
                active_orchestration: None,
                archived: false,
                external_channel: None,
                selected_worktree_path: None,
                created_at: now_ms - 70_000,
            },
        ],
        pending_actions: vec![fixture!({
            "id": "act-perm-conv",
            "host_id": "local",
            "kind": "acp_permission",
            "status": "open",
            "thread_id": "thread:conv:permission",
            "title": "Allow bash command?",
            "payload": {},
            "created_at": now_ms - 8_000,
        })],
        ..Snapshot::default()
    };
    // Pre-seed Conv Idle thread cache so live chat.delta transitions can be verified directly.
    ui.chats.threads.update(|map| {
        let entry = map.entry("thread:conv:idle".to_owned()).or_default();
        entry.initialized = true;
        entry.highwater_sequence = 1;
        entry.messages.push(ChatMessage {
            id: "msg-idle-1".into(),
            thread_id: "thread:conv:idle".into(),
            sequence: 1,
            client_request_key: None,
            sender_kind: ChatSenderKind::User,
            sender_id: "user".into(),
            profile_id: None,
            external_sender: None,
            parts: vec![ChatContentPart::Text { text: "hi".into() }],
            status: ChatMessageStatus::Completed,
            created_at: now_ms - 20_000,
            updated_at: now_ms - 20_000,
        });
    });
    // Ensure snapshot reflects read_seq=1 on Conv Idle.
    snap.chat_threads[2].last_read_sequence = 1;
    ui.snapshot.set(snap);
    ui.chats.selected_thread.set("thread:conv:idle".into());

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .label(RAIL_STATUS_SEND_STREAMING_DELTA)
                .on_press(move |_: &()| {
                    chats::state::apply_chat_delta_event(
                        ui,
                        "local",
                        "thread:conv:idle",
                        serde_json::to_value(ChatDeltaPatch::FullMessage {
                            message: ChatMessage {
                                id: "msg-idle-2".into(),
                                thread_id: "thread:conv:idle".into(),
                                sequence: 2,
                                client_request_key: None,
                                sender_kind: ChatSenderKind::Bot,
                                sender_id: MAIN_BOT_ID.into(),
                                profile_id: None,
                                external_sender: None,
                                parts: vec![ChatContentPart::Thinking {
                                    text: "Thinking through the request...".into(),
                                }],
                                status: ChatMessageStatus::Streaming,
                                created_at: now_ms - 1_000,
                                updated_at: now_ms - 1_000,
                            },
                        })
                        .ok(),
                        None,
                    );
                }),
        )
        .child(
            view()
                .absolute()
                .label(RAIL_STATUS_SETTLE_COMPLETED_DELTA)
                .on_press(move |_: &()| {
                    chats::state::apply_chat_delta_event(
                        ui,
                        "local",
                        "thread:conv:idle",
                        serde_json::to_value(ChatDeltaPatch::FullMessage {
                            message: ChatMessage {
                                id: "msg-idle-2".into(),
                                thread_id: "thread:conv:idle".into(),
                                sequence: 2,
                                client_request_key: None,
                                sender_kind: ChatSenderKind::Bot,
                                sender_id: MAIN_BOT_ID.into(),
                                profile_id: None,
                                external_sender: None,
                                parts: vec![ChatContentPart::Text {
                                    text: "Final reply ready.".into(),
                                }],
                                status: ChatMessageStatus::Completed,
                                created_at: now_ms - 1_000,
                                updated_at: now_ms,
                            },
                        })
                        .ok(),
                        None,
                    );
                }),
        )
        .child(canban_ui::sidebar(ui))
}

pub(super) fn verify_rail_single_slot_status_indicators(
    now_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    // 1. Storage-layer truth: streaming thinking messages NEVER count as unread;
    //    completed non-user replies DO; failed turns set has_unread_error and clear on mark_read;
    //    interrupted turns produce neither unread reply nor error.
    {
        let temp_home = tempfile::tempdir()
            .context("create isolated tempdir for sidebar status store verification")?;
        let mut store = canban_storage::Store::open(temp_home.path())
            .context("open isolated store for sidebar status verification")?;
        let tid = "thread:conv:storage-status-test";
        let thread = canban_types::ChatThread {
            id: tid.into(),
            owner: ThreadOwner::conversation("storage-status-test", PROJECT),
            scope_id: Some(PROJECT.into()),
            bot_id: Some(MAIN_BOT_ID.into()),
            title: "Status Test".into(),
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
        store.write_topic("chat", |db| {
            db.save_chat_thread(&thread)?;
            let (u1, _) = db.append_chat_message(&ChatMessage {
                id: "m1".into(),
                thread_id: tid.into(),
                sequence: 0,
                client_request_key: None,
                sender_kind: ChatSenderKind::User,
                sender_id: "user".into(),
                profile_id: None,
                external_sender: None,
                parts: vec![ChatContentPart::Text {
                    text: "Hello".into(),
                }],
                status: ChatMessageStatus::Completed,
                created_at: now_ms + 1,
                updated_at: now_ms + 1,
            })?;
            db.mark_chat_read(tid, u1.sequence, now_ms + 1)?;

            // Append thinking/streaming placeholder: unread_count MUST stay 0 and max_settled MUST stay 1.
            let (mut a1, _) = db.append_chat_message(&ChatMessage {
                id: "m2".into(),
                thread_id: tid.into(),
                sequence: 0,
                client_request_key: None,
                sender_kind: ChatSenderKind::Bot,
                sender_id: MAIN_BOT_ID.into(),
                profile_id: None,
                external_sender: None,
                parts: vec![ChatContentPart::Thinking {
                    text: "Reasoning...".into(),
                }],
                status: ChatMessageStatus::Streaming,
                created_at: now_ms + 2,
                updated_at: now_ms + 2,
            })?;
            ensure!(
                db.max_settled_chat_sequence(tid)? == 1,
                "max_settled_chat_sequence must exclude in-flight Streaming message"
            );
            let summary_thinking = db
                .list_chat_thread_summaries(20)?
                .into_iter()
                .find(|t| t.id == tid)
                .context("missing thread summary while thinking")?;
            ensure!(
                summary_thinking.unread_count == 0 && !summary_thinking.has_unread_error,
                "streaming thinking placeholder must not register as unread or error: {summary_thinking:?}"
            );

            // Finalize as Completed: unread_count MUST become 1, has_unread_error=false.
            a1.parts.push(ChatContentPart::Text {
                text: "Done!".into(),
            });
            a1.status = ChatMessageStatus::Completed;
            a1.updated_at = now_ms + 3;
            db.update_chat_message(&a1)?;
            let summary_replied = db
                .list_chat_thread_summaries(20)?
                .into_iter()
                .find(|t| t.id == tid)
                .context("missing thread summary after reply")?;
            ensure!(
                summary_replied.unread_count == 1 && !summary_replied.has_unread_error,
                "completed bot reply must set unread_count=1: {summary_replied:?}"
            );
            db.mark_chat_read(tid, a1.sequence, now_ms + 4)?;
            let summary_read = db
                .list_chat_thread_summaries(20)?
                .into_iter()
                .find(|t| t.id == tid)
                .context("missing thread summary after mark_read")?;
            ensure!(
                summary_read.unread_count == 0 && !summary_read.has_unread_error,
                "mark_chat_read must clear unread_count: {summary_read:?}"
            );

            // Append Failed turn: unread_count MUST stay 0, has_unread_error=true, last_error populated.
            let (f1, _) = db.append_chat_message(&ChatMessage {
                id: "m3".into(),
                thread_id: tid.into(),
                sequence: 0,
                client_request_key: None,
                sender_kind: ChatSenderKind::Bot,
                sender_id: MAIN_BOT_ID.into(),
                profile_id: None,
                external_sender: None,
                parts: vec![ChatContentPart::Text {
                    text: "ACP turn failed: upstream 503".into(),
                }],
                status: ChatMessageStatus::Failed,
                created_at: now_ms + 5,
                updated_at: now_ms + 5,
            })?;
            let summary_failed = db
                .list_chat_thread_summaries(20)?
                .into_iter()
                .find(|t| t.id == tid)
                .context("missing thread summary after failure")?;
            ensure!(
                summary_failed.unread_count == 0
                    && summary_failed.has_unread_error
                    && summary_failed
                        .last_error
                        .as_deref()
                        .is_some_and(|e| e.contains("503")),
                "failed turn must set has_unread_error + last_error without bumping unread_count: {summary_failed:?}"
            );
            db.mark_chat_read(tid, f1.sequence, now_ms + 6)?;
            let summary_failed_read = db
                .list_chat_thread_summaries(20)?
                .into_iter()
                .find(|t| t.id == tid)
                .context("missing thread summary after reading failure")?;
            ensure!(
                !summary_failed_read.has_unread_error && summary_failed_read.last_error.is_none(),
                "mark_chat_read must clear has_unread_error and last_error: {summary_failed_read:?}"
            );

            // Append Interrupted turn: neither unread_count nor has_unread_error.
            let (_i1, _) = db.append_chat_message(&ChatMessage {
                id: "m4".into(),
                thread_id: tid.into(),
                sequence: 0,
                client_request_key: None,
                sender_kind: ChatSenderKind::Bot,
                sender_id: MAIN_BOT_ID.into(),
                profile_id: None,
                external_sender: None,
                parts: vec![ChatContentPart::Thinking {
                    text: "Cancelled".into(),
                }],
                status: ChatMessageStatus::Interrupted,
                created_at: now_ms + 7,
                updated_at: now_ms + 7,
            })?;
            let summary_interrupted = db
                .list_chat_thread_summaries(20)?
                .into_iter()
                .find(|t| t.id == tid)
                .context("missing thread summary after interrupt")?;
            ensure!(
                summary_interrupted.unread_count == 0 && !summary_interrupted.has_unread_error,
                "interrupted turn must not trigger unread reply or error: {summary_interrupted:?}"
            );
            Ok(())
        })?;
    }

    // 2. Mounted Desktop Sidebar UI verification.
    let rpc = RailArchiveRpcQueue::default();
    let rpc_prop = rpc.clone();
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_with_options(
        1440.,
        900.,
        now_ms,
        ProbeMountOptions {
            projected_state_mounting: true,
            ..Default::default()
        },
        &Root::new::<RailStatusIndicatorProbe>(move || RailStatusProbeProps {
            now_ms: now_ms.into(),
            rpc: rpc_prop.clone().into(),
        }),
        "initial mount of RailStatusIndicatorProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

    let sidebar_w = canban_ui::rail::WORKSPACE_SIDEBAR_WIDTH;
    let footer_y = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.label.as_deref() == Some("Schedules"))
                .then(|| mounted.abs_rect(id).map(|r| r.1))
                .flatten()
        })
        .context("missing Schedules footer button")?;

    // Zero numeric unread badges ("1".."5") may appear in the conversation/bot/task body above the footer.
    let body_numeric_badges: Vec<String> = mounted
        .nodes
        .iter()
        .filter_map(|(&id, node)| {
            let is_num = matches!(node.text.as_str(), "1" | "2" | "3" | "4" | "5");
            if !is_num {
                return None;
            }
            let rect = mounted.abs_rect(id)?;
            (rect.0 < sidebar_w + 0.5 && rect.1 + rect.3 < footer_y - 1.0)
                .then(|| node.text.clone())
        })
        .collect();
    ensure!(
        body_numeric_badges.is_empty(),
        "sidebar conversation/bot/task rows must render zero numeric badges, found: {body_numeric_badges:?}"
    );

    let count_labels = |mounted: &Mounted, lbl: &str| -> usize {
        mounted
            .nodes
            .iter()
            .filter(|&(&id, node)| {
                node.label.as_deref() == Some(lbl)
                    && mounted
                        .abs_rect(id)
                        .is_some_and(|r| r.0 >= -0.5 && r.0 + r.2 <= sidebar_w + 0.5)
            })
            .count()
    };

    // Initial counts across the 7 rows:
    // - Thinking (2): Main Bot + Conv Thinking
    // - New reply (2): Reviewer Bot + Conv Replied
    // - Permission (1): Conv Permission ("Allow bash command?")
    // - Failed (1): Conv Failed ("Provider rate limited")
    // - Idle (1): Conv Idle (none)
    ensure!(
        count_labels(&mounted, "Thinking") == 2,
        "expected 2 Thinking indicators, got {}",
        count_labels(&mounted, "Thinking")
    );
    ensure!(
        count_labels(&mounted, "New reply") == 2,
        "expected 2 New reply indicators, got {}",
        count_labels(&mounted, "New reply")
    );
    ensure!(
        count_labels(&mounted, "Allow bash command?") == 1,
        "expected 1 Permission indicator ('Allow bash command?'), got {}",
        count_labels(&mounted, "Allow bash command?")
    );
    ensure!(
        count_labels(&mounted, "Provider rate limited") == 1,
        "expected 1 Failed indicator ('Provider rate limited'), got {}",
        count_labels(&mounted, "Provider rate limited")
    );

    // 3. Streaming delta on currently selected thread MUST NOT dispatch chat.mark_read;
    //    settling that message to Completed MUST dispatch chat.mark_read(sequence=2).
    let send_stream_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.label.as_deref() == Some(RAIL_STATUS_SEND_STREAMING_DELTA)).then_some(id)
        })
        .context("missing RAIL_STATUS_SEND_STREAMING_DELTA trigger")?;
    ensure!(
        core.component_event(send_stream_id, EventKind::Press, &EventPayload::None),
        "failed to trigger streaming delta"
    );
    mounted.pump_changes(&mut core, &clock)?;
    ensure!(
        rpc.0.lock().unwrap().is_empty(),
        "incoming Streaming delta must NOT call chat.mark_read"
    );

    let settle_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.label.as_deref() == Some(RAIL_STATUS_SETTLE_COMPLETED_DELTA)).then_some(id)
        })
        .context("missing RAIL_STATUS_SETTLE_COMPLETED_DELTA trigger")?;
    ensure!(
        core.component_event(settle_id, EventKind::Press, &EventPayload::None),
        "failed to trigger settled completed delta"
    );
    mounted.pump_changes(&mut core, &clock)?;
    let mark_req = rpc
        .0
        .lock()
        .unwrap()
        .pop_front()
        .context("settling streaming message on active thread must call chat.mark_read")?;
    ensure!(
        mark_req.method == "chat.mark_read"
            && mark_req.params["thread_id"].as_str() == Some("thread:conv:idle")
            && mark_req.params["sequence"].as_u64() == Some(2),
        "unexpected mark_read params on active thread completion: {:?}",
        mark_req.params
    );
    let _ = mark_req.response.send(Ok(json!({
        "read_cursor": {
            "thread_id": "thread:conv:idle",
            "last_read_sequence": 2,
            "updated_at": now_ms,
        }
    })));
    mounted.pump_changes(&mut core, &clock)?;

    // 4. Clicking Conv Replied and Conv Failed marks them read and clears their indicators,
    //    while clicking Conv Permission keeps the amber permission indicator until resolved.
    let click_row_by_title =
        |core: &mut Core<ApproxTextEngine>, mounted: &Mounted, title: &str| -> Result<()> {
            let text_id = mounted
                .nodes
                .iter()
                .find_map(|(&id, node)| (node.text == title).then_some(id))
                .with_context(|| format!("missing sidebar row text {title:?}"))?;
            let mut cur = mounted.nodes[&text_id].parent;
            let mut press_id = None;
            while let Some(pid) = cur {
                if let Some(pnode) = mounted.nodes.get(&pid) {
                    if pnode.events.contains(EventKind::Press) {
                        press_id = Some(pid);
                        break;
                    }
                    cur = pnode.parent;
                } else {
                    break;
                }
            }
            let press_id =
                press_id.with_context(|| format!("missing press ancestor for {title:?}"))?;
            ensure!(
                core.component_event(press_id, EventKind::Press, &EventPayload::None),
                "Press was not handled on {title:?}"
            );
            Ok(())
        };

    // Click Conv Replied -> optimistic ThreadMarkRead clears its "New reply" dot (2 -> 1).
    click_row_by_title(&mut core, &mounted, "Conv Replied")?;
    mounted.pump_changes(&mut core, &clock)?;
    while let Some(req) = rpc.0.lock().unwrap().pop_front() {
        let tid = req.params["thread_id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let seq = req.params["sequence"].as_u64().unwrap_or(2);
        let _ = req.response.send(Ok(json!({
            "read_cursor": { "thread_id": tid, "last_read_sequence": seq, "updated_at": now_ms }
        })));
    }
    mounted.pump_changes(&mut core, &clock)?;
    ensure!(
        count_labels(&mounted, "New reply") == 1,
        "clicking Conv Replied must clear its New reply dot (expected 1 remaining, got {})",
        count_labels(&mounted, "New reply")
    );

    // Click Conv Failed -> optimistic ThreadMarkRead clears its Failed indicator (1 -> 0).
    click_row_by_title(&mut core, &mounted, "Conv Failed")?;
    mounted.pump_changes(&mut core, &clock)?;
    while let Some(req) = rpc.0.lock().unwrap().pop_front() {
        let tid = req.params["thread_id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let seq = req.params["sequence"].as_u64().unwrap_or(2);
        let _ = req.response.send(Ok(json!({
            "read_cursor": { "thread_id": tid, "last_read_sequence": seq, "updated_at": now_ms }
        })));
    }
    mounted.pump_changes(&mut core, &clock)?;
    ensure!(
        count_labels(&mounted, "Provider rate limited") == 0,
        "clicking Conv Failed must clear its Failed indicator (got {})",
        count_labels(&mounted, "Provider rate limited")
    );

    // Click Conv Permission -> Permission indicator MUST persist until the action is resolved.
    click_row_by_title(&mut core, &mounted, "Conv Permission")?;
    mounted.pump_changes(&mut core, &clock)?;
    while let Some(req) = rpc.0.lock().unwrap().pop_front() {
        let tid = req.params["thread_id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let seq = req.params["sequence"].as_u64().unwrap_or(2);
        let _ = req.response.send(Ok(json!({
            "read_cursor": { "thread_id": tid, "last_read_sequence": seq, "updated_at": now_ms }
        })));
    }
    mounted.pump_changes(&mut core, &clock)?;
    ensure!(
        count_labels(&mounted, "Allow bash command?") == 1,
        "clicking Conv Permission without resolving must preserve Permission indicator"
    );

    trace.record_actor(
        106,
        now_ms,
        "DesktopUI",
        "rail_single_slot_status_indicators_verified",
        json!({
            "thinking_count": 2,
            "replied_cleared": true,
            "failed_cleared": true,
            "permission_persisted": true,
        })
        .to_string(),
    );
    record_coverage_hit(RAIL_SINGLE_SLOT_STATUS_COVERAGE);
    Ok(())
}

const SIDEBAR_NEW_PROJECT_COVERAGE: &str = "desktop_ui.sidebar_new_project_host_preselect_verified";
const SIDEBAR_NEW_PROJ_GO_BOARD: &str = "__probe_sidebar_new_proj_go_board";
const SIDEBAR_NEW_PROJ_GLOBAL_OPEN: &str = "__probe_sidebar_new_proj_global_open";
const SIDEBAR_NEW_PROJ_OFFLINE_DEVPC: &str = "__probe_sidebar_new_proj_offline_devpc";
const SIDEBAR_NEW_PROJ_REMOVE_DEVPC: &str = "__probe_sidebar_new_proj_remove_devpc";

#[derive(Clone, PartialEq, Props)]
struct SidebarNewProjectProbeProps {
    now_ms: u64,
}

#[component]
fn SidebarNewProjectProbe(props: SidebarNewProjectProbeProps) -> impl IntoElement {
    let now_ms = props.now_ms;
    let ui = Ui::new();
    ui.runtime_clock.set(now_ms);
    ui.snapshot_ready.set(true);
    ui.page.set("chats".into());
    ui.project.set("canban".into());

    let local_host = host("local", "This Mac", now_ms);
    let mut devpc_host = host("devpc", "devpc", now_ms);
    devpc_host.project_count = 0;
    let mut gpu_box_host = host("gpu-box", "gpu-box", now_ms);
    gpu_box_host.project_count = 0;
    gpu_box_host.connection = HostConnectionState::Offline {
        error: "connection refused".into(),
        cached_at: Some(now_ms),
    };
    let mut build_box_host = host("build-box", "build-box", now_ms);
    build_box_host.project_count = 0;
    build_box_host.connection = HostConnectionState::Updating {
        version: "0.9.0".into(),
    };

    let mut snap = Snapshot::default();
    snap.client
        .host_summaries
        .insert("local".into(), local_host.clone());
    snap.client
        .host_summaries
        .insert("devpc".into(), devpc_host.clone());
    snap.client
        .host_summaries
        .insert("gpu-box".into(), gpu_box_host.clone());
    snap.client
        .host_summaries
        .insert("build-box".into(), build_box_host.clone());
    snap.projects.push(project("canban", "canban"));
    ui.hosts
        .set(vec![local_host, devpc_host, gpu_box_host, build_box_host]);
    ui.accept_snapshot(snap);

    view()
        .w(px(1440.))
        .h(px(900.))
        .flex_col()
        .child(
            view()
                .h(px(0.))
                .overflow_hidden()
                .child(text(move || {
                    format!(
                        "__probe_state:page={}|host={}|ret={}",
                        ui.page.get(),
                        ui.new_project_host.get().unwrap_or_default(),
                        ui.new_project_return_page.get().unwrap_or_default(),
                    )
                }))
                .child(
                    view()
                        .label(SIDEBAR_NEW_PROJ_GO_BOARD)
                        .on_press(move |_: &()| ui.navigate("board")),
                )
                .child(
                    view()
                        .label(SIDEBAR_NEW_PROJ_GLOBAL_OPEN)
                        .on_press(move |_: &()| ui.navigate("new-project")),
                )
                .child(
                    view()
                        .label(SIDEBAR_NEW_PROJ_OFFLINE_DEVPC)
                        .on_press(move |_: &()| {
                            ui.hosts.update(|list| {
                                if let Some(h) = list.iter_mut().find(|h| h.id == "devpc") {
                                    h.connection = HostConnectionState::Offline {
                                        error: "connection dropped".into(),
                                        cached_at: Some(now_ms),
                                    };
                                }
                            });
                        }),
                )
                .child(
                    view()
                        .label(SIDEBAR_NEW_PROJ_REMOVE_DEVPC)
                        .on_press(move |_: &()| {
                            ui.hosts.update(|list| list.retain(|h| h.id != "devpc"));
                            ui.snapshot.update(|s| {
                                s.client.host_summaries.remove("devpc");
                            });
                        }),
                ),
        )
        .child(
            view()
                .flex_1()
                .w_full()
                .min_h(px(0.))
                .child(frame::screen(ui)),
        )
}

pub(super) fn verify_sidebar_new_project_flow(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_with_options(
        1440.,
        900.,
        now_ms,
        ProbeMountOptions {
            with_layout: true,
            projected_state_mounting: true,
            ..Default::default()
        },
        &Root::new::<SidebarNewProjectProbe>(move || SidebarNewProjectProbeProps { now_ms }),
        "initial mount of SidebarNewProjectProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

    let count_press_label = |mounted: &Mounted, lbl: &str| -> usize {
        mounted
            .nodes
            .values()
            .filter(|n| n.label.as_deref() == Some(lbl) && n.events.contains(EventKind::Press))
            .count()
    };
    let press_by_label =
        |core: &mut Core<ApproxTextEngine>, mounted: &Mounted, lbl: &str| -> Result<()> {
            let id = mounted
                .nodes
                .iter()
                .find_map(|(&id, n)| {
                    (n.label.as_deref() == Some(lbl) && n.events.contains(EventKind::Press))
                        .then_some(id)
                })
                .with_context(|| format!("missing press target with label {lbl:?}"))?;
            ensure!(
                core.component_event(id, EventKind::Press, &EventPayload::None),
                "Press was not handled on label {lbl:?}"
            );
            Ok(())
        };
    let press_by_text =
        |core: &mut Core<ApproxTextEngine>, mounted: &Mounted, txt: &str| -> Result<()> {
            let text_id = mounted
                .nodes
                .iter()
                .find_map(|(&id, n)| (n.text == txt).then_some(id))
                .with_context(|| format!("missing text node {txt:?}"))?;
            let mut cur = mounted.nodes[&text_id].parent;
            let mut press_id = None;
            while let Some(pid) = cur {
                if let Some(pnode) = mounted.nodes.get(&pid) {
                    if pnode.events.contains(EventKind::Press) {
                        press_id = Some(pid);
                        break;
                    }
                    cur = pnode.parent;
                } else {
                    break;
                }
            }
            let press_id =
                press_id.with_context(|| format!("missing press ancestor for text {txt:?}"))?;
            ensure!(
                core.component_event(press_id, EventKind::Press, &EventPayload::None),
                "Press was not handled on text {txt:?}"
            );
            Ok(())
        };
    let probe_state = |mounted: &Mounted| -> String {
        mounted
            .nodes
            .values()
            .find_map(|n| n.text.strip_prefix("__probe_state:").map(str::to_owned))
            .unwrap_or_default()
    };
    let is_host_segment_selected = |mounted: &Mounted, label: &str| -> bool {
        mounted
            .nodes
            .values()
            .any(|n| n.label.as_deref() == Some(label) && n.selected)
    };

    // 1. Online hosts render [📁+] with exact labels; offline and updating hosts do NOT.
    ensure!(
        count_press_label(&mounted, "New Project") == 1,
        "online local host must render exactly 1 'New Project' header button"
    );
    ensure!(
        count_press_label(&mounted, "New Project on devpc") == 2,
        "online remote host devpc with 0 projects must render header button + quiet row labeled 'New Project on devpc'"
    );
    ensure!(
        count_press_label(&mounted, "New Project on gpu-box") == 0,
        "offline host gpu-box must NOT render a New Project button"
    );
    ensure!(
        count_press_label(&mounted, "New Project on build-box") == 0,
        "updating host build-box must NOT render a New Project button"
    );
    ensure!(
        mounted.nodes.values().any(|n| n.text == "Retry"),
        "offline host gpu-box must preserve its Retry action"
    );
    ensure!(
        mounted.nodes.values().any(|n| n.text == "New project"),
        "online host with 0 projects (devpc) must render quiet 'New project' action row"
    );

    // 2. Clicking 'New Project on devpc' from Chats opens New Project pre-bound to devpc
    //    with a '← Back' button that returns to Chats and clears pre-selection state.
    press_by_label(&mut core, &mounted, "New Project on devpc")?;
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        probe_state(&mounted) == "page=new-project|host=|ret=chats",
        "expected new-project with consumed host & return=chats, got {}",
        probe_state(&mounted)
    );
    ensure!(
        is_host_segment_selected(&mounted, "devpc")
            && !is_host_segment_selected(&mounted, "This Mac"),
        "new_project_host_picker must immediately select 'devpc' when opened from devpc header"
    );
    ensure!(
        mounted.nodes.values().any(|n| n.text == "← Back"),
        "header back button must show '← Back' when opened from Chats"
    );
    press_by_text(&mut core, &mounted, "← Back")?;
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        probe_state(&mounted) == "page=chats|host=|ret=",
        "clicking '← Back' must return to Chats and clear return state, got {}",
        probe_state(&mounted)
    );

    // 3. Opening from Board preserves '← Board', pre-selects local, and switching to devpc
    //    while already on New Project updates the host picker without losing return=board.
    press_by_label(&mut core, &mounted, SIDEBAR_NEW_PROJ_GO_BOARD)?;
    mounted.pump_with_layout(&mut core, &clock)?;
    press_by_label(&mut core, &mounted, "New Project")?;
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        probe_state(&mounted) == "page=new-project|host=|ret=board",
        "expected new-project with return=board, got {}",
        probe_state(&mounted)
    );
    ensure!(
        is_host_segment_selected(&mounted, "This Mac")
            && !is_host_segment_selected(&mounted, "devpc"),
        "new_project_host_picker must select 'This Mac' when opened from local header"
    );
    ensure!(
        mounted.nodes.values().any(|n| n.text == "← Board"),
        "header back button must preserve '← Board' when opened from Board"
    );

    // Switch host via sidebar button while already on new-project.
    press_by_label(&mut core, &mounted, "New Project on devpc")?;
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        is_host_segment_selected(&mounted, "devpc")
            && !is_host_segment_selected(&mounted, "This Mac"),
        "clicking another host's header button while on New Project must update target_host to devpc"
    );
    ensure!(
        probe_state(&mounted) == "page=new-project|host=|ret=board",
        "switching host while already on new-project must preserve return=board, got {}",
        probe_state(&mounted)
    );
    press_by_text(&mut core, &mounted, "← Board")?;
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        probe_state(&mounted) == "page=board|host=|ret=",
        "clicking '← Board' must return to Board and clear state, got {}",
        probe_state(&mounted)
    );

    // 4. Subsequent global open (Command Palette / Board) defaults back to local (no stale devpc leak).
    press_by_label(&mut core, &mounted, SIDEBAR_NEW_PROJ_GLOBAL_OPEN)?;
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        is_host_segment_selected(&mounted, "This Mac")
            && !is_host_segment_selected(&mounted, "devpc"),
        "global New Project open after remote open must default to 'This Mac' without stale devpc leak"
    );
    press_by_text(&mut core, &mounted, "Cancel")?;
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        probe_state(&mounted) == "page=board|host=|ret=",
        "clicking Cancel must return to previous page (board), got {}",
        probe_state(&mounted)
    );

    // 5. While on New Project targeting devpc, going offline disables 'Create Project',
    //    and removing devpc resets target_host back to local ('This Mac') and clears directory.
    press_by_label(&mut core, &mounted, "New Project on devpc")?;
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        is_host_segment_selected(&mounted, "devpc"),
        "expected devpc selected before offline/removal transition"
    );
    let dir_input_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| {
            (n.events.contains(EventKind::ChangeText) && n.label.as_deref() != Some("Project name"))
                .then_some(id)
        })
        .context("missing directory ChangeText input in new_project_form")?;
    ensure!(
        core.component_event(
            dir_input_id,
            EventKind::ChangeText,
            &EventPayload::Text {
                text: "/srv/demo".into(),
                count: 1,
            },
        ),
        "ChangeText was not handled on directory input"
    );
    mounted.pump_with_layout(&mut core, &clock)?;
    let create_btn_disabled = |mounted: &Mounted| -> Result<bool> {
        let text_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, n)| (n.text == "Create Project").then_some(id))
            .context("missing 'Create Project' button text")?;
        let btn_id = mounted.nodes[&text_id]
            .parent
            .context("missing parent button for 'Create Project'")?;
        let btn = mounted
            .nodes
            .get(&btn_id)
            .context("missing 'Create Project' parent node")?;
        Ok(btn.disabled || !btn.events.contains(EventKind::Press))
    };
    ensure!(
        !create_btn_disabled(&mounted)?,
        "'Create Project' must be enabled when devpc is online and directory+name are populated"
    );
    press_by_label(&mut core, &mounted, SIDEBAR_NEW_PROJ_OFFLINE_DEVPC)?;
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        create_btn_disabled(&mounted)?,
        "'Create Project' must be disabled when selected remote host devpc transitions offline"
    );
    press_by_label(&mut core, &mounted, SIDEBAR_NEW_PROJ_REMOVE_DEVPC)?;
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        is_host_segment_selected(&mounted, "This Mac")
            && !is_host_segment_selected(&mounted, "devpc"),
        "removing selected remote host devpc must reset target_host to local ('This Mac')"
    );
    let cleared_dir = mounted
        .nodes
        .values()
        .all(|n| n.input_value.as_deref() != Some("/srv/demo"));
    ensure!(
        cleared_dir,
        "removing selected remote host devpc must clear stale remote directory input"
    );

    trace.record_actor(
        107,
        now_ms,
        "DesktopUI",
        "sidebar_new_project_host_preselect_verified",
        json!({
            "local_button": true,
            "remote_devpc_button": true,
            "offline_gpu_box_hidden": true,
            "updating_build_box_hidden": true,
            "back_to_chats": true,
            "back_to_board": true,
            "no_stale_host_leak": true,
        })
        .to_string(),
    );
    record_coverage_hit(SIDEBAR_NEW_PROJECT_COVERAGE);
    Ok(())
}
