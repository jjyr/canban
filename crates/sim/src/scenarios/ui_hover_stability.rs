//! Mount desktop views and preserve their interaction identity during background updates.
use crate::{
    trace::{EventTrace, record_coverage_hit},
    ui_probe::{SimMountedTree, SimPropHandle},
};
use anyhow::{Context, Result, ensure};
use canban_types::{
    AcpSessionState, ActionCard, Bot, BotScope, Card, ChatContentPart, ChatDeltaPatch, ChatMessage,
    ChatMessageStatus, ChatSenderKind, ChatThreadSummary, DiffFileStat, GLOBAL_PROJECT_ID,
    HostConnectionState, HostSummary, MAIN_BOT_ID, MAIN_THREAD_ID, PermissionPolicy, Project,
    ResourceRef, ReviewPreview, Snapshot, ThreadOwner,
};
use canban_ui::{
    board, card, chats, frame, hosts, overview, presenter::Ui, review, schedules, utilities,
    workflows,
};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, NodeId, element::Root, geometry::size,
    prelude::*, tailwind::state, time::Clock,
};
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, UNIX_EPOCH},
};
use tokio::sync::oneshot;

pub const COVERAGE: &str = "ui_hover_stability.desktop_background_updates";
const APPLY: &str = "Apply simulated background update";
const PROJECT: &str = "desktop";
const CARD: &str = "review-card";
const ACTIVE_CARD: &str = "active";
const HEARTBEAT_TERMINAL: &str = "background-terminal";
const WORKFLOW: &str = "nightly.yaml";
const STREAM_MSG_ID: &str = "stream-msg-2";
const HELPER_BOT_ID: &str = "helper-bot";
const HELPER_THREAD_ID: &str = "thread:bot:helper-bot";
const HELPER_STREAM_MSG_ID: &str = "helper-stream-msg-2";

macro_rules! fixture {
    ($($tokens:tt)*) => {
        serde_json::from_value(json!($($tokens)*)).expect("desktop fixture")
    };
}

#[derive(Clone, Copy)]
enum Surface {
    UtilityBar,
    Overview,
    Board,
    Card,
    Chats,
    Schedules,
    Workflows,
    Review,
    Rail,
    Chrome,
}

impl Surface {
    const ALL: [Self; 10] = [
        Self::UtilityBar,
        Self::Overview,
        Self::Board,
        Self::Card,
        Self::Chats,
        Self::Schedules,
        Self::Workflows,
        Self::Review,
        Self::Rail,
        Self::Chrome,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::UtilityBar => "Utility Bar",
            Self::Overview => "Overview",
            Self::Board => "Board",
            Self::Card => "Card",
            Self::Chats => "Chats",
            Self::Schedules => "Schedules",
            Self::Workflows => "Workflows",
            Self::Review => "Review",
            Self::Rail => "Rail",
            Self::Chrome => "Chrome",
        }
    }

    fn page(self) -> &'static str {
        match self {
            Self::Rail | Self::UtilityBar | Self::Chats => "chats",
            Self::Chrome | Self::Board => "board",
            Self::Overview => "overview",
            Self::Card => "card",
            Self::Schedules => "schedules",
            Self::Workflows => "workflows",
            Self::Review => "review",
        }
    }

    fn mount(self, ui: Ui) -> AnyElement {
        match self {
            Self::UtilityBar => utilities::bar(ui).into_element(),
            Self::Overview => overview::screen(ui).into_element(),
            Self::Board => board::screen(ui).into_element(),
            Self::Card => card::at(ui, CARD.into()).into_element(),
            Self::Chats => chats::screen(ui).into_element(),
            Self::Schedules => view()
                .flex_1()
                .min_h(px(0.))
                .child(schedules::chrome_bar(ui))
                .child(schedules::screen(ui))
                .into_element(),
            Self::Workflows => view()
                .flex_1()
                .min_h(px(0.))
                .child(workflows::chrome_bar(ui))
                .child(workflows::screen(ui))
                .into_element(),
            Self::Review => review::screen(ui).into_element(),
            Self::Rail => canban_ui::sidebar(ui).into_element(),
            Self::Chrome => view()
                .h(px(42.))
                .flex_row()
                .child(board::chrome_bar(ui))
                .child(hosts::trigger_pill(ui))
                .into_element(),
        }
    }
}

#[derive(Clone, Copy)]
enum Perturbation {
    RuntimeClock,
    UtilityClock,
    Usage,
    Hosts,
    SnapshotHeartbeat,
    ChatDelta,
}

impl Perturbation {
    const BACKGROUND_UPDATES: [Self; 6] = [
        Self::RuntimeClock,
        Self::UtilityClock,
        Self::Usage,
        Self::Hosts,
        Self::SnapshotHeartbeat,
        Self::ChatDelta,
    ];

    fn for_surface(_surface: Surface) -> impl Iterator<Item = Self> {
        Self::BACKGROUND_UPDATES.into_iter()
    }

    fn name(self) -> &'static str {
        match self {
            Self::RuntimeClock => "runtime_clock +5000 ms",
            Self::UtilityClock => "utility_clock +60 s",
            Self::Usage => "usage update",
            Self::Hosts => "hosts heartbeat and RTT",
            Self::SnapshotHeartbeat => "unrelated terminal observed_at",
            Self::ChatDelta => "live streaming ChatDelta chunk",
        }
    }

    fn apply(self, ui: Ui) {
        match self {
            Self::RuntimeClock => ui.runtime_clock.update(|ms| *ms += 5_000),
            Self::UtilityClock => ui.utility_clock.update(|secs| *secs += 60),
            Self::Usage => ui.usage.update(|usage| {
                usage["readings"][0]["windows"][0]["used"] = json!(42);
                usage["readings"][1]["windows"][0]["used"] = json!(36);
                usage["readings"][2]["windows"][0]["remaining"] = json!(30.4);
                usage["readings"][2]["windows"][0]["used"] = json!(69.6);
            }),
            Self::Hosts => ui.hosts.update(|hosts| {
                hosts[1].last_synced_at = hosts[1].last_synced_at.map(|ms| ms + 5_000);
                if let HostConnectionState::Connected { rtt_ms, .. } = &mut hosts[1].connection {
                    *rtt_ms += 9;
                }
            }),
            Self::SnapshotHeartbeat => ui.snapshot.update(|snapshot| {
                let terminal = snapshot
                    .terminals
                    .iter_mut()
                    .find(|terminal| terminal.id == HEARTBEAT_TERMINAL)
                    .expect("heartbeat terminal");
                let lifecycle = &mut terminal.agent.as_mut().expect("heartbeat agent").lifecycle;
                lifecycle.observed_at = lifecycle.observed_at.map(|ms| ms + 5_000);
            }),
            Self::ChatDelta => {
                let patch = ChatDeltaPatch::AppendText {
                    message_id: HELPER_STREAM_MSG_ID.into(),
                    part_index: 0,
                    delta: " ...live streaming chunk".into(),
                };
                chats::state::apply_chat_delta_event(
                    ui,
                    "local",
                    HELPER_THREAD_ID,
                    Some(serde_json::to_value(patch).expect("chat delta patch")),
                    None,
                );
            }
        }
    }
}

#[derive(Clone, PartialEq, Props)]
struct ProbeProps {
    #[prop(default)]
    surface: Prop<u32>,
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn HoverProbe(props: ProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let surface = Surface::ALL[props.surface.get_untracked() as usize];
    let now_ms = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    ui.page.set(surface.page().into());
    ui.project.set(PROJECT.into());
    if matches!(surface, Surface::Card | Surface::Review) {
        ui.card.set(CARD.into());
    }
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.snapshot.set(snapshot(now_ms));
    // Start just before the minute timer fires so its tick does not expire
    // otherwise unchanged Agent observations in the Inbox projection.
    ui.utility_clock.set(now_ms / 1_000 - 55);
    ui.hosts.set(vec![
        host("local", "Desktop", now_ms),
        host("remote", "Build host", now_ms),
    ]);
    ui.all_runtimes.update(|runtimes| {
        if !runtimes.iter().any(|r| !r.is_identity() && r.id == "agy") {
            runtimes.push(canban_types::RuntimeConfig {
                id: "agy".into(),
                name: Some("Antigravity".into()),
                enabled: true,
                identity: false,
                preset: Some("agy".into()),
                ..Default::default()
            });
        }
    });
    ui.usage.set(json!({"readings": [
        {"provider": "codex", "account": "engineering", "windows": [
            {"name": "Weekly", "used": 41, "resets_at": "2026-07-27T12:02:00Z"}
        ]},
        {"provider": "claude", "account": "engineering", "windows": [
            {"name": "Session", "used": 35, "resets_at": "2026-07-27T12:45:00Z"}
        ]},
        {"provider": "agy", "account": "Current account", "windows": [
            {
                "id": "gemini-weekly",
                "name": "Gemini · Weekly",
                "used": 68.6,
                "remaining": 31.4,
                "resets_at": "2026-07-29T11:30:00Z",
                "summary": true
            },
            {
                "id": "gemini-5h",
                "name": "Gemini · 5h",
                "used": 18.0,
                "remaining": 82.0,
                "resets_at": "2026-07-27T14:30:00Z"
            },
            {
                "id": "3p-weekly",
                "name": "Claude/GPT · Weekly",
                "used": 100.0,
                "remaining": 0.0,
                "resets_at": "2026-07-28T11:30:00Z"
            },
            {
                "id": "3p-5h",
                "name": "Claude/GPT · 5h",
                "disabled": true,
                "resets_at": null
            }
        ]}
    ]}));
    ui.github.gh_status.set(json!({"state": "connected"}));
    if matches!(surface, Surface::Workflows) {
        ui.workflows.drafts.update(|drafts| {
            drafts.insert(
                PROJECT.into(),
                workflows::Draft {
                    base: json!({"sources": [{"filename": WORKFLOW, "source": WORKFLOW_YAML}]}),
                    sources: BTreeMap::from([(WORKFLOW.into(), WORKFLOW_YAML.into())]),
                    selected: WORKFLOW.into(),
                },
            );
        });
    }
    if matches!(surface, Surface::Review) {
        ui.review.set(Some(review_preview()));
    }
    ui.chats.selected_thread.set(MAIN_THREAD_ID.into());
    ui.chats.threads.update(|map| {
        map.insert(
            MAIN_THREAD_ID.into(),
            chats::state::ThreadMessagesState {
                messages: vec![
                    ChatMessage {
                        id: "user-msg-1".into(),
                        thread_id: MAIN_THREAD_ID.into(),
                        sequence: 1,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::User,
                        sender_id: "user".into(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::Text {
                            text: "Check worker health".into(),
                        }],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms - 15_000,
                        updated_at: now_ms - 15_000,
                    },
                    ChatMessage {
                        id: STREAM_MSG_ID.into(),
                        thread_id: MAIN_THREAD_ID.into(),
                        sequence: 2,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::Bot,
                        sender_id: MAIN_BOT_ID.into(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::Text {
                            text: "Inspecting active worker".into(),
                        }],
                        status: ChatMessageStatus::Streaming,
                        created_at: now_ms - 10_000,
                        updated_at: now_ms - 5_000,
                    },
                ],
                loading: false,
                initialized: true,
                highwater_sequence: 2,
                has_more_before: false,
                loading_older: false,
                error: String::new(),
            },
        );
        map.insert(
            HELPER_THREAD_ID.into(),
            chats::state::ThreadMessagesState {
                messages: vec![
                    ChatMessage {
                        id: "helper-user-msg-1".into(),
                        thread_id: HELPER_THREAD_ID.into(),
                        sequence: 1,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::User,
                        sender_id: "user".into(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::Text {
                            text: "Monitor build host".into(),
                        }],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms - 60_000,
                        updated_at: now_ms - 60_000,
                    },
                    ChatMessage {
                        id: HELPER_STREAM_MSG_ID.into(),
                        thread_id: HELPER_THREAD_ID.into(),
                        sequence: 2,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::Bot,
                        sender_id: HELPER_BOT_ID.into(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::Text {
                            text: "Background bot streaming".into(),
                        }],
                        status: ChatMessageStatus::Streaming,
                        created_at: now_ms - 10_000,
                        updated_at: now_ms - 5_000,
                    },
                ],
                loading: false,
                initialized: true,
                highwater_sequence: 2,
                has_more_before: false,
                loading_older: false,
                error: String::new(),
            },
        );
    });

    let step = stored(0_usize);
    view()
        .size_full()
        .child(view().absolute().label(APPLY).on_press(move |_: &()| {
            let i = step.get();
            Perturbation::for_surface(surface)
                .nth(i)
                .expect("fixture perturbation")
                .apply(ui);
            step.replace(i + 1);
        }))
        .child(surface.mount(ui))
}

const WORKFLOW_YAML: &str = r#"
schema: 13
id: nightly
name: Nightly checks
on:
  nightly:
    event: schedule
    cron: "0 13 * * *"
    timezone: UTC
    start_at: checks
steps:
  - id: checks
    name: Check worker
    run: cargo check
"#;

fn snapshot(now_ms: u64) -> Snapshot {
    let mut review_card = fixture_card(
        CARD,
        PROJECT,
        17,
        "Review worker changes",
        "review",
        now_ms - 9_000,
    );
    review_card.worktree = Some("/sim/desktop-review".into());
    review_card.branch = Some("worker-changes".into());
    review_card.human_gate = Some(fixture!({"reason": "Review required"}));
    let mut shipped = fixture_card(
        "shipped",
        PROJECT,
        16,
        "Ship health telemetry",
        "review",
        now_ms - 60_000,
    );
    shipped.resolution = Some(fixture!({
        "resolved_at": now_ms - 10_000, "kind": "merged", "actor": "Maintainer"
    }));
    Snapshot {
        projects: vec![
            project(PROJECT, "Desktop"),
            project("background", "Background"),
        ],
        cards: vec![
            review_card,
            fixture_card(
                ACTIVE_CARD,
                PROJECT,
                18,
                "Implement worker health",
                "develop",
                now_ms - 600_000,
            ),
            fixture_card(
                "earlier",
                PROJECT,
                15,
                "Investigate worker retries",
                "backlog",
                now_ms - 86_400_000,
            ),
            shipped,
            fixture_card(
                "background-card",
                "background",
                1,
                "Maintain build host",
                "develop",
                now_ms - 300_000,
            ),
        ],
        card_summaries: BTreeMap::from([(
            CARD.into(),
            fixture!({
                "last_event_seq": 3, "reply_count": 1, "last_activity_at": now_ms - 8_000,
            }),
        )]),
        reminders: vec![fixture!({
            "id": "review-required", "project_id": PROJECT, "card_id": CARD,
            "message": "Ready for human review", "unread": true, "pending": true,
            "sequence": 3, "created_at": now_ms - 8_000,
        })],
        terminals: vec![
            agent_terminal("active-terminal", PROJECT, ACTIVE_CARD, "codex", now_ms),
            agent_terminal(
                HEARTBEAT_TERMINAL,
                "background",
                "background-card",
                "claude",
                now_ms,
            ),
        ],
        workflow_sources: vec![fixture!({
            "id": "workflow-source", "project_id": PROJECT, "filename": WORKFLOW,
            "workflow_id": "nightly", "revision": 1, "hash": "nightly-v1",
            "revision_id": "nightly-v1", "enabled": true,
            "rules": {"nightly": {"event":"schedule", "cron":"0 13 * * *",
                                  "timezone":"UTC", "start_at":"checks"}},
        })],
        schedule_states: vec![fixture!({
            "id": "nightly-schedule", "project_id": PROJECT, "workflow_id": "nightly",
            "workflow_name": "Nightly checks", "filename": WORKFLOW, "rule_id": "nightly",
            "cron": "0 13 * * *", "timezone": "UTC", "creates_card": false, "enabled": true,
            "last_scheduled_at": now_ms - 3_600_000, "next_run_at": now_ms + 3_600_000,
            "last_run_id": "nightly-run", "run_count": 1, "updated_at": now_ms - 3_600_000,
        })],
        scheduled_runs: vec![fixture!({
            "id": "nightly-run", "schedule_id": "nightly-schedule", "project_id": PROJECT,
            "workflow_id": "nightly", "workflow_name": "Nightly checks", "filename": WORKFLOW,
            "rule_id": "nightly", "cron": "0 13 * * *", "number": 1,
            "trigger_kind": "cron", "creates_card": false, "state": "completed",
            "summary": "Worker checks passed", "scheduled_at": now_ms - 3_600_000,
            "started_at": now_ms - 3_600_000, "completed_at": now_ms - 3_590_000,
            "updated_at": now_ms - 3_590_000,
        })],
        bots: vec![
            Bot {
                id: MAIN_BOT_ID.into(),
                slug: MAIN_BOT_ID.into(),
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
                created_at: now_ms - 86_400_000,
                updated_at: now_ms - 5_000,
            },
            Bot {
                id: HELPER_BOT_ID.into(),
                slug: HELPER_BOT_ID.into(),
                name: "Ops Helper".into(),
                scope: BotScope::Global,
                scope_id: None,
                profile_id: "claude".into(),
                acp_agent: "claude".into(),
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
                last_message_at: now_ms - 5_000,
                last_sequence: 2,
                last_read_sequence: 1,
                unread_count: 1,
                has_unread_error: false,
                last_error: None,
                last_preview: Some("Inspecting active worker".into()),
                active_acp_state: Some(canban_types::AcpSessionState::Running),
                active_orchestration: None,
                archived: false,
                external_channel: None,
                created_at: now_ms - 86_400_000,
            },
            ChatThreadSummary {
                id: HELPER_THREAD_ID.into(),
                owner: ThreadOwner::Bot {
                    bot_id: HELPER_BOT_ID.into(),
                },
                scope_id: None,
                bot_id: Some(HELPER_BOT_ID.into()),
                title: "Ops Helper".into(),
                acp_agent: None,
                acp_model: None,
                reasoning_effort: None,
                orchestrator: None,
                pinned: false,
                last_message_at: now_ms - 60_000,
                last_sequence: 2,
                last_read_sequence: 1,
                unread_count: 1,
                has_unread_error: false,
                last_error: None,
                last_preview: Some("Background bot streaming".into()),
                active_acp_state: Some(canban_types::AcpSessionState::Running),
                active_orchestration: None,
                archived: false,
                external_channel: None,
                created_at: now_ms - 86_400_000,
            },
        ],
        ..Snapshot::default()
    }
}

fn project(id: &str, name: &str) -> Project {
    Project {
        id: id.into(),
        name: name.into(),
        directory: format!("/sim/{id}"),
        target_branch: Some("main".into()),
        workflow: Default::default(),
        created_at: 1,
        github: None,
        detected_github: None,
        github_disconnected: false,
        delivery_mode: Default::default(),
        agent_overrides: BTreeMap::new(),
        tags: Vec::new(),
    }
}

fn fixture_card(
    id: &str,
    project: &str,
    number: u64,
    title: &str,
    stage: &str,
    created_at: u64,
) -> Card {
    fixture!({
        "id": id, "project_id": project, "number": number, "title": title,
        "body": "Check the worker behavior and verify the change before delivery.",
        "stage": stage, "revision": 2, "created_at": created_at,
    })
}

fn agent_terminal(
    id: &str,
    project: &str,
    card_id: &str,
    engine: &str,
    now_ms: u64,
) -> canban_types::TerminalEntry {
    fixture!({
        "id": id, "number": 1, "conversation_id": id, "created_at": now_ms - 120_000,
        "name": canban_types::friendly_agent_engine(engine),
        "agent_engine": engine,
        "agent": {
            "id": id, "project_id": project, "card_id": card_id,
            "state": "running", "stage": "develop", "terminal": id, "core_id": "sim-core",
            "connection_state": "connected", "cwd": format!("/sim/{project}"),
            "profile": {"id": "developer"},
            "started_at": now_ms - 120_000, "lifecycle": {"observed_at": now_ms - 20_000},
            "observed": {"state": "running", "status": {"state": "working"}},
        },
    })
}

fn host(id: &str, name: &str, now_ms: u64) -> HostSummary {
    fixture!({
        "id": id, "name": name, "is_local": id == "local",
        "transport_label": if id == "local" {"Local"} else {"SSH"},
        "endpoint_label": name, "active_agents": 1, "max_agents": 3, "project_count": 1,
        "connection": {"state":"connected", "rtt_ms":12}, "last_synced_at": now_ms - 5000,
    })
}

fn review_preview() -> ReviewPreview {
    fixture!({
        "card_id": CARD, "revision": 2, "target_branch": "main", "target_head": "base",
        "card_head": "head", "source_branch": "worker-changes", "worktree": "/sim/desktop-review",
        "files": ["src/worker.rs"],
        "patch": "diff --git a/src/worker.rs b/src/worker.rs\n--- a/src/worker.rs\n+++ b/src/worker.rs\n@@ -1 +1 @@\n-fn health() -> bool { false }\n+fn health() -> bool { true }\n",
        "truncated": false, "dirty": false, "conflicts": [], "token": "review-token", "merge_allowed": true,
    })
}

type Mounted = SimMountedTree;

pub(super) fn run(seed: u64) -> Result<u64> {
    // Noon UTC, away from the 06:00 Inbox cutoff.
    let now_ms = 1_785_153_600_000 + seed % 1_000;
    let mut trace = EventTrace::new(seed, "ui_hover_stability");
    let mut steps = Vec::new();
    let mut violations = Vec::new();
    let mut setup_errors = Vec::new();
    for (index, surface) in Surface::ALL.into_iter().enumerate() {
        if let Err(error) = inspect_surface(
            index,
            surface,
            now_ms,
            &mut trace,
            &mut steps,
            &mut violations,
        ) {
            setup_errors.push(format!("{}: {error:#}", surface.name()));
        }
    }
    if let Err(error) = verify_rail_long_title_geometry(now_ms, &mut trace) {
        setup_errors.push(format!("Rail long-title geometry: {error:#}"));
    }
    if let Err(error) = verify_chat_running_command_geometry(now_ms, &mut trace) {
        setup_errors.push(format!("Chat running-command geometry: {error:#}"));
    }
    if let Err(error) = verify_desktop_tool_call_zero_flicker(seed, now_ms, &mut trace) {
        setup_errors.push(format!("Desktop tool-call zero-flicker: {error:#}"));
    }
    if let Err(error) = verify_chrome_bar_long_title_geometry(now_ms, &mut trace) {
        setup_errors.push(format!("Chrome bar long-title geometry: {error:#}"));
    }
    if let Err(error) = verify_chrome_bar_git_sync_and_task_btn(seed, now_ms, &mut trace) {
        setup_errors.push(format!("Chrome bar git sync & Task button: {error:#}"));
    }
    if let Err(error) = verify_task_brief_and_outcome_report(now_ms, &mut trace) {
        setup_errors.push(format!("Task brief & outcome report: {error:#}"));
    }
    if let Err(error) = verify_chat_composer_height_geometry(now_ms, &mut trace) {
        setup_errors.push(format!("Chat composer height geometry: {error:#}"));
    }
    if let Err(error) = verify_composer_queue_bar_geometry(now_ms, &mut trace) {
        setup_errors.push(format!("Composer Queue Bar geometry: {error:#}"));
    }
    if let Err(error) = verify_rail_stable_order_and_task_archive(now_ms, &mut trace) {
        setup_errors.push(format!("Rail stable order & task archive: {error:#}"));
    }
    if let Err(error) =
        verify_remote_sidebar_task_passive_read_and_in_flight_guard(now_ms, &mut trace)
    {
        setup_errors.push(format!(
            "Remote sidebar task passive read & InFlightGuard: {error:#}"
        ));
    }
    if let Err(error) = verify_branch_diff_summary_geometry(now_ms, &mut trace) {
        setup_errors.push(format!("Branch diff summary geometry: {error:#}"));
    }
    if let Err(error) = verify_task_merge_failure_attention_icon(now_ms, &mut trace) {
        setup_errors.push(format!("Task merge failure attention icon: {error:#}"));
    }
    if let Err(error) = verify_workbench_diff_status_and_icons(now_ms, &mut trace) {
        setup_errors.push(format!("Workbench diff, status & icons: {error:#}"));
    }
    if let Err(error) = verify_shortcuts_and_new_task_modal(now_ms, &mut trace) {
        setup_errors.push(format!("Shortcuts & New Task modal: {error:#}"));
    }
    if let Err(error) = verify_desktop_chat_ux_and_theme_invariants(seed, now_ms, &mut trace) {
        setup_errors.push(format!("Desktop Chat UX & Theme invariants: {error:#}"));
    }
    if let Err(error) = verify_merge_batch_conv_and_activity_202(now_ms, &mut trace) {
        setup_errors.push(format!("Merge batch conv & Activity #202: {error:#}"));
    }
    if let Err(error) = verify_rail_single_slot_status_indicators(now_ms, &mut trace) {
        setup_errors.push(format!("Rail single-slot status indicators: {error:#}"));
    }
    if let Err(error) = verify_sidebar_new_project_flow(now_ms, &mut trace) {
        setup_errors.push(format!("Sidebar New Project flow: {error:#}"));
    }
    if let Err(error) = verify_swarm_inspector_hover_stability(now_ms, &mut trace) {
        setup_errors.push(format!("Swarm Inspector hover stability: {error:#}"));
    }
    ensure!(
        violations.is_empty() && setup_errors.is_empty(),
        "UI hover stability: {} violations, {} setup errors\n{}",
        violations.len(),
        setup_errors.len(),
        serde_json::to_string_pretty(&json!({
            "seed": seed, "steps": steps, "violations": violations, "setup_errors": setup_errors,
        }))?
    );
    record_coverage_hit(COVERAGE);
    Ok(trace.digest())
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
        created_at: now_ms - 86_400_000,
    });
    ui.snapshot.set(snap);
    ui.chats.selected_thread.set(MAIN_THREAD_ID.into());

    view().size_full().child(canban_ui::sidebar(ui))
}

fn verify_rail_long_title_geometry(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    let long_bot_name = long_title_120("AutonomousReleaseEngineeringCoordinatorBot-", 'B');
    let long_project_name = long_title_120("DistributedDeterministicSimulationWorkspace-", 'P');
    let long_conv_title = long_title_120("InvestigateLongTitleSidebarOverflowRegression-", 'C');
    ensure!(long_bot_name.len() == 120);
    ensure!(long_project_name.len() == 120);
    ensure!(long_conv_title.len() == 120);

    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(1440.), px(1800.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.mount_root(&Root::new::<RailLongTitleProbe>(move || {
        RailLongTitleProps {
            now_ms: now_ms.into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_changes(&mut core, &clock)
        .context("initial mount of RailLongTitleProbe")?;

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

const CHAT_RUNNING_CMD_COVERAGE: &str = "desktop_ui.chat_running_command_bounded_verified";
const TOOL_CALL_COLLAPSED_EXPANDED_COVERAGE: &str =
    "ui_hover_stability.tool_call_collapsed_and_expanded_verified";
const TOOL_CALL_ZERO_FLICKER_COVERAGE: &str =
    "ui_hover_stability.tool_call_zero_flicker_50_burst_verified";

fn long_running_command_200() -> String {
    let mut s =
        "cargo test --workspace --manifest-path /workspace/canban/Cargo.toml -- --nocapture "
            .to_owned();
    while s.len() < 200 {
        s.push('x');
    }
    s.truncate(200);
    s
}

#[derive(Clone, PartialEq, Props)]
struct ChatRunningCommandProps {
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn ChatRunningCommandProbe(props: ChatRunningCommandProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let long_cmd = long_running_command_200();
    let ui = Ui::with_clock(move || now_ms);
    ui.page.set("chats".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.snapshot.set(snapshot(now_ms));
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);
    ui.chats.selected_thread.set(MAIN_THREAD_ID.into());
    ui.chats.threads.update(|map| {
        map.insert(
            MAIN_THREAD_ID.into(),
            chats::state::ThreadMessagesState {
                messages: vec![
                    ChatMessage {
                        id: "user-cmd-1".into(),
                        thread_id: MAIN_THREAD_ID.into(),
                        sequence: 1,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::User,
                        sender_id: "user".into(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::Text {
                            text: "Run full workspace verification".into(),
                        }],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms - 20_000,
                        updated_at: now_ms - 20_000,
                    },
                    ChatMessage {
                        id: "bot-short-tool-1".into(),
                        thread_id: MAIN_THREAD_ID.into(),
                        sequence: 2,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::Bot,
                        sender_id: MAIN_BOT_ID.into(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::ToolCall {
                            id: "short-tc-1".into(),
                            name: "git diff".into(),
                            arguments: json!({"path": "crates/ui/src/chats/view.rs", "flags": "--stat"}),
                            status: "completed".into(),
                            output: Some(json!("clean-diff-output")),
                            error: None,
                        }],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms - 15_000,
                        updated_at: now_ms - 15_000,
                    },
                    ChatMessage {
                        id: "bot-long-single-tool-1".into(),
                        thread_id: MAIN_THREAD_ID.into(),
                        sequence: 3,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::Bot,
                        sender_id: MAIN_BOT_ID.into(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::ToolCall {
                            id: "long-single-tc-1".into(),
                            name: long_cmd.clone(),
                            arguments: json!({"cmd": "long-single-arg"}),
                            status: "completed".into(),
                            output: Some(json!("long-single-output")),
                            error: None,
                        }],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms - 12_000,
                        updated_at: now_ms - 12_000,
                    },
                    ChatMessage {
                        id: "bot-running-cmd-2".into(),
                        thread_id: MAIN_THREAD_ID.into(),
                        sequence: 4,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::Bot,
                        sender_id: MAIN_BOT_ID.into(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![
                            ChatContentPart::ToolCall {
                                id: "tc-1".into(),
                                name: "git status".into(),
                                arguments: json!({"short": true}),
                                status: "completed".into(),
                                output: Some(json!("clean-status")),
                                error: None,
                            },
                            ChatContentPart::ToolCall {
                                id: "tc-2".into(),
                                name: "cargo check".into(),
                                arguments: json!({"workspace": true}),
                                status: "completed".into(),
                                output: Some(json!("check-ok-output")),
                                error: None,
                            },
                            ChatContentPart::ToolCall {
                                id: "tc-3".into(),
                                name: long_cmd,
                                arguments: json!({"cmd": "long-running-arg"}),
                                status: "running".into(),
                                output: None,
                                error: None,
                            },
                        ],
                        status: ChatMessageStatus::Streaming,
                        created_at: now_ms - 10_000,
                        updated_at: now_ms - 2_000,
                    },
                ],
                loading: false,
                initialized: true,
                highwater_sequence: 4,
                has_more_before: false,
                loading_older: false,
                error: String::new(),
            },
        );
    });

    view().w(px(640.)).h(px(900.)).child(chats::screen(ui))
}

fn verify_chat_running_command_geometry(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    let long_cmd = long_running_command_200();
    ensure!(long_cmd.len() == 200);
    let expected_running_summary = "Running 3 tools";
    let expected_single_summary = "Ran 1 tool";

    let chat_width = 640.0_f32;
    let chat_left = 0.0_f32;
    let chat_right = chat_width;

    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(chat_width), px(900.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.mount_root(&Root::new::<ChatRunningCommandProbe>(move || {
        ChatRunningCommandProps {
            now_ms: now_ms.into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_changes(&mut core, &clock)
        .context("initial mount of ChatRunningCommandProbe")?;

    let interactive_ancestor = |m: &Mounted, node_id: NodeId| -> Option<NodeId> {
        let mut cur = m.nodes.get(&node_id).and_then(|n| n.parent);
        while let Some(pid) = cur {
            if let Some(pnode) = m.nodes.get(&pid) {
                if pnode.interactive_excluding(Some(APPLY)) {
                    return Some(pid);
                }
                cur = pnode.parent;
            } else {
                break;
            }
        }
        None
    };

    let is_descendant_of = |m: &Mounted, node_id: NodeId, ancestor: NodeId| -> bool {
        let mut c = m.nodes.get(&node_id).and_then(|n| n.parent);
        while let Some(pid) = c {
            if pid == ancestor {
                return true;
            }
            c = m.nodes.get(&pid).and_then(|n| n.parent);
        }
        false
    };

    let check_bounded = |m: &Mounted, id: NodeId, what: &str| -> Result<(f32, f32, f32, f32)> {
        let rect = m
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

    // 1. Collapsed state: Option A count-only summaries, ZERO <cmd>/tool-name leak!
    let collapsed_texts: Vec<String> = mounted
        .nodes
        .values()
        .map(|n| n.text.clone())
        .filter(|t| !t.is_empty())
        .collect();
    for forbidden in [
        long_cmd.as_str(),
        "cargo test",
        "git diff",
        "git status",
        "cargo check",
        "· 3 tools",
        "Running tools…",
        "Thinking…",
    ] {
        ensure!(
            !collapsed_texts.iter().any(|t| t.contains(forbidden)),
            "collapsed tool-group UI must NEVER leak raw command/tool name or stale footer {forbidden:?}; rendered={collapsed_texts:?}"
        );
    }

    let running_summary_text_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == expected_running_summary).then_some(id))
        .with_context(|| {
            format!(
                "missing collapsed summary {expected_running_summary:?}; rendered texts: {collapsed_texts:?}"
            )
        })?;
    let running_summary_btn_id = interactive_ancestor(&mounted, running_summary_text_id)
        .context("missing interactive summary_btn ancestor for 'Running 3 tools'")?;
    let elapsed_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.text == "10.0s" && is_descendant_of(&mounted, id, running_summary_btn_id))
                .then_some(id)
        })
        .context("missing elapsed timer '10.0s' inside 'Running 3 tools' summary_btn")?;
    let running_chevron_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.text == "▸" && is_descendant_of(&mounted, id, running_summary_btn_id))
                .then_some(id)
        })
        .context("missing collapsed chevron '▸' inside 'Running 3 tools' summary_btn")?;

    let btn_rect = check_bounded(
        &mounted,
        running_summary_btn_id,
        "running tool-group summary_btn",
    )?;
    let text_rect = check_bounded(
        &mounted,
        running_summary_text_id,
        "running tool-group summary text",
    )?;
    let elapsed_rect = check_bounded(&mounted, elapsed_id, "running tool-group elapsed timer")?;
    let chevron_rect = check_bounded(&mounted, running_chevron_id, "running tool-group chevron")?;
    ensure!(
        text_rect.3 <= 24.0 && btn_rect.3 <= 32.0,
        "running tool-group header must stay single-line (text_h={}, btn_h={})",
        text_rect.3,
        btn_rect.3
    );

    // Both 1-tool completed messages must render collapsed as count-only "Ran 1 tool" with "✓" + "▸".
    let mut single_summary_ids: Vec<(f32, NodeId, NodeId)> = mounted
        .nodes
        .iter()
        .filter_map(|(&id, node)| {
            if node.text == expected_single_summary {
                let btn = interactive_ancestor(&mounted, id)?;
                let y = mounted.abs_rect(btn).map(|r| r.1).unwrap_or(0.0);
                Some((y, id, btn))
            } else {
                None
            }
        })
        .collect();
    single_summary_ids.sort_by(|a, b| a.0.total_cmp(&b.0));
    ensure!(
        single_summary_ids.len() == 2,
        "expected exactly 2 collapsed 'Ran 1 tool' headers, found {}: texts={collapsed_texts:?}",
        single_summary_ids.len()
    );
    let (_, short_single_text_id, short_single_btn_id) = single_summary_ids[0];
    let (_, long_single_text_id, long_single_btn_id) = single_summary_ids[1];
    let short_rect = check_bounded(&mounted, short_single_text_id, "short 1-tool summary")?;
    let _long_single_rect = check_bounded(&mounted, long_single_text_id, "long 1-tool summary")?;
    ensure!(
        short_rect.2 > 20.0 && short_rect.3 <= 24.0,
        "1-tool collapsed summary geometry invalid: {short_rect:?}"
    );
    ensure!(
        mounted.nodes.iter().any(|(&id, n)| {
            n.text == "✓" && is_descendant_of(&mounted, id, short_single_btn_id)
        }),
        "1-tool completed summary must show '✓' glyph"
    );

    // 2. Expand 1-tool short view ("git diff") -> full tool name, unclipped status pill, args, output!
    ensure!(
        core.component_event(short_single_btn_id, EventKind::Press, &EventPayload::None),
        "failed to press short 1-tool summary button"
    );
    mounted.pump_with_layout(&mut core, &clock)?;
    let short_tool_name_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.text == "git diff").then_some(id))
        .context("expanded 1-tool view missing full tool name 'git diff'")?;
    let _ = check_bounded(&mounted, short_tool_name_id, "expanded 1-tool name")?;
    let completed_pill_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.text == "Completed").then_some(id))
        .context("expanded 1-tool view missing 'Completed' status pill")?;
    let pill_rect = check_bounded(&mounted, completed_pill_id, "expanded 1-tool status pill")?;
    ensure!(
        pill_rect.2 >= 40.0 && pill_rect.3 <= 28.0,
        "expanded 1-tool status pill clipped or wrapped: {pill_rect:?}"
    );
    ensure!(
        mounted.nodes.values().any(|n| n.text == "Arguments")
            && mounted.nodes.values().any(|n| n.text.contains("--stat"))
            && mounted.nodes.values().any(|n| n.text == "Output")
            && mounted
                .nodes
                .values()
                .any(|n| n.text.contains("clean-diff-output")),
        "expanded 1-tool view must render Arguments, args payload, Output, and output payload"
    );

    // 3. Expand 1-tool 200-char command view -> bounded header with unclipped 'Completed' pill + args + output!
    ensure!(
        core.component_event(long_single_btn_id, EventKind::Press, &EventPayload::None),
        "failed to press 200-char 1-tool summary button"
    );
    mounted.pump_with_layout(&mut core, &clock)?;
    let long_single_name_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.text == long_cmd).then_some(id))
        .context("expanded 200-char 1-tool view missing full command")?;
    let _ = check_bounded(
        &mounted,
        long_single_name_id,
        "expanded 200-char 1-tool name",
    )?;
    let completed_pills: Vec<NodeId> = mounted
        .nodes
        .iter()
        .filter_map(|(&id, n)| (n.text == "Completed").then_some(id))
        .collect();
    ensure!(
        completed_pills.len() == 2,
        "both expanded 1-tool views must render unclipped 'Completed' status pills, got {}",
        completed_pills.len()
    );
    for pid in completed_pills {
        let r = check_bounded(&mounted, pid, "expanded 1-tool Completed pill")?;
        ensure!(
            r.2 >= 40.0 && r.3 <= 28.0,
            "expanded 1-tool Completed pill clipped with 200-char command: {r:?}"
        );
    }
    ensure!(
        mounted
            .nodes
            .values()
            .any(|n| n.text.contains("long-single-arg"))
            && mounted
                .nodes
                .values()
                .any(|n| n.text.contains("long-single-output")),
        "expanded 200-char 1-tool view must render args and output"
    );

    // 4. Expand N-tool active view ("Running 3 tools") -> renders all 3 tool rows, bounded + expandable args/output!
    ensure!(
        core.component_event(
            running_summary_btn_id,
            EventKind::Press,
            &EventPayload::None
        ),
        "failed to press 'Running 3 tools' summary button"
    );
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        mounted.nodes.iter().any(|(&id, n)| {
            n.text == "▾" && is_descendant_of(&mounted, id, running_summary_btn_id)
        }),
        "expanding 'Running 3 tools' must flip chevron to '▾'"
    );
    for row_name in ["git status", "cargo check"] {
        let row_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, n)| (n.text == row_name).then_some(id))
            .with_context(|| format!("expanded N-tool view missing tool row {row_name:?}"))?;
        let _ = check_bounded(&mounted, row_id, row_name)?;
    }
    let long_row_ids: Vec<NodeId> = mounted
        .nodes
        .iter()
        .filter_map(|(&id, n)| (n.text == long_cmd).then_some(id))
        .collect();
    ensure!(
        long_row_ids.len() == 2,
        "expected long_cmd in both expanded 1-tool view and expanded N-tool row, found {}",
        long_row_ids.len()
    );
    for &lid in &long_row_ids {
        let _ = check_bounded(&mounted, lid, "expanded N-tool long_cmd row")?;
    }
    // Expand the cargo check row and long running row inside the N-tool group to verify args & output.
    let cargo_row_btn = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.text == "cargo check").then_some(id))
        .and_then(|id| interactive_ancestor(&mounted, id))
        .context("missing interactive row button for 'cargo check'")?;
    ensure!(
        core.component_event(cargo_row_btn, EventKind::Press, &EventPayload::None),
        "failed to expand 'cargo check' row"
    );
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        mounted
            .nodes
            .values()
            .any(|n| n.text.contains("check-ok-output")),
        "expanding 'cargo check' row inside N-tool view must render its output"
    );
    let long_running_row_btn = long_row_ids
        .iter()
        .filter_map(|&id| interactive_ancestor(&mounted, id))
        .next()
        .context("missing interactive row button for 200-char running row")?;
    ensure!(
        core.component_event(long_running_row_btn, EventKind::Press, &EventPayload::None),
        "failed to expand 200-char running row"
    );
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        mounted
            .nodes
            .values()
            .any(|n| n.text.contains("long-running-arg")),
        "expanding 200-char running row inside N-tool view must render its arguments"
    );

    trace.record_actor(
        100,
        now_ms,
        "Chats",
        "running-command geometry",
        json!({
            "chat_right": chat_right,
            "summary_btn_right": btn_rect.0 + btn_rect.2,
            "summary_text_w": text_rect.2,
            "elapsed_right": elapsed_rect.0 + elapsed_rect.2,
            "chevron_right": chevron_rect.0 + chevron_rect.2,
            "short_tool_w": short_rect.2,
            "pill_w": pill_rect.2,
        })
        .to_string(),
    );
    record_coverage_hit(CHAT_RUNNING_CMD_COVERAGE);
    record_coverage_hit(TOOL_CALL_COLLAPSED_EXPANDED_COVERAGE);
    Ok(())
}

fn verify_desktop_tool_call_zero_flicker(
    seed: u64,
    start_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    type FlickerAct = Box<dyn FnOnce(Ui) + Send>;

    #[derive(Default)]
    struct FlickerDriverState {
        next: Option<FlickerAct>,
    }
    type FlickerDriver = SimPropHandle<FlickerDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct FlickerProbeProps {
        #[prop(default)]
        start_ms: Prop<u64>,
        #[prop(default)]
        sim_clock: Prop<SimPropHandle<Arc<AtomicU64>>>,
        #[prop(default)]
        driver: Prop<FlickerDriver>,
    }

    #[component]
    fn DesktopToolFlickerProbe(props: FlickerProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let start_ms = props.start_ms.get_untracked();
        let sim_clock = Arc::clone(&*props.sim_clock.get_untracked().lock());
        let driver = props.driver.get_untracked();
        let ui = Ui::with_clock(move || sim_clock.load(Ordering::Relaxed));
        ui.page.set("chats".into());
        ui.project.set(PROJECT.into());
        ui.onboarded.set(true);
        ui.snapshot_ready.set(true);
        ui.snapshot.set(snapshot(start_ms));
        ui.hosts.set(vec![host("local", "Desktop", start_ms)]);
        ui.chats.selected_thread.set(MAIN_THREAD_ID.into());
        view()
            .w(px(640.))
            .h(px(900.))
            .relative()
            .child(
                view()
                    .absolute()
                    .label("__desktop_flicker_act")
                    .on_press(move |_: &()| {
                        let act = driver.lock().next.take();
                        if let Some(f) = act {
                            f(ui);
                        }
                    }),
            )
            .child(chats::screen(ui))
    }

    let long_cmd = long_running_command_200();
    let sample_cmds: [&str; 6] = [
        "rg",
        "git diff",
        "bash",
        "cargo test --workspace",
        "rg -n summarize_tool_call_group crates/",
        long_cmd.as_str(),
    ];
    let forbidden_leaks: [&str; 6] = [
        "rg",
        "git diff",
        "bash",
        "cargo test",
        "summarize_tool_call_group",
        &long_cmd[..32],
    ];

    let mut rng = StdRng::seed_from_u64(seed ^ 0xD35C_F11C_0001);
    let mut sim_now_ms = start_ms;
    let clock_atomic = Arc::new(AtomicU64::new(sim_now_ms));
    let clock_handle = SimPropHandle::new(Arc::clone(&clock_atomic));
    let driver = FlickerDriver::default();

    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(sim_now_ms));
    let base_instant = clock.now();
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(640.), px(900.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    let probe_driver = driver.clone();
    let probe_clock = clock_handle.clone();
    core.mount_root(&Root::new::<DesktopToolFlickerProbe>(move || {
        FlickerProbeProps {
            start_ms: start_ms.into(),
            sim_clock: probe_clock.clone().into(),
            driver: probe_driver.clone().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_changes(&mut core, &clock)
        .context("initial mount of DesktopToolFlickerProbe")?;

    let apply = |core: &mut Core<ApproxTextEngine>,
                 mounted: &mut Mounted,
                 clock: &Clock,
                 clock_atomic: &Arc<AtomicU64>,
                 now_ms: u64,
                 act: FlickerAct|
     -> Result<()> {
        clock_atomic.store(now_ms, Ordering::Relaxed);
        clock.advance_to(base_instant + Duration::from_millis(now_ms.saturating_sub(start_ms)));
        driver.lock().next = Some(act);
        mounted.press_label(core, clock, "__desktop_flicker_act")?;
        mounted.pump_with_layout(core, clock)?;
        Ok(())
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum GroupVisualPhase {
        None,
        Running,
        Completed,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum FooterVisualPhase {
        None,
        Thinking,
        RunningTools,
        AwaitingApproval,
        Writing,
    }

    let extract_ui_phases = |m: &Mounted| -> (Option<String>, GroupVisualPhase, FooterVisualPhase) {
        let texts: Vec<&str> = m
            .nodes
            .values()
            .map(|n| n.text.as_str())
            .filter(|t| !t.is_empty())
            .collect();
        let group_label = texts
            .iter()
            .find(|t| t.starts_with("Running ") && (t.ends_with(" tool") || t.ends_with(" tools")))
            .or_else(|| {
                texts.iter().find(|t| {
                    t.starts_with("Ran ")
                        && (t.ends_with(" tool")
                            || t.ends_with(" tools")
                            || t.ends_with(" failed)"))
                })
            })
            .map(|s| (*s).to_owned());
        let group_phase = match group_label.as_deref() {
            Some(l) if l.starts_with("Running ") => GroupVisualPhase::Running,
            Some(l) if l.starts_with("Ran ") => GroupVisualPhase::Completed,
            _ => GroupVisualPhase::None,
        };
        let footer_phase = if texts.contains(&"Awaiting approval") {
            FooterVisualPhase::AwaitingApproval
        } else if texts.contains(&"Thinking…") {
            FooterVisualPhase::Thinking
        } else if texts.contains(&"Running tools…") {
            FooterVisualPhase::RunningTools
        } else if texts.contains(&"Writing…") {
            FooterVisualPhase::Writing
        } else {
            FooterVisualPhase::None
        };
        (group_label, group_phase, footer_phase)
    };

    let assert_no_cmd_leak = |m: &Mounted, step_desc: &str| -> Result<()> {
        for n in m.nodes.values() {
            if n.text.is_empty() {
                continue;
            }
            for leak in forbidden_leaks {
                ensure!(
                    !n.text.contains(leak),
                    "Desktop collapsed/footer leaked command token {leak:?} at {step_desc}: rendered text={:?}",
                    n.text
                );
            }
        }
        Ok(())
    };

    let user_msg = ChatMessage {
        id: "flicker-user-1".into(),
        thread_id: MAIN_THREAD_ID.into(),
        sequence: 1,
        client_request_key: None,
        sender_kind: ChatSenderKind::User,
        sender_id: "user".into(),
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Text {
            text: "Audit workspace across 50 steps".into(),
        }],
        status: ChatMessageStatus::Completed,
        created_at: start_ms - 1_000,
        updated_at: start_ms - 1_000,
    };

    let mut snap = snapshot(start_ms);
    if let Some(t) = snap
        .chat_threads
        .iter_mut()
        .find(|t| t.id == MAIN_THREAD_ID)
    {
        t.active_acp_state = Some(AcpSessionState::Running);
    }

    let mut burst_msg = ChatMessage {
        id: "flicker-bot-50".into(),
        thread_id: MAIN_THREAD_ID.into(),
        sequence: 2,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.into(),
        profile_id: None,
        external_sender: None,
        parts: Vec::new(),
        status: ChatMessageStatus::Streaming,
        created_at: start_ms,
        updated_at: start_ms,
    };

    let mut group_timeline: Vec<(GroupVisualPhase, u64)> = Vec::new();
    let mut footer_timeline: Vec<(FooterVisualPhase, u64)> = Vec::new();
    let mut record_timeline = |gp: GroupVisualPhase, fp: FooterVisualPhase, ts: u64| {
        if group_timeline.last().map(|(p, _)| *p) != Some(gp) {
            group_timeline.push((gp, ts));
        }
        if footer_timeline.last().map(|(p, _)| *p) != Some(fp) {
            footer_timeline.push((fp, ts));
        }
    };

    let mut observed_labels: Vec<String> = Vec::new();
    let mut steps_sampled: u64 = 0;

    let push_state = |core: &mut Core<ApproxTextEngine>,
                      mounted: &mut Mounted,
                      clock: &Clock,
                      clock_atomic: &Arc<AtomicU64>,
                      now_ms: u64,
                      snap: &Snapshot,
                      msgs: &[ChatMessage]|
     -> Result<()> {
        let snap_clone = snap.clone();
        let msgs_clone = msgs.to_vec();
        apply(
            core,
            mounted,
            clock,
            clock_atomic,
            now_ms,
            Box::new(move |ui| {
                batch(move || {
                    ui.runtime_clock.set(now_ms);
                    ui.snapshot.set(snap_clone);
                    ui.chats.threads.update(|map| {
                        let hw = msgs_clone.iter().map(|m| m.sequence).max().unwrap_or(0);
                        map.insert(
                            MAIN_THREAD_ID.into(),
                            chats::state::ThreadMessagesState {
                                messages: msgs_clone,
                                loading: false,
                                initialized: true,
                                highwater_sequence: hw,
                                has_more_before: false,
                                loading_older: false,
                                error: String::new(),
                            },
                        );
                    });
                });
            }),
        )
    };

    // Drive 50 back-to-back tool calls with seed-randomized <500ms run & gap timings.
    for tool_idx in 1..=50_usize {
        let cmd_name = sample_cmds[(tool_idx - 1 + (seed as usize)) % sample_cmds.len()].to_owned();
        let tool_id = format!("burst-tc-{tool_idx}");
        let expected_noun = if tool_idx == 1 { "tool" } else { "tools" };
        let expected_label = format!("Running {tool_idx} {expected_noun}");

        // (a) Tool starts (`status: "running"`)
        burst_msg.parts.push(ChatContentPart::ToolCall {
            id: tool_id,
            name: cmd_name,
            arguments: json!({"step": tool_idx, "cmd": "bash -c rg"}),
            status: "running".into(),
            output: None,
            error: None,
        });
        burst_msg.updated_at = sim_now_ms;
        let msgs = vec![user_msg.clone(), burst_msg.clone()];

        // Sample production projections on start
        let summary = chats::state::summarize_tool_call_group(&burst_msg.parts, true, true);
        ensure!(
            summary.tool_count == tool_idx
                && summary.is_active
                && summary.has_in_progress_tool
                && summary.label == expected_label,
            "Desktop start projection mismatch at tool {tool_idx}: {summary:?}"
        );
        ensure!(
            chats::state::is_trailing_tool_group_active(&burst_msg),
            "is_trailing_tool_group_active must be true on tool {tool_idx} start"
        );
        ensure!(
            chats::state::effective_tool_call_status("running", true) == "running",
            "effective_tool_call_status must preserve 'running' while streaming"
        );
        let phase = chats::state::streaming_phase_and_start(&snap, MAIN_THREAD_ID, &msgs);
        ensure!(
            phase.as_ref().map(|(p, _)| p.as_str()) == Some("Running tools…"),
            "streaming_phase_and_start mismatch at tool {tool_idx} start: {phase:?}"
        );

        push_state(
            &mut core,
            &mut mounted,
            &clock,
            &clock_atomic,
            sim_now_ms,
            &snap,
            &msgs,
        )?;
        assert_no_cmd_leak(&mounted, &format!("tool {tool_idx} start"))?;
        let (lbl, gp, fp) = extract_ui_phases(&mounted);
        ensure!(
            lbl.as_deref() == Some(expected_label.as_str())
                && gp == GroupVisualPhase::Running
                && fp == FooterVisualPhase::None,
            "Desktop UI mismatch at tool {tool_idx} start: lbl={lbl:?} gp={gp:?} fp={fp:?}"
        );
        if observed_labels.last() != Some(&expected_label) {
            observed_labels.push(expected_label.clone());
        }
        record_timeline(gp, fp, sim_now_ms);
        steps_sampled += 1;

        // (b) Tool runs for 20ms..180ms (seed RNG) and completes (`status: "completed"`)
        let run_dur_ms: u64 = rng.random_range(20..=180);
        sim_now_ms += run_dur_ms;
        if let Some(ChatContentPart::ToolCall { status, output, .. }) = burst_msg.parts.last_mut() {
            *status = "completed".into();
            *output = Some(json!("ok"));
        }
        burst_msg.updated_at = sim_now_ms;
        let msgs = vec![user_msg.clone(), burst_msg.clone()];

        let summary_done = chats::state::summarize_tool_call_group(&burst_msg.parts, true, true);
        ensure!(
            summary_done.tool_count == tool_idx
                && summary_done.is_active
                && !summary_done.has_in_progress_tool
                && summary_done.label == expected_label,
            "Desktop tool-complete projection must hold active '{expected_label}' across inter-tool gap: {summary_done:?}"
        );
        ensure!(
            chats::state::is_trailing_tool_group_active(&burst_msg),
            "is_trailing_tool_group_active must stay true immediately after tool {tool_idx} completes"
        );
        push_state(
            &mut core,
            &mut mounted,
            &clock,
            &clock_atomic,
            sim_now_ms,
            &snap,
            &msgs,
        )?;
        assert_no_cmd_leak(&mounted, &format!("tool {tool_idx} complete"))?;
        let (lbl, gp, fp) = extract_ui_phases(&mounted);
        ensure!(
            lbl.as_deref() == Some(expected_label.as_str())
                && gp == GroupVisualPhase::Running
                && fp == FooterVisualPhase::None,
            "Desktop <500ms flicker detected on tool {tool_idx} complete! lbl={lbl:?} gp={gp:?} fp={fp:?}"
        );
        record_timeline(gp, fp, sim_now_ms);
        steps_sampled += 1;

        // Mid-burst WaitingPermission parity check at tool 25 (must show "Awaiting approval", never "Thinking…")
        if tool_idx == 25 {
            sim_now_ms += 40;
            if let Some(t) = snap
                .chat_threads
                .iter_mut()
                .find(|t| t.id == MAIN_THREAD_ID)
            {
                t.active_acp_state = Some(AcpSessionState::WaitingPermission);
            }
            let phase_wp = chats::state::streaming_phase_and_start(&snap, MAIN_THREAD_ID, &msgs);
            ensure!(
                phase_wp.as_ref().map(|(p, _)| p.as_str()) == Some("Awaiting approval"),
                "Desktop WaitingPermission projection must be 'Awaiting approval', got {phase_wp:?}"
            );
            push_state(
                &mut core,
                &mut mounted,
                &clock,
                &clock_atomic,
                sim_now_ms,
                &snap,
                &msgs,
            )?;
            assert_no_cmd_leak(&mounted, "tool 25 WaitingPermission")?;
            let (lbl_wp, gp_wp, fp_wp) = extract_ui_phases(&mounted);
            ensure!(
                lbl_wp.as_deref() == Some(expected_label.as_str())
                    && gp_wp == GroupVisualPhase::Running
                    && fp_wp == FooterVisualPhase::AwaitingApproval
                    && !mounted.nodes.values().any(|n| n.text == "Thinking…"),
                "Desktop WaitingPermission must show 'Awaiting approval' without flashing 'Thinking…': lbl={lbl_wp:?} gp={gp_wp:?} fp={fp_wp:?}"
            );
            record_timeline(gp_wp, fp_wp, sim_now_ms);
            steps_sampled += 1;

            // Resume running after permission granted
            sim_now_ms += 40;
            if let Some(t) = snap
                .chat_threads
                .iter_mut()
                .find(|t| t.id == MAIN_THREAD_ID)
            {
                t.active_acp_state = Some(AcpSessionState::Running);
            }
            push_state(
                &mut core,
                &mut mounted,
                &clock,
                &clock_atomic,
                sim_now_ms,
                &snap,
                &msgs,
            )?;
            let (lbl_res, gp_res, fp_res) = extract_ui_phases(&mounted);
            ensure!(
                lbl_res.as_deref() == Some(expected_label.as_str())
                    && gp_res == GroupVisualPhase::Running
                    && fp_res == FooterVisualPhase::None,
                "Desktop resume after WaitingPermission must suppress footer cleanly: lbl={lbl_res:?} gp={gp_res:?} fp={fp_res:?}"
            );
            record_timeline(gp_res, fp_res, sim_now_ms);
            steps_sampled += 1;
        }

        // (c) Inter-tool gap (30ms..150ms total, including empty/whitespace Text and Thinking frames!)
        if tool_idx < 50 {
            let total_gap_ms: u64 = rng.random_range(30..=150);
            let gap_part_1 = total_gap_ms / 3;
            let gap_part_2 = total_gap_ms / 3;
            let gap_part_3 = total_gap_ms - gap_part_1 - gap_part_2;

            // Empty/whitespace Text frame
            sim_now_ms += gap_part_1;
            burst_msg.parts.push(ChatContentPart::Text {
                text: "  \n\t ".into(),
            });
            burst_msg.updated_at = sim_now_ms;
            let msgs_ws = vec![user_msg.clone(), burst_msg.clone()];
            ensure!(
                chats::state::is_trailing_tool_group_active(&burst_msg),
                "whitespace Text frame must NOT break trailing tool group at tool {tool_idx}"
            );
            push_state(
                &mut core,
                &mut mounted,
                &clock,
                &clock_atomic,
                sim_now_ms,
                &snap,
                &msgs_ws,
            )?;
            assert_no_cmd_leak(&mounted, &format!("tool {tool_idx} empty Text gap"))?;
            let (lbl_ws, gp_ws, fp_ws) = extract_ui_phases(&mounted);
            ensure!(
                lbl_ws.as_deref() == Some(expected_label.as_str())
                    && gp_ws == GroupVisualPhase::Running
                    && fp_ws == FooterVisualPhase::None,
                "Desktop <500ms flicker on empty Text gap after tool {tool_idx}: lbl={lbl_ws:?} gp={gp_ws:?} fp={fp_ws:?}"
            );
            record_timeline(gp_ws, fp_ws, sim_now_ms);
            steps_sampled += 1;

            // Thinking frame
            sim_now_ms += gap_part_2;
            burst_msg.parts.push(ChatContentPart::Thinking {
                text: format!("Planning next tool call after step {tool_idx}"),
            });
            burst_msg.updated_at = sim_now_ms;
            let msgs_th = vec![user_msg.clone(), burst_msg.clone()];
            ensure!(
                chats::state::is_trailing_tool_group_active(&burst_msg),
                "Thinking frame must NOT break trailing tool group at tool {tool_idx}"
            );
            push_state(
                &mut core,
                &mut mounted,
                &clock,
                &clock_atomic,
                sim_now_ms,
                &snap,
                &msgs_th,
            )?;
            assert_no_cmd_leak(&mounted, &format!("tool {tool_idx} Thinking gap"))?;
            let (lbl_th, gp_th, fp_th) = extract_ui_phases(&mounted);
            ensure!(
                lbl_th.as_deref() == Some(expected_label.as_str())
                    && gp_th == GroupVisualPhase::Running
                    && fp_th == FooterVisualPhase::None,
                "Desktop <500ms Thinking flicker after tool {tool_idx}: lbl={lbl_th:?} gp={gp_th:?} fp={fp_th:?}"
            );
            record_timeline(gp_th, fp_th, sim_now_ms);
            steps_sampled += 1;

            sim_now_ms += gap_part_3;
        }
    }

    // (d) Final non-empty Text arrives while still Streaming -> single transition to "Ran 50 tools" + "Writing…"
    sim_now_ms += 60;
    burst_msg.parts.push(ChatContentPart::Text {
        text: "Completed all 50 deterministic verification checks.".into(),
    });
    burst_msg.updated_at = sim_now_ms;
    let msgs_final_stream = vec![user_msg.clone(), burst_msg.clone()];
    ensure!(
        !chats::state::is_trailing_tool_group_active(&burst_msg),
        "non-empty final Text must end trailing tool group active state"
    );
    let phase_writing =
        chats::state::streaming_phase_and_start(&snap, MAIN_THREAD_ID, &msgs_final_stream);
    ensure!(
        phase_writing.as_ref().map(|(p, _)| p.as_str()) == Some("Writing…"),
        "streaming_phase_and_start with final Text must be 'Writing…', got {phase_writing:?}"
    );
    push_state(
        &mut core,
        &mut mounted,
        &clock,
        &clock_atomic,
        sim_now_ms,
        &snap,
        &msgs_final_stream,
    )?;
    assert_no_cmd_leak(&mounted, "final streaming text")?;
    let (lbl_txt, gp_txt, fp_txt) = extract_ui_phases(&mounted);
    ensure!(
        lbl_txt.as_deref() == Some("Ran 50 tools")
            && gp_txt == GroupVisualPhase::Completed
            && fp_txt == FooterVisualPhase::Writing,
        "Desktop final streaming text transition mismatch: lbl={lbl_txt:?} gp={gp_txt:?} fp={fp_txt:?}"
    );
    observed_labels.push("Ran 50 tools".to_owned());
    record_timeline(gp_txt, fp_txt, sim_now_ms);
    steps_sampled += 1;

    // (e) Message transitions to Completed -> footer clears, group remains "Ran 50 tools"
    sim_now_ms += 50;
    burst_msg.status = ChatMessageStatus::Completed;
    burst_msg.updated_at = sim_now_ms;
    if let Some(t) = snap
        .chat_threads
        .iter_mut()
        .find(|t| t.id == MAIN_THREAD_ID)
    {
        t.active_acp_state = None;
    }
    let msgs_done = vec![user_msg.clone(), burst_msg.clone()];
    ensure!(
        chats::state::streaming_phase_and_start(&snap, MAIN_THREAD_ID, &msgs_done).is_none(),
        "completed thread must have no streaming phase"
    );
    push_state(
        &mut core,
        &mut mounted,
        &clock,
        &clock_atomic,
        sim_now_ms,
        &snap,
        &msgs_done,
    )?;
    assert_no_cmd_leak(&mounted, "message completed")?;
    let (lbl_done, gp_done, fp_done) = extract_ui_phases(&mounted);
    ensure!(
        lbl_done.as_deref() == Some("Ran 50 tools")
            && gp_done == GroupVisualPhase::Completed
            && fp_done == FooterVisualPhase::None,
        "Desktop completed message mismatch: lbl={lbl_done:?} gp={gp_done:?} fp={fp_done:?}"
    );
    record_timeline(gp_done, fp_done, sim_now_ms);
    steps_sampled += 1;

    // Verify monotonic label sequence: Running 1 tool -> Running 2 tools -> ... -> Running 50 tools -> Ran 50 tools
    let mut expected_sequence: Vec<String> = (1..=50_usize)
        .map(|i| {
            let noun = if i == 1 { "tool" } else { "tools" };
            format!("Running {i} {noun}")
        })
        .collect();
    expected_sequence.push("Ran 50 tools".to_owned());
    ensure!(
        observed_labels == expected_sequence,
        "Desktop collapsed label sequence was not strictly monotonic: observed_len={} expected_len={}",
        observed_labels.len(),
        expected_sequence.len()
    );

    // Hard <500ms flicker dwell timeline check across entire burst!
    ensure!(
        group_timeline.len() == 2
            && group_timeline[0].0 == GroupVisualPhase::Running
            && group_timeline[1].0 == GroupVisualPhase::Completed,
        "Desktop group visual timeline must have exactly one Running -> Completed transition (ZERO <500ms flickers): {group_timeline:?}"
    );
    for win in group_timeline.windows(2) {
        let dwell_ms = win[1].1.saturating_sub(win[0].1);
        ensure!(
            dwell_ms >= 500,
            "Desktop group phase {:?} dwelled only {dwell_ms}ms (<500ms flicker): {group_timeline:?}",
            win[0].0
        );
    }
    ensure!(
        !footer_timeline.iter().any(|(p, _)| matches!(
            p,
            FooterVisualPhase::Thinking | FooterVisualPhase::RunningTools
        )),
        "Desktop streaming footer must NEVER flash Thinking… or Running tools… during tool burst: {footer_timeline:?}"
    );

    // (f) Open ActionCard mid-stream WaitingPermission parity (without active_acp_state = WaitingPermission)
    sim_now_ms += 100;
    if let Some(t) = snap
        .chat_threads
        .iter_mut()
        .find(|t| t.id == MAIN_THREAD_ID)
    {
        t.active_acp_state = Some(AcpSessionState::Running);
    }
    let action_card_msg = ChatMessage {
        id: "flicker-action-card".into(),
        thread_id: MAIN_THREAD_ID.into(),
        sequence: 2,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.into(),
        profile_id: None,
        external_sender: None,
        parts: vec![
            ChatContentPart::ToolCall {
                id: "ac-tc-1".into(),
                name: "bash".into(),
                arguments: json!({"cmd": "rm -rf /tmp/demo"}),
                status: "completed".into(),
                output: Some(json!("ok")),
                error: None,
            },
            ChatContentPart::ActionCard(ActionCard {
                action_id: "act-perm-desktop-1".into(),
                kind: "acp_permission".into(),
                title: "Approve command execution".into(),
                body: "Allow shell step".into(),
                status: "open".into(),
                options: Vec::new(),
                resource_ref: None,
                payload: json!({}),
            }),
        ],
        status: ChatMessageStatus::Streaming,
        created_at: sim_now_ms - 500,
        updated_at: sim_now_ms,
    };
    let msgs_ac = vec![user_msg.clone(), action_card_msg];
    let phase_ac = chats::state::streaming_phase_and_start(&snap, MAIN_THREAD_ID, &msgs_ac);
    ensure!(
        phase_ac.as_ref().map(|(p, _)| p.as_str()) == Some("Awaiting approval"),
        "Desktop open ActionCard projection must be 'Awaiting approval', got {phase_ac:?}"
    );
    push_state(
        &mut core,
        &mut mounted,
        &clock,
        &clock_atomic,
        sim_now_ms,
        &snap,
        &msgs_ac,
    )?;
    let (_, _, fp_ac) = extract_ui_phases(&mounted);
    ensure!(
        fp_ac == FooterVisualPhase::AwaitingApproval
            && !mounted.nodes.values().any(|n| n.text == "Thinking…"),
        "Desktop open ActionCard must render 'Awaiting approval' without flashing 'Thinking…', got {fp_ac:?}"
    );

    // (g) Failed tool counts: 1-tool failed & N-tool with K failed
    sim_now_ms += 100;
    if let Some(t) = snap
        .chat_threads
        .iter_mut()
        .find(|t| t.id == MAIN_THREAD_ID)
    {
        t.active_acp_state = None;
    }
    let failed_single_parts = vec![ChatContentPart::ToolCall {
        id: "fail-1".into(),
        name: "bash".into(),
        arguments: json!({}),
        status: "failed".into(),
        output: None,
        error: Some("exit 1".into()),
    }];
    let fail_1_sum = chats::state::summarize_tool_call_group(&failed_single_parts, false, false);
    ensure!(
        fail_1_sum.label == "Ran 1 tool (1 failed)"
            && fail_1_sum.failed_count == 1
            && fail_1_sum.last_tool_failed
            && !fail_1_sum.is_active,
        "1-tool failure summary mismatch: {fail_1_sum:?}"
    );
    let failed_multi_parts = vec![
        ChatContentPart::ToolCall {
            id: "fm-1".into(),
            name: "rg".into(),
            arguments: json!({}),
            status: "completed".into(),
            output: Some(json!("ok")),
            error: None,
        },
        ChatContentPart::ToolCall {
            id: "fm-2".into(),
            name: "git diff".into(),
            arguments: json!({}),
            status: "failed".into(),
            output: None,
            error: Some("err".into()),
        },
        ChatContentPart::ToolCall {
            id: "fm-3".into(),
            name: "bash".into(),
            arguments: json!({}),
            status: "error".into(),
            output: None,
            error: Some("err".into()),
        },
        ChatContentPart::ToolCall {
            id: "fm-4".into(),
            name: long_cmd.clone(),
            arguments: json!({}),
            status: "completed".into(),
            output: Some(json!("ok")),
            error: None,
        },
    ];
    let fail_multi_sum = chats::state::summarize_tool_call_group(&failed_multi_parts, false, false);
    ensure!(
        fail_multi_sum.label == "Ran 4 tools (2 failed)"
            && fail_multi_sum.failed_count == 2
            && !fail_multi_sum.last_tool_failed
            && !fail_multi_sum.is_active,
        "N-tool recovered failure summary mismatch (last tool succeeded -> success style + failed count): {fail_multi_sum:?}"
    );
    let failed_msg = ChatMessage {
        id: "flicker-failed-4".into(),
        thread_id: MAIN_THREAD_ID.into(),
        sequence: 2,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.into(),
        profile_id: None,
        external_sender: None,
        parts: failed_multi_parts,
        status: ChatMessageStatus::Completed,
        created_at: sim_now_ms - 500,
        updated_at: sim_now_ms,
    };
    push_state(
        &mut core,
        &mut mounted,
        &clock,
        &clock_atomic,
        sim_now_ms,
        &snap,
        &[user_msg.clone(), failed_msg],
    )?;
    assert_no_cmd_leak(&mounted, "failed N-tool message")?;
    let (lbl_fail, gp_fail, _) = extract_ui_phases(&mounted);
    ensure!(
        lbl_fail.as_deref() == Some("Ran 4 tools (2 failed)")
            && gp_fail == GroupVisualPhase::Completed
            && mounted.nodes.values().any(|n| n.text == "✓")
            && !mounted.nodes.values().any(|n| n.text == "×"),
        "Desktop recovered N-tool failure must render success glyph '✓' (not '×') alongside 'Ran 4 tools (2 failed)': lbl={lbl_fail:?} gp={gp_fail:?}"
    );
    // When the LAST tool in the group fails -> render failure style '×' alongside failed count.
    let tail_failed_parts = vec![
        ChatContentPart::ToolCall {
            id: "tf-1".into(),
            name: "rg".into(),
            arguments: json!({}),
            status: "completed".into(),
            output: Some(json!("ok")),
            error: None,
        },
        ChatContentPart::ToolCall {
            id: "tf-2".into(),
            name: "bash".into(),
            arguments: json!({}),
            status: "failed".into(),
            output: None,
            error: Some("exit 1".into()),
        },
    ];
    let tail_failed_sum = chats::state::summarize_tool_call_group(&tail_failed_parts, false, false);
    ensure!(
        tail_failed_sum.label == "Ran 2 tools (1 failed)"
            && tail_failed_sum.failed_count == 1
            && tail_failed_sum.last_tool_failed
            && !tail_failed_sum.is_active,
        "N-tool tail-failure summary mismatch: {tail_failed_sum:?}"
    );
    let tail_failed_msg = ChatMessage {
        id: "flicker-tail-failed-2".into(),
        thread_id: MAIN_THREAD_ID.into(),
        sequence: 2,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.into(),
        profile_id: None,
        external_sender: None,
        parts: tail_failed_parts,
        status: ChatMessageStatus::Completed,
        created_at: sim_now_ms - 500,
        updated_at: sim_now_ms,
    };
    push_state(
        &mut core,
        &mut mounted,
        &clock,
        &clock_atomic,
        sim_now_ms,
        &snap,
        &[user_msg.clone(), tail_failed_msg],
    )?;
    assert_no_cmd_leak(&mounted, "tail-failed N-tool message")?;
    let (lbl_tail_fail, gp_tail_fail, _) = extract_ui_phases(&mounted);
    ensure!(
        lbl_tail_fail.as_deref() == Some("Ran 2 tools (1 failed)")
            && gp_tail_fail == GroupVisualPhase::Completed
            && mounted.nodes.values().any(|n| n.text == "×")
            && !mounted.nodes.values().any(|n| n.text == "✓"),
        "Desktop tail-failed N-tool must render failure glyph '×' (not '✓') alongside 'Ran 2 tools (1 failed)': lbl={lbl_tail_fail:?} gp={gp_tail_fail:?}"
    );

    // (h) Terminal messages (Completed / Interrupted / Failed) with orphaned `status: "running"` tool
    for (idx, terminal_status) in [
        ChatMessageStatus::Completed,
        ChatMessageStatus::Interrupted,
        ChatMessageStatus::Failed,
    ]
    .into_iter()
    .enumerate()
    {
        sim_now_ms += 100;
        let orphan_parts = vec![ChatContentPart::ToolCall {
            id: format!("orphan-tc-{idx}"),
            name: "git diff".into(),
            arguments: json!({}),
            status: "running".into(),
            output: None,
            error: None,
        }];
        ensure!(
            chats::state::effective_tool_call_status("running", false) == "interrupted",
            "terminal orphaned 'running' tool must normalize to 'interrupted'"
        );
        let orphan_sum = chats::state::summarize_tool_call_group(&orphan_parts, false, false);
        ensure!(
            !orphan_sum.is_active
                && !orphan_sum.has_in_progress_tool
                && orphan_sum.label == "Ran 1 tool",
            "terminal {terminal_status:?} orphaned running tool must render completed/interrupted (not Running): {orphan_sum:?}"
        );
        let orphan_msg = ChatMessage {
            id: format!("flicker-orphan-{idx}"),
            thread_id: MAIN_THREAD_ID.into(),
            sequence: 2,
            client_request_key: None,
            sender_kind: ChatSenderKind::Bot,
            sender_id: MAIN_BOT_ID.into(),
            profile_id: None,
            external_sender: None,
            parts: orphan_parts,
            status: terminal_status,
            created_at: sim_now_ms - 500,
            updated_at: sim_now_ms,
        };
        push_state(
            &mut core,
            &mut mounted,
            &clock,
            &clock_atomic,
            sim_now_ms,
            &snap,
            &[user_msg.clone(), orphan_msg],
        )?;
        assert_no_cmd_leak(&mounted, &format!("terminal orphan {terminal_status:?}"))?;
        let (lbl_orph, gp_orph, fp_orph) = extract_ui_phases(&mounted);
        ensure!(
            lbl_orph.as_deref() == Some("Ran 1 tool")
                && gp_orph == GroupVisualPhase::Completed
                && fp_orph == FooterVisualPhase::None,
            "Desktop terminal {terminal_status:?} orphaned tool must never render Running: lbl={lbl_orph:?} gp={gp_orph:?} fp={fp_orph:?}"
        );
        // Expand the orphaned 1-tool group on the first terminal case and verify status pill is "Interrupted" (not "Running")
        if idx == 0 {
            let ran_btn = mounted
                .nodes
                .iter()
                .find_map(|(&id, n)| (n.text == "Ran 1 tool").then_some(id))
                .and_then(|id| {
                    let mut c = mounted.nodes[&id].parent;
                    while let Some(pid) = c {
                        if mounted
                            .nodes
                            .get(&pid)
                            .is_some_and(|p| p.interactive_excluding(Some(APPLY)))
                        {
                            return Some(pid);
                        }
                        c = mounted.nodes.get(&pid).and_then(|p| p.parent);
                    }
                    None
                })
                .context("missing interactive button for terminal orphaned 'Ran 1 tool'")?;
            ensure!(
                core.component_event(ran_btn, EventKind::Press, &EventPayload::None),
                "failed to expand terminal orphaned 1-tool group"
            );
            mounted.pump_with_layout(&mut core, &clock)?;
            ensure!(
                mounted.nodes.values().any(|n| n.text == "Interrupted")
                    && !mounted.nodes.values().any(|n| n.text == "Running"),
                "expanded terminal orphaned running tool must render 'Interrupted' pill, never 'Running'"
            );
        }
    }

    trace.record_actor(
        101,
        sim_now_ms,
        "Chats",
        "desktop_tool_call_zero_flicker",
        json!({
            "seed": seed,
            "tools": 50,
            "steps_sampled": steps_sampled,
            "total_elapsed_ms": sim_now_ms - start_ms,
            "group_transitions": group_timeline.len(),
            "footer_transitions": footer_timeline.len(),
        })
        .to_string(),
    );
    trace.mix_u64(steps_sampled ^ (sim_now_ms - start_ms));
    record_coverage_hit(TOOL_CALL_ZERO_FLICKER_COVERAGE);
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
                error: String::new(),
            },
        );
    });

    view().w(px(1024.)).h(px(768.)).child(frame::screen(ui))
}

fn verify_chrome_bar_long_title_geometry(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    let long_title = long_task_title_160();
    ensure!(long_title.len() == 160);
    let viewport_w = 1024.0_f32;
    let viewport_h = 768.0_f32;

    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(viewport_w), px(viewport_h)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.mount_root(&Root::new::<ChromeBarLongTitleProbe>(move || {
        ChromeBarLongTitleProps {
            now_ms: now_ms.into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_with_layout(&mut core, &clock)
        .context("initial mount of ChromeBarLongTitleProbe")?;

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

const TASK_BRIEF_OUTCOME_COVERAGE: &str = "desktop_ui.task_brief_and_outcome_report_verified";
const WORKFLOW_PROMPT_SENTINEL: &str = "RAW_PROMPT_BODY_SENTINEL_HIDDEN_BY_DEFAULT";

#[derive(Clone, PartialEq, Props)]
struct TaskBriefOutcomeProps {
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn TaskBriefOutcomeProbe(props: TaskBriefOutcomeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let task_card_id = "task-brief-card";
    let task_thread_id = "thread:card:task-brief-card";

    let ui = Ui::with_clock(move || now_ms);
    ui.page.set("chats".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);

    let mut snap = snapshot(now_ms);
    snap.cards.push(fixture_card(
        task_card_id,
        PROJECT,
        42,
        "Fix keepalive timeout",
        "develop",
        now_ms - 30_000,
    ));
    snap.chat_threads.push(ChatThreadSummary {
        id: task_thread_id.into(),
        owner: ThreadOwner::Resource(ResourceRef::new("card", task_card_id, Some(PROJECT.into()))),
        scope_id: Some(PROJECT.into()),
        bot_id: None,
        title: "Fix keepalive timeout".into(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms - 5_000,
        last_sequence: 2,
        last_read_sequence: 2,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: Some("Fixed keepalive timeout cleanly.".into()),
        active_acp_state: None,
        active_orchestration: None,
        archived: false,
        external_channel: None,
        created_at: now_ms - 30_000,
    });
    ui.snapshot.set(snap);
    ui.chats.selected_thread.set(task_thread_id.into());

    let long_workflow_prompt = format!(
        "# Workflow Instructions\n\
         You are an autonomous developer working on this task.\n\
         Always run verification before reporting.\n\n\
         ## Task\n\
         Fix keepalive timeout in the sync transport layer.\n\n\
         Detailed checklist:\n\
         - {WORKFLOW_PROMPT_SENTINEL}\n\
         - Inspect reconnect backoff and heartbeat jitter.\n"
    );

    ui.chats.threads.update(|map| {
        map.insert(
            task_thread_id.into(),
            chats::state::ThreadMessagesState {
                messages: vec![
                    ChatMessage {
                        id: "wf-start-msg-1".into(),
                        thread_id: task_thread_id.into(),
                        sequence: 1,
                        client_request_key: Some("wf:run-1:agent:develop:1".into()),
                        sender_kind: ChatSenderKind::System,
                        sender_id: "workflow:run-1".into(),
                        profile_id: Some("developer".into()),
                        external_sender: None,
                        parts: vec![ChatContentPart::Text {
                            text: long_workflow_prompt,
                        }],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms - 25_000,
                        updated_at: now_ms - 25_000,
                    },
                    ChatMessage {
                        id: "agent-outcome-msg-2".into(),
                        thread_id: task_thread_id.into(),
                        sequence: 2,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::Agent,
                        sender_id: "agent-dev".into(),
                        profile_id: Some("developer".into()),
                        external_sender: None,
                        parts: vec![
                            ChatContentPart::ToolCall {
                                id: "tc-status".into(),
                                name: "git status".into(),
                                arguments: json!({}),
                                status: "completed".into(),
                                output: Some(json!("clean")),
                                error: None,
                            },
                            ChatContentPart::ToolCall {
                                id: "tc-outcome".into(),
                                name: "canban_report_outcome".into(),
                                arguments: json!({
                                    "outcome": "completed",
                                    "summary": "Fixed keepalive timeout cleanly."
                                }),
                                status: "completed".into(),
                                output: Some(json!({"ok": true})),
                                error: None,
                            },
                        ],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms - 5_000,
                        updated_at: now_ms - 5_000,
                    },
                ],
                loading: false,
                initialized: true,
                highwater_sequence: 2,
                has_more_before: false,
                loading_older: false,
                error: String::new(),
            },
        );
    });

    view().w(px(640.)).h(px(900.)).child(chats::screen(ui))
}

fn verify_task_brief_and_outcome_report(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    let chat_width = 640.0_f32;
    let chat_left = 0.0_f32;
    let chat_right = chat_width;

    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(chat_width), px(900.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.mount_root(&Root::new::<TaskBriefOutcomeProbe>(move || {
        TaskBriefOutcomeProps {
            now_ms: now_ms.into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_changes(&mut core, &clock)
        .context("initial mount of TaskBriefOutcomeProbe")?;

    let check_bounded = |id: NodeId, what: &str| -> Result<(f32, f32, f32, f32)> {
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

    let prompt_toggle_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "Prompt ▸").then_some(id))
        .context("missing 'Prompt ▸' toggle for workflow:* system start brief")?;
    let prompt_toggle_rect = check_bounded(prompt_toggle_id, "workflow prompt toggle")?;

    let brief_summary_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.text == "Fix keepalive timeout in the sync transport layer.").then_some(id)
        })
        .context("missing 1-line extracted task brief summary")?;
    let brief_summary_rect = check_bounded(brief_summary_id, "workflow brief summary")?;

    ensure!(
        !mounted
            .nodes
            .values()
            .any(|node| node.text.contains(WORKFLOW_PROMPT_SENTINEL)),
        "raw workflow prompt body must be hidden by default when collapsed"
    );

    let outcome_title_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "Completed").then_some(id))
        .context("missing 'Completed' title in structured Outcome Report")?;
    let outcome_title_rect = check_bounded(outcome_title_id, "outcome report status title")?;

    let outcome_summary_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            node.text
                .contains("Fixed keepalive timeout cleanly.")
                .then_some(id)
        })
        .context("missing 'Fixed keepalive timeout cleanly.' body in structured Outcome Report")?;
    let outcome_summary_rect = check_bounded(outcome_summary_id, "outcome report summary body")?;

    ensure!(
        !mounted
            .nodes
            .values()
            .any(|node| node.text.contains("{\"outcome\":")),
        "canban_report_outcome must not dump raw JSON in the chat feed"
    );

    let diff_btn_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "Diff").then_some(id))
        .context("missing 'Diff' action in Outcome Report footer")?;
    let diff_btn_rect = check_bounded(diff_btn_id, "outcome report Diff button")?;

    let open_task_btn_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == "Task ↗").then_some(id))
        .context("missing 'Task ↗' action in Outcome Report footer")?;
    let open_task_btn_rect = check_bounded(open_task_btn_id, "outcome report Task button")?;

    trace.record_actor(
        102,
        now_ms,
        "Chats",
        "task-brief-and-outcome-report",
        json!({
            "chat_right": chat_right,
            "prompt_toggle_right": prompt_toggle_rect.0 + prompt_toggle_rect.2,
            "brief_summary_right": brief_summary_rect.0 + brief_summary_rect.2,
            "outcome_title_right": outcome_title_rect.0 + outcome_title_rect.2,
            "outcome_summary_right": outcome_summary_rect.0 + outcome_summary_rect.2,
            "diff_btn_right": diff_btn_rect.0 + diff_btn_rect.2,
            "open_task_btn_right": open_task_btn_rect.0 + open_task_btn_rect.2,
        })
        .to_string(),
    );
    record_coverage_hit(TASK_BRIEF_OUTCOME_COVERAGE);
    Ok(())
}

fn inspect_surface(
    index: usize,
    surface: Surface,
    now_ms: u64,
    trace: &mut EventTrace,
    steps: &mut Vec<Value>,
    violations: &mut Vec<Value>,
) -> Result<()> {
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(1440.), px(1800.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.mount_root(&Root::new::<HoverProbe>(move || ProbeProps {
        surface: (index as u32).into(),
        now_ms: now_ms.into(),
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_changes(&mut core, &clock)
        .context("initial mount")?;
    let driver = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.label.as_deref() == Some(APPLY)).then_some(id))
        .context("missing background update driver")?;
    validate_fixture(surface, &mounted)?;

    for (step, perturbation) in Perturbation::for_surface(surface).enumerate() {
        let before = mounted.controls(Some(APPLY));
        let mut hovered = BTreeSet::new();
        for &id in before.keys() {
            if mounted.nodes[&id].hoverable() {
                core.set_states(id, state::HOVERED);
                hovered.insert(id);
            }
        }
        ensure!(
            !hovered.is_empty(),
            "no hoverable controls before {}",
            perturbation.name()
        );
        let arming = mounted
            .pump_changes(&mut core, &clock)
            .context("set hover states")?;
        ensure!(
            hovered.iter().all(|id| !arming.deleted.contains(id)
                && !arming.detached.contains(id)
                && !arming.hover_tracking_lost.contains(id)),
            "setting hover invalidated a target before {}",
            perturbation.name(),
        );
        ensure!(
            core.component_event(driver, EventKind::Press, &EventPayload::None),
            "background update driver did not receive {}",
            perturbation.name(),
        );
        let changes = mounted
            .pump_changes(&mut core, &clock)
            .with_context(|| perturbation.name())?;
        let expected_text: &[&str] = match (surface, perturbation) {
            (Surface::UtilityBar, Perturbation::UtilityClock) => {
                &["59% left · 2m", "65% left · 45m", "31% left · 2d"]
            }
            (Surface::UtilityBar, Perturbation::Usage) => {
                &["58% left · 2m", "64% left · 45m", "30% left · 2d"]
            }
            _ => &[],
        };
        for label in expected_text {
            ensure!(
                mounted.has_text(label),
                "{} did not render {label:?} after {}",
                surface.name(),
                perturbation.name(),
            );
        }
        if matches!(surface, Surface::UtilityBar) {
            ensure!(
                !mounted.has_text("0% left · 1d"),
                "UtilityBar must display Gemini weekly summary on the agy chip, not exhausted 3p-weekly"
            );
        }
        let after = mounted.controls(Some(APPLY));
        let start = violations.len();
        for (&id, label) in &before {
            let deleted = changes.deleted.contains(&id);
            let detached = changes.detached.contains(&id);
            let recreated = changes.created.contains(&id);
            let missing = !after.contains_key(&id);
            let hover_lost = hovered.contains(&id) && changes.hover_tracking_lost.contains(&id);
            if deleted || detached || recreated || missing || hover_lost {
                let replacements = after
                    .iter()
                    .filter_map(|(&new_id, new_label)| {
                        (new_id != id && label == new_label && changes.created.contains(&new_id))
                            .then_some(new_id)
                    })
                    .collect::<Vec<_>>();
                violations.push(json!({
                    "surface": surface.name(), "perturbation": perturbation.name(),
                    "label": label, "node_id": id, "deleted": deleted, "detached": detached,
                    "recreated_with_same_id": recreated, "control_missing": missing,
                    "was_hovered": hovered.contains(&id), "hover_tracking_lost": hover_lost,
                    "replacement_candidates": replacements,
                }));
            }
        }
        let stats = json!({
            "surface": surface.name(), "perturbation": perturbation.name(),
            "controls": before.len(), "hovered": hovered.len(),
            "create": changes.created.len(), "remove": changes.detached.len(),
            "delete": changes.deleted.len(), "violations": violations.len() - start,
        });
        trace.record_actor(
            step as u64,
            now_ms,
            surface.name(),
            "background update",
            stats.to_string(),
        );
        steps.push(stats);
    }
    Ok(())
}

fn validate_fixture(surface: Surface, mounted: &Mounted) -> Result<()> {
    let text: &[&str] = match surface {
        Surface::Board => &["Implement worker health"],
        Surface::Card => &["Review worker changes"],
        Surface::Chats => &["Check worker health"],
        Surface::Schedules => &["Nightly checks / nightly"],
        Surface::Workflows => &[WORKFLOW],
        Surface::Review => &["worker.rs"],
        Surface::Overview => &["Overview"],
        _ => &[],
    };
    for label in text {
        ensure!(
            mounted.has_text(label),
            "fixture did not render text {label:?}",
        );
    }
    let expected: &[&str] = match surface {
        Surface::UtilityBar => &[
            "Refresh Codex subscription usage",
            "Refresh Claude subscription usage",
            "Refresh Antigravity subscription usage",
        ],
        Surface::Rail => &["Search workspace", "Schedules", "Settings"],
        Surface::Schedules => &["Run now"],
        _ => &[],
    };
    let controls = mounted.controls(Some(APPLY));
    for label in expected {
        ensure!(
            controls.iter().any(|(id, name)| (name == label
                || name
                    .strip_prefix(label)
                    .is_some_and(|suffix| suffix.starts_with(" · ")))
                && mounted.nodes[id].hoverable()),
            "fixture did not render hoverable {label:?}; found {controls:?}",
        );
    }
    Ok(())
}

const CHAT_COMPOSER_HEIGHT_COVERAGE: &str = "desktop_ui.chat_composer_height_verified";
const COMPOSER_STEP_APPLY: &str = "__sim_composer_step";

const COMPOSER_DRAFT_STEPS: [&str; 8] = [
    "",
    "hello",
    "hello\n",
    "hello\nworld",
    "hello\nworld\n",
    "1\n2\n3\n4\n5\n6\n7\n8\n9",
    "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11",
    "back to one",
];

#[derive(Clone, PartialEq, Props)]
struct ChatComposerHeightProps {
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn ChatComposerHeightProbe(props: ChatComposerHeightProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    ui.page.set("chats".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);
    ui.snapshot.set(snapshot(now_ms));
    ui.chats.selected_thread.set(MAIN_THREAD_ID.into());
    ui.chats.draft.set(COMPOSER_DRAFT_STEPS[0].into());

    let step = stored(0_usize);
    view()
        .w(px(800.))
        .h(px(900.))
        .child(
            view()
                .absolute()
                .label(COMPOSER_STEP_APPLY)
                .on_press(move |_: &()| {
                    let next = step.get() + 1;
                    step.replace(next);
                    if let Some(draft) = COMPOSER_DRAFT_STEPS.get(next) {
                        ui.chats.draft.set((*draft).to_owned());
                    }
                }),
        )
        .child(chats::screen(ui))
}

fn verify_chat_composer_height_geometry(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(800.), px(900.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.mount_root(&Root::new::<ChatComposerHeightProbe>(move || {
        ChatComposerHeightProps {
            now_ms: now_ms.into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_changes(&mut core, &clock)
        .context("initial mount of ChatComposerHeightProbe")?;

    let apply_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.label.as_deref() == Some(COMPOSER_STEP_APPLY)).then_some(id))
        .context("missing composer step trigger")?;

    let expected_rows: [usize; 8] = [1, 1, 2, 2, 3, 9, 9, 1];
    let mut step_metrics = Vec::with_capacity(COMPOSER_DRAFT_STEPS.len());

    for (idx, (draft, rows)) in COMPOSER_DRAFT_STEPS
        .iter()
        .zip(expected_rows.iter().copied())
        .enumerate()
    {
        if idx > 0 {
            ensure!(
                core.component_event(apply_id, EventKind::Press, &EventPayload::None),
                "composer step trigger did not handle press"
            );
            mounted
                .pump_changes(&mut core, &clock)
                .with_context(|| format!("pump composer step {idx}"))?;
        }
        let msg_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, n)| (n.label.as_deref() == Some("Message")).then_some(id))
            .context("missing Message editor node in Chats composer")?;
        // Ancestor chain for two-zone floating desktop composer:
        // depth 0: Message sink
        // depth 1: Editor outer view (grow_height = rows * 20.0)
        // depth 2: MarkdownInput::render_embedded wrapper
        // depth 3: top editor zone (pt_2p5 + pb_1 -> rows * 20.0 + 14.0)
        // depth 4: composer outer rounded card (border_1 + editor zone + bottom action toolbar -> rows * 20.0 + 50.0)
        let mut ancestors = Vec::with_capacity(5);
        let mut cur = Some(msg_id);
        for _ in 0..5 {
            let cid = cur.context("composer ancestor chain shorter than expected")?;
            let frame = mounted.nodes[&cid]
                .frame
                .context("missing laid-out frame on composer ancestor")?;
            ancestors.push((cid, frame));
            cur = mounted.nodes[&cid].parent;
        }
        let editor_frame = ancestors[1].1;
        let editor_zone_frame = ancestors[3].1;
        let card_frame = ancestors[4].1;

        let expected_editor_h = (rows as f32) * 20.0;
        let expected_editor_zone_h = expected_editor_h + 14.0;
        let expected_card_h = expected_editor_h + 50.0;

        ensure!(
            (editor_frame.size.height.0 - expected_editor_h).abs() < 0.5,
            "step {idx} (draft={draft:?}): editor height {} != expected {expected_editor_h} ({rows} rows * 20px)",
            editor_frame.size.height.0
        );
        ensure!(
            (editor_zone_frame.size.height.0 - expected_editor_zone_h).abs() < 0.5,
            "step {idx} (draft={draft:?}): editor zone height {} != expected {expected_editor_zone_h}",
            editor_zone_frame.size.height.0
        );
        ensure!(
            (card_frame.size.height.0 - expected_card_h).abs() < 0.5,
            "step {idx} (draft={draft:?}): composer card height {} != expected {expected_card_h} (two-zone floating composer: editor + bottom action bar)",
            card_frame.size.height.0
        );

        let send_label = canban_ui::components::composer::send_tooltip(false);
        let action_btn_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, n)| {
                (n.label.as_deref() == Some(send_label.as_str())
                    || n.label.as_deref() == Some(canban_ui::components::composer::STOP_TOOLTIP))
                .then_some(id)
            })
            .context("missing Send/Stop action button in Chats composer")?;
        let action_btn_rect = mounted
            .abs_rect(action_btn_id)
            .context("missing absolute rect for Send/Stop action button")?;
        let editor_abs_rect = mounted
            .abs_rect(ancestors[1].0)
            .context("missing absolute rect for composer editor")?;
        ensure!(
            action_btn_rect.1 >= editor_abs_rect.1 + editor_abs_rect.3,
            "step {idx} (draft={draft:?}): Send/Stop button top ({}) must sit in the bottom action toolbar below the editor (bottom {})",
            action_btn_rect.1,
            editor_abs_rect.1 + editor_abs_rect.3,
        );

        step_metrics.push(json!({
            "step": idx,
            "rows": rows,
            "editor_h": editor_frame.size.height.0,
            "editor_zone_h": editor_zone_frame.size.height.0,
            "card_h": card_frame.size.height.0,
        }));
    }

    trace.record_actor(
        0,
        now_ms,
        "chats",
        "composer_height_verified",
        json!({ "steps": step_metrics }).to_string(),
    );
    record_coverage_hit(CHAT_COMPOSER_HEIGHT_COVERAGE);
    Ok(())
}

pub const COMPOSER_QUEUE_BAR_COVERAGE: &str = "desktop_ui.composer_queue_bar_non_overlap_verified";

// Unbroken ASCII suffix >= 120 chars so ApproxTextEngine min_content_width > 780px
// and removing `.min_w(0)` fails even at 1440px viewports.
const LONG_QUEUED_MESSAGE: &str = "这是一条超长中英文混合排队消息用于验证QueueBar尾部省略号严格截断在右侧闪电图标之前绝不遮挡_UnbrokenEnglishOverflowGuardSuffix0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

#[derive(Clone, PartialEq, Props)]
struct ComposerQueueProbeProps {
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    task_thread: Prop<bool>,
    #[prop(default)]
    streaming: Prop<bool>,
}

#[component]
fn ComposerQueueProbe(props: ComposerQueueProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let task_thread = props.task_thread.get_untracked();
    let is_streaming = props.streaming.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    ui.page.set("chats".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);

    let mut snap = snapshot(now_ms);
    let target_thread_id = if task_thread {
        let tid = canban_types::resource_thread_id("card", CARD);
        snap.chat_threads.push(ChatThreadSummary {
            id: tid.clone(),
            owner: ThreadOwner::Resource(canban_types::ResourceRef::new(
                "card",
                CARD,
                Some(PROJECT.into()),
            )),
            scope_id: Some(PROJECT.into()),
            bot_id: Some(MAIN_BOT_ID.into()),
            title: "Review worker changes".into(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms - 2_000,
            last_sequence: 1,
            last_read_sequence: 1,
            unread_count: 0,
            has_unread_error: false,
            last_error: None,
            last_preview: Some("Streaming task reply".into()),
            active_acp_state: is_streaming.then_some(canban_types::AcpSessionState::Running),
            active_orchestration: None,
            archived: false,
            external_channel: None,
            created_at: now_ms - 60_000,
        });
        tid
    } else {
        if !is_streaming
            && let Some(t) = snap
                .chat_threads
                .iter_mut()
                .find(|t| t.id == MAIN_THREAD_ID)
        {
            t.active_acp_state = None;
        }
        MAIN_THREAD_ID.to_owned()
    };
    ui.snapshot.set(snap);

    let mut runtimes = chats::state::AcpRuntimesState::fallback_preview();
    runtimes.loaded = true;
    ui.chats.acp_runtimes.set(runtimes);
    ui.chats.selected_thread.set(target_thread_id.clone());
    ui.chats.draft.set(LONG_QUEUED_MESSAGE.into());
    ui.chats.threads.update(|map| {
        map.insert(
            target_thread_id.clone(),
            chats::state::ThreadMessagesState {
                messages: vec![ChatMessage {
                    id: STREAM_MSG_ID.into(),
                    thread_id: target_thread_id.clone(),
                    sequence: 2,
                    client_request_key: None,
                    sender_kind: ChatSenderKind::Bot,
                    sender_id: MAIN_BOT_ID.into(),
                    profile_id: None,
                    external_sender: None,
                    parts: vec![ChatContentPart::Text {
                        text: if is_streaming {
                            "Streaming reply".into()
                        } else {
                            "Completed reply".into()
                        },
                    }],
                    status: if is_streaming {
                        ChatMessageStatus::Streaming
                    } else {
                        ChatMessageStatus::Completed
                    },
                    created_at: now_ms - 5_000,
                    updated_at: now_ms - 1_000,
                }],
                loading: false,
                initialized: true,
                highwater_sequence: 2,
                has_more_before: false,
                loading_older: false,
                error: String::new(),
            },
        );
    });
    if is_streaming && !task_thread {
        ui.chats.queued_messages.update(|map| {
            map.insert(
                target_thread_id,
                vec![chats::QueuedChatMessage {
                    id: "q-long-1".into(),
                    text: LONG_QUEUED_MESSAGE.into(),
                    images: Vec::new(),
                }],
            );
        });
    }

    view().size_full().child(chats::screen(ui))
}

fn assert_desktop_queue_bar_layers(
    mounted: &Mounted,
    surface_tag: &str,
    viewport_w: f32,
    quoted_preview: &str,
) -> Result<()> {
    let steer_label = canban_ui::components::composer::steer_tooltip();
    let prefix_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.text == "Queued (1):").then_some(id))
        .with_context(|| {
            format!("[{surface_tag} width={viewport_w}] missing Queued (1): prefix")
        })?;
    let preview_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.text == quoted_preview).then_some(id))
        .with_context(|| format!("[{surface_tag} width={viewport_w}] missing Queue Bar preview"))?;

    let preview_node = &mounted.nodes[&preview_id];
    ensure!(
        preview_node.max_lines == 1
            && preview_node.ellipsize == Some(nsh_core::EllipsizeMode::Tail),
        "[{surface_tag} width={viewport_w}] Queue Bar preview must enforce single-line Tail truncation, got max_lines={:?} ellipsize={:?}",
        preview_node.max_lines,
        preview_node.ellipsize
    );
    let left_container_id = preview_node.parent.with_context(|| {
        format!("[{surface_tag} width={viewport_w}] preview missing left container parent")
    })?;
    let left_container = &mounted.nodes[&left_container_id];
    ensure!(
        left_container.overflow_hidden && !left_container.hidden,
        "[{surface_tag} width={viewport_w}] Queue Bar left container must have overflow_hidden=true and hidden=false"
    );
    let outer_bar_id = left_container.parent.with_context(|| {
        format!("[{surface_tag} width={viewport_w}] left container missing outer Queue Bar parent")
    })?;
    let outer_bar = &mounted.nodes[&outer_bar_id];
    ensure!(
        outer_bar.overflow_hidden && !outer_bar.hidden,
        "[{surface_tag} width={viewport_w}] outer Queue Bar must have overflow_hidden=true and hidden=false"
    );

    let find_icon_btn = |lbl: &str, side: f32| -> Result<(f32, f32, f32, f32)> {
        let id = mounted
            .nodes
            .iter()
            .find_map(|(&id, n)| (n.label.as_deref() == Some(lbl)).then_some(id))
            .with_context(|| {
                format!("[{surface_tag} width={viewport_w}] missing button {lbl:?}")
            })?;
        let rect = mounted.abs_rect(id).with_context(|| {
            format!("[{surface_tag} width={viewport_w}] missing rect for {lbl:?}")
        })?;
        ensure!(
            (rect.2 - side).abs() < 0.5 && (rect.3 - side).abs() < 0.5,
            "[{surface_tag} width={viewport_w}] button {lbl:?} must be {side}x{side}, got {rect:?}"
        );
        Ok(rect)
    };

    let prefix_rect = mounted
        .abs_rect(prefix_id)
        .context("missing Queue Bar prefix rect")?;
    let preview_rect = mounted
        .abs_rect(preview_id)
        .context("missing Queue Bar preview rect")?;
    let steer_rect = find_icon_btn(&steer_label, 24.0)?;
    let edit_rect = find_icon_btn(canban_ui::components::composer::EDIT_QUEUE_TOOLTIP, 24.0)?;
    let remove_rect = find_icon_btn(canban_ui::components::composer::REMOVE_QUEUE_A11Y, 24.0)?;

    ensure!(
        preview_rect.2 > 0.0 && preview_rect.3 > 0.0 && preview_rect.3 <= 24.0,
        "[{surface_tag} width={viewport_w}] Queue Bar preview must stay single-line (0 < h <= 24.0) with positive width: {preview_rect:?}"
    );
    ensure!(
        prefix_rect.0 + prefix_rect.2 <= preview_rect.0 + 0.5,
        "[{surface_tag} width={viewport_w}] Queue Bar prefix overlapped preview: prefix={prefix_rect:?} preview={preview_rect:?}"
    );
    ensure!(
        preview_rect.0 + preview_rect.2 <= steer_rect.0 + 0.5,
        "[{surface_tag} width={viewport_w}] Queue Bar preview overlapped Steer icon: preview={preview_rect:?} steer={steer_rect:?}"
    );
    ensure!(
        steer_rect.0 + steer_rect.2 <= edit_rect.0 + 0.5
            && edit_rect.0 + edit_rect.2 <= remove_rect.0 + 0.5
            && remove_rect.0 + remove_rect.2 <= viewport_w + 0.5,
        "[{surface_tag} width={viewport_w}] Queue Bar icons overlapped or overflowed: steer={steer_rect:?} edit={edit_rect:?} remove={remove_rect:?}"
    );
    Ok(())
}

fn verify_composer_queue_bar_geometry(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    let quoted_preview = format!(
        "\"{}\"",
        canban_ui::components::composer::normalize_queue_preview(LONG_QUEUED_MESSAGE)
    );
    let queue_label = canban_ui::components::composer::queue_tooltip();
    let send_label = canban_ui::components::composer::send_tooltip(false);

    // 1. Desktop Bot/Conversation streaming composer + Queue Bar across regular & narrow viewports.
    for viewport_w in [1440.0_f32, 480.0_f32] {
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
        let _clock = clock.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(viewport_w), px(900.)));
        core.set_components(nsh_base::registry());
        core.set_tree_order_tracking(true);
        core.mount_root(&Root::new::<ComposerQueueProbe>(move || {
            ComposerQueueProbeProps {
                now_ms: now_ms.into(),
                task_thread: false.into(),
                streaming: true.into(),
            }
        }));
        let mut mounted = Mounted::default();
        mounted
            .pump_changes(&mut core, &clock)
            .with_context(|| format!("mount Chats composer at width={viewport_w}"))?;

        for forbidden in ["Steer", "Queue"] {
            ensure!(
                !mounted.has_text(forbidden),
                "[chats width={viewport_w}] residual text button {forbidden:?} rendered in Chats composer"
            );
        }

        assert_desktop_queue_bar_layers(&mounted, "chats", viewport_w, &quoted_preview)?;
        for lbl in [
            queue_label.as_str(),
            canban_ui::components::composer::STOP_TOOLTIP,
        ] {
            let id = mounted
                .nodes
                .iter()
                .find_map(|(&id, n)| (n.label.as_deref() == Some(lbl)).then_some(id))
                .with_context(|| format!("[chats width={viewport_w}] missing {lbl:?} button"))?;
            let rect = mounted
                .abs_rect(id)
                .context("missing streaming action rect")?;
            ensure!(
                (rect.2 - 28.0).abs() < 0.5 && (rect.3 - 28.0).abs() < 0.5,
                "[chats width={viewport_w}] {lbl:?} must be 28x28, got {rect:?}"
            );
        }
    }

    // 2. Desktop Task Conversation thread (unified into chats::screen): idle Send + streaming Queue -> Queue Bar.
    {
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
        let _clock = clock.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(1200.), px(900.)));
        core.set_components(nsh_base::registry());
        core.set_tree_order_tracking(true);
        core.mount_root(&Root::new::<ComposerQueueProbe>(move || {
            ComposerQueueProbeProps {
                now_ms: now_ms.into(),
                task_thread: true.into(),
                streaming: false.into(),
            }
        }));
        let mut mounted = Mounted::default();
        mounted
            .pump_changes(&mut core, &clock)
            .context("mount idle Task Conversation composer")?;

        let send_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, n)| (n.label.as_deref() == Some(send_label.as_str())).then_some(id))
            .with_context(|| {
                format!("Task Conversation missing Send icon button {send_label:?}")
            })?;
        let send_rect = mounted
            .abs_rect(send_id)
            .context("missing Task Conversation Send rect")?;
        ensure!(
            (send_rect.2 - 28.0).abs() < 0.5 && (send_rect.3 - 28.0).abs() < 0.5,
            "Task Conversation Send button must be 28x28, got {send_rect:?}"
        );
    }

    for viewport_w in [1200.0_f32, 480.0_f32] {
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
        let _clock = clock.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(viewport_w), px(900.)));
        core.set_components(nsh_base::registry());
        core.set_tree_order_tracking(true);
        core.mount_root(&Root::new::<ComposerQueueProbe>(move || {
            ComposerQueueProbeProps {
                now_ms: now_ms.into(),
                task_thread: true.into(),
                streaming: true.into(),
            }
        }));
        let mut mounted = Mounted::default();
        mounted
            .pump_changes(&mut core, &clock)
            .with_context(|| format!("mount streaming Task Conversation at width={viewport_w}"))?;

        for forbidden in ["Steer", "Queue"] {
            ensure!(
                !mounted.has_text(forbidden),
                "[task-streaming width={viewport_w}] residual text button {forbidden:?} rendered"
            );
        }

        let queue_btn_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, n)| (n.label.as_deref() == Some(queue_label.as_str())).then_some(id))
            .with_context(|| {
                format!(
                    "[task-streaming width={viewport_w}] missing Queue icon button {queue_label:?}"
                )
            })?;
        let queue_rect = mounted
            .abs_rect(queue_btn_id)
            .context("missing Task Queue rect")?;
        ensure!(
            (queue_rect.2 - 28.0).abs() < 0.5 && (queue_rect.3 - 28.0).abs() < 0.5,
            "[task-streaming width={viewport_w}] Queue button must be 28x28, got {queue_rect:?}"
        );
        let stop_btn_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, n)| {
                (n.label.as_deref() == Some(canban_ui::components::composer::STOP_TOOLTIP))
                    .then_some(id)
            })
            .with_context(|| format!("[task-streaming width={viewport_w}] missing Stop button"))?;
        let stop_rect = mounted
            .abs_rect(stop_btn_id)
            .context("missing Task Stop rect")?;
        ensure!(
            (stop_rect.2 - 28.0).abs() < 0.5 && (stop_rect.3 - 28.0).abs() < 0.5,
            "[task-streaming width={viewport_w}] Stop button must be 28x28, got {stop_rect:?}"
        );

        // Press Queue icon button to populate the Queue Bar with the 200+ char draft.
        ensure!(
            core.component_event(queue_btn_id, EventKind::Press, &EventPayload::None),
            "[task-streaming width={viewport_w}] pressing Queue button was not handled"
        );
        mounted.pump_changes(&mut core, &clock).with_context(|| {
            format!("pump after enqueueing in Task Conversation at width={viewport_w}")
        })?;
        assert_desktop_queue_bar_layers(&mounted, "task-streaming", viewport_w, &quoted_preview)?;
    }

    trace.record_actor(
        100,
        now_ms,
        "Composer",
        "queue bar and icon action geometry",
        json!({
            "chat_viewports": [1440, 480],
            "task_viewports": [1200, 480],
            "send_label": send_label,
        })
        .to_string(),
    );
    record_coverage_hit(COMPOSER_QUEUE_BAR_COVERAGE);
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

fn verify_chrome_bar_git_sync_and_task_btn(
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

    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(viewport_w), px(viewport_h)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.mount_root(&Root::new::<ChromeBarGitSyncProbe>(move || {
        ChromeBarGitSyncProps {
            seed: seed.into(),
            now_ms: now_ms.into(),
            rpc: rpc_prop.clone().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_with_layout(&mut core, &clock)
        .context("initial mount of ChromeBarGitSyncProbe")?;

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

fn verify_rail_stable_order_and_task_archive(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    let long_task_title = long_title_120("LongTaskConversationTitleForPinnedArchiveCheck-", 'T');
    ensure!(long_task_title.len() == 120);
    let task_card_id = "rail-archive-task-card";
    let task_thread_id = "thread:card:rail-archive-task-card";
    let rpc = RailArchiveRpcQueue::default();
    let rpc_prop = rpc.clone();

    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(1440.), px(1800.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.mount_root(&Root::new::<RailOrderArchiveProbe>(move || {
        RailOrderArchiveProps {
            now_ms: now_ms.into(),
            rpc: rpc_prop.clone().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_changes(&mut core, &clock)
        .context("initial mount of RailOrderArchiveProbe")?;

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

fn verify_remote_sidebar_task_passive_read_and_in_flight_guard(
    now_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    let remote_card_id = "host::devpc::card-remote-88";
    let remote_thread_id = "host::devpc::thread:card:card-remote-88";
    let remote_task_title = long_title_120("RemoteHostTaskPassiveReadClickabilityCheck-", 'R');
    ensure!(remote_task_title.len() == 120);

    let rpc = RailArchiveRpcQueue::default();
    let rpc_prop = rpc.clone();

    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(1440.), px(1800.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.mount_root(&Root::new::<RemoteSidebarTaskPassiveReadProbe>(move || {
        RemoteSidebarTaskPassiveReadProps {
            now_ms: now_ms.into(),
            rpc: rpc_prop.clone().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_changes(&mut core, &clock)
        .context("initial mount of RemoteSidebarTaskPassiveReadProbe")?;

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

fn verify_branch_diff_summary_geometry(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    let chat_width = 640.0_f32;
    let chat_left = 0.0_f32;
    let chat_right = chat_width;

    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(chat_width), px(900.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.mount_root(&Root::new::<BranchDiffSummaryProbe>(move || {
        BranchDiffSummaryProps {
            now_ms: now_ms.into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_changes(&mut core, &clock)
        .context("initial mount of BranchDiffSummaryProbe")?;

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

const TASK_MERGE_FAILURE_ATTENTION_ICON_COVERAGE: &str =
    "desktop_ui.task_merge_failure_attention_icon_verified";
const TASK_ATTENTION_SWITCH_CONFLICT: &str = "__sim_task_attention_switch_conflict";
const TASK_ATTENTION_CLEAR: &str = "__sim_task_attention_clear";

#[derive(Clone, PartialEq, Props)]
struct TaskAttentionIconProps {
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn TaskAttentionIconProbe(props: TaskAttentionIconProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let card_id = "merge-fail-card-204";
    let thread_id = "thread:card:merge-fail-card-204";

    let ui = Ui::with_clock(move || now_ms);
    ui.page.set("chats".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);
    ui.chats.selected_thread.set(thread_id.into());

    let mut card = fixture_card(
        card_id,
        PROJECT,
        204,
        "Deliver queue merge with long descriptive title for overflow check across surfaces",
        "review",
        now_ms - 40_000,
    );
    card.worktree = Some("/sim/desktop-204".into());
    card.branch = Some("feat/attention-204".into());

    let failed_deliver_run: canban_types::WorkflowRun = fixture!({
        "id": "run-deliver-204",
        "project_id": PROJECT,
        "card_id": card_id,
        "workflow_id": "delivery",
        "definition_revision": 1,
        "definition": {
            "id": "delivery",
            "name": "Delivery",
            "entries": {"review": "deliver"},
            "steps": {
                "deliver": {
                    "type": "deliver",
                    "sync_upstream": true,
                    "max_conflict_attempts": 3,
                    "next": "done"
                },
                "done": {"type": "complete"}
            }
        },
        "state": "failed",
        "step": "deliver",
        "visit": 1,
        "terminal_id": null,
        "trigger_event_id": null,
        "input_digest": "d204",
        "inputs": {"queued_at": now_ms - 30_000},
        "outputs": {},
        "history": [],
        "error": "Auto-merge failed: test suite exited with code 1",
        "created_at": now_ms - 30_000,
        "updated_at": now_ms - 5_000
    });

    let mut snap = Snapshot {
        projects: vec![project(PROJECT, "Desktop")],
        cards: vec![card],
        workflow_runs: vec![failed_deliver_run],
        chat_threads: vec![ChatThreadSummary {
            id: thread_id.into(),
            owner: ThreadOwner::Resource(ResourceRef {
                kind: "card".into(),
                id: card_id.into(),
                scope_id: Some(PROJECT.into()),
            }),
            scope_id: Some(PROJECT.into()),
            bot_id: None,
            title: "Task #204".into(),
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
            last_preview: Some("Auto-merge failed".into()),
            active_acp_state: None,
            active_orchestration: None,
            archived: false,
            external_channel: None,
            created_at: now_ms - 40_000,
        }],
        ..Snapshot::default()
    };
    snap.bots = snapshot(now_ms).bots;
    ui.snapshot.set(snap);

    view()
        .size_full()
        .flex_row()
        .overflow_hidden()
        .child(
            view()
                .absolute()
                .label(TASK_ATTENTION_SWITCH_CONFLICT)
                .on_press(move |_: &()| {
                    ui.snapshot.update(|s| {
                        s.workflow_runs.clear();
                        s.merge_batches.push(fixture!({
                            "id": "batch-204",
                            "project_id": PROJECT,
                            "profile_id": "merger",
                            "target_branch": "main",
                            "target_head": "abc1234",
                            "worktree": "/sim/batch-204",
                            "state": "running",
                            "failure_kind": "conflict",
                            "conflict_card_number": 204,
                            "conflict_files": ["crates/ui/src/rail.rs"],
                            "items": [{
                                "card_id": card_id,
                                "card_number": 204,
                                "workflow_run_id": "run-deliver-204",
                                "branch": "feat/attention-204",
                                "worktree": "/sim/desktop-204",
                                "base_head": "abc1234",
                                "evicted": false
                            }],
                            "prompt": "Resolve merge conflict",
                            "created_at": now_ms - 4_000,
                            "updated_at": now_ms - 2_000
                        }));
                    });
                }),
        )
        .child(
            view()
                .absolute()
                .label(TASK_ATTENTION_CLEAR)
                .on_press(move |_: &()| {
                    ui.snapshot.update(|s| {
                        s.workflow_runs.clear();
                        s.merge_batches.clear();
                        for c in &mut s.cards {
                            if c.id == card_id {
                                c.attention = None;
                                c.human_gate = None;
                            }
                        }
                    });
                }),
        )
        .child(canban_ui::sidebar(ui))
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .h_full()
                .flex_col()
                .overflow_hidden()
                .child(
                    view()
                        .w_full()
                        .h(px(42.))
                        .flex_shrink_0()
                        .flex_row()
                        .items_center()
                        .overflow_hidden()
                        .child(chats::chrome_bar(ui)),
                )
                .child(
                    view()
                        .flex_1()
                        .min_h(px(0.))
                        .w_full()
                        .overflow_hidden()
                        .child(board::screen(ui)),
                ),
        )
}

fn verify_task_merge_failure_attention_icon(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    let viewport_w = 1280.0_f32;
    let viewport_h = 820.0_f32;
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(viewport_w), px(viewport_h)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.mount_root(&Root::new::<TaskAttentionIconProbe>(move || {
        TaskAttentionIconProps {
            now_ms: now_ms.into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_changes(&mut core, &clock)
        .context("initial mount of TaskAttentionIconProbe")?;

    let assert_attention_on_all_three_surfaces = |mounted: &Mounted,
                                                  expected_label: &str|
     -> Result<(usize, usize, usize)> {
        let mut sidebar_hits = 0usize;
        let mut chrome_hits = 0usize;
        let mut board_hits = 0usize;
        for (&id, node) in &mounted.nodes {
            if node.label.as_deref() != Some(expected_label) {
                continue;
            }
            let (x, y, w, h) = mounted
                .abs_rect(id)
                .with_context(|| format!("attention icon '{expected_label}' missing frame"))?;
            ensure!(
                w >= 10.0 && h >= 10.0,
                "attention icon '{expected_label}' collapsed to {w}x{h}"
            );
            if x < 240.5 {
                ensure!(
                    x >= -0.5 && x + w <= 240.5,
                    "sidebar attention icon overflowed 240px rail: x={x}, w={w}"
                );
                sidebar_hits += 1;
            } else if y < 44.0 {
                ensure!(
                    x >= 239.5 && x + w <= viewport_w + 0.5,
                    "chrome bar attention icon overflowed viewport {viewport_w}: x={x}, w={w}"
                );
                chrome_hits += 1;
            } else {
                ensure!(
                    x >= 239.5 && x + w <= viewport_w + 0.5,
                    "board tile attention icon overflowed viewport {viewport_w}: x={x}, w={w}"
                );
                board_hits += 1;
            }
        }
        ensure!(
            sidebar_hits >= 1 && chrome_hits >= 1 && board_hits >= 1,
            "expected '{expected_label}' icon on sidebar ({sidebar_hits}), chrome bar ({chrome_hits}), and board ({board_hits})"
        );
        Ok((sidebar_hits, chrome_hits, board_hits))
    };

    // 1. Failed auto-merge renders warning icon on all 3 surfaces with zero horizontal overflow.
    let (s1, c1, b1) =
        assert_attention_on_all_three_surfaces(&mounted, "Auto-merge failed — needs attention")?;

    // 2. Switching to active MergeBatch conflict updates all 3 surfaces to Merge conflict tooltip.
    let switch_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.label.as_deref() == Some(TASK_ATTENTION_SWITCH_CONFLICT)).then_some(id)
        })
        .context("missing TASK_ATTENTION_SWITCH_CONFLICT trigger")?;
    ensure!(
        core.component_event(switch_id, EventKind::Press, &EventPayload::None),
        "TASK_ATTENTION_SWITCH_CONFLICT did not handle Press"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after switching to merge conflict")?;
    let (s2, c2, b2) =
        assert_attention_on_all_three_surfaces(&mounted, "Merge conflict — needs attention")?;
    ensure!(
        !mounted
            .nodes
            .values()
            .any(|node| node.label.as_deref() == Some("Auto-merge failed — needs attention")),
        "old 'Auto-merge failed — needs attention' icon must clear once state switches to conflict"
    );

    // 3. Clearing the failure removes the warning icon from all 3 surfaces.
    let clear_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.label.as_deref() == Some(TASK_ATTENTION_CLEAR)).then_some(id))
        .context("missing TASK_ATTENTION_CLEAR trigger")?;
    ensure!(
        core.component_event(clear_id, EventKind::Press, &EventPayload::None),
        "TASK_ATTENTION_CLEAR did not handle Press"
    );
    mounted
        .pump_changes(&mut core, &clock)
        .context("pump after clearing task attention")?;
    for stale_label in [
        "Auto-merge failed — needs attention",
        "Merge conflict — needs attention",
    ] {
        ensure!(
            !mounted
                .nodes
                .values()
                .any(|node| node.label.as_deref() == Some(stale_label)),
            "attention icon '{stale_label}' must disappear across all surfaces once failure clears"
        );
    }

    trace.record_actor(
        104,
        now_ms,
        "TaskAttention",
        "task_merge_failure_attention_icon_verified",
        json!({
            "failed_hits": [s1, c1, b1],
            "conflict_hits": [s2, c2, b2],
        })
        .to_string(),
    );
    record_coverage_hit(TASK_MERGE_FAILURE_ATTENTION_ICON_COVERAGE);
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

fn verify_workbench_diff_status_and_icons(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    let wb_width = 380.0_f32;
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(wb_width), px(900.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.mount_root(&Root::new::<WorkbenchNarrowProbe>(move || {
        WorkbenchNarrowProps {
            now_ms: now_ms.into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_with_layout(&mut core, &clock)
        .context("initial mount of WorkbenchNarrowProbe")?;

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

const SHORTCUTS_AND_NEW_TASK_MODAL_COVERAGE: &str =
    "desktop_ui.shortcuts_and_new_task_modal_verified";
const SHORTCUT_FOCUS_TRIGGER: &str = "__probe_focus_composer__";
const NEW_TASK_OPEN_TRIGGER: &str = "__probe_open_new_task__";

#[derive(Clone, PartialEq, Props)]
struct ComposerShortcutProbeProps {
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn ComposerShortcutProbe(props: ComposerShortcutProbeProps) -> impl IntoElement {
    let _ = props.now_ms.get_untracked();
    canban_ui_kit::tokens::install_theme();
    let editor = canban_ui_kit::markdown::MarkdownInput::new();
    let draft = signal("hello".to_owned());
    let submits = signal(0_u32);
    editor.on_submit(|| true, move || submits.update(|n| *n += 1));

    let source = editor.embedded_source(
        draft,
        "Chat composer",
        "Enter to send · Shift+Enter for newline",
        6,
    );

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .label(SHORTCUT_FOCUS_TRIGGER)
                .on_press(move |_: &()| {
                    editor.focus();
                }),
        )
        .child(text(move || format!("__submits__:{}", submits.get())))
        .child(text(move || {
            format!("__newlines__:{}", draft.with(|s| s.matches('\n').count()))
        }))
        .child(canban_ui::components::composer::desktop_composer_card(editor).child(source))
}

#[derive(Clone, PartialEq, Props)]
struct NewTaskModalProbeProps {
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn NewTaskModalProbe(props: NewTaskModalProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    ui.page.set("board".into());
    ui.project.set(PROJECT.into());
    ui.card.set(CARD.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.snapshot.set(snapshot(now_ms));
    ui.utility_clock.set(now_ms / 1_000 - 55);
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);
    canban_ui::files::sidebar::open_tab(ui, canban_ui::files::sidebar::WorkbenchTab::Board);

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .label(NEW_TASK_OPEN_TRIGGER)
                .on_press(move |_: &()| {
                    ui.new_card();
                }),
        )
        .child(
            view().absolute().child(
                text(move || {
                    format!(
                        "__wb_state__:open={}:page={}",
                        canban_ui::files::sidebar::is_open(ui),
                        ui.page.get()
                    )
                })
                .text_size(px(1.)),
            ),
        )
        .child(frame::screen(ui))
}

fn verify_shortcuts_and_new_task_modal(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    // 1. Verify unified shortcut contract on MarkdownInput (Chat Composer & Card Comment Edit):
    //    - Shift+Enter inserts a newline without submitting.
    //    - Plain Enter submits.
    //    - Cmd+Enter (mod+enter) submits.
    let send_tip = canban_ui::components::composer::send_tooltip(false);
    let queue_tip = canban_ui::components::composer::queue_tooltip();
    ensure!(
        send_tip.contains("Enter") && send_tip.contains("Shift+Enter for newline"),
        "send_tooltip must document Enter and Shift+Enter for newline, got {send_tip:?}"
    );
    ensure!(
        queue_tip.contains("Enter") && queue_tip.contains("Shift+Enter for newline"),
        "queue_tooltip must document Enter and Shift+Enter for newline, got {queue_tip:?}"
    );

    {
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        let _clock_guard = clock.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(760.0), px(320.0)));
        core.set_environment(nsh_core::element::Environment {
            os: nsh_core::platform::Os::MacOs,
            idiom: nsh_core::platform::Idiom::Desktop,
            ..Default::default()
        });
        core.set_components(nsh_base::registry());
        let mut mounted = Mounted::default();
        core.mount_root(&Root::new::<ComposerShortcutProbe>(move || {
            ComposerShortcutProbeProps {
                now_ms: Prop::new(now_ms),
            }
        }));
        mounted
            .pump_with_layout(&mut core, &clock)
            .context("initial ComposerShortcutProbe mount")?;

        let focus_trigger = mounted
            .nodes
            .iter()
            .find_map(|(&id, node)| {
                (node.label.as_deref() == Some(SHORTCUT_FOCUS_TRIGGER)).then_some(id)
            })
            .context("missing SHORTCUT_FOCUS_TRIGGER probe node")?;
        ensure!(
            core.component_event(focus_trigger, EventKind::Press, &EventPayload::None),
            "SHORTCUT_FOCUS_TRIGGER did not handle Press"
        );
        // Simulate native focus event on the Editor's input sink so Editor::bind_keys()
        // and MarkdownInput's on_focus / focus_epoch both run identically to desktop.
        for (&id, node) in &mounted.nodes {
            if node.events.contains(EventKind::Focus) {
                let _ = core.component_event(id, EventKind::Focus, &EventPayload::None);
            }
        }
        mounted
            .pump_changes(&mut core, &clock)
            .context("pump after focusing ComposerShortcutProbe editor")?;

        let dispatch_key = |chord: &str,
                            core: &mut Core<ApproxTextEngine>,
                            mounted: &mut Mounted,
                            clock: &Clock|
         -> Result<()> {
            let stroke = nsh_core::keymap::Keystroke::parse_with(chord, true)
                .expect("valid macOS keystroke");
            let nsh_core::keymap::KeyMatch::Fire(id) = mounted.keymap.find(stroke, true, false)
            else {
                anyhow::bail!("shortcut {chord:?} did not match any active keymap binding");
            };
            ensure!(
                core.component_event(
                    nsh_core::ROOT_ID,
                    EventKind::KeyCommand,
                    &EventPayload::Value(nsh_core::PayloadValue::Number(id as f64)),
                ),
                "KeyCommand for {chord:?} was not handled"
            );
            mounted
                .pump_changes(core, clock)
                .with_context(|| format!("pump after dispatching {chord:?}"))?;
            Ok(())
        };

        // Shift+Enter -> inserts newline, MUST NOT submit.
        dispatch_key("shift+enter", &mut core, &mut mounted, &clock)?;
        ensure!(
            mounted.has_text("__submits__:0"),
            "Shift+Enter must not submit the composer"
        );
        ensure!(
            mounted.has_text("__newlines__:1"),
            "Shift+Enter must insert a newline into the composer"
        );

        // Plain Enter -> submits!
        dispatch_key("enter", &mut core, &mut mounted, &clock)?;
        ensure!(
            mounted.has_text("__submits__:1"),
            "Plain Enter must submit the composer"
        );

        // Cmd+Enter (mod+enter) -> submits!
        dispatch_key("mod+enter", &mut core, &mut mounted, &clock)?;
        ensure!(
            mounted.has_text("__submits__:2"),
            "Cmd+Enter (mod+enter) must submit the composer"
        );
    }

    // 2. Verify New Task modal (#199 / #209) renders as a centered flat dialog decoupled
    //    from the Right Workbench with zero overlap/clipping, no 'Create & Start' button,
    //    stable ~620px height (no 360px collapse), and a visible unclipped Body editor.
    let (modal_rect, body_rect, create_rect, discard_rect) = {
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        let _clock_guard = clock.enter();
        let viewport_w = 1440.0_f32;
        let viewport_h = 900.0_f32;
        let mut core = Core::new(ApproxTextEngine, size(px(viewport_w), px(viewport_h)));
        core.set_environment(nsh_core::element::Environment {
            os: nsh_core::platform::Os::MacOs,
            idiom: nsh_core::platform::Idiom::Desktop,
            ..Default::default()
        });
        core.set_components(nsh_base::registry());
        let mut mounted = Mounted::default();
        core.mount_root(&Root::new::<NewTaskModalProbe>(move || {
            NewTaskModalProbeProps {
                now_ms: Prop::new(now_ms),
            }
        }));
        mounted
            .pump_with_layout(&mut core, &clock)
            .context("initial NewTaskModalProbe mount")?;

        ensure!(
            mounted.has_text("__wb_state__:open=true:page=board"),
            "expected Right Workbench open on board before opening New Task"
        );

        let open_trigger = mounted
            .nodes
            .iter()
            .find_map(|(&id, node)| {
                (node.label.as_deref() == Some(NEW_TASK_OPEN_TRIGGER)).then_some(id)
            })
            .context("missing NEW_TASK_OPEN_TRIGGER probe node")?;
        ensure!(
            core.component_event(open_trigger, EventKind::Press, &EventPayload::None),
            "NEW_TASK_OPEN_TRIGGER did not handle Press"
        );
        mounted
            .pump_with_layout(&mut core, &clock)
            .context("pump after opening New Task modal")?;

        ensure!(
            mounted.has_text("__wb_state__:open=true:page=new-card"),
            "Right Workbench must remain open and decoupled when New Task modal opens"
        );
        ensure!(
            mounted.has_text("New Task"),
            "New Task modal must display strictly English title 'New Task'"
        );
        ensure!(
            !mounted
                .nodes
                .values()
                .any(|n| n.text.contains("Create & Start")),
            "New Task modal must NOT render any 'Create & Start' button (#209)"
        );

        let modal_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, node)| (node.label.as_deref() == Some("New Task")).then_some(id))
            .context("missing centered 'New Task' modal container")?;
        let modal_rect = mounted
            .abs_rect(modal_id)
            .context("missing layout rect for 'New Task' modal container")?;
        let modal_cx = modal_rect.0 + modal_rect.2 / 2.0;
        let modal_cy = modal_rect.1 + modal_rect.3 / 2.0;
        ensure!(
            modal_rect.2 >= 400.0 && modal_rect.2 <= 641.0,
            "New Task modal width out of expected centered range: {modal_rect:?}"
        );
        ensure!(
            modal_rect.3 >= 580.0 && modal_rect.3 <= 622.0,
            "New Task modal height must stay near 620px on 1440x900 (must not collapse to 360px): {modal_rect:?}"
        );
        ensure!(
            (modal_cx - viewport_w / 2.0).abs() <= 4.0,
            "New Task modal must be horizontally centered in {viewport_w}px viewport, got center={modal_cx:.1} rect={modal_rect:?}"
        );
        ensure!(
            (modal_cy - viewport_h / 2.0).abs() <= 4.0,
            "New Task modal must be vertically centered in {viewport_h}px viewport, got center={modal_cy:.1} rect={modal_rect:?}"
        );
        ensure!(
            modal_rect.0 >= 0.0
                && modal_rect.1 >= 0.0
                && modal_rect.0 + modal_rect.2 <= viewport_w + 0.5
                && modal_rect.1 + modal_rect.3 <= viewport_h + 0.5,
            "New Task modal clipped outside viewport: {modal_rect:?}"
        );

        let create_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, node)| (node.text == "Create").then_some(id))
            .context("missing 'Create' button inside New Task modal")?;
        let discard_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, node)| (node.text == "Discard").then_some(id))
            .context("missing 'Discard' button inside New Task modal")?;
        let create_rect = mounted
            .abs_rect(create_id)
            .context("missing rect for 'Create' button")?;
        let discard_rect = mounted
            .abs_rect(discard_id)
            .context("missing rect for 'Discard' button")?;
        for (name, r) in [("Create", create_rect), ("Discard", discard_rect)] {
            ensure!(
                r.0 >= modal_rect.0 - 0.5
                    && r.1 >= modal_rect.1 - 0.5
                    && r.0 + r.2 <= modal_rect.0 + modal_rect.2 + 0.5
                    && r.1 + r.3 <= modal_rect.1 + modal_rect.3 + 0.5,
                "modal button '{name}' rect {r:?} clipped outside modal rect {modal_rect:?}"
            );
        }

        // Verify Body editor ('Task description') is genuinely visible and unclipped above the footer.
        let is_hidden_in_tree = |mounted: &Mounted, mut id: NodeId| -> bool {
            loop {
                let Some(node) = mounted.nodes.get(&id) else {
                    return true;
                };
                if node.hidden || node.opacity_zero {
                    return true;
                }
                match node.parent {
                    Some(pid) => id = pid,
                    None => return false,
                }
            }
        };
        let body_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, node)| {
                (node.label.as_deref() == Some("Task description")
                    && !is_hidden_in_tree(&mounted, id))
                .then_some(id)
            })
            .context("missing visible 'Task description' body editor inside New Task modal")?;
        // Walk up from the inner 'Task description' editor node to the height-sized
        // overflow_hidden body editor viewport container inside the modal.
        let mut body_container_id = body_id;
        let mut cur = mounted.nodes[&body_id].parent;
        while let Some(pid) = cur {
            if pid == modal_id {
                break;
            }
            if let Some(pnode) = mounted.nodes.get(&pid) {
                if pnode.overflow_hidden
                    && mounted
                        .abs_rect(pid)
                        .is_some_and(|r| r.2 >= 400.0 && r.3 >= 100.0)
                {
                    body_container_id = pid;
                    break;
                }
                cur = pnode.parent;
            } else {
                break;
            }
        }
        let body_rect = mounted
            .abs_rect(body_container_id)
            .context("missing layout rect for 'Task description' body editor container")?;
        ensure!(
            body_rect.3 >= 220.0 && body_rect.2 >= 400.0,
            "New Task modal body editor must be >= 220px tall and >= 400px wide (got {body_rect:?}, modal={modal_rect:?})"
        );
        ensure!(
            body_rect.0 >= modal_rect.0 - 0.5
                && body_rect.0 + body_rect.2 <= modal_rect.0 + modal_rect.2 + 0.5
                && body_rect.1 >= modal_rect.1 - 0.5
                && body_rect.1 + body_rect.3 <= create_rect.1 + 0.5
                && body_rect.1 + body_rect.3 <= discard_rect.1 + 0.5
                && body_rect.1 + body_rect.3 <= modal_rect.1 + modal_rect.3 + 0.5,
            "New Task modal body editor rect {body_rect:?} clipped or overlapped footer (modal={modal_rect:?}, create={create_rect:?}, discard={discard_rect:?})"
        );

        // Pressing the dimmed backdrop dismisses New Task while keeping Right Workbench open.
        let backdrop_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, node)| {
                (node.label.as_deref() == Some("Dismiss New Task")).then_some(id)
            })
            .context("missing 'Dismiss New Task' backdrop press target")?;
        ensure!(
            core.component_event(backdrop_id, EventKind::Press, &EventPayload::None),
            "'Dismiss New Task' backdrop did not handle Press"
        );
        mounted
            .pump_with_layout(&mut core, &clock)
            .context("pump after dismissing New Task modal via backdrop")?;
        ensure!(
            mounted.has_text("__wb_state__:open=true:page=board"),
            "backdrop press must close New Task modal and keep Right Workbench open"
        );
        ensure!(
            !mounted.has_text("New Task"),
            "New Task modal must unmount after backdrop dismiss"
        );
        (modal_rect, body_rect, create_rect, discard_rect)
    };

    trace.record_actor(
        104,
        now_ms,
        "DesktopUI",
        "shortcuts_and_new_task_modal_verified",
        json!({
            "modal_rect": modal_rect,
            "body_rect": body_rect,
            "create_rect": create_rect,
            "discard_rect": discard_rect,
        })
        .to_string(),
    );
    record_coverage_hit(SHORTCUTS_AND_NEW_TASK_MODAL_COVERAGE);
    Ok(())
}

const MERGE_BATCH_CONV_AND_ACTIVITY_202_COVERAGE: &str =
    "desktop_ui.merge_batch_conv_and_activity_202_verified";

#[derive(Clone, PartialEq, Props)]
struct MergeBatch202ProbeProps {
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn MergeBatch202Probe(props: MergeBatch202ProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    ui.runtime_clock.set(now_ms);
    ui.utility_clock.set(now_ms / 1_000 - 55);
    ui.project.set(PROJECT.into());
    ui.page.set("card".into());
    ui.card.set("card-200".into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);

    let mut snap = Snapshot::default();
    let base_snap = snapshot(now_ms);
    snap.projects = base_snap.projects;
    snap.bots = base_snap.bots;
    snap.cards.push(fixture!({
        "id": "card-198",
        "project_id": PROJECT,
        "number": 198,
        "title": "First card in merge batch",
        "body": "",
        "stage": "review",
        "worktree": "/sim/wt-198",
        "branch": "card/198",
        "revision": 1,
        "created_at": 1
    }));
    snap.cards.push(fixture!({
        "id": "card-200",
        "project_id": PROJECT,
        "number": 200,
        "title": "Long merge conflict activity layout test",
        "body": "Body",
        "stage": "review",
        "worktree": "/sim/wt-200",
        "branch": "card/200",
        "revision": 1,
        "created_at": 2
    }));
    let batch_id = "merge-queue:desktop:b202";
    let thread_id = format!("thread:merge_batch:{batch_id}");
    snap.merge_batches.push(fixture!({
        "id": batch_id,
        "project_id": PROJECT,
        "profile_id": "merger",
        "thread_id": thread_id,
        "target_branch": "main",
        "target_head": "abc1234",
        "worktree": "/sim/_merge_queue",
        "state": "running",
        "failure_kind": "conflict",
        "conflict_card_number": 200,
        "conflict_files": ["crates/ui/src/card/workflow.rs"],
        "items": [
            {
                "card_id": "card-198",
                "card_number": 198,
                "workflow_run_id": "run-198",
                "branch": "card/198",
                "worktree": "/sim/wt-198",
                "base_head": "abc1234",
                "evicted": false
            },
            {
                "card_id": "card-200",
                "card_number": 200,
                "workflow_run_id": "run-200",
                "branch": "card/200",
                "worktree": "/sim/wt-200",
                "base_head": "abc1234",
                "evicted": false
            }
        ],
        "prompt": "Resolve merge conflict",
        "created_at": now_ms - 5_000,
        "updated_at": now_ms - 1_000
    }));
    snap.workflow_runs.push(fixture!({
        "id": "run-200",
        "project_id": PROJECT,
        "card_id": "card-200",
        "workflow_id": "delivery-pipeline",
        "definition_revision": 1,
        "definition": {
            "id": "delivery-pipeline",
            "name": "Delivery & Automated Merge Conflict Resolution Pipeline",
            "entries": { "review": "ship" },
            "steps": {
                "ship": {
                    "type": "deliver",
                    "target_branch": "main",
                    "strategy": "rebase",
                    "sync_upstream": false,
                    "batch_size": 2
                }
            }
        },
        "state": "waiting_batch",
        "step": "ship",
        "visit": 1,
        "input_digest": "d202",
        "inputs": {
            "batch_id": batch_id,
            "batch_thread_id": thread_id,
            "conflict_attempts": 1
        },
        "outputs": {},
        "history": [],
        "error": null,
        "created_at": now_ms - 6_000,
        "updated_at": now_ms - 1_000
    }));
    snap.chat_threads.push(ChatThreadSummary {
        id: thread_id.clone(),
        owner: ThreadOwner::Resource(ResourceRef::new(
            "merge_batch",
            batch_id,
            Some(PROJECT.into()),
        )),
        scope_id: Some(PROJECT.into()),
        bot_id: None,
        title: "Merge batch (#198, #200)".into(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        archived: false,
        last_message_at: now_ms - 1_000,
        last_sequence: 1,
        last_read_sequence: 1,
        created_at: now_ms - 5_000,
        last_preview: Some("Resolve merge conflict".into()),
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        active_acp_state: Some(canban_types::AcpSessionState::Running),
        active_orchestration: None,
        external_channel: None,
    });
    snap.bots = snapshot(now_ms).bots;
    ui.snapshot.set(snap);

    view()
        .size_full()
        .flex_row()
        .overflow_hidden()
        .child(canban_ui::sidebar(ui))
        .child(
            view()
                .w(px(520.))
                .h_full()
                .overflow_hidden()
                .child(card::at(ui, "card-200".into())),
        )
}

fn verify_merge_batch_conv_and_activity_202(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    let _clock_guard = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(800.), px(720.)));
    core.set_environment(nsh_core::element::Environment {
        os: nsh_core::platform::Os::MacOs,
        idiom: nsh_core::platform::Idiom::Desktop,
        ..Default::default()
    });
    core.set_components(nsh_base::registry());
    let mut mounted = Mounted::default();
    core.mount_root(&Root::new::<MergeBatch202Probe>(move || {
        MergeBatch202ProbeProps {
            now_ms: Prop::new(now_ms),
        }
    }));
    mounted
        .pump_with_layout(&mut core, &clock)
        .context("initial MergeBatch202Probe mount")?;

    // 1. Left sidebar renders `Merge batch (#198, #200)` with `Icon::GitMerge` and zero overflow.
    let sidebar_w = canban_ui::rail::WORKSPACE_SIDEBAR_WIDTH;
    let mb_title_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.text == "Merge batch (#198, #200)"
                && mounted.abs_rect(id).is_some_and(|r| r.0 < sidebar_w))
            .then_some(id)
        })
        .context("missing 'Merge batch (#198, #200)' row in left sidebar")?;
    let mb_title_rect = mounted
        .abs_rect(mb_title_id)
        .context("missing layout rect for merge batch sidebar label")?;
    ensure!(
        mb_title_rect.0 >= 0.0 && mb_title_rect.0 + mb_title_rect.2 <= sidebar_w + 0.5,
        "Merge batch sidebar label overflowed {sidebar_w}px rail: {mb_title_rect:?}"
    );
    let mb_icon_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.label.as_deref() == Some("Merge batch icon")
                && mounted.abs_rect(id).is_some_and(|r| r.0 < sidebar_w))
            .then_some(id)
        })
        .context("missing Icon::GitMerge ('Merge batch icon') in left sidebar")?;
    let mb_icon_rect = mounted
        .abs_rect(mb_icon_id)
        .context("missing layout rect for Merge batch Icon::GitMerge")?;
    ensure!(
        mb_icon_rect.2 >= 10.0
            && mb_icon_rect.3 >= 10.0
            && mb_icon_rect.0 + mb_icon_rect.2 <= mb_title_rect.0 + 1.0,
        "Merge batch Icon::GitMerge rect {mb_icon_rect:?} misaligned with title {mb_title_rect:?}"
    );

    // 2. Card Activity renders `Conversation ↗` (NO `Open @merger terminal` or `Terminals ↗`)
    //    and long merge conflict header text NEVER overlaps `Conversation ↗`.
    ensure!(
        !mounted.nodes.values().any(|n| {
            n.text.contains("Open @merger terminal") || n.text.contains("Terminals ↗")
        }),
        "Card Activity must not render legacy 'Open @merger terminal' or 'Terminals ↗' buttons"
    );
    let conv_btn_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.text == "Conversation ↗"
                && mounted.abs_rect(id).is_some_and(|r| r.0 >= sidebar_w - 0.5))
            .then_some(id)
        })
        .context("missing 'Conversation ↗' button in Card Activity")?;
    let conv_rect = mounted
        .abs_rect(conv_btn_id)
        .context("missing layout rect for 'Conversation ↗' button")?;
    let header_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node
                .text
                .contains("Delivery & Automated Merge Conflict Resolution Pipeline")
                && mounted.abs_rect(id).is_some_and(|r| r.0 >= sidebar_w - 0.5))
            .then_some(id)
        })
        .context("missing workflow header label in Card Activity")?;
    let header_rect = mounted
        .abs_rect(header_id)
        .context("missing layout rect for workflow header label")?;
    let horiz_overlap = header_rect.0 < conv_rect.0 + conv_rect.2 - 0.5
        && conv_rect.0 < header_rect.0 + header_rect.2 - 0.5;
    let vert_overlap = header_rect.1 < conv_rect.1 + conv_rect.3 - 0.5
        && conv_rect.1 < header_rect.1 + header_rect.3 - 0.5;
    ensure!(
        !(horiz_overlap && vert_overlap),
        "Card Activity long merge conflict header {header_rect:?} overlapped 'Conversation ↗' button {conv_rect:?}"
    );
    ensure!(
        conv_rect.0 + conv_rect.2 <= sidebar_w + 520.0 + 0.5,
        "'Conversation ↗' button overflowed Card panel: {conv_rect:?}"
    );

    trace.record_actor(
        105,
        now_ms,
        "DesktopUI",
        "merge_batch_conv_and_activity_202_verified",
        json!({
            "mb_title_rect": mb_title_rect,
            "mb_icon_rect": mb_icon_rect,
            "header_rect": header_rect,
            "conv_rect": conv_rect,
        })
        .to_string(),
    );
    record_coverage_hit(MERGE_BATCH_CONV_AND_ACTIVITY_202_COVERAGE);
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

fn verify_rail_single_slot_status_indicators(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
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
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(1440.), px(900.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.set_projected_state_mounting(true);
    core.mount_root(&Root::new::<RailStatusIndicatorProbe>(move || {
        RailStatusProbeProps {
            now_ms: now_ms.into(),
            rpc: rpc_prop.clone().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_changes(&mut core, &clock)
        .context("initial mount of RailStatusIndicatorProbe")?;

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
    snap.host_summaries
        .insert("local".into(), local_host.clone());
    snap.host_summaries
        .insert("devpc".into(), devpc_host.clone());
    snap.host_summaries
        .insert("gpu-box".into(), gpu_box_host.clone());
    snap.host_summaries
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
                                s.host_summaries.remove("devpc");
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

fn verify_sidebar_new_project_flow(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(1440.), px(900.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.set_projected_state_mounting(true);
    core.mount_root(&Root::new::<SidebarNewProjectProbe>(move || {
        SidebarNewProjectProbeProps { now_ms }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_with_layout(&mut core, &clock)
        .context("initial mount of SidebarNewProjectProbe")?;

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

fn wcag_relative_luminance(rgb: u32) -> f64 {
    let channel = |shift: u32| -> f64 {
        let s = ((rgb >> shift) & 0xff) as f64 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
}

fn wcag_contrast_ratio(a: u32, b: u32) -> f64 {
    let la = wcag_relative_luminance(a);
    let lb = wcag_relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

const DESKTOP_CHAT_UX_STEP_ACT: &str = "__desktop_chat_ux_step_act";

type DesktopUiAct = Box<dyn FnOnce(Ui) + Send>;

#[derive(Default)]
struct DesktopChatUxDriverState {
    sent_rpcs: Vec<(&'static str, Value)>,
    messages: Vec<ChatMessage>,
    next_act: Option<DesktopUiAct>,
}

type DesktopChatUxDriver = SimPropHandle<DesktopChatUxDriverState>;

#[derive(Clone, PartialEq, Props)]
struct DesktopChatUxProps {
    #[prop(default)]
    seed: Prop<u64>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    driver: Prop<DesktopChatUxDriver>,
}

#[component]
fn DesktopChatUxProbe(props: DesktopChatUxProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let seed = props.seed.get_untracked();
    let now_ms = props.now_ms.get_untracked();
    let driver = props.driver.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    let rpc_driver = driver.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(seed ^ 0x471e),
        move |method, params, _project| {
            let resp = {
                let mut state = rpc_driver.lock();
                state.sent_rpcs.push((method, params));
                if method == "chat.messages.list" {
                    json!({ "messages": state.messages.clone(), "has_more": false })
                } else {
                    json!({ "ok": true })
                }
            };
            async move { Ok(resp) }
        },
    );
    ui.page.set("chats".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);
    ui.snapshot.set(snapshot(now_ms));
    ui.chats.selected_thread.set(MAIN_THREAD_ID.into());

    view()
        .w(px(900.))
        .h(px(900.))
        .child(
            view()
                .absolute()
                .label(DESKTOP_CHAT_UX_STEP_ACT)
                .on_press(move |_: &()| {
                    let act = driver.lock().next_act.take();
                    if let Some(f) = act {
                        f(ui);
                    }
                }),
        )
        .child(chats::screen(ui))
}

fn verify_desktop_chat_ux_and_theme_invariants(
    seed: u64,
    now_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    // 1. Theme & Visual Craft WCAG AA contrast invariants across ALL built-in themes.
    for theme in canban_themes::THEMES {
        let code_bg = theme.code_bg();
        for slot in 2..=5 {
            let fg = theme.syntax_color(slot);
            let ratio = wcag_contrast_ratio(fg, code_bg);
            ensure!(
                ratio >= 4.5,
                "theme {:?} syntax_color({slot}) (#{fg:06x}) vs code_bg (#{code_bg:06x}) has WCAG contrast {ratio:.2} < 4.5",
                theme.id
            );
        }
    }
    let paper = canban_themes::resolve("paper");
    ensure!(paper.id == "paper", "expected Paper Light theme id 'paper'");
    let paper_chrome = paper.chrome();
    let paper_muted_vs_bg = wcag_contrast_ratio(paper_chrome[4], paper_chrome[0]);
    let paper_muted_vs_inset = wcag_contrast_ratio(paper_chrome[4], paper_chrome[2]);
    ensure!(
        paper_muted_vs_bg >= 4.5 && paper_muted_vs_inset >= 4.5,
        "Paper Light MUTED contrast must be >= 4.5 against BACKGROUND ({paper_muted_vs_bg:.2}) and INSET ({paper_muted_vs_inset:.2})"
    );

    let mut web_prefs = canban_ui::web_engine::WebPreferences::default();
    web_prefs.device.theme = "paper".to_owned();
    let light_payload = web_prefs.theme_sync_payload();
    ensure!(
        light_payload["dark"] == json!(false)
            && light_payload["surface"]
                .as_str()
                .is_some_and(|s| s.starts_with('#'))
            && light_payload["text"]
                .as_str()
                .is_some_and(|s| s.starts_with('#'))
            && light_payload["accent"]
                .as_str()
                .is_some_and(|s| s.starts_with('#')),
        "WebPreferences::theme_sync_payload() for Paper Light must emit dark=false + surface/text/accent, got {light_payload}"
    );
    web_prefs.device.theme = canban_themes::DEFAULT.to_owned();
    let dark_payload = web_prefs.theme_sync_payload();
    ensure!(
        dark_payload["dark"] == json!(true)
            && dark_payload["surface"]
                .as_str()
                .is_some_and(|s| s.starts_with('#'))
            && dark_payload["text"]
                .as_str()
                .is_some_and(|s| s.starts_with('#'))
            && dark_payload["accent"]
                .as_str()
                .is_some_and(|s| s.starts_with('#')),
        "WebPreferences::theme_sync_payload() for Canban Dark must emit dark=true + surface/text/accent, got {dark_payload}"
    );

    // 2. Desktop mounted-UI 4-Tier Steer/Stop/Interrupted/Failed + ActionCard terminal states + system briefs.
    let driver = DesktopChatUxDriver::default();
    let driver_prop = driver.clone();
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(900.), px(900.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.mount_root(&Root::new::<DesktopChatUxProbe>(move || {
        DesktopChatUxProps {
            seed: seed.into(),
            now_ms: now_ms.into(),
            driver: driver_prop.clone().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_changes(&mut core, &clock)
        .context("initial mount of DesktopChatUxProbe")?;

    let act_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.label.as_deref() == Some(DESKTOP_CHAT_UX_STEP_ACT)).then_some(id))
        .context("missing DesktopChatUxProbe step act node")?;

    let apply_ui = |core: &mut Core<ApproxTextEngine>,
                    mounted: &mut Mounted,
                    f: Box<dyn FnOnce(Ui) + Send>|
     -> Result<()> {
        driver.lock().next_act.replace(f);
        ensure!(
            core.component_event(act_id, EventKind::Press, &EventPayload::None),
            "DesktopChatUxProbe act node rejected press"
        );
        mounted.pump_changes(core, &clock)?;
        Ok(())
    };

    let is_visible_text_node = |mounted: &Mounted, id: NodeId| -> bool {
        let mut cur = Some(id);
        while let Some(nid) = cur {
            if let Some(n) = mounted.nodes.get(&nid) {
                if n.hidden || n.opacity_zero {
                    return false;
                }
                cur = n.parent;
            } else {
                break;
            }
        }
        true
    };
    let count_visible_text = |mounted: &Mounted, needle: &str| -> usize {
        mounted
            .nodes
            .iter()
            .filter(|&(&id, n)| n.text.trim() == needle && is_visible_text_node(mounted, id))
            .count()
    };
    let has_any_text = |mounted: &Mounted, needle: &str| -> bool {
        mounted.nodes.values().any(|n| n.text.trim() == needle)
    };
    let contains_any_text = |mounted: &Mounted, needle: &str| -> bool {
        mounted.nodes.values().any(|n| n.text.contains(needle))
    };
    let find_button_by_text = |mounted: &Mounted, needle: &str| -> Option<NodeId> {
        for (&id, n) in &mounted.nodes {
            if n.text.trim() == needle && is_visible_text_node(mounted, id) {
                let mut cur = Some(id);
                while let Some(cid) = cur {
                    if mounted
                        .nodes
                        .get(&cid)
                        .is_some_and(|node| node.events.contains(EventKind::Press))
                    {
                        return Some(cid);
                    }
                    cur = mounted.nodes.get(&cid).and_then(|node| node.parent);
                }
            }
        }
        None
    };

    let make_msg = |seq: u64,
                    sender: &str,
                    sender_kind: ChatSenderKind,
                    status: ChatMessageStatus,
                    parts: Vec<ChatContentPart>|
     -> ChatMessage {
        ChatMessage {
            id: format!("ux-msg-{seq}"),
            thread_id: MAIN_THREAD_ID.to_owned(),
            sequence: seq,
            client_request_key: None,
            sender_kind,
            sender_id: sender.to_owned(),
            profile_id: None,
            external_sender: None,
            parts,
            status,
            created_at: now_ms - (20 - seq) * 1_000,
            updated_at: now_ms - (20 - seq) * 1_000,
        }
    };
    let make_action_card = |id: &str, title: &str, status: &str| -> ChatContentPart {
        ChatContentPart::ActionCard(canban_bots::ActionCard {
            action_id: id.to_owned(),
            kind: "permission".to_owned(),
            title: title.to_owned(),
            body: String::new(),
            status: status.to_owned(),
            options: Vec::new(),
            resource_ref: None,
            payload: json!({}),
        })
    };

    // Step A: Case 1 (empty steered Interrupted omitted) + Case 2 (partial steered Interrupted -> Stopped only)
    //         + ActionCard terminal states + collapsible schedule:/merge_batch: briefs + Case 3a (tail partial Interrupted -> Stopped + Continue).
    let step_a_msgs = vec![
        make_msg(
            1,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Initial prompt".to_owned(),
            }],
        ),
        // Case 1: Superseded Interrupted with whitespace-only output -> MUST be omitted completely.
        make_msg(
            2,
            "main",
            ChatSenderKind::Bot,
            ChatMessageStatus::Interrupted,
            vec![ChatContentPart::Text {
                text: "   \n\t  ".to_owned(),
            }],
        ),
        make_msg(
            3,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Steer during empty thinking".to_owned(),
            }],
        ),
        // Case 2: Superseded Interrupted with partial output -> partial content + quiet "Stopped", ZERO Retry/Continue.
        make_msg(
            4,
            "main",
            ChatSenderKind::Bot,
            ChatMessageStatus::Interrupted,
            vec![ChatContentPart::Text {
                text: "Desktop partial before steer".to_owned(),
            }],
        ),
        make_msg(
            5,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Steer after partial output".to_owned(),
            }],
        ),
        // ActionCard terminal states: Approved, Denied, Superseded, Expired (ZERO "Resolved").
        make_msg(
            6,
            "main",
            ChatSenderKind::Bot,
            ChatMessageStatus::Completed,
            vec![
                make_action_card("act-approved", "Run build", "approved"),
                make_action_card("act-denied", "Delete prod", "denied"),
                make_action_card("act-superseded", "Old check", "superseded"),
                make_action_card("act-expired", "Timed out", "expired"),
            ],
        ),
        // Collapsible schedule: and merge_batch: system briefs.
        make_msg(
            7,
            "schedule:daily-audit",
            ChatSenderKind::System,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Daily audit summary\nRAW_SCHEDULE_BODY_HIDDEN_BY_DEFAULT".to_owned(),
            }],
        ),
        make_msg(
            8,
            "merge_batch:mb-42",
            ChatSenderKind::System,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Merge batch #42\nRAW_MERGE_BATCH_BODY_HIDDEN_BY_DEFAULT".to_owned(),
            }],
        ),
        // Case 3a: Tail Interrupted with partial content -> "Stopped" + "Continue", NO "Retry".
        make_msg(
            9,
            "main",
            ChatSenderKind::Bot,
            ChatMessageStatus::Interrupted,
            vec![ChatContentPart::Text {
                text: "Desktop tail partial output".to_owned(),
            }],
        ),
    ];
    driver.lock().messages = step_a_msgs.clone();
    apply_ui(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            ui.chats.draft.set("Keep desktop draft safe".to_owned());
            ui.chats.threads.update(|map| {
                map.insert(
                    MAIN_THREAD_ID.to_owned(),
                    chats::state::ThreadMessagesState {
                        messages: step_a_msgs,
                        loading: false,
                        initialized: true,
                        highwater_sequence: 9,
                        has_more_before: false,
                        loading_older: false,
                        error: String::new(),
                    },
                );
            });
        }),
    )?;

    ensure!(
        !has_any_text(&mounted, "Interrupted"),
        "Desktop MUST NEVER render legacy 'Interrupted' badge"
    );
    // Exactly 2 "Stopped" badges (Case 2 + Case 3a; Case 1 ghost row is omitted!).
    let visible_texts: Vec<&str> = mounted
        .nodes
        .iter()
        .filter(|&(&id, n)| !n.text.trim().is_empty() && is_visible_text_node(&mounted, id))
        .map(|(_, n)| n.text.trim())
        .collect();
    ensure!(
        count_visible_text(&mounted, "Stopped") == 2,
        "Desktop Case 1+2+3a must render exactly 2 'Stopped' badges (Case 1 ghost omitted), got {} (visible_texts={visible_texts:?})",
        count_visible_text(&mounted, "Stopped")
    );
    ensure!(
        has_any_text(&mounted, "Desktop partial before steer")
            && has_any_text(&mounted, "Desktop tail partial output"),
        "Desktop Case 2 & 3a partial assistant text must be preserved"
    );
    ensure!(
        count_visible_text(&mounted, "Continue") == 1 && count_visible_text(&mounted, "Retry") == 0,
        "Desktop Case 3a must render exactly 1 visible 'Continue' and 0 'Retry' (continue={}, retry={})",
        count_visible_text(&mounted, "Continue"),
        count_visible_text(&mounted, "Retry")
    );
    for terminal_label in ["Approved", "Denied", "Superseded", "Expired"] {
        ensure!(
            count_visible_text(&mounted, terminal_label) >= 1,
            "Desktop ActionCard missing accurate terminal state label {terminal_label:?}"
        );
    }
    ensure!(
        !has_any_text(&mounted, "Resolved"),
        "Desktop ActionCard must NOT render generic 'Resolved' label for approved/denied/superseded/expired"
    );
    ensure!(
        contains_any_text(&mounted, "Schedule · daily-audit")
            && contains_any_text(&mounted, "Daily audit summary")
            && contains_any_text(&mounted, "Merge Batch · mb-42")
            && contains_any_text(&mounted, "Merge batch #42"),
        "Desktop schedule:/merge_batch: collapsed system brief headers/summaries must render"
    );
    ensure!(
        !contains_any_text(&mounted, "RAW_SCHEDULE_BODY_HIDDEN_BY_DEFAULT")
            && !contains_any_text(&mounted, "RAW_MERGE_BATCH_BODY_HIDDEN_BY_DEFAULT"),
        "Desktop schedule:/merge_batch: system briefs must render collapsed by default"
    );

    // Click "Continue" -> verify "Continue." dispatched without clobbering composer draft!
    let continue_btn = find_button_by_text(&mounted, "Continue")
        .context("missing clickable Desktop 'Continue' button")?;
    driver.lock().sent_rpcs.clear();
    ensure!(
        core.component_event(continue_btn, EventKind::Press, &EventPayload::None),
        "Desktop 'Continue' button rejected press"
    );
    mounted.pump_changes(&mut core, &clock)?;
    let sent_continue = driver.lock().sent_rpcs.iter().any(|(m, p)| {
        *m == "chat.send" && p.get("text").and_then(Value::as_str) == Some("Continue.")
    });
    ensure!(
        sent_continue,
        "Clicking Desktop 'Continue' must dispatch chat.send with text='Continue.', got {:?}",
        driver.lock().sent_rpcs
    );
    let draft_preserved = Arc::new(Mutex::new(String::new()));
    let draft_out = draft_preserved.clone();
    apply_ui(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            *draft_out.lock().unwrap() = ui.chats.draft.get_untracked();
        }),
    )?;
    ensure!(
        *draft_preserved.lock().unwrap() == "Keep desktop draft safe",
        "Clicking Desktop 'Continue' must NOT clobber composer draft, got {:?}",
        *draft_preserved.lock().unwrap()
    );

    // Step B: Case 3b (tail Interrupted with ZERO content -> Stopped + Retry) -> then superseded by External turn.
    let step_b_msgs = vec![
        make_msg(
            1,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Run diagnostic".to_owned(),
            }],
        ),
        make_msg(
            2,
            "main",
            ChatSenderKind::Bot,
            ChatMessageStatus::Interrupted,
            Vec::new(),
        ),
    ];
    apply_ui(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            ui.chats.threads.update(|map| {
                if let Some(t) = map.get_mut(MAIN_THREAD_ID) {
                    t.messages = step_b_msgs;
                    t.highwater_sequence = 2;
                }
            });
        }),
    )?;
    ensure!(
        count_visible_text(&mounted, "Stopped") == 1
            && count_visible_text(&mounted, "Retry") == 1
            && count_visible_text(&mounted, "Continue") == 0,
        "Desktop Case 3b (empty tail Interrupted) must show Stopped + Retry (no Continue)"
    );

    // Append External turn -> ghost empty Interrupted row omitted & Retry disappears!
    let ext_msg = make_msg(
        3,
        "telegram:alice",
        ChatSenderKind::External,
        ChatMessageStatus::Completed,
        vec![ChatContentPart::Text {
            text: "Follow up from Telegram".to_owned(),
        }],
    );
    apply_ui(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            ui.chats.threads.update(|map| {
                if let Some(t) = map.get_mut(MAIN_THREAD_ID) {
                    t.messages.push(ext_msg);
                    t.highwater_sequence = 3;
                }
            });
        }),
    )?;
    ensure!(
        count_visible_text(&mounted, "Stopped") == 0
            && count_visible_text(&mounted, "Retry") == 0
            && count_visible_text(&mounted, "Continue") == 0,
        "Desktop External follow-up turn must supersede empty Interrupted row and remove Retry/Continue"
    );

    // Step C: Case 4 (Failed tail -> pinned Retry visible; once superseded by User turn -> Retry hidden/hover-only).
    let step_c_msgs = vec![
        make_msg(
            1,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Trigger failing turn".to_owned(),
            }],
        ),
        make_msg(
            2,
            "main",
            ChatSenderKind::Bot,
            ChatMessageStatus::Failed,
            vec![ChatContentPart::Text {
                text: "Upstream 502 error".to_owned(),
            }],
        ),
    ];
    apply_ui(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            ui.chats.threads.update(|map| {
                if let Some(t) = map.get_mut(MAIN_THREAD_ID) {
                    t.messages = step_c_msgs;
                    t.highwater_sequence = 2;
                }
            });
        }),
    )?;
    ensure!(
        count_visible_text(&mounted, "Failed") == 1 && count_visible_text(&mounted, "Retry") == 1,
        "Desktop Case 4 tail Failed turn must render 'Failed' + pinned visible 'Retry'"
    );
    let follow_user = make_msg(
        3,
        "user",
        ChatSenderKind::User,
        ChatMessageStatus::Completed,
        vec![ChatContentPart::Text {
            text: "Trying again myself".to_owned(),
        }],
    );
    apply_ui(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            ui.chats.threads.update(|map| {
                if let Some(t) = map.get_mut(MAIN_THREAD_ID) {
                    t.messages.push(follow_user);
                    t.highwater_sequence = 3;
                }
            });
        }),
    )?;
    ensure!(
        count_visible_text(&mounted, "Failed") == 1 && count_visible_text(&mounted, "Retry") == 0,
        "Desktop Case 4 superseded Failed turn must unpin 'Retry' (hover-only, opacity=0 when not hovered)"
    );

    trace.record_actor(
        108,
        now_ms,
        "DesktopUI",
        "chat_ux_4tier_and_themes_verified",
        json!({
            "themes_checked": canban_themes::THEMES.len(),
            "paper_muted_vs_bg": paper_muted_vs_bg,
            "paper_muted_vs_inset": paper_muted_vs_inset,
            "four_tier_cases": ["case1_omit", "case2_partial_stopped", "case3a_continue_preserves_draft", "case3b_external_supersede", "case4_failed_unpin"],
            "action_card_terminal_states": ["Approved", "Denied", "Superseded", "Expired"],
            "collapsible_briefs": ["schedule:", "merge_batch:"],
        })
        .to_string(),
    );
    Ok(())
}

fn verify_swarm_inspector_hover_stability(now_ms: u64, trace: &mut EventTrace) -> Result<()> {
    use canban_runtimes::{InteractiveControlCaps, RuntimeOrchestrationCaps};
    use canban_types::{
        AgentRunOrigin, AgentRunRecord, AgentRunStatus, ChildTranscriptItem,
        SubagentVisibilityTier, SwarmBoardMessageRecord, SwarmGroupRecord, SwarmPlanStep,
        SwarmStatus,
    };
    use canban_ui::chats::{
        orchestration::{
            InspectorTab, apply_orchestration_delta, open_swarm_inspector, select_inspector_tab,
            select_transcript_worker,
        },
        state::{AcpRuntimeEntry, AcpRuntimesState},
    };

    const SWARM_HOVER_ACT: &str = "__swarm_hover_act";
    const SWARM_ID: &str = "swarm-hover-1";

    #[derive(Clone)]
    struct MockSwarmServer {
        updated_at: u64,
        arch_status: AgentRunStatus,
        arch_activity: String,
        dst_activity: String,
        arch_step_count: u32,
        extra_board_post: bool,
        extra_tx_turn: bool,
        swarm_get_calls: usize,
        board_list_calls: usize,
        transcript_calls: usize,
    }

    type SwarmAct = Box<dyn FnOnce(Ui) + Send>;

    #[derive(Default)]
    struct SwarmHoverDriverState {
        next: Option<SwarmAct>,
    }
    type SwarmHoverDriver = SimPropHandle<SwarmHoverDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct SwarmHoverProbeProps {
        #[prop(default)]
        now_ms: Prop<u64>,
        #[prop(default)]
        driver: Prop<SwarmHoverDriver>,
        #[prop(default)]
        server: Prop<SimPropHandle<Option<MockSwarmServer>>>,
    }

    fn build_mock_roster(st: &MockSwarmServer, now_ms: u64) -> Vec<AgentRunRecord> {
        vec![
            AgentRunRecord {
                id: "run-arch".to_owned(),
                thread_id: MAIN_THREAD_ID.to_owned(),
                message_id: "msg-swarm-1".to_owned(),
                swarm_id: Some(SWARM_ID.to_owned()),
                provider_run_key: "arch-designer".to_owned(),
                provider_session_id: Some("conv-arch".to_owned()),
                origin: AgentRunOrigin::SwarmWorker,
                role: "Architect".to_owned(),
                roster_name: Some("arch-designer".to_owned()),
                model: Some("claude-opus-4".to_owned()),
                status: st.arch_status,
                task: "Draft RPC contract".to_owned(),
                latest_activity: Some(st.arch_activity.clone()),
                depth: 1,
                step_count: st.arch_step_count,
                has_transcript: true,
                workspace_mode: Some("share".to_owned()),
                workspace_path: Some("/sim/desktop-review".to_owned()),
                visibility_tier: SubagentVisibilityTier::FullTranscript,
                started_at: now_ms - 90_000,
                updated_at: st.updated_at,
                ..Default::default()
            },
            AgentRunRecord {
                id: "run-dst".to_owned(),
                thread_id: MAIN_THREAD_ID.to_owned(),
                message_id: "msg-swarm-1".to_owned(),
                swarm_id: Some(SWARM_ID.to_owned()),
                provider_run_key: "dst-auditor".to_owned(),
                provider_session_id: Some("conv-dst".to_owned()),
                origin: AgentRunOrigin::SwarmWorker,
                role: "Auditor".to_owned(),
                roster_name: Some("dst-auditor".to_owned()),
                model: Some("gpt-5.4".to_owned()),
                status: AgentRunStatus::Running,
                task: "Verify hover stability".to_owned(),
                latest_activity: Some(st.dst_activity.clone()),
                depth: 1,
                step_count: 3,
                has_transcript: true,
                visibility_tier: SubagentVisibilityTier::FullTranscript,
                started_at: now_ms - 60_000,
                updated_at: st.updated_at,
                ..Default::default()
            },
        ]
    }

    #[component]
    fn SwarmHoverProbe(props: SwarmHoverProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let now_ms = props.now_ms.get_untracked();
        let driver = props.driver.get_untracked();
        let server_handle = props.server.get_untracked();
        let ui = Ui::with_clock(move || now_ms);
        ui.page.set("chats".into());
        ui.project.set(PROJECT.into());
        ui.onboarded.set(true);
        ui.snapshot_ready.set(true);
        ui.snapshot.set(snapshot(now_ms));
        ui.utility_clock.set(now_ms / 1_000 - 55);
        ui.hosts.set(vec![
            host("local", "Desktop", now_ms),
            host("remote", "Build host", now_ms),
        ]);
        ui.chats.selected_thread.set(MAIN_THREAD_ID.into());

        // Enable interactive control caps on the active runtime so [Interrupt] and [Stop] render.
        let mut caps = RuntimeOrchestrationCaps::for_catalog_id("codex");
        caps.interactive_control = InteractiveControlCaps {
            steer: true,
            interrupt: true,
            kill: true,
            resume: true,
        };
        ui.chats.acp_runtimes.set(AcpRuntimesState {
            default_acp_agent: "codex".to_owned(),
            runtimes: vec![AcpRuntimeEntry {
                id: "codex".to_owned(),
                name: "Codex".to_owned(),
                binary: "codex".to_owned(),
                installed: true,
                path: Some("/usr/local/bin/codex".to_owned()),
                is_default: true,
                supports_orchestrator: true,
                orchestration_caps: Some(caps),
                capabilities: None,
                default_model: None,
                default_effort: None,
                default_orchestrator: None,
                probe_error: None,
            }],
            loading: false,
            loaded: true,
            error: String::new(),
        });

        let rpc_server = server_handle.clone();
        ui.set_rpc_dispatcher(
            Arc::new(canban_types::DeterministicIdGen::new(0x5A01)),
            move |method, _params, _project| {
                let mut guard = rpc_server.lock();
                let st = guard.as_mut().expect("mock swarm server");
                let resp = match method {
                    "swarm.get" => {
                        st.swarm_get_calls += 1;
                        let plan_steps = vec![
                            SwarmPlanStep {
                                id: Some("p1".to_owned()),
                                label: "Eliminate hover flicker".to_owned(),
                                status: "running".to_owned(),
                                owner: Some("arch-designer".to_owned()),
                            },
                            SwarmPlanStep {
                                id: Some("p2".to_owned()),
                                label: "Upgrade worker transcript".to_owned(),
                                status: "pending".to_owned(),
                                owner: Some("dst-auditor".to_owned()),
                            },
                        ];
                        let swarm = SwarmGroupRecord {
                            id: SWARM_ID.to_owned(),
                            thread_id: MAIN_THREAD_ID.to_owned(),
                            message_id: "msg-swarm-1".to_owned(),
                            provider_swarm_ref: "agy-swarm-hover".to_owned(),
                            title: "Hover Stability Swarm".to_owned(),
                            status: SwarmStatus::Active,
                            plan_steps: plan_steps.clone(),
                            board_head_seq: 3,
                            started_at: now_ms - 100_000,
                            finished_at: None,
                            updated_at: st.updated_at,
                        };
                        let roster = build_mock_roster(st, now_ms);
                        Ok(json!({
                            "swarm": swarm,
                            "roster": roster,
                            "plan_steps": plan_steps,
                            "board_head_seq": 3,
                        }))
                    }
                    "swarm.list" => Ok(json!({ "swarms": [] })),
                    "agent.runs.list" => {
                        let roster = build_mock_roster(st, now_ms);
                        Ok(json!({ "runs": roster }))
                    }
                    "swarm.board.list" => {
                        st.board_list_calls += 1;
                        let mut msgs = vec![
                            SwarmBoardMessageRecord {
                                swarm_id: SWARM_ID.to_owned(),
                                seq: 1,
                                sender: "coordinator".to_owned(),
                                kind: "post".to_owned(),
                                mentions: vec!["all".to_owned()],
                                text: "Swarm started".to_owned(),
                                created_at: now_ms - 80_000,
                            },
                            SwarmBoardMessageRecord {
                                swarm_id: SWARM_ID.to_owned(),
                                seq: 2,
                                sender: "arch-designer".to_owned(),
                                kind: "post".to_owned(),
                                mentions: vec!["coordinator".to_owned()],
                                text: "Narrowing Roster memos".to_owned(),
                                created_at: now_ms - 40_000,
                            },
                            SwarmBoardMessageRecord {
                                swarm_id: SWARM_ID.to_owned(),
                                seq: 3,
                                sender: "dst-auditor".to_owned(),
                                kind: "post".to_owned(),
                                mentions: vec!["arch-designer".to_owned()],
                                text: "Ready for DST check".to_owned(),
                                created_at: now_ms - 10_000,
                            },
                        ];
                        if st.extra_board_post {
                            msgs.push(SwarmBoardMessageRecord {
                                swarm_id: SWARM_ID.to_owned(),
                                seq: 4,
                                sender: "coordinator".to_owned(),
                                kind: "post".to_owned(),
                                mentions: vec!["all".to_owned()],
                                text: "Appended board post #4".to_owned(),
                                created_at: now_ms - 2_000,
                            });
                        }
                        let head_seq = msgs.last().map_or(0, |m| m.seq);
                        Ok(json!({
                            "messages": msgs,
                            "head_seq": head_seq,
                            "has_more": false,
                        }))
                    }
                    "agent.run.transcript" => {
                        st.transcript_calls += 1;
                        let roster = build_mock_roster(st, now_ms);
                        let run = roster[0].clone();
                        let mut items = vec![
                            ChildTranscriptItem {
                                sequence: 1,
                                kind: "user_input".to_owned(),
                                role: Some("user_explicit".to_owned()),
                                text: Some("Fix hover flicker".to_owned()),
                                created_at: now_ms - 50_000,
                                ..Default::default()
                            },
                            ChildTranscriptItem {
                                sequence: 2,
                                kind: "planner_response".to_owned(),
                                role: Some("model".to_owned()),
                                text: Some("Split Roster into narrow memos.".to_owned()),
                                created_at: now_ms - 20_000,
                                ..Default::default()
                            },
                        ];
                        if st.extra_tx_turn {
                            items.push(ChildTranscriptItem {
                                sequence: 3,
                                kind: "user_input".to_owned(),
                                role: Some("user_explicit".to_owned()),
                                text: Some("Follow-up turn #3".to_owned()),
                                created_at: now_ms - 5_000,
                                ..Default::default()
                            });
                        }
                        Ok(json!({
                            "run": run,
                            "items": items,
                            "has_more": false,
                            "source": "agy_jsonl",
                        }))
                    }
                    other => Err(anyhow::anyhow!("unexpected mock RPC: {other}")),
                };
                Box::pin(async move { resp })
            },
        );

        open_swarm_inspector(
            ui,
            MAIN_THREAD_ID.to_owned(),
            SWARM_ID.to_owned(),
            "Hover Stability Swarm".to_owned(),
            InspectorTab::Roster,
            None,
        );

        view()
            .w(px(460.))
            .h(px(900.))
            .relative()
            .child(
                view()
                    .absolute()
                    .label(SWARM_HOVER_ACT)
                    .on_press(move |_: &()| {
                        let act = driver.lock().next.take();
                        if let Some(f) = act {
                            f(ui);
                        }
                    }),
            )
            .child(chats::orchestration::render_inspector_pane(ui))
    }

    let server = SimPropHandle::new(Some(MockSwarmServer {
        updated_at: now_ms - 5_000,
        arch_status: AgentRunStatus::Running,
        arch_activity: "Drafting RPC contract".to_owned(),
        dst_activity: "Auditing roster memos".to_owned(),
        arch_step_count: 6,
        extra_board_post: false,
        extra_tx_turn: false,
        swarm_get_calls: 0,
        board_list_calls: 0,
        transcript_calls: 0,
    }));
    let driver = SwarmHoverDriver::default();

    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(460.), px(900.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    let probe_driver = driver.clone();
    let probe_server = server.clone();
    core.mount_root(&Root::new::<SwarmHoverProbe>(move || {
        SwarmHoverProbeProps {
            now_ms: now_ms.into(),
            driver: probe_driver.clone().into(),
            server: probe_server.clone().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted
        .pump_changes(&mut core, &clock)
        .context("initial mount of SwarmHoverProbe")?;

    let driver_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.label.as_deref() == Some(SWARM_HOVER_ACT)).then_some(id))
        .context("missing SwarmHoverProbe driver")?;

    let find_hover_target_for_text = |m: &Mounted, exact_text: &str| -> Result<NodeId> {
        let text_id = m
            .nodes
            .iter()
            .find_map(|(&id, n)| (n.text == exact_text).then_some(id))
            .with_context(|| format!("missing text node {exact_text:?}"))?;
        let mut cur = Some(text_id);
        while let Some(id) = cur {
            if m.nodes
                .get(&id)
                .is_some_and(crate::ui_probe::SimNode::hoverable)
            {
                return Ok(id);
            }
            cur = m.nodes.get(&id).and_then(|n| n.parent);
        }
        anyhow::bail!("text node {exact_text:?} has no hoverable ancestor");
    };

    let assert_hover_preserved = |core: &mut Core<ApproxTextEngine>,
                                  mounted: &mut Mounted,
                                  clock: &Clock,
                                  targets: &[(&str, NodeId)],
                                  act_name: &str,
                                  act: SwarmAct|
     -> Result<()> {
        for &(_, id) in targets {
            core.set_states(id, state::HOVERED);
        }
        let arming = mounted
            .pump_changes(core, clock)
            .with_context(|| format!("arming hover before {act_name}"))?;
        for &(name, id) in targets {
            ensure!(
                !arming.deleted.contains(&id)
                    && !arming.detached.contains(&id)
                    && !arming.hover_tracking_lost.contains(&id),
                "arming hover invalidated {name} before {act_name}"
            );
        }
        driver.lock().next = Some(act);
        ensure!(
            core.component_event(driver_id, EventKind::Press, &EventPayload::None),
            "SwarmHoverProbe driver did not receive {act_name}"
        );
        let changes = mounted
            .pump_changes(core, clock)
            .with_context(|| format!("pumping {act_name}"))?;
        for &(name, id) in targets {
            ensure!(
                mounted.nodes.contains_key(&id)
                    && !changes.deleted.contains(&id)
                    && !changes.detached.contains(&id)
                    && !changes.created.contains(&id)
                    && !changes.hover_tracking_lost.contains(&id),
                "Swarm hover stability violated on {name} (node {id:?}) during {act_name}: \
                 exists={} deleted={} detached={} recreated={} hover_lost={}",
                mounted.nodes.contains_key(&id),
                changes.deleted.contains(&id),
                changes.detached.contains(&id),
                changes.created.contains(&id),
                changes.hover_tracking_lost.contains(&id),
            );
        }
        Ok(())
    };

    // 1. Roster tab: Workers rows + Board Entry stay mounted & hovered across background ticks,
    //    no-op OrchestrationDelta (volatile updated_at bump), AND single-worker latest_activity update!
    ensure!(
        mounted.has_text("@arch-designer")
            && mounted.has_text("@dst-auditor")
            && mounted.has_text("BOARD · 3")
            && mounted.has_text("Drafting RPC contract"),
        "Swarm Roster fixture did not render expected rows"
    );
    let roster_targets = vec![
        (
            "Roster Plan toggle",
            find_hover_target_for_text(&mounted, "Current: Eliminate hover flicker")?,
        ),
        (
            "Roster @arch-designer row",
            find_hover_target_for_text(&mounted, "@arch-designer")?,
        ),
        (
            "Roster @dst-auditor row",
            find_hover_target_for_text(&mounted, "@dst-auditor")?,
        ),
        (
            "Roster BOARD · 3 entry",
            find_hover_target_for_text(&mounted, "BOARD · 3")?,
        ),
    ];

    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &roster_targets,
        "Roster runtime_clock",
        Box::new(|ui| Perturbation::RuntimeClock.apply(ui)),
    )?;
    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &roster_targets,
        "Roster utility_clock",
        Box::new(|ui| Perturbation::UtilityClock.apply(ui)),
    )?;
    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &roster_targets,
        "Roster SnapshotHeartbeat",
        Box::new(|ui| Perturbation::SnapshotHeartbeat.apply(ui)),
    )?;
    let swarm_gets_before = server.lock().as_ref().unwrap().swarm_get_calls;
    server.lock().as_mut().unwrap().updated_at += 5_000;
    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &roster_targets,
        "Roster no-op OrchestrationDelta (updated_at bump)",
        Box::new(|ui| {
            apply_orchestration_delta(
                ui,
                "local",
                10,
                MAIN_THREAD_ID,
                Some(SWARM_ID),
                Some("run-arch"),
                Some(3),
            );
        }),
    )?;
    ensure!(
        server.lock().as_ref().unwrap().swarm_get_calls > swarm_gets_before,
        "no-op OrchestrationDelta must exercise swarm.get RPC path"
    );

    // Single-worker latest_activity update must update text in place WITHOUT remounting the hovered row!
    {
        let mut g = server.lock();
        let st = g.as_mut().unwrap();
        st.updated_at += 5_000;
        st.arch_activity = "Updating inspector_roster.rs".to_owned();
    }
    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &roster_targets,
        "Roster single-worker latest_activity update",
        Box::new(|ui| {
            apply_orchestration_delta(
                ui,
                "local",
                11,
                MAIN_THREAD_ID,
                Some(SWARM_ID),
                Some("run-arch"),
                Some(3),
            );
        }),
    )?;
    ensure!(
        mounted.has_text("Updating inspector_roster.rs"),
        "single-worker latest_activity update must render updated activity text in place"
    );

    // Worker Running -> Waiting transition changes progress summary counts without remounting
    // the Plan toggle, worker rows, or Board entry!
    {
        let mut g = server.lock();
        let st = g.as_mut().unwrap();
        st.updated_at += 5_000;
        st.arch_status = AgentRunStatus::Waiting;
    }
    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &roster_targets,
        "Roster worker Running -> Waiting transition",
        Box::new(|ui| {
            apply_orchestration_delta(
                ui,
                "local",
                111,
                MAIN_THREAD_ID,
                Some(SWARM_ID),
                Some("run-arch"),
                Some(3),
            );
        }),
    )?;
    ensure!(
        mounted.has_text("0/2 steps · 1 active · 1 waiting"),
        "Roster progress strip must reflect Running -> Waiting count change"
    );
    server.lock().as_mut().unwrap().arch_status = AgentRunStatus::Running;

    // 2. Board tab: @sender chip, @mention chip, and Filter button keep hover across ticks & no-op delta!
    driver.lock().next = Some(Box::new(|ui| select_inspector_tab(ui, InspectorTab::Board)));
    ensure!(
        core.component_event(driver_id, EventKind::Press, &EventPayload::None),
        "failed to switch to Board tab"
    );
    mounted.pump_changes(&mut core, &clock)?;
    ensure!(
        mounted.has_text("Narrowing Roster memos") && mounted.has_text("Filter: All"),
        "Board tab fixture did not render messages and filter"
    );
    let board_targets = vec![
        (
            "Board @arch-designer sender chip",
            find_hover_target_for_text(&mounted, "@arch-designer")?,
        ),
        (
            "Board @coordinator mention chip",
            find_hover_target_for_text(&mounted, "@coordinator")?,
        ),
        (
            "Board Filter: All button",
            find_hover_target_for_text(&mounted, "Filter: All")?,
        ),
    ];
    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &board_targets,
        "Board runtime_clock",
        Box::new(|ui| Perturbation::RuntimeClock.apply(ui)),
    )?;
    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &board_targets,
        "Board utility_clock",
        Box::new(|ui| Perturbation::UtilityClock.apply(ui)),
    )?;
    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &board_targets,
        "Board SnapshotHeartbeat",
        Box::new(|ui| Perturbation::SnapshotHeartbeat.apply(ui)),
    )?;
    let board_calls_before = server.lock().as_ref().unwrap().board_list_calls;
    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &board_targets,
        "Board no-op OrchestrationDelta",
        Box::new(|ui| {
            apply_orchestration_delta(
                ui,
                "local",
                12,
                MAIN_THREAD_ID,
                Some(SWARM_ID),
                None,
                Some(3),
            );
        }),
    )?;
    ensure!(
        server.lock().as_ref().unwrap().board_list_calls > board_calls_before,
        "Board no-op OrchestrationDelta must exercise swarm.board.list RPC path"
    );
    // Appending a new board post #4 via keyed `each` must NOT remount earlier hovered #2 chips!
    server.lock().as_mut().unwrap().extra_board_post = true;
    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &board_targets,
        "Board new post #4 append (keyed by seq)",
        Box::new(|ui| {
            apply_orchestration_delta(
                ui,
                "local",
                121,
                MAIN_THREAD_ID,
                Some(SWARM_ID),
                None,
                Some(4),
            );
        }),
    )?;
    ensure!(
        mounted.has_text("Appended board post #4"),
        "Board tab must render newly appended post #4"
    );

    // 3. Transcript tab: worker switcher, [Diff][Files][>_], [Interrupt][Stop], and ‹ keep hover
    //    across ticks, no-op OrchestrationDelta, updated_at bump, and step_count/activity updates!
    driver.lock().next = Some(Box::new(|ui| {
        select_transcript_worker(ui, "run-arch".to_owned());
    }));
    ensure!(
        core.component_event(driver_id, EventKind::Press, &EventPayload::None),
        "failed to switch to Transcript tab"
    );
    mounted.pump_changes(&mut core, &clock)?;
    ensure!(
        mounted.has_text("@arch-designer")
            && mounted.has_text("Diff")
            && mounted.has_text("Files")
            && mounted.has_text(">_")
            && mounted.has_text("Interrupt")
            && mounted.has_text("Stop")
            && mounted.has_text("6 tools"),
        "Transcript header fixture missing expected controls"
    );
    let transcript_targets = vec![
        (
            "Transcript back button ‹",
            find_hover_target_for_text(&mounted, "‹")?,
        ),
        (
            "Transcript worker switcher",
            find_hover_target_for_text(&mounted, "@arch-designer")?,
        ),
        (
            "Transcript Diff button",
            find_hover_target_for_text(&mounted, "Diff")?,
        ),
        (
            "Transcript Files button",
            find_hover_target_for_text(&mounted, "Files")?,
        ),
        (
            "Transcript Shell button >_",
            find_hover_target_for_text(&mounted, ">_")?,
        ),
        (
            "Transcript Interrupt button",
            find_hover_target_for_text(&mounted, "Interrupt")?,
        ),
        (
            "Transcript Stop button",
            find_hover_target_for_text(&mounted, "Stop")?,
        ),
    ];
    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &transcript_targets,
        "Transcript runtime_clock",
        Box::new(|ui| Perturbation::RuntimeClock.apply(ui)),
    )?;
    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &transcript_targets,
        "Transcript utility_clock",
        Box::new(|ui| Perturbation::UtilityClock.apply(ui)),
    )?;
    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &transcript_targets,
        "Transcript SnapshotHeartbeat",
        Box::new(|ui| Perturbation::SnapshotHeartbeat.apply(ui)),
    )?;
    let tx_calls_before = server.lock().as_ref().unwrap().transcript_calls;
    {
        let mut g = server.lock();
        let st = g.as_mut().unwrap();
        st.updated_at += 5_000;
        st.arch_activity = "Running cargo clippy".to_owned();
        st.dst_activity = "Checking board chips".to_owned();
        st.arch_step_count = 7;
    }
    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &transcript_targets,
        "Transcript OrchestrationDelta (updated_at + activity + step_count)",
        Box::new(|ui| {
            apply_orchestration_delta(
                ui,
                "local",
                13,
                MAIN_THREAD_ID,
                Some(SWARM_ID),
                Some("run-arch"),
                Some(3),
            );
        }),
    )?;
    ensure!(
        server.lock().as_ref().unwrap().transcript_calls > tx_calls_before,
        "Transcript OrchestrationDelta must exercise agent.run.transcript RPC path"
    );
    ensure!(
        mounted.has_text("7 tools"),
        "Transcript header must update step count reactively in place to '7 tools'"
    );

    // Running -> Waiting transition AND appending a new transcript turn must preserve header controls
    // AND earlier message nodes!
    let first_msg_text_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.text == "Fix hover flicker").then_some(id))
        .context("missing first transcript message text")?;
    {
        let mut g = server.lock();
        let st = g.as_mut().unwrap();
        st.updated_at += 5_000;
        st.arch_status = AgentRunStatus::Waiting;
        st.extra_tx_turn = true;
    }
    assert_hover_preserved(
        &mut core,
        &mut mounted,
        &clock,
        &transcript_targets,
        "Transcript Running -> Waiting + new turn append",
        Box::new(|ui| {
            apply_orchestration_delta(
                ui,
                "local",
                14,
                MAIN_THREAD_ID,
                Some(SWARM_ID),
                Some("run-arch"),
                Some(4),
            );
        }),
    )?;
    ensure!(
        mounted.nodes.contains_key(&first_msg_text_id) && mounted.has_text("Follow-up turn #3"),
        "appending a new transcript turn must preserve earlier message NodeId and render new turn"
    );

    trace.record_actor(
        109,
        now_ms,
        "DesktopUI",
        "swarm_inspector_hover_stability_verified",
        json!({
            "roster_targets": roster_targets.len(),
            "board_targets": board_targets.len(),
            "transcript_targets": transcript_targets.len(),
        })
        .to_string(),
    );
    Ok(())
}
