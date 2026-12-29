//! Mount desktop views and preserve their interaction identity during background updates.
use super::ui_harness::MountedProbeSession;
use crate::{
    trace::{EventTrace, record_coverage_hit},
    ui_probe::{SimMountedTree, SimPropHandle},
};
use anyhow::{Context, Result, ensure};
use canban_types::{
    Bot, BotScope, Card, ChatContentPart, ChatDeltaPatch, ChatMessage, ChatMessageStatus,
    ChatSenderKind, ChatThreadSummary, HostConnectionState, HostSummary, MAIN_BOT_ID,
    MAIN_THREAD_ID, PermissionPolicy, Project, ResourceRef, ReviewPreview, Snapshot, ThreadOwner,
};
use canban_ui::{
    board, card, chats, frame, hosts, overview, presenter::Ui, review, schedules, utilities,
    workflows,
};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, NodeId, element::Root, prelude::*,
    tailwind::state, time::Clock,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub const COVERAGE: &str = "ui_hover_stability.desktop_background_updates";
pub use super::ui_desktop_chat_geometry::COMPOSER_QUEUE_BAR_COVERAGE;
pub(super) const APPLY: &str = "Apply simulated background update";
pub(super) const PROJECT: &str = "desktop";
pub(super) const CARD: &str = "review-card";
const ACTIVE_CARD: &str = "active";
const HEARTBEAT_TERMINAL: &str = "background-terminal";
const WORKFLOW: &str = "nightly.yaml";
pub(super) const STREAM_MSG_ID: &str = "stream-msg-2";
pub(super) const HELPER_BOT_ID: &str = "helper-bot";
pub(super) const HELPER_THREAD_ID: &str = "thread:bot:helper-bot";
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
                history_expanded: false,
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
                history_expanded: false,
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

pub(super) fn snapshot(now_ms: u64) -> Snapshot {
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
                selected_worktree_path: None,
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
                selected_worktree_path: None,
                created_at: now_ms - 86_400_000,
            },
        ],
        ..Snapshot::default()
    }
}

pub(super) fn project(id: &str, name: &str) -> Project {
    Project {
        id: id.into(),
        name: name.into(),
        directory: format!("/sim/{id}"),
        target_branch: Some("main".into()),
        workflow: Default::default(),
        autopilot_card_cap: None,
        created_at: 1,
        github: None,
        detected_github: None,
        github_disconnected: false,
        delivery_mode: Default::default(),
        agent_overrides: BTreeMap::new(),
        tags: Vec::new(),
    }
}

pub(super) fn fixture_card(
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

pub(super) fn host(id: &str, name: &str, now_ms: u64) -> HostSummary {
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
    if let Err(error) =
        super::ui_desktop_chrome_rail::verify_rail_long_title_geometry(now_ms, &mut trace)
    {
        setup_errors.push(format!("Rail long-title geometry: {error:#}"));
    }
    if let Err(error) =
        super::ui_desktop_chat_geometry::verify_chat_running_command_geometry(now_ms, &mut trace)
    {
        setup_errors.push(format!("Chat running-command geometry: {error:#}"));
    }
    if let Err(error) = super::ui_desktop_chat_geometry::verify_desktop_tool_call_zero_flicker(
        seed, now_ms, &mut trace,
    ) {
        setup_errors.push(format!("Desktop tool-call zero-flicker: {error:#}"));
    }
    if let Err(error) =
        super::ui_desktop_chrome_rail::verify_chrome_bar_long_title_geometry(now_ms, &mut trace)
    {
        setup_errors.push(format!("Chrome bar long-title geometry: {error:#}"));
    }
    if let Err(error) = super::ui_desktop_chrome_rail::verify_chrome_bar_git_sync_and_task_btn(
        seed, now_ms, &mut trace,
    ) {
        setup_errors.push(format!("Chrome bar git sync & Task button: {error:#}"));
    }
    if let Err(error) = verify_task_brief_and_outcome_report(now_ms, &mut trace) {
        setup_errors.push(format!("Task brief & outcome report: {error:#}"));
    }
    if let Err(error) =
        super::ui_desktop_chat_geometry::verify_chat_composer_height_geometry(now_ms, &mut trace)
    {
        setup_errors.push(format!("Chat composer height geometry: {error:#}"));
    }
    if let Err(error) =
        super::ui_desktop_chat_geometry::verify_composer_queue_bar_geometry(now_ms, &mut trace)
    {
        setup_errors.push(format!("Composer Queue Bar geometry: {error:#}"));
    }
    if let Err(error) =
        super::ui_desktop_chrome_rail::verify_rail_stable_order_and_task_archive(now_ms, &mut trace)
    {
        setup_errors.push(format!("Rail stable order & task archive: {error:#}"));
    }
    if let Err(error) =
        super::ui_desktop_chrome_rail::verify_remote_sidebar_task_passive_read_and_in_flight_guard(
            now_ms, &mut trace,
        )
    {
        setup_errors.push(format!(
            "Remote sidebar task passive read & InFlightGuard: {error:#}"
        ));
    }
    if let Err(error) =
        super::ui_desktop_chrome_rail::verify_branch_diff_summary_geometry(now_ms, &mut trace)
    {
        setup_errors.push(format!("Branch diff summary geometry: {error:#}"));
    }
    if let Err(error) = verify_task_merge_failure_attention_icon(now_ms, &mut trace) {
        setup_errors.push(format!("Task merge failure attention icon: {error:#}"));
    }
    if let Err(error) =
        super::ui_desktop_chrome_rail::verify_workbench_diff_status_and_icons(now_ms, &mut trace)
    {
        setup_errors.push(format!("Workbench diff, status & icons: {error:#}"));
    }
    if let Err(error) = verify_shortcuts_and_new_task_modal(now_ms, &mut trace) {
        setup_errors.push(format!("Shortcuts & New Task modal: {error:#}"));
    }
    if let Err(error) = super::ui_desktop_chat_geometry::verify_desktop_chat_ux_and_theme_invariants(
        seed, now_ms, &mut trace,
    ) {
        setup_errors.push(format!("Desktop Chat UX & Theme invariants: {error:#}"));
    }
    if let Err(error) = verify_merge_batch_conv_and_activity_202(now_ms, &mut trace) {
        setup_errors.push(format!("Merge batch conv & Activity #202: {error:#}"));
    }
    if let Err(error) =
        super::ui_desktop_chrome_rail::verify_rail_single_slot_status_indicators(now_ms, &mut trace)
    {
        setup_errors.push(format!("Rail single-slot status indicators: {error:#}"));
    }
    if let Err(error) =
        super::ui_desktop_chrome_rail::verify_sidebar_new_project_flow(now_ms, &mut trace)
    {
        setup_errors.push(format!("Sidebar New Project flow: {error:#}"));
    }
    if let Err(error) = verify_swarm_inspector_hover_stability(now_ms, &mut trace) {
        setup_errors.push(format!("Swarm Inspector hover stability: {error:#}"));
    }
    if let Err(error) = verify_autopilot_optimism_and_hover_stability(now_ms, &mut trace) {
        setup_errors.push(format!("Autopilot optimism & hover stability: {error:#}"));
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
        selected_worktree_path: None,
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
                history_expanded: false,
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

    let (_core, mounted, clock) = MountedProbeSession::mount(
        chat_width,
        900.,
        now_ms,
        &Root::new::<TaskBriefOutcomeProbe>(move || TaskBriefOutcomeProps {
            now_ms: now_ms.into(),
        }),
        "initial mount of TaskBriefOutcomeProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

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
    let (mut core, mut mounted, clock) = MountedProbeSession::mount(
        1440.,
        1800.,
        now_ms,
        &Root::new::<HoverProbe>(move || ProbeProps {
            surface: (index as u32).into(),
            now_ms: now_ms.into(),
        }),
        "initial mount",
    )?
    .into_parts();
    let _clock = clock.enter();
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
            selected_worktree_path: None,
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
    let (mut core, mut mounted, clock) = MountedProbeSession::mount(
        viewport_w,
        viewport_h,
        now_ms,
        &Root::new::<TaskAttentionIconProbe>(move || TaskAttentionIconProps {
            now_ms: now_ms.into(),
        }),
        "initial mount of TaskAttentionIconProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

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
        let (mut core, mut mounted, clock) = MountedProbeSession::mount_with_env_and_layout(
            760.0,
            320.0,
            (1_700_000_000) * 1_000,
            nsh_core::element::Environment {
                os: nsh_core::platform::Os::MacOs,
                idiom: nsh_core::platform::Idiom::Desktop,
                ..Default::default()
            },
            &Root::new::<ComposerShortcutProbe>(move || ComposerShortcutProbeProps {
                now_ms: Prop::new(now_ms),
            }),
            "initial ComposerShortcutProbe mount",
        )?
        .into_parts();
        let _clock_guard = clock.enter();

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
        let viewport_w = 1440.0_f32;
        let viewport_h = 900.0_f32;
        let (mut core, mut mounted, clock) = MountedProbeSession::mount_with_env_and_layout(
            viewport_w,
            viewport_h,
            (1_700_000_000) * 1_000,
            nsh_core::element::Environment {
                os: nsh_core::platform::Os::MacOs,
                idiom: nsh_core::platform::Idiom::Desktop,
                ..Default::default()
            },
            &Root::new::<NewTaskModalProbe>(move || NewTaskModalProbeProps {
                now_ms: Prop::new(now_ms),
            }),
            "initial NewTaskModalProbe mount",
        )?
        .into_parts();
        let _clock_guard = clock.enter();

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
        selected_worktree_path: None,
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
    let (_core, mounted, clock) = MountedProbeSession::mount_with_env_and_layout(
        800.,
        720.,
        1_700_000_000_000,
        nsh_core::element::Environment {
            os: nsh_core::platform::Os::MacOs,
            idiom: nsh_core::platform::Idiom::Desktop,
            ..Default::default()
        },
        &Root::new::<MergeBatch202Probe>(move || MergeBatch202ProbeProps {
            now_ms: Prop::new(now_ms),
        }),
        "initial MergeBatch202Probe mount",
    )?
    .into_parts();
    let _clock_guard = clock.enter();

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

    let probe_driver = driver.clone();
    let probe_server = server.clone();
    let (mut core, mut mounted, clock) = MountedProbeSession::mount(
        460.,
        900.,
        now_ms,
        &Root::new::<SwarmHoverProbe>(move || SwarmHoverProbeProps {
            now_ms: now_ms.into(),
            driver: probe_driver.clone().into(),
            server: probe_server.clone().into(),
        }),
        "initial mount of SwarmHoverProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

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

fn verify_autopilot_optimism_and_hover_stability(
    now_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    use canban_types::{
        AutopilotPauseReason, AutopilotStatus, ProjectAutopilot, RichEmbed, autopilot_thread_id,
    };
    use canban_ui::autopilot;
    use canban_ui::chats::parts::ChatDensity;
    use std::collections::VecDeque;

    const AP_ACT: &str = "Autopilot optimism probe driver";
    type ApAct = Box<dyn FnOnce(Ui) + Send>;

    struct PendingApRpc {
        method: &'static str,
        tx: tokio::sync::oneshot::Sender<anyhow::Result<Value>>,
    }

    #[derive(Default)]
    struct ApDriverState {
        next: Option<ApAct>,
        ui_obs: Option<ApObs>,
    }

    #[derive(Clone, Debug, Default)]
    struct ApObs {
        in_flight_count: usize,
        is_pending: bool,
        committed_autopilot_count: usize,
        status: Option<AutopilotStatus>,
        revision: Option<u64>,
        pause_acknowledged: Option<bool>,
        operation_error: String,
        toast: String,
    }

    type ApDriver = SimPropHandle<ApDriverState>;
    type PendingRpcQueue = SimPropHandle<VecDeque<PendingApRpc>>;

    let make_ap = |status: AutopilotStatus,
                   revision: u64,
                   pause_reason: Option<AutopilotPauseReason>,
                   pause_acknowledged: bool|
     -> ProjectAutopilot {
        ProjectAutopilot {
            project_id: PROJECT.into(),
            bot_id: MAIN_BOT_ID.into(),
            thread_id: autopilot_thread_id(PROJECT),
            status,
            goal: Some("Ship telemetry".into()),
            card_cap: Some(5),
            max_wakeups: 20,
            shipped_count: 2,
            wakeup_count: 3,
            consecutive_failures: 0,
            consecutive_idle_turns: 0,
            active_card_ids: vec![ACTIVE_CARD.into()],
            pause_reason,
            pause_summary: None,
            pause_acknowledged,
            event_cursor: 10,
            pending_wakeup_at: None,
            pending_first_event_at: None,
            pending_event_summary: Vec::new(),
            revision,
            started_at: Some(now_ms - 120_000),
            updated_at: now_ms - 5_000 + revision,
        }
    };

    #[derive(Clone, PartialEq, Props)]
    struct AutopilotProbeProps {
        #[prop(default)]
        now_ms: Prop<u64>,
        #[prop(default)]
        driver: Prop<ApDriver>,
        #[prop(default)]
        rpcs: Prop<PendingRpcQueue>,
    }

    #[component]
    fn AutopilotOptimismProbe(props: AutopilotProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let now_ms = props.now_ms.get_untracked();
        let driver = props.driver.get_untracked();
        let rpcs = props.rpcs.get_untracked();

        let ui = Ui::with_clock(move || now_ms);
        ui.page.set("board".into());
        ui.project.set(PROJECT.into());
        ui.onboarded.set(true);
        ui.snapshot_ready.set(true);
        ui.utility_clock.set(now_ms / 1_000 - 55);
        ui.hosts.set(vec![host("local", "Desktop", now_ms)]);

        let mut snap = snapshot(now_ms);
        snap.project_autopilots.push(ProjectAutopilot {
            project_id: PROJECT.into(),
            bot_id: MAIN_BOT_ID.into(),
            thread_id: autopilot_thread_id(PROJECT),
            status: AutopilotStatus::Running,
            goal: Some("Ship telemetry".into()),
            card_cap: Some(5),
            max_wakeups: 20,
            shipped_count: 2,
            wakeup_count: 3,
            consecutive_failures: 0,
            consecutive_idle_turns: 0,
            active_card_ids: vec![ACTIVE_CARD.into()],
            pause_reason: None,
            pause_summary: None,
            pause_acknowledged: false,
            event_cursor: 10,
            pending_wakeup_at: None,
            pending_first_event_at: None,
            pending_event_summary: Vec::new(),
            revision: 3,
            started_at: Some(now_ms - 120_000),
            updated_at: now_ms - 5_000,
        });
        ui.snapshot.set(snap);

        let rpc_queue = rpcs.clone();
        ui.set_rpc_dispatcher(
            Arc::new(canban_types::DeterministicIdGen::new(0xA901)),
            move |method, _params, _project| {
                let (tx, rx) = tokio::sync::oneshot::channel();
                rpc_queue.lock().push_back(PendingApRpc { method, tx });
                Box::pin(async move {
                    rx.await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("mock RPC channel dropped")))
                })
            },
        );

        let embed = RichEmbed {
            kind: "autopilot".into(),
            title: "Desktop Autopilot".into(),
            subtitle: Some("Ship telemetry".into()),
            status: Some("running".into()),
            resource_ref: Some(ResourceRef::new("autopilot", PROJECT, Some(PROJECT.into()))),
            fields: Vec::new(),
            payload: json!({
                "project_id": PROJECT,
                "thread_id": autopilot_thread_id(PROJECT),
            }),
        };

        let driver_press = driver.clone();
        view()
            .w(px(460.))
            .h(px(900.))
            .flex_col()
            .gap_3()
            .relative()
            .child(view().absolute().label(AP_ACT).on_press(move |_: &()| {
                let act = driver_press.lock().next.take();
                if let Some(f) = act {
                    f(ui);
                }
                let obs = ui.snapshot.with_untracked(|s| {
                    let ap = autopilot::autopilot_for_project(s, PROJECT);
                    ApObs {
                        in_flight_count: ui.in_flight_count.get_untracked(),
                        is_pending: autopilot::is_autopilot_pending_untracked(ui, PROJECT),
                        committed_autopilot_count: ui.pending_committed_autopilot_count(),
                        status: ap.map(|a| a.status),
                        revision: ap.map(|a| a.revision),
                        pause_acknowledged: ap.map(|a| a.pause_acknowledged),
                        operation_error: ui.operation_error.get_untracked(),
                        toast: ui.toast.get_untracked(),
                    }
                });
                driver_press.lock().ui_obs = Some(obs);
            }))
            .child(autopilot::autopilot_control_body(
                ui,
                PROJECT.into(),
                false,
                || {},
                |_| {},
            ))
            .child(autopilot::render_autopilot_embed(
                ui,
                &embed,
                ChatDensity::Desktop,
                |_| {},
                |_| {},
            ))
    }

    let driver = ApDriver::default();
    let rpcs = PendingRpcQueue::default();
    let probe_driver = driver.clone();
    let probe_rpcs = rpcs.clone();
    let (mut core, mut mounted, clock) = MountedProbeSession::mount(
        460.,
        900.,
        now_ms,
        &Root::new::<AutopilotOptimismProbe>(move || AutopilotProbeProps {
            now_ms: now_ms.into(),
            driver: probe_driver.clone().into(),
            rpcs: probe_rpcs.clone().into(),
        }),
        "initial mount of AutopilotOptimismProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

    let driver_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.label.as_deref() == Some(AP_ACT)).then_some(id))
        .context("missing AutopilotOptimismProbe driver")?;

    let run_act = |core: &mut Core<ApproxTextEngine>,
                   mounted: &mut Mounted,
                   clock: &Clock,
                   label: &str,
                   act: Option<ApAct>|
     -> Result<ApObs> {
        driver.lock().next = act;
        ensure!(
            core.component_event(driver_id, EventKind::Press, &EventPayload::None),
            "AutopilotOptimismProbe driver did not receive {label}"
        );
        mounted
            .pump_changes(core, clock)
            .with_context(|| format!("pumping {label}"))?;
        driver
            .lock()
            .ui_obs
            .clone()
            .with_context(|| format!("missing observation after {label}"))
    };

    let find_hover_target = |m: &Mounted, exact_text: &str| -> Result<NodeId> {
        let text_id = m
            .nodes
            .iter()
            .find_map(|(&id, n)| (n.text == exact_text).then_some(id))
            .with_context(|| format!("missing Autopilot text node {exact_text:?}"))?;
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
        anyhow::bail!("Autopilot text node {exact_text:?} has no hoverable ancestor");
    };

    // 1. Hover stability of Autopilot control body + RichEmbed controls during unrelated updates.
    ensure!(
        mounted.has_text("Running")
            && mounted.has_text("Pause")
            && mounted.has_text("Drain")
            && mounted.has_text("Open Thread ↗")
            && mounted.has_text("Autopilot ↗")
            && mounted.has_text("Board ↗"),
        "Autopilot probe fixture missing initial controls"
    );
    let hover_targets = vec![
        (
            "Autopilot Drain button",
            find_hover_target(&mounted, "Drain")?,
        ),
        (
            "Autopilot Pause button",
            find_hover_target(&mounted, "Pause")?,
        ),
        (
            "Autopilot Open Thread button",
            find_hover_target(&mounted, "Open Thread ↗")?,
        ),
        (
            "Autopilot Embed Board button",
            find_hover_target(&mounted, "Board ↗")?,
        ),
    ];
    for (act_name, pert) in [
        ("Autopilot runtime_clock", Perturbation::RuntimeClock),
        ("Autopilot utility_clock", Perturbation::UtilityClock),
        (
            "Autopilot SnapshotHeartbeat",
            Perturbation::SnapshotHeartbeat,
        ),
    ] {
        for &(_, id) in &hover_targets {
            core.set_states(id, state::HOVERED);
        }
        let arming = mounted
            .pump_changes(&mut core, &clock)
            .with_context(|| format!("arming hover before {act_name}"))?;
        for &(name, id) in &hover_targets {
            ensure!(
                !arming.deleted.contains(&id)
                    && !arming.detached.contains(&id)
                    && !arming.hover_tracking_lost.contains(&id),
                "arming hover invalidated {name} before {act_name}"
            );
        }
        driver.lock().next = Some(Box::new(move |ui| pert.apply(ui)));
        ensure!(
            core.component_event(driver_id, EventKind::Press, &EventPayload::None),
            "driver did not receive {act_name}"
        );
        let changes = mounted
            .pump_changes(&mut core, &clock)
            .with_context(|| format!("pumping {act_name}"))?;
        for &(name, id) in &hover_targets {
            ensure!(
                mounted.nodes.contains_key(&id)
                    && !changes.deleted.contains(&id)
                    && !changes.detached.contains(&id)
                    && !changes.created.contains(&id)
                    && !changes.hover_tracking_lost.contains(&id),
                "Autopilot hover stability violated on {name} (node {id:?}) during {act_name}"
            );
        }
    }

    // 2. t=0ms Optimistic Pause -> double-submit guard -> server convergence -> CommittedWrites drain.
    let obs_t0 = run_act(
        &mut core,
        &mut mounted,
        &clock,
        "t=0ms optimistic autopilot.pause",
        Some(Box::new(|ui| {
            autopilot::dispatch_autopilot_action(ui, "autopilot.pause", PROJECT.into(), Some(3));
            // Duplicate rapid tap while in flight must be ignored.
            autopilot::dispatch_autopilot_action(ui, "autopilot.pause", PROJECT.into(), Some(3));
        })),
    )?;
    ensure!(
        obs_t0.in_flight_count == 1
            && obs_t0.is_pending
            && obs_t0.status == Some(AutopilotStatus::Paused)
            && obs_t0.committed_autopilot_count == 0
            && mounted.has_text("Paused")
            && mounted.has_text("Resume")
            && rpcs.lock().len() == 1,
        "t=0ms optimistic autopilot.pause invariant failed: obs={obs_t0:?} queued_rpcs={}",
        rpcs.lock().len()
    );

    // Resolve RPC with server-confirmed revision 4.
    let pending_pause = rpcs
        .lock()
        .pop_front()
        .context("missing queued autopilot.pause RPC")?;
    ensure!(
        pending_pause.method == "autopilot.pause",
        "unexpected RPC method {}",
        pending_pause.method
    );
    let paused_rev4 = make_ap(
        AutopilotStatus::Paused,
        4,
        Some(AutopilotPauseReason::UserPaused),
        false,
    );
    let _ = pending_pause
        .tx
        .send(Ok(json!({ "autopilot": paused_rev4 })));
    mounted.pump_changes(&mut core, &clock)?;
    let obs_committed = run_act(
        &mut core,
        &mut mounted,
        &clock,
        "observe committed autopilot.pause",
        None,
    )?;
    ensure!(
        obs_committed.in_flight_count == 0
            && !obs_committed.is_pending
            && obs_committed.committed_autopilot_count == 1
            && obs_committed.status == Some(AutopilotStatus::Paused)
            && obs_committed.revision == Some(4),
        "committed autopilot.pause invariant failed: obs={obs_committed:?}"
    );

    // Monotonicity guard: recording a stale rev 3 receipt must NOT overwrite rev 4,
    // and applying a stale rev 3 snapshot must keep rev 4 via CommittedWrites overlay.
    let stale_rev3 = make_ap(AutopilotStatus::Running, 3, None, false);
    let mut stale_snap = snapshot(now_ms);
    stale_snap.project_autopilots.push(stale_rev3.clone());
    let obs_stale = run_act(
        &mut core,
        &mut mounted,
        &clock,
        "stale rev3 receipt and snapshot monotonicity",
        Some(Box::new(move |ui| {
            ui.record_committed_write(
                "autopilot.resume",
                &json!({ "autopilot": stale_rev3 }),
                "local",
            );
            ui.accept_snapshot(stale_snap);
        })),
    )?;
    ensure!(
        obs_stale.status == Some(AutopilotStatus::Paused)
            && obs_stale.revision == Some(4)
            && obs_stale.committed_autopilot_count == 1,
        "CommittedWrites monotonicity/stale-snapshot guard failed: obs={obs_stale:?}"
    );

    // Server convergence: authoritative rev 4 snapshot drains CommittedWrites to 0.
    let mut converged_snap = snapshot(now_ms);
    converged_snap.project_autopilots.push(paused_rev4);
    let obs_converged = run_act(
        &mut core,
        &mut mounted,
        &clock,
        "authoritative rev4 convergence",
        Some(Box::new(move |ui| {
            ui.accept_snapshot(converged_snap);
        })),
    )?;
    ensure!(
        obs_converged.committed_autopilot_count == 0
            && obs_converged.in_flight_count == 0
            && obs_converged.status == Some(AutopilotStatus::Paused)
            && obs_converged.revision == Some(4),
        "CommittedWrites quiescence drain to 0 failed: obs={obs_converged:?}"
    );

    // 3. t=0ms Optimistic pause_acknowledged dismissal -> RPC failure rollback + visible error.
    let obs_ack_t0 = run_act(
        &mut core,
        &mut mounted,
        &clock,
        "t=0ms optimistic pause_acknowledged",
        Some(Box::new(|ui| {
            autopilot::dispatch_autopilot_acknowledge_pause(ui, PROJECT.into(), 4);
        })),
    )?;
    ensure!(
        obs_ack_t0.in_flight_count == 1 && obs_ack_t0.pause_acknowledged == Some(true),
        "t=0ms optimistic pause_acknowledged failed: obs={obs_ack_t0:?}"
    );
    let pending_ack = rpcs
        .lock()
        .pop_front()
        .context("missing queued autopilot.update RPC")?;
    let _ = pending_ack
        .tx
        .send(Err(anyhow::anyhow!("revision conflict: expected 4, got 5")));
    mounted.pump_changes(&mut core, &clock)?;
    let obs_ack_rollback = run_act(
        &mut core,
        &mut mounted,
        &clock,
        "observe pause_acknowledged rollback",
        None,
    )?;
    ensure!(
        obs_ack_rollback.in_flight_count == 0
            && obs_ack_rollback.pause_acknowledged == Some(false)
            && obs_ack_rollback.committed_autopilot_count == 0
            && obs_ack_rollback.operation_error.contains("Dismiss failed")
            && obs_ack_rollback
                .operation_error
                .contains("revision conflict")
            && !obs_ack_rollback.toast.is_empty(),
        "pause_acknowledged failure rollback invariant failed: obs={obs_ack_rollback:?}"
    );

    // 4. t=0ms Optimistic Resume -> RPC failure rollback to Paused + visible error.
    let obs_resume_t0 = run_act(
        &mut core,
        &mut mounted,
        &clock,
        "t=0ms optimistic autopilot.resume",
        Some(Box::new(|ui| {
            autopilot::dispatch_autopilot_action(ui, "autopilot.resume", PROJECT.into(), Some(4));
        })),
    )?;
    ensure!(
        obs_resume_t0.in_flight_count == 1
            && obs_resume_t0.status == Some(AutopilotStatus::Running)
            && mounted.has_text("Running"),
        "t=0ms optimistic autopilot.resume failed: obs={obs_resume_t0:?}"
    );
    let pending_resume = rpcs
        .lock()
        .pop_front()
        .context("missing queued autopilot.resume RPC")?;
    let _ = pending_resume
        .tx
        .send(Err(anyhow::anyhow!("bot unavailable")));
    mounted.pump_changes(&mut core, &clock)?;
    let obs_resume_rollback = run_act(
        &mut core,
        &mut mounted,
        &clock,
        "observe autopilot.resume rollback",
        None,
    )?;
    ensure!(
        obs_resume_rollback.in_flight_count == 0
            && obs_resume_rollback.status == Some(AutopilotStatus::Paused)
            && obs_resume_rollback.committed_autopilot_count == 0
            && mounted.has_text("Paused")
            && obs_resume_rollback
                .operation_error
                .contains("Autopilot update failed")
            && obs_resume_rollback
                .operation_error
                .contains("bot unavailable"),
        "autopilot.resume failure rollback invariant failed: obs={obs_resume_rollback:?}"
    );

    trace.record_actor(
        110,
        now_ms,
        "DesktopUI",
        "autopilot_optimism_and_hover_stability_verified",
        json!({
            "hover_targets": hover_targets.len(),
            "converged_revision": 4,
            "committed_quiescent": obs_converged.committed_autopilot_count == 0,
        })
        .to_string(),
    );
    Ok(())
}
