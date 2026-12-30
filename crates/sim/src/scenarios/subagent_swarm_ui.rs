//! Deterministic Simulation Testing scenario for Desktop Native + Mobile Subagent & Swarm UI:
//! verifies all 5 runtime tiers (Full Swarm, Codex rich subagent + control, Claude nested +
//! inline approval, Coarse zero-empty-chrome, `pi` zero-chrome), 3-level progressive disclosure
//! Swarm UX on Desktop & Mobile (Level 0 abstract `SwarmAnchor` → Level 1 Overview with collapsed
//! Plan, pinned Approvals, Board Top Entry above 1-line Workers → Level 2A Worker Detail &
//! Level 2B Board Detail with stack back navigation, upward pagination, unread board counter,
//! seeded seq-ordered board preview parity, narrow `OrchestrationDelta` refresh without full
//! `app.state` reload or eager `swarm.board.list`, mutual exclusivity with Bot Drawer & Workbench),
//! Mobile pushed `MobileRoute::Swarm` + `MobileSheet::AgentRun` Large Sheet, auto-collapse/pin
//! semantics, and Desktop/Mobile sidebar `active_orchestration` badge parity.

use super::ui_harness::MountedProbeSession;
use crate::trace::{EventTrace, record_coverage_hit};
use crate::ui_probe::SimMountedTree;
use anyhow::{Context, Result, ensure};
use canban_runtimes::{InteractiveControlCaps, RuntimeOrchestrationCaps};
use canban_types::{
    AgentRunOrigin, AgentRunRecord, AgentRunStatus, Bot, Card, ChatContentPart, ChatMessage,
    ChatMessageStatus, ChatSenderKind, ChatThreadSummary, ChildTranscriptItem, DeterministicIdGen,
    GLOBAL_PROJECT_ID, HostSummary, MAIN_BOT_ID, MAIN_THREAD_ID, Project, Snapshot, SubagentStep,
    SubagentVisibilityTier, SwarmBoardMessageRecord, SwarmBoardPreview, SwarmGroupRecord,
    SwarmPlanProgress, SwarmPlanStep, SwarmStatus, SwarmWorkerSummary, ThreadOrchestrationBadge,
    ThreadOwner,
};
use canban_ui::{
    BackendRefreshAction,
    backend::BackendEvent,
    chats::{
        self,
        orchestration::{
            self, InspectorTab, InspectorTarget, SessionOrchestrationKind, SwarmListData,
            apply_orchestration_delta, board_unread_count, collect_session_orchestration_entries,
            compute_session_swarm_tab_badge, control_caps_for_run, format_subagent_group_header,
            format_subagent_steps_label, format_thread_orchestration_counter,
            is_subagent_group_expanded, is_subagent_row_expanded, is_swarm_anchor_expanded,
            open_subagent_inspector, open_swarm_inspector, pin_closed_key, pin_open_key,
            project_transcript_to_messages, resolve_active_session_thread_id, same_session_thread,
            seed_swarm_board_preview, select_default_session_target, select_transcript_worker,
            should_clear_target_for_session, should_render_orchestration_chrome,
            should_show_subagent_steps, should_show_transcript_action, toggle_pinned_expansion,
        },
        state::{AcpRuntimeEntry, AcpRuntimesState, ThreadMessagesState},
    },
    files::sidebar::{self as workbench_sidebar, WorkbenchTab},
    mobile::{self, MobileRoute, MobileState},
    plan_backend_events,
    presenter::Ui,
    rail::{self, ThreadIndicator, resolve_thread_indicator},
};
use nsh_core::{ApproxTextEngine, Core, element::Root, prelude::*, time::Clock};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

pub const COVERAGE_PROPERTIES: &[&str] = &[
    "subagent_swarm_ui.full_swarm_desktop_inspector",
    "subagent_swarm_ui.orchestration_delta_narrow_refresh",
    "subagent_swarm_ui.codex_rich_subagent_and_control",
    "subagent_swarm_ui.claude_nested_and_inline_approval",
    "subagent_swarm_ui.coarse_subagent_zero_empty_chrome",
    "subagent_swarm_ui.pi_zero_orchestration_chrome",
    "subagent_swarm_ui.auto_collapse_and_manual_pin_rules",
    "subagent_swarm_ui.sidebar_and_mobile_badge_parity",
    "subagent_swarm_ui.mobile_swarm_route_and_agent_sheet",
    "subagent_swarm_ui.hardening_races_lru_and_multihost",
    "subagent_swarm_ui.session_scoped_workbench_swarm_isolation",
    "subagent_swarm_ui.codex_multi_subagent_session_workbench",
    "subagent_swarm_ui.session_thread_resolution_and_canonical_aliases",
    "subagent_swarm_ui.ui_parity_and_approval_regressions",
];

const NOW_MS: u64 = 1_760_000_200_000;
const SWARM_THREAD_ID: &str = MAIN_THREAD_ID;
const CODEX_THREAD_ID: &str = "thread:bot:codex-bot";
const CLAUDE_THREAD_ID: &str = "thread:bot:claude-bot";
const GEMINI_THREAD_ID: &str = "thread:bot:gemini-bot";
const PI_THREAD_ID: &str = "thread:bot:pi-bot";

#[derive(Clone, Default)]
struct RecordedRpcLog {
    calls: Arc<Mutex<Vec<(String, Value)>>>,
}

impl RecordedRpcLog {
    fn record(&self, method: &str, params: Value) {
        self.calls.lock().unwrap().push((method.to_owned(), params));
    }

    fn count(&self, method: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == method)
            .count()
    }

    fn calls_for(&self, method: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, p)| p.clone())
            .collect()
    }
}

fn build_runtimes_state() -> AcpRuntimesState {
    let make = |id: &str, name: &str| AcpRuntimeEntry {
        id: id.to_owned(),
        name: name.to_owned(),
        binary: id.to_owned(),
        installed: true,
        path: Some(format!("/usr/local/bin/{id}")),
        is_default: id == "agy",
        supports_orchestrator: id == "agy",
        orchestration_caps: Some(RuntimeOrchestrationCaps::for_catalog_id(id)),
        capabilities: None,
        default_model: None,
        default_effort: None,
        default_orchestrator: None,
        probe_error: None,
    };
    AcpRuntimesState {
        default_acp_agent: "agy".to_owned(),
        runtimes: vec![
            make("agy", "Antigravity (agy)"),
            make("codex", "Codex (codex)"),
            make("claude", "Claude (claude)"),
            make("gemini", "Gemini (gemini)"),
            make("pi", "Pi (pi)"),
        ],
        loading: false,
        loaded: true,
        error: String::new(),
    }
}

fn build_bot(id: &str, name: &str, agent: &str, builtin: bool) -> Bot {
    serde_json::from_value(json!({
        "id": id,
        "slug": id,
        "name": name,
        "builtin": builtin,
        "enabled": true,
        "scope": "global",
        "acp_agent": agent,
        "created_at": NOW_MS - 60_000,
        "updated_at": NOW_MS - 1_000,
    }))
    .expect("bot fixture")
}

fn build_thread(
    id: &str,
    bot_id: &str,
    title: &str,
    badge: Option<ThreadOrchestrationBadge>,
) -> ChatThreadSummary {
    ChatThreadSummary {
        id: id.to_owned(),
        owner: ThreadOwner::Bot {
            bot_id: bot_id.to_owned(),
        },
        bot_id: Some(bot_id.to_owned()),
        scope_id: Some(GLOBAL_PROJECT_ID.to_owned()),
        title: title.to_owned(),
        archived: false,
        pinned: false,
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        external_channel: None,
        last_sequence: 1,
        last_read_sequence: 1,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        last_message_at: NOW_MS - 5_000,
        active_acp_state: None,
        active_orchestration: badge,
        selected_worktree_path: None,
        created_at: NOW_MS - 60_000,
    }
}

fn build_snapshot() -> Snapshot {
    let mut snap = Snapshot::default();
    let host_summary: HostSummary = serde_json::from_value(json!({
        "id": "local",
        "name": "SimHost",
        "is_local": true,
        "transport_label": "Local",
        "endpoint_label": "SimHost",
        "active_agents": 1,
        "max_agents": 4,
        "project_count": 1,
        "connection": { "state": "connected", "rtt_ms": 1 },
        "last_synced_at": NOW_MS - 1_000,
    }))
    .expect("host summary fixture");
    snap.client
        .host_summaries
        .insert("local".to_owned(), host_summary);
    snap.projects.push(Project {
        id: "proj-1".to_owned(),
        name: "Canban".to_owned(),
        directory: "/workspace/canban".to_owned(),
        target_branch: Some("main".to_owned()),
        workflow: Default::default(),
        autopilot_card_cap: None,
        created_at: NOW_MS - 60_000,
        github: None,
        detected_github: None,
        github_disconnected: false,
        delivery_mode: Default::default(),
        agent_overrides: std::collections::BTreeMap::new(),
        tags: Vec::new(),
    });
    snap.bots = vec![
        build_bot(MAIN_BOT_ID, "Bot", "agy", true),
        build_bot("codex-bot", "Codex Bot", "codex", false),
        build_bot("claude-bot", "Claude Bot", "claude", false),
        build_bot("gemini-bot", "Gemini Bot", "gemini", false),
        build_bot("pi-bot", "Pi Bot", "pi", false),
    ];
    snap.chat_threads = vec![
        build_thread(
            SWARM_THREAD_ID,
            MAIN_BOT_ID,
            "Bot",
            Some(ThreadOrchestrationBadge {
                active_subagents: 0,
                waiting_permission_count: 1,
                active_swarm_id: Some("swarm-1".to_owned()),
                swarm_working: 2,
                swarm_total: 4,
            }),
        ),
        build_thread(
            CODEX_THREAD_ID,
            "codex-bot",
            "Codex Bot",
            Some(ThreadOrchestrationBadge {
                active_subagents: 2,
                waiting_permission_count: 0,
                active_swarm_id: None,
                swarm_working: 0,
                swarm_total: 0,
            }),
        ),
        build_thread(
            CLAUDE_THREAD_ID,
            "claude-bot",
            "Claude Bot",
            Some(ThreadOrchestrationBadge {
                active_subagents: 1,
                waiting_permission_count: 1,
                active_swarm_id: None,
                swarm_working: 0,
                swarm_total: 0,
            }),
        ),
        build_thread(
            GEMINI_THREAD_ID,
            "gemini-bot",
            "Gemini Bot",
            Some(ThreadOrchestrationBadge {
                active_subagents: 0,
                waiting_permission_count: 0,
                active_swarm_id: Some("swarm-2".to_owned()),
                swarm_working: 2,
                swarm_total: 4,
            }),
        ),
        build_thread(PI_THREAD_ID, "pi-bot", "Pi Bot", None),
    ];
    snap.pending_actions = vec![
        serde_json::from_value(json!({
            "id": "act-swarm-1",
            "thread_id": SWARM_THREAD_ID,
            "bot_id": MAIN_BOT_ID,
            "kind": "acp_permission",
            "title": "Write sim fixture",
            "status": "open",
            "payload": {
                "roster_name": "dst-auditor",
                "body": "Write crates/sim/src/fixture.rs",
                "options": [
                    { "id": "allow_once", "label": "Approve", "style": "primary" },
                    { "id": "deny", "label": "Reject", "style": "quiet" }
                ]
            },
            "created_at": NOW_MS - 12_000,
        }))
        .expect("swarm pending action fixture"),
        serde_json::from_value(json!({
            "id": "act-child-1",
            "thread_id": CLAUDE_THREAD_ID,
            "bot_id": "claude-bot",
            "kind": "acp_permission",
            "title": "Run DST suite",
            "status": "open",
            "payload": {
                "roster_name": "shell-runner",
                "body": "cargo run -p canban-sim -- corpus",
                "options": [
                    { "id": "allow_once", "label": "Approve", "style": "primary" },
                    { "id": "deny", "label": "Reject", "style": "quiet" }
                ]
            },
            "created_at": NOW_MS - 22_000,
        }))
        .expect("claude pending action fixture"),
    ];
    snap
}

fn swarm_anchor_message(status: &str, attention_count: u16) -> ChatMessage {
    ChatMessage {
        id: "msg-swarm-1".to_owned(),
        thread_id: SWARM_THREAD_ID.to_owned(),
        sequence: 1,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.to_owned(),
        profile_id: None,
        external_sender: None,
        parts: vec![
            ChatContentPart::Text {
                text: "Starting a 4-agent swarm.".to_owned(),
            },
            ChatContentPart::SwarmAnchor {
                swarm_id: "swarm-1".to_owned(),
                title: "Subagent & Swarm Design".to_owned(),
                status: status.to_owned(),
                started_at: Some(NOW_MS - 134_000),
                finished_at: (status == "completed").then_some(NOW_MS - 1_000),
                roster: vec![
                    SwarmWorkerSummary {
                        run_id: "run-arch".to_owned(),
                        name: "arch-designer".to_owned(),
                        status: if status == "completed" {
                            "completed"
                        } else {
                            "running"
                        }
                        .to_owned(),
                        model: Some("claude-opus-4".to_owned()),
                        latest_activity: Some("Drafting RPC contract".to_owned()),
                        attention_count: 0,
                        has_transcript: true,
                    },
                    SwarmWorkerSummary {
                        run_id: "run-dst".to_owned(),
                        name: "dst-auditor".to_owned(),
                        status: if attention_count > 0 {
                            "waiting_permission"
                        } else if status == "failed" {
                            "failed"
                        } else {
                            "completed"
                        }
                        .to_owned(),
                        model: Some("gpt-5.4".to_owned()),
                        latest_activity: Some(
                            if status == "failed" && attention_count == 0 {
                                "Build error"
                            } else {
                                "Write sim fixture"
                            }
                            .to_owned(),
                        ),
                        attention_count,
                        has_transcript: true,
                    },
                    SwarmWorkerSummary {
                        run_id: "run-ui".to_owned(),
                        name: "ui-designer".to_owned(),
                        status: if status == "completed" {
                            "completed"
                        } else {
                            "waiting"
                        }
                        .to_owned(),
                        model: Some("gemini-2.5-pro".to_owned()),
                        latest_activity: Some("Parked on #6".to_owned()),
                        attention_count: 0,
                        has_transcript: true,
                    },
                    SwarmWorkerSummary {
                        run_id: "run-acp".to_owned(),
                        name: "acp-verifier".to_owned(),
                        status: "completed".to_owned(),
                        model: Some("gemini-2.5-pro".to_owned()),
                        latest_activity: Some("Matrix posted (#6)".to_owned()),
                        attention_count: 0,
                        has_transcript: true,
                    },
                ],
                board_message_count: 7,
                latest_board_preview: Some(SwarmBoardPreview {
                    seq: 7,
                    sender: "arch-designer".to_owned(),
                    text: "Posted unified AgentRun + Swarm DTOs".to_owned(),
                    at: NOW_MS - 10_000,
                }),
                attention_count,
                plan_progress: Some(SwarmPlanProgress { done: 4, total: 7 }),
            },
        ],
        status: ChatMessageStatus::Completed,
        created_at: NOW_MS - 134_000,
        updated_at: NOW_MS - 10_000,
    }
}

fn codex_subagent_message() -> ChatMessage {
    ChatMessage {
        id: "msg-codex-1".to_owned(),
        thread_id: CODEX_THREAD_ID.to_owned(),
        sequence: 1,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: "codex-bot".to_owned(),
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Subagent {
            id: "run-codex-1".to_owned(),
            role: "Codebase Explorer".to_owned(),
            model: Some("gpt-5.4".to_owned()),
            status: "running".to_owned(),
            task: "Audit ACP session/update normalization".to_owned(),
            latest_activity: Some("run_command codex generate-json-schema".to_owned()),
            steps: vec![
                SubagentStep {
                    id: "s1".to_owned(),
                    name: "read_file".to_owned(),
                    status: "completed".to_owned(),
                    detail: Some("crates/acp/src/stdio.rs".to_owned()),
                },
                SubagentStep {
                    id: "s2".to_owned(),
                    name: "grep".to_owned(),
                    status: "completed".to_owned(),
                    detail: Some("parentToolCallId".to_owned()),
                },
                SubagentStep {
                    id: "s3".to_owned(),
                    name: "read_file".to_owned(),
                    status: "completed".to_owned(),
                    detail: Some("crates/acp/src/codex_app_server.rs".to_owned()),
                },
                SubagentStep {
                    id: "s4".to_owned(),
                    name: "run_command".to_owned(),
                    status: "running".to_owned(),
                    detail: Some("codex app-server generate-json-schema".to_owned()),
                },
            ],
            summary: None,
            error: None,
            started_at: Some(NOW_MS - 24_000),
            finished_at: None,
            target_thread_id: None,
            run_id: Some("run-codex-1".to_owned()),
            parent_run_id: None,
            depth: 1,
            nested_run_count: 2,
            swarm_id: None,
            child_session_id: Some("codex-child-thread-1".to_owned()),
            step_count: 11,
            has_transcript: true,
            pending_action_id: None,
            visibility_tier: SubagentVisibilityTier::FullTranscript,
        }],
        status: ChatMessageStatus::Streaming,
        created_at: NOW_MS - 24_000,
        updated_at: NOW_MS - 1_000,
    }
}

fn claude_approval_message() -> ChatMessage {
    ChatMessage {
        id: "msg-claude-1".to_owned(),
        thread_id: CLAUDE_THREAD_ID.to_owned(),
        sequence: 1,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: "claude-bot".to_owned(),
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Subagent {
            id: "run-claude-1".to_owned(),
            role: "Shell Runner".to_owned(),
            model: Some("claude-sonnet-4".to_owned()),
            status: "waiting_permission".to_owned(),
            task: "Run isolated DST regression suite".to_owned(),
            latest_activity: Some("rm -rf target/".to_owned()),
            steps: vec![SubagentStep {
                id: "c1".to_owned(),
                name: "read_file".to_owned(),
                status: "completed".to_owned(),
                detail: Some("crates/sim/corpus/regressions.txt".to_owned()),
            }],
            summary: None,
            error: None,
            started_at: Some(NOW_MS - 22_000),
            finished_at: None,
            target_thread_id: None,
            run_id: Some("run-claude-1".to_owned()),
            parent_run_id: None,
            depth: 1,
            nested_run_count: 1,
            swarm_id: None,
            child_session_id: None,
            step_count: 1,
            has_transcript: true,
            pending_action_id: Some("act-child-1".to_owned()),
            visibility_tier: SubagentVisibilityTier::StreamingSteps,
        }],
        status: ChatMessageStatus::Streaming,
        created_at: NOW_MS - 22_000,
        updated_at: NOW_MS - 1_000,
    }
}

fn coarse_gemini_message() -> ChatMessage {
    ChatMessage {
        id: "msg-gemini-1".to_owned(),
        thread_id: GEMINI_THREAD_ID.to_owned(),
        sequence: 1,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: "gemini-bot".to_owned(),
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Subagent {
            id: "run-gemini-1".to_owned(),
            role: "Codebase Investigator".to_owned(),
            model: Some("gemini-2.5-pro".to_owned()),
            status: "failed".to_owned(),
            task: "Map all session/update handlers".to_owned(),
            latest_activity: None,
            steps: vec![],
            summary: None,
            error: Some("Timeout contacting provider".to_owned()),
            started_at: Some(NOW_MS - 27_000),
            finished_at: Some(NOW_MS - 1_000),
            target_thread_id: None,
            run_id: Some("run-gemini-1".to_owned()),
            parent_run_id: None,
            depth: 1,
            nested_run_count: 0,
            swarm_id: None,
            child_session_id: None,
            step_count: 0,
            has_transcript: false,
            pending_action_id: None,
            visibility_tier: SubagentVisibilityTier::Coarse,
        }],
        status: ChatMessageStatus::Completed,
        created_at: NOW_MS - 27_000,
        updated_at: NOW_MS - 1_000,
    }
}

fn pi_plain_tools_message() -> ChatMessage {
    ChatMessage {
        id: "msg-pi-1".to_owned(),
        thread_id: PI_THREAD_ID.to_owned(),
        sequence: 1,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: "pi-bot".to_owned(),
        profile_id: None,
        external_sender: None,
        parts: vec![
            ChatContentPart::ToolCall {
                id: "tc-1".to_owned(),
                name: "task".to_owned(),
                arguments: json!({ "name": "format" }),
                status: "completed".to_owned(),
                output: Some(json!("ok")),
                error: None,
            },
            ChatContentPart::Text {
                text: "Formatted files cleanly.".to_owned(),
            },
        ],
        status: ChatMessageStatus::Completed,
        created_at: NOW_MS - 5_000,
        updated_at: NOW_MS - 1_000,
    }
}

fn mock_swarm_roster(thread_id: &str, swarm_id: &str) -> Vec<AgentRunRecord> {
    vec![
        AgentRunRecord {
            id: "run-arch".to_owned(),
            thread_id: thread_id.to_owned(),
            message_id: "msg-swarm-1".to_owned(),
            swarm_id: Some(swarm_id.to_owned()),
            provider_run_key: "arch-designer".to_owned(),
            provider_session_id: Some("conv-arch".to_owned()),
            origin: AgentRunOrigin::SwarmWorker,
            role: "Architect".to_owned(),
            roster_name: Some("arch-designer".to_owned()),
            model: Some("claude-opus-4".to_owned()),
            status: AgentRunStatus::Running,
            task: "Draft RPC contract".to_owned(),
            latest_activity: Some("Writing SQLite schema".to_owned()),
            depth: 1,
            step_count: 6,
            has_transcript: true,
            workspace_mode: Some("share".to_owned()),
            workspace_path: Some("/workspace/canban/.worktrees/arch-designer".to_owned()),
            visibility_tier: SubagentVisibilityTier::FullTranscript,
            started_at: NOW_MS - 125_000,
            updated_at: NOW_MS - 1_000,
            ..Default::default()
        },
        AgentRunRecord {
            id: "run-dst".to_owned(),
            thread_id: thread_id.to_owned(),
            message_id: "msg-swarm-1".to_owned(),
            swarm_id: Some(swarm_id.to_owned()),
            provider_run_key: "dst-auditor".to_owned(),
            provider_session_id: Some("conv-dst".to_owned()),
            origin: AgentRunOrigin::SwarmWorker,
            role: "Auditor".to_owned(),
            roster_name: Some("dst-auditor".to_owned()),
            model: Some("gpt-5.4".to_owned()),
            status: AgentRunStatus::WaitingPermission,
            task: "Write sim fixture".to_owned(),
            latest_activity: Some("Write sim fixture".to_owned()),
            depth: 1,
            has_transcript: true,
            pending_action_id: Some("act-swarm-1".to_owned()),
            visibility_tier: SubagentVisibilityTier::FullTranscript,
            started_at: NOW_MS - 42_000,
            updated_at: NOW_MS - 1_000,
            ..Default::default()
        },
        AgentRunRecord {
            id: "run-nested-schema".to_owned(),
            thread_id: thread_id.to_owned(),
            message_id: "msg-swarm-1".to_owned(),
            parent_run_id: Some("run-arch".to_owned()),
            swarm_id: Some(swarm_id.to_owned()),
            provider_run_key: "schema-helper".to_owned(),
            provider_session_id: Some("conv-schema".to_owned()),
            origin: AgentRunOrigin::SubagentTool,
            role: "Schema Helper".to_owned(),
            model: Some("claude-sonnet-4".to_owned()),
            status: AgentRunStatus::Running,
            task: "Check migration 34 -> 35".to_owned(),
            depth: 2,
            has_transcript: true,
            visibility_tier: SubagentVisibilityTier::StreamingSteps,
            started_at: NOW_MS - 20_000,
            updated_at: NOW_MS - 1_000,
            ..Default::default()
        },
    ]
}

fn mock_orchestration_rpc(
    log: RecordedRpcLog,
    method: &'static str,
    params: Value,
) -> Result<Value> {
    log.record(method, params.clone());
    match method {
        "swarm.list" => Ok(json!({ "swarms": [] })),
        "swarm.get" => {
            let swarm_id = params["swarm_id"].as_str().unwrap_or("swarm-1");
            let thread_id = params["thread_id"].as_str().unwrap_or(SWARM_THREAD_ID);
            if swarm_id == "swarm-empty" {
                let swarm = SwarmGroupRecord {
                    id: swarm_id.to_owned(),
                    thread_id: thread_id.to_owned(),
                    message_id: "msg-swarm-empty".to_owned(),
                    provider_swarm_ref: "agy-swarm-empty".to_owned(),
                    title: "Empty Swarm".to_owned(),
                    status: SwarmStatus::Active,
                    plan_steps: vec![],
                    board_head_seq: 0,
                    started_at: NOW_MS - 5_000,
                    finished_at: None,
                    updated_at: NOW_MS - 1_000,
                };
                return Ok(json!({
                    "swarm": swarm,
                    "roster": [],
                    "plan_steps": [],
                    "board_head_seq": 0,
                }));
            }
            let plan_steps = vec![
                SwarmPlanStep {
                    id: Some("p1".to_owned()),
                    label: "Verify ACP & runtimes".to_owned(),
                    status: "completed".to_owned(),
                    owner: Some("acp-verifier".to_owned()),
                },
                SwarmPlanStep {
                    id: Some("p2".to_owned()),
                    label: "Design unified DTOs".to_owned(),
                    status: "running".to_owned(),
                    owner: Some("arch-designer".to_owned()),
                },
                SwarmPlanStep {
                    id: Some("p3".to_owned()),
                    label: "Build UI mockups".to_owned(),
                    status: "pending".to_owned(),
                    owner: Some("ui-designer".to_owned()),
                },
            ];
            let swarm = SwarmGroupRecord {
                id: swarm_id.to_owned(),
                thread_id: thread_id.to_owned(),
                message_id: "msg-swarm-1".to_owned(),
                provider_swarm_ref: "agy-swarm-1".to_owned(),
                title: "Subagent & Swarm Design".to_owned(),
                status: SwarmStatus::Active,
                plan_steps: plan_steps.clone(),
                board_head_seq: 7,
                started_at: NOW_MS - 134_000,
                finished_at: None,
                updated_at: NOW_MS - 1_000,
            };
            let roster = mock_swarm_roster(thread_id, swarm_id);
            Ok(json!({
                "swarm": swarm,
                "roster": roster,
                "plan_steps": plan_steps,
                "board_head_seq": 7,
            }))
        }
        "swarm.board.list" => {
            let swarm_id = params["swarm_id"].as_str().unwrap_or("swarm-1");
            let before_seq = params.get("before_seq").and_then(Value::as_u64);
            let after_seq = params.get("after_seq").and_then(Value::as_u64);
            let (messages, head_seq, has_more) = if before_seq == Some(4) {
                (
                    vec![
                        SwarmBoardMessageRecord {
                            swarm_id: swarm_id.to_owned(),
                            seq: 1,
                            sender: "coordinator".to_owned(),
                            kind: "post".to_owned(),
                            mentions: vec!["all".to_owned()],
                            text: "Swarm initialized".to_owned(),
                            created_at: NOW_MS - 130_000,
                        },
                        SwarmBoardMessageRecord {
                            swarm_id: swarm_id.to_owned(),
                            seq: 2,
                            sender: "acp-verifier".to_owned(),
                            kind: "post".to_owned(),
                            mentions: vec![],
                            text: "Probing Codex & agy wire frames".to_owned(),
                            created_at: NOW_MS - 120_000,
                        },
                        SwarmBoardMessageRecord {
                            swarm_id: swarm_id.to_owned(),
                            seq: 3,
                            sender: "ui-designer".to_owned(),
                            kind: "post".to_owned(),
                            mentions: vec![],
                            text: "Auditing Desktop & Mobile chat view".to_owned(),
                            created_at: NOW_MS - 110_000,
                        },
                    ],
                    7,
                    false,
                )
            } else if let Some(after) = after_seq {
                (
                    vec![
                        SwarmBoardMessageRecord {
                            swarm_id: swarm_id.to_owned(),
                            seq: after + 1,
                            sender: "dst-auditor".to_owned(),
                            kind: "post".to_owned(),
                            mentions: vec!["coordinator".to_owned()],
                            text: "DST fixtures verified".to_owned(),
                            created_at: NOW_MS - 2_000,
                        },
                        SwarmBoardMessageRecord {
                            swarm_id: swarm_id.to_owned(),
                            seq: after + 2,
                            sender: "arch-designer".to_owned(),
                            kind: "post".to_owned(),
                            mentions: vec!["ui-impl".to_owned()],
                            text: "Ready for Stage 3".to_owned(),
                            created_at: NOW_MS - 1_000,
                        },
                    ],
                    after + 2,
                    false,
                )
            } else {
                (
                    vec![
                        SwarmBoardMessageRecord {
                            swarm_id: swarm_id.to_owned(),
                            seq: 4,
                            sender: "ui-designer".to_owned(),
                            kind: "post".to_owned(),
                            mentions: vec![],
                            text: "UI inventory ready".to_owned(),
                            created_at: NOW_MS - 90_000,
                        },
                        SwarmBoardMessageRecord {
                            swarm_id: swarm_id.to_owned(),
                            seq: 6,
                            sender: "acp-verifier".to_owned(),
                            kind: "post".to_owned(),
                            mentions: vec!["arch-designer".to_owned()],
                            text: "Verified runtime matrix".to_owned(),
                            created_at: NOW_MS - 60_000,
                        },
                        SwarmBoardMessageRecord {
                            swarm_id: swarm_id.to_owned(),
                            seq: 7,
                            sender: "arch-designer".to_owned(),
                            kind: "post".to_owned(),
                            mentions: vec!["ui-designer".to_owned()],
                            text: "Posted unified AgentRun + Swarm DTOs".to_owned(),
                            created_at: NOW_MS - 10_000,
                        },
                    ],
                    7,
                    true,
                )
            };
            Ok(json!({
                "messages": messages,
                "head_seq": head_seq,
                "has_more": has_more,
            }))
        }
        "agent.runs.list" => {
            let thread_id = params["thread_id"].as_str().unwrap_or(CODEX_THREAD_ID);
            if let Some(swarm_id) = params.get("swarm_id").and_then(Value::as_str) {
                let runs = if swarm_id == "swarm-empty" {
                    vec![]
                } else {
                    mock_swarm_roster(thread_id, swarm_id)
                };
                return Ok(json!({ "runs": runs }));
            }
            let runs = vec![
                AgentRunRecord {
                    id: "run-codex-1".to_owned(),
                    thread_id: thread_id.to_owned(),
                    message_id: "msg-codex-1".to_owned(),
                    provider_run_key: "codex-child-thread-1".to_owned(),
                    provider_session_id: Some("codex-child-thread-1".to_owned()),
                    origin: AgentRunOrigin::ChildSession,
                    role: "Codebase Explorer".to_owned(),
                    model: Some("gpt-5.4".to_owned()),
                    status: AgentRunStatus::Running,
                    depth: 1,
                    has_transcript: true,
                    visibility_tier: SubagentVisibilityTier::FullTranscript,
                    started_at: NOW_MS - 24_000,
                    updated_at: NOW_MS - 1_000,
                    ..Default::default()
                },
                AgentRunRecord {
                    id: "run-codex-nested-1".to_owned(),
                    thread_id: thread_id.to_owned(),
                    message_id: "msg-codex-1".to_owned(),
                    parent_run_id: Some("run-codex-1".to_owned()),
                    provider_run_key: "codex-nested-1".to_owned(),
                    provider_session_id: Some("codex-nested-session-1".to_owned()),
                    origin: AgentRunOrigin::ChildSession,
                    role: "Schema Leaf".to_owned(),
                    model: Some("gpt-5.4".to_owned()),
                    status: AgentRunStatus::Completed,
                    depth: 2,
                    has_transcript: true,
                    visibility_tier: SubagentVisibilityTier::FullTranscript,
                    started_at: NOW_MS - 15_000,
                    finished_at: Some(NOW_MS - 5_000),
                    updated_at: NOW_MS - 5_000,
                    ..Default::default()
                },
            ];
            Ok(json!({ "runs": runs }))
        }
        "agent.run.transcript" => {
            let run_id = params["run_id"].as_str().unwrap_or("run-arch");
            let thread_id = params["thread_id"].as_str().unwrap_or(SWARM_THREAD_ID);
            let before_seq = params.get("before_sequence").and_then(Value::as_u64);
            let (items, has_more) = if before_seq == Some(10) {
                (
                    vec![ChildTranscriptItem {
                        sequence: 5,
                        kind: "tool_call".to_owned(),
                        name: Some("read_file".to_owned()),
                        status: Some("completed".to_owned()),
                        detail: Some("crates/chat/src/orchestration.rs".to_owned()),
                        created_at: NOW_MS - 40_000,
                        ..Default::default()
                    }],
                    false,
                )
            } else {
                (
                    vec![
                        ChildTranscriptItem {
                            sequence: 10,
                            kind: "tool_call".to_owned(),
                            name: Some("read_file".to_owned()),
                            status: Some("completed".to_owned()),
                            detail: Some("crates/acp/src/stdio.rs".to_owned()),
                            created_at: NOW_MS - 20_000,
                            ..Default::default()
                        },
                        ChildTranscriptItem {
                            sequence: 11,
                            kind: "text".to_owned(),
                            text: Some("Drafted AgentRun + Swarm tables.".to_owned()),
                            created_at: NOW_MS - 10_000,
                            ..Default::default()
                        },
                    ],
                    true,
                )
            };
            let run = AgentRunRecord {
                id: run_id.to_owned(),
                thread_id: thread_id.to_owned(),
                message_id: "msg-1".to_owned(),
                provider_run_key: run_id.to_owned(),
                provider_session_id: Some(format!("sess-{run_id}")),
                origin: AgentRunOrigin::ChildSession,
                role: if run_id == "run-codex-1" {
                    "Codebase Explorer".to_owned()
                } else {
                    "Architect".to_owned()
                },
                roster_name: (run_id == "run-arch").then(|| "arch-designer".to_owned()),
                model: Some(if run_id == "run-arch" {
                    "claude-opus-4".to_owned()
                } else {
                    "gpt-5.4".to_owned()
                }),
                status: AgentRunStatus::Running,
                depth: 1,
                step_count: if run_id == "run-arch" { 6 } else { 0 },
                has_transcript: true,
                workspace_mode: (run_id == "run-arch").then(|| "share".to_owned()),
                workspace_path: (run_id == "run-arch")
                    .then(|| "/workspace/canban/.worktrees/arch-designer".to_owned()),
                visibility_tier: SubagentVisibilityTier::FullTranscript,
                started_at: NOW_MS - 24_000,
                updated_at: NOW_MS - 1_000,
                ..Default::default()
            };
            Ok(json!({
                "run": run,
                "items": items,
                "has_more": has_more,
                "source": "local_db",
            }))
        }
        "agent.run.control" => {
            let run_id = params["run_id"].as_str().unwrap_or("run-codex-1");
            let thread_id = params["thread_id"].as_str().unwrap_or(CODEX_THREAD_ID);
            let action = params["action"].as_str().unwrap_or("steer");
            let next_status = match action {
                "cancel" | "interrupt" => AgentRunStatus::Cancelled,
                _ => AgentRunStatus::Running,
            };
            let run = AgentRunRecord {
                id: run_id.to_owned(),
                thread_id: thread_id.to_owned(),
                message_id: "msg-codex-1".to_owned(),
                provider_run_key: run_id.to_owned(),
                provider_session_id: Some("codex-child-thread-1".to_owned()),
                origin: AgentRunOrigin::ChildSession,
                role: "Codebase Explorer".to_owned(),
                model: Some("gpt-5.4".to_owned()),
                status: next_status,
                depth: 1,
                has_transcript: true,
                visibility_tier: SubagentVisibilityTier::FullTranscript,
                started_at: NOW_MS - 24_000,
                finished_at: (next_status == AgentRunStatus::Cancelled).then_some(NOW_MS),
                updated_at: NOW_MS,
                ..Default::default()
            };
            Ok(json!({
                "ok": true,
                "run": run,
                "action": action,
                "provider_result": { "accepted": true }
            }))
        }
        "action.resolve" => Ok(json!({ "ok": true })),
        _ => Ok(json!({ "ok": true })),
    }
}

fn verify_pure_rules(trace: &mut EventTrace) -> Result<()> {
    // 1. Auto-collapse & manual pin rules (#8 Section 3A)
    let empty_pins = BTreeSet::new();
    ensure!(
        !is_subagent_row_expanded("r1", "running", &empty_pins),
        "single running subagent should default collapsed"
    );
    ensure!(
        is_subagent_row_expanded("r1", "waiting_permission", &empty_pins),
        "single waiting_permission subagent must auto-expand"
    );
    ensure!(
        is_subagent_row_expanded("r1", "failed", &empty_pins),
        "single failed subagent must auto-expand"
    );
    ensure!(
        !is_subagent_row_expanded("r1", "completed", &empty_pins),
        "single completed subagent should stay collapsed"
    );
    let mut manual_pins = BTreeSet::new();
    manual_pins.insert(pin_open_key("r1"));
    ensure!(
        is_subagent_row_expanded("r1", "completed", &manual_pins),
        "manual pin-open must survive completion without auto-collapse override"
    );
    let mut closed_pins = BTreeSet::new();
    closed_pins.insert(pin_closed_key("r1"));
    ensure!(
        !is_subagent_row_expanded("r1", "failed", &closed_pins),
        "manual pin-closed must stay collapsed even on failed state"
    );

    let done_parts = vec![
        ChatContentPart::Subagent {
            id: "a".into(),
            role: "A".into(),
            model: None,
            status: "completed".into(),
            task: String::new(),
            latest_activity: None,
            steps: vec![],
            summary: None,
            error: None,
            started_at: None,
            finished_at: None,
            target_thread_id: None,
            run_id: None,
            parent_run_id: None,
            depth: 1,
            nested_run_count: 0,
            swarm_id: None,
            child_session_id: None,
            step_count: 0,
            has_transcript: false,
            pending_action_id: None,
            visibility_tier: SubagentVisibilityTier::Coarse,
        },
        ChatContentPart::Subagent {
            id: "b".into(),
            role: "B".into(),
            model: None,
            status: "completed".into(),
            task: String::new(),
            latest_activity: None,
            steps: vec![],
            summary: None,
            error: None,
            started_at: None,
            finished_at: None,
            target_thread_id: None,
            run_id: None,
            parent_run_id: None,
            depth: 1,
            nested_run_count: 0,
            swarm_id: None,
            child_session_id: None,
            step_count: 0,
            has_transcript: false,
            pending_action_id: None,
            visibility_tier: SubagentVisibilityTier::Coarse,
        },
    ];
    let (hdr, _) = format_subagent_group_header(&done_parts);
    ensure!(
        hdr == "Subagents · 2 done",
        "unexpected group header: {hdr}"
    );
    ensure!(
        is_subagent_group_expanded("g1", &done_parts, true, &empty_pins),
        "group stays expanded while parent message is still streaming"
    );
    ensure!(
        !is_subagent_group_expanded("g1", &done_parts, false, &empty_pins),
        "cleanly completed group must auto-collapse once parent finishes streaming"
    );
    let mut group_pinned = BTreeSet::new();
    group_pinned.insert(pin_open_key("g1"));
    ensure!(
        is_subagent_group_expanded("g1", &done_parts, false, &group_pinned),
        "manually pinned group must not auto-collapse"
    );
    let mut child_pinned = BTreeSet::new();
    child_pinned.insert(pin_open_key("m1:subagent:3:b"));
    ensure!(
        is_subagent_group_expanded("m1:subagent-group:2", &done_parts, false, &child_pinned),
        "group with an explicitly pinned-open child row must remain expanded"
    );
    child_pinned.insert(pin_closed_key("m1:subagent-group:2"));
    ensure!(
        !is_subagent_group_expanded("m1:subagent-group:2", &done_parts, false, &child_pinned),
        "explicit group pin-closed must still collapse even when a child is pinned open"
    );

    ensure!(
        is_swarm_anchor_expanded("sw1", "active", 0, &empty_pins),
        "active SwarmAnchor should default expanded"
    );
    ensure!(
        !is_swarm_anchor_expanded("sw1", "completed", 0, &empty_pins),
        "cleanly completed SwarmAnchor must auto-collapse"
    );
    ensure!(
        is_swarm_anchor_expanded("sw1", "completed", 1, &empty_pins),
        "SwarmAnchor with pending attention must remain expanded"
    );
    let mut sw_pin = BTreeSet::new();
    sw_pin.insert(pin_open_key("sw1"));
    ensure!(
        is_swarm_anchor_expanded("sw1", "completed", 0, &sw_pin),
        "manually pinned SwarmAnchor must not auto-collapse"
    );
    trace.mix_u64(0xA10C_0001);
    record_coverage_hit("subagent_swarm_ui.auto_collapse_and_manual_pin_rules");

    // 2. Visibility tier & capability gating
    ensure!(
        !should_show_subagent_steps(SubagentVisibilityTier::Coarse, 0, 0),
        "Coarse subagent must never show empty tools drawer"
    );
    ensure!(
        !should_show_subagent_steps(SubagentVisibilityTier::Opaque, 3, 0),
        "Opaque subagent must not show tools drawer"
    );
    ensure!(
        should_show_subagent_steps(SubagentVisibilityTier::FullTranscript, 11, 4),
        "FullTranscript subagent with steps must show tools drawer"
    );
    ensure!(
        format_subagent_steps_label(11, 4) == "11 tools (showing last 4)",
        "steps label mismatch"
    );
    ensure!(
        !should_show_transcript_action(SubagentVisibilityTier::Coarse, false),
        "Coarse subagent without transcript must omit Transcript button"
    );
    ensure!(
        should_show_transcript_action(SubagentVisibilityTier::FullTranscript, true),
        "FullTranscript subagent with transcript must expose Transcript button"
    );

    let codex_caps = RuntimeOrchestrationCaps::for_catalog_id("codex");
    let claude_caps = RuntimeOrchestrationCaps::for_catalog_id("claude");
    let pi_caps = RuntimeOrchestrationCaps::for_catalog_id("pi");
    ensure!(
        control_caps_for_run(codex_caps, AgentRunStatus::Running, true)
            == InteractiveControlCaps {
                steer: true,
                interrupt: true,
                kill: true,
                resume: false,
            },
        "Codex running child with session must enable steer/interrupt/kill"
    );
    ensure!(
        !control_caps_for_run(claude_caps, AgentRunStatus::Running, true).any(),
        "Claude must omit interactive control footer"
    );
    ensure!(
        !should_render_orchestration_chrome(pi_caps, false),
        "pi with zero orchestration parts must render zero orchestration chrome"
    );

    // 3. Narrow OrchestrationDelta event planning (never triggers app.state reload or chat epoch bump)
    let plan = plan_backend_events(
        vec![BackendEvent::OrchestrationDelta {
            host_id: "local".into(),
            seq: 42,
            thread_id: SWARM_THREAD_ID.into(),
            swarm_id: Some("swarm-1".into()),
            run_id: Some("run-arch".into()),
            board_head_seq: Some(9),
        }],
        true,
    );
    ensure!(
        plan.orchestration_deltas.len() == 1
            && plan.host_events.is_empty()
            && !plan.bump_chat_epoch
            && plan.refresh_action == BackendRefreshAction::None,
        "OrchestrationDelta must route narrowly without full snapshot or chat epoch reload"
    );
    ensure!(
        board_unread_count(InspectorTab::Roster, 9, 7) == 2
            && board_unread_count(InspectorTab::Board, 9, 7) == 0,
        "Board unread counter semantics mismatch"
    );

    // 4. Sidebar & Mobile active_orchestration badge priority
    let snap = build_snapshot();
    let swarm_thread = snap
        .chat_threads
        .iter()
        .find(|t| t.id == SWARM_THREAD_ID)
        .context("swarm thread missing")?;
    let codex_thread = snap
        .chat_threads
        .iter()
        .find(|t| t.id == CODEX_THREAD_ID)
        .context("codex thread missing")?;
    let gemini_thread = snap
        .chat_threads
        .iter()
        .find(|t| t.id == GEMINI_THREAD_ID)
        .context("gemini thread missing")?;
    let pi_thread = snap
        .chat_threads
        .iter()
        .find(|t| t.id == PI_THREAD_ID)
        .context("pi thread missing")?;

    ensure!(
        matches!(
            resolve_thread_indicator(
                &snap,
                Some(swarm_thread),
                SWARM_THREAD_ID,
                true,
                false,
                None
            ),
            ThreadIndicator::Permission { .. }
        ),
        "waiting_permission_count > 0 must take priority as Permission indicator"
    );
    ensure!(
        format_thread_orchestration_counter(swarm_thread.active_orchestration.as_ref()).is_none(),
        "waiting_permission thread should suppress running counter in favor of Permission badge"
    );
    ensure!(
        resolve_thread_indicator(
            &snap,
            Some(codex_thread),
            CODEX_THREAD_ID,
            false,
            false,
            None
        ) == ThreadIndicator::Idle
            && format_thread_orchestration_counter(codex_thread.active_orchestration.as_ref())
                .as_deref()
                == Some("2"),
        "idle primary thread with active subagents must stay Idle while exposing independent '2' counter"
    );
    ensure!(
        resolve_thread_indicator(
            &snap,
            Some(gemini_thread),
            GEMINI_THREAD_ID,
            false,
            false,
            None
        ) == ThreadIndicator::Idle
            && format_thread_orchestration_counter(gemini_thread.active_orchestration.as_ref())
                .as_deref()
                == Some("2/4"),
        "idle primary thread with active swarm must stay Idle while exposing independent '2/4' counter"
    );
    // Regression: primary agent replied (unread_count > 0) while swarm is still working (2/4).
    // The primary indicator MUST stay Replied (never masked into Thinking by the swarm).
    let mut replied_with_swarm = gemini_thread.clone();
    replied_with_swarm.unread_count = 1;
    replied_with_swarm.active_acp_state = Some(canban_types::AcpSessionState::Idle);
    ensure!(
        resolve_thread_indicator(
            &snap,
            Some(&replied_with_swarm),
            GEMINI_THREAD_ID,
            false,
            false,
            None
        ) == ThreadIndicator::Replied
            && format_thread_orchestration_counter(
                replied_with_swarm.active_orchestration.as_ref()
            )
            .as_deref()
                == Some("2/4"),
        "replied primary thread with active swarm must preserve Replied indicator alongside '2/4' counter"
    );
    // Primary agent actively running alongside swarm shows both Thinking and '2/4' counter.
    let mut running_with_swarm = gemini_thread.clone();
    running_with_swarm.active_acp_state = Some(canban_types::AcpSessionState::Running);
    ensure!(
        resolve_thread_indicator(
            &snap,
            Some(&running_with_swarm),
            GEMINI_THREAD_ID,
            false,
            false,
            None
        ) == ThreadIndicator::Thinking
            && format_thread_orchestration_counter(
                running_with_swarm.active_orchestration.as_ref()
            )
            .as_deref()
                == Some("2/4"),
        "running primary thread with active swarm must show Thinking alongside '2/4' counter"
    );
    // Bot thread indicator parity: Replied + active swarm must stay Replied (never Thinking).
    ensure!(
        canban_ui::rail::resolve_bot_thread_indicator(
            &snap,
            Some(&replied_with_swarm),
            "local",
            "gemini-bot",
            GEMINI_THREAD_ID,
            false,
        ) == ThreadIndicator::Replied,
        "bot thread indicator must preserve Replied alongside active swarm"
    );
    // Idle swarm (swarm_working == 0, swarm_total > 0) must suppress list counter.
    let mut idle_swarm_thread = gemini_thread.clone();
    if let Some(ref mut badge) = idle_swarm_thread.active_orchestration {
        badge.swarm_working = 0;
    }
    ensure!(
        format_thread_orchestration_counter(idle_swarm_thread.active_orchestration.as_ref())
            .is_none(),
        "idle swarm (0/4 working) must suppress sidebar/mobile counter"
    );
    ensure!(
        resolve_thread_indicator(&snap, Some(pi_thread), PI_THREAD_ID, false, false, None)
            == ThreadIndicator::Idle,
        "idle pi thread must remain Idle"
    );

    Ok(())
}

#[derive(Clone, PartialEq, Props)]
struct DesktopOrchProbeProps {
    #[prop(default)]
    thread_id: Prop<String>,
    #[prop(default)]
    mode: Prop<String>,
}

thread_local! {
    static PROBE_LOG: std::cell::RefCell<Option<RecordedRpcLog>> = const { std::cell::RefCell::new(None) };
}

fn current_probe_log() -> RecordedRpcLog {
    PROBE_LOG.with(|cell| cell.borrow().clone().unwrap_or_default())
}

#[component]
fn DesktopOrchProbe(props: DesktopOrchProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let ui = Ui::with_clock(|| NOW_MS);
    let log = current_probe_log();
    let ids = DeterministicIdGen::arc(100);
    ui.set_rpc_dispatcher(ids, move |method, params, _project| {
        let log = log.clone();
        async move { mock_orchestration_rpc(log, method, params) }
    });

    let mut snap = build_snapshot();
    let tid = props.thread_id.get_untracked();
    let mode = props.mode.get_untracked();
    if mode == "swarm_clean" || mode == "swarm_failed" {
        snap.pending_actions
            .retain(|a| a.thread_id != SWARM_THREAD_ID);
    } else if mode == "swarm_controllable"
        && let Some(bot) = snap.bots.iter_mut().find(|b| b.id == MAIN_BOT_ID)
    {
        bot.acp_agent = "codex".to_owned();
    }
    let hosts = snap.client.host_summaries.values().cloned().collect();

    batch(move || {
        ui.runtime_clock.set(NOW_MS);
        ui.window_size.set((1360.0, 900.0));
        ui.apply_hosts(hosts);
        ui.snapshot.set(snap);
        ui.chats.acp_runtimes.set(build_runtimes_state());
        ui.chats.selected_thread.set(tid.clone());
        ui.page.set("chats".to_owned());

        let msgs = match tid.as_str() {
            SWARM_THREAD_ID if mode == "swarm_clean" => vec![swarm_anchor_message("active", 0)],
            SWARM_THREAD_ID if mode == "swarm_failed" => vec![swarm_anchor_message("failed", 0)],
            SWARM_THREAD_ID => vec![swarm_anchor_message("active", 1)],
            CODEX_THREAD_ID => vec![codex_subagent_message()],
            CLAUDE_THREAD_ID => vec![claude_approval_message()],
            GEMINI_THREAD_ID => vec![coarse_gemini_message()],
            PI_THREAD_ID => vec![pi_plain_tools_message()],
            _ => vec![],
        };
        ui.chats.threads.update(|map| {
            map.insert(
                tid.clone(),
                ThreadMessagesState {
                    messages: msgs,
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
        if mode == "expand_codex" {
            ui.chats.expanded_tools.update(|set| {
                set.insert(pin_open_key("msg-codex-1:subagent:0:run-codex-1"));
            });
        } else if mode == "narrow_swarm" {
            ui.narrow.set(true);
        }
    });

    let ui_delta = ui;
    let ui_open_drawer = ui;
    let ui_switch_thread = ui;
    let ui_resolve_snap = ui;
    let ui_steer_codex = ui;

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .label("probe:emit-delta")
                .on_press(move || {
                    apply_orchestration_delta(
                        ui_delta,
                        "local",
                        99,
                        SWARM_THREAD_ID,
                        Some("swarm-1"),
                        Some("run-arch"),
                        Some(9),
                    );
                }),
        )
        .child(
            view()
                .absolute()
                .label("probe:open-drawer")
                .on_press(move || {
                    chats::state::open_drawer(ui_open_drawer, chats::state::DrawerTab::General);
                }),
        )
        .child(
            view()
                .absolute()
                .label("probe:switch-thread")
                .on_press(move || {
                    chats::state::open_thread(ui_switch_thread, CODEX_THREAD_ID.to_owned());
                }),
        )
        .child(
            view()
                .absolute()
                .label("probe:resolve-claude-action")
                .on_press(move || {
                    ui_resolve_snap.snapshot.update(|s| {
                        if let Some(a) =
                            s.pending_actions.iter_mut().find(|a| a.id == "act-child-1")
                        {
                            a.status = canban_types::PendingActionStatus::Resolved;
                        }
                    });
                }),
        )
        .child(
            view()
                .absolute()
                .label("probe:steer-codex")
                .on_press(move || {
                    orchestration::send_run_control(
                        ui_steer_codex,
                        CODEX_THREAD_ID.to_owned(),
                        "run-codex-1".to_owned(),
                        canban_types::AgentRunControlAction::Steer {
                            text: "Focus on normalize.rs".to_owned(),
                        },
                    );
                }),
        )
        .child(canban_ui::files::sidebar::workspace(
            ui,
            view()
                .size_full()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .flex_row()
                .child(rail::sidebar(ui))
                .child(chats::screen(ui)),
        ))
}

#[derive(Clone, PartialEq, Props)]
struct MobileOrchProbeProps {
    #[prop(default)]
    push_chat_thread: Prop<String>,
    #[prop(default)]
    swarm_clean: Prop<bool>,
}

#[component]
fn MobileOrchProbe(props: MobileOrchProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let ui = Ui::with_clock(|| NOW_MS);
    let state = MobileState::new();
    let log = current_probe_log();
    let ids = DeterministicIdGen::arc(500);
    ui.set_rpc_dispatcher(ids, move |method, params, _project| {
        let log = log.clone();
        async move { mock_orchestration_rpc(log, method, params) }
    });

    let mut snap = build_snapshot();
    let swarm_clean = props.swarm_clean.get_untracked();
    if swarm_clean {
        snap.pending_actions
            .retain(|a| a.thread_id != SWARM_THREAD_ID);
    }
    let hosts = snap.client.host_summaries.values().cloned().collect();
    let push_tid = props.push_chat_thread.get_untracked();
    batch(move || {
        ui.runtime_clock.set(NOW_MS);
        ui.window_size.set((1360.0, 900.0));
        ui.apply_hosts(hosts);
        ui.snapshot.set(snap);
        ui.chats.acp_runtimes.set(build_runtimes_state());
        ui.chats.threads.update(|map| {
            map.insert(
                SWARM_THREAD_ID.to_owned(),
                ThreadMessagesState {
                    messages: vec![swarm_anchor_message(
                        "active",
                        if swarm_clean { 0 } else { 1 },
                    )],
                    loading: false,
                    initialized: true,
                    highwater_sequence: 1,
                    has_more_before: false,
                    loading_older: false,
                    history_expanded: false,
                    error: String::new(),
                },
            );
            map.insert(
                CODEX_THREAD_ID.to_owned(),
                ThreadMessagesState {
                    messages: vec![codex_subagent_message()],
                    loading: false,
                    initialized: true,
                    highwater_sequence: 1,
                    has_more_before: false,
                    loading_older: false,
                    history_expanded: false,
                    error: String::new(),
                },
            );
            map.insert(
                CLAUDE_THREAD_ID.to_owned(),
                ThreadMessagesState {
                    messages: vec![claude_approval_message()],
                    loading: false,
                    initialized: true,
                    highwater_sequence: 1,
                    has_more_before: false,
                    loading_older: false,
                    history_expanded: false,
                    error: String::new(),
                },
            );
            map.insert(
                PI_THREAD_ID.to_owned(),
                ThreadMessagesState {
                    messages: vec![pi_plain_tools_message()],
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
    });

    if !push_tid.is_empty() {
        state.push_chat(push_tid);
    }

    let state_close_sheet = state;
    let ui_codex_delta = ui;
    let ui_swarm_delta = ui;
    let ui_seed_older = ui;
    let ui_seed_newer = ui;

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .label("mprobe:close-sheet")
                .on_press(move || {
                    state_close_sheet.close_sheet();
                }),
        )
        .child(
            view()
                .absolute()
                .label("mprobe:emit-codex-delta")
                .on_press(move || {
                    apply_orchestration_delta(
                        ui_codex_delta,
                        "local",
                        101,
                        CODEX_THREAD_ID,
                        None,
                        Some("run-codex-1"),
                        None,
                    );
                }),
        )
        .child(
            view()
                .absolute()
                .label("mprobe:emit-swarm-delta")
                .on_press(move || {
                    apply_orchestration_delta(
                        ui_swarm_delta,
                        "local",
                        102,
                        SWARM_THREAD_ID,
                        Some("swarm-1"),
                        Some("run-arch"),
                        Some(9),
                    );
                }),
        )
        .child(
            view()
                .absolute()
                .label("mprobe:seed-older-preview")
                .on_press(move || {
                    seed_swarm_board_preview(
                        ui_seed_older,
                        "swarm-1",
                        Some(SwarmBoardPreview {
                            seq: 5,
                            sender: "stale-bot".to_owned(),
                            text: "Stale old preview".to_owned(),
                            at: NOW_MS - 50_000,
                        }),
                        5,
                    );
                }),
        )
        .child(
            view()
                .absolute()
                .label("mprobe:seed-newer-preview")
                .on_press(move || {
                    seed_swarm_board_preview(
                        ui_seed_newer,
                        "swarm-1",
                        Some(SwarmBoardPreview {
                            seq: 11,
                            sender: "dst-auditor".to_owned(),
                            text: "Holdout chaos sweep green".to_owned(),
                            at: NOW_MS - 500,
                        }),
                        11,
                    );
                }),
        )
        .child(mobile::screen(ui, state))
}

fn visible_texts_after(mounted: &SimMountedTree, marker: &str) -> Result<Vec<String>> {
    let texts = mounted.all_visible_texts();
    let idx = texts
        .iter()
        .position(|t| t == marker)
        .with_context(|| format!("missing marker '{marker}' in visible texts: {texts:?}"))?;
    Ok(texts[idx + 1..].to_vec())
}

fn assert_above(
    mounted: &SimMountedTree,
    upper_needle: &str,
    lower_needle: &str,
    context: &str,
) -> Result<()> {
    let upper_id = mounted
        .visible_text_node(upper_needle)
        .with_context(|| format!("{context}: missing visible text '{upper_needle}'"))?;
    let lower_id = mounted
        .visible_text_node(lower_needle)
        .with_context(|| format!("{context}: missing visible text '{lower_needle}'"))?;
    let upper_pos = mounted
        .order
        .iter()
        .position(|&id| id == upper_id)
        .context("upper node missing from tree order")?;
    let lower_pos = mounted
        .order
        .iter()
        .position(|&id| id == lower_id)
        .context("lower node missing from tree order")?;
    ensure!(
        upper_pos < lower_pos,
        "{context}: expected '{upper_needle}' (tree pos {upper_pos}) before '{lower_needle}' (tree pos {lower_pos})"
    );
    let (_, upper_y, _, upper_h) = mounted
        .abs_rect(upper_id)
        .with_context(|| format!("{context}: missing layout frame for '{upper_needle}'"))?;
    let (_, lower_y, _, _) = mounted
        .abs_rect(lower_id)
        .with_context(|| format!("{context}: missing layout frame for '{lower_needle}'"))?;
    ensure!(
        upper_y < lower_y && upper_y + upper_h <= lower_y + 1.0,
        "{context}: expected '{upper_needle}' (y={upper_y}, h={upper_h}) strictly above '{lower_needle}' (y={lower_y})"
    );
    Ok(())
}

fn mount_desktop_probe(
    thread_id: &str,
    mode: &str,
    log: RecordedRpcLog,
) -> (Core<ApproxTextEngine>, Clock, SimMountedTree) {
    PROBE_LOG.with(|cell| *cell.borrow_mut() = Some(log));
    let tid = thread_id.to_owned();
    let mode_owned = mode.to_owned();
    let (core, mounted, clock) = MountedProbeSession::mount_standard(
        1360.0,
        900.0,
        NOW_MS,
        &Root::new::<DesktopOrchProbe>(move || DesktopOrchProbeProps {
            thread_id: tid.clone().into(),
            mode: mode_owned.clone().into(),
        }),
    )
    .into_parts();
    (core, clock, mounted)
}

fn mount_mobile_probe(
    push_chat_thread: &str,
    log: RecordedRpcLog,
) -> (Core<ApproxTextEngine>, Clock, SimMountedTree) {
    mount_mobile_probe_with(push_chat_thread, false, log)
}

fn mount_mobile_probe_with(
    push_chat_thread: &str,
    swarm_clean: bool,
    log: RecordedRpcLog,
) -> (Core<ApproxTextEngine>, Clock, SimMountedTree) {
    PROBE_LOG.with(|cell| *cell.borrow_mut() = Some(log));
    let tid = push_chat_thread.to_owned();
    let (core, mounted, clock) = MountedProbeSession::mount_standard(
        390.0,
        844.0,
        NOW_MS,
        &Root::new::<MobileOrchProbe>(move || MobileOrchProbeProps {
            push_chat_thread: tid.clone().into(),
            swarm_clean: swarm_clean.into(),
        }),
    )
    .into_parts();
    (core, clock, mounted)
}

fn verify_desktop_full_swarm_and_inspector(trace: &mut EventTrace) -> Result<()> {
    // 0a. Level 0 clean active SwarmAnchor (attention_count == 0): 1 compact line, NO sub-row, NO inline workers.
    {
        let clean_log = RecordedRpcLog::default();
        let (_core, _clock, clean_mounted) =
            mount_desktop_probe(SWARM_THREAD_ID, "swarm_clean", clean_log);
        let clean_texts = clean_mounted.all_visible_texts();
        ensure!(
            clean_texts.iter().any(|t| t == "Subagent & Swarm Design")
                && clean_texts.iter().any(|t| t == "4/7 steps · 1 active"),
            "Level 0 clean active SwarmAnchor must render 1-line title + summary: {clean_texts:?}"
        );
        for forbidden in [
            "Inspect ↗",
            "@arch-designer",
            "Drafting RPC contract",
            "Board (7)",
            "approval needed",
            "Review ›",
            "Failed ·",
            "Swarm failed",
        ] {
            ensure!(
                !clean_texts.iter().any(|t| t.contains(forbidden)),
                "Level 0 clean active SwarmAnchor must NOT render '{forbidden}': {clean_texts:?}"
            );
        }
    }

    // 0b. Level 0 failed SwarmAnchor (attention_count == 0, status == "failed"): shows Failed sub-row, NO inline workers.
    {
        let fail_log = RecordedRpcLog::default();
        let (_core, _clock, fail_mounted) =
            mount_desktop_probe(SWARM_THREAD_ID, "swarm_failed", fail_log);
        let fail_texts = fail_mounted.all_visible_texts();
        ensure!(
            fail_texts.iter().any(|t| t == "Subagent & Swarm Design")
                && fail_texts
                    .iter()
                    .any(|t| t.contains("Failed · @dst-auditor · Build error"))
                && fail_texts.iter().any(|t| t == "Review ›"),
            "Level 0 failed SwarmAnchor must render failure sub-row + Review ›: {fail_texts:?}"
        );
        for forbidden in ["Inspect ↗", "@arch-designer", "Drafting RPC contract"] {
            ensure!(
                !fail_texts.iter().any(|t| t.contains(forbidden)),
                "Level 0 failed SwarmAnchor must NOT inline-expand workers ('{forbidden}'): {fail_texts:?}"
            );
        }
    }

    // 1. Level 0 active SwarmAnchor with attention_count == 1 + sidebar badge parity.
    let log = RecordedRpcLog::default();
    let (mut core, clock, mut mounted) = mount_desktop_probe(SWARM_THREAD_ID, "", log.clone());
    let _clock = clock.enter();

    let texts = mounted.all_visible_texts();
    ensure!(
        texts.iter().any(|t| t == "Subagent & Swarm Design"),
        "Desktop Level 0 SwarmAnchor title missing: {texts:?}"
    );
    ensure!(
        texts.iter().any(|t| t == "4/7 steps · 2 active"),
        "Desktop Level 0 SwarmAnchor compact summary missing: {texts:?}"
    );
    ensure!(
        texts
            .iter()
            .any(|t| t == "1 approval needed · @dst-auditor")
            && texts.iter().any(|t| t == "Review ›"),
        "Desktop Level 0 SwarmAnchor attention sub-row missing: {texts:?}"
    );
    for forbidden in [
        "Inspect ↗",
        "@arch-designer",
        "Drafting RPC contract",
        "Board (7)",
    ] {
        ensure!(
            !texts.iter().any(|t| t.contains(forbidden)),
            "Desktop Level 0 SwarmAnchor must NOT inline-expand workers or legacy chrome ('{forbidden}'): {texts:?}"
        );
    }
    // Sidebar badge parity on Desktop: Codex Bot ("2") & Gemini Bot ("2/4")
    ensure!(
        texts.iter().any(|t| t == "2") && texts.iter().any(|t| t == "2/4"),
        "Desktop sidebar active_orchestration mono counters missing: {texts:?}"
    );

    // 2. Click Level 0 SwarmAnchor -> opens Right Workbench directly to Level 1 Overview (InspectorTab::Roster)
    //    and seeds latest_board_preview WITHOUT eagerly fetching swarm.board.list!
    mounted.press_text_exact(&mut core, &clock, "Subagent & Swarm Design")?;
    ensure!(
        log.count("swarm.get") >= 1 && log.count("swarm.board.list") == 0,
        "opening Level 1 Overview must fetch swarm.get and MUST NOT eagerly call swarm.board.list (board calls={})",
        log.count("swarm.board.list")
    );
    let overview_texts = mounted.all_visible_texts();
    for forbidden_tab in ["Feed", "Roster", "Trace", "Pin", "Pinned"] {
        ensure!(
            !overview_texts.iter().any(|t| t == forbidden_tab),
            "Desktop Level 1 Overview must omit legacy segmented tab / standalone pin '{forbidden_tab}': {overview_texts:?}"
        );
    }
    // Seeded latest_board_preview renders immediately on Overview without swarm.board.list!
    ensure!(
        overview_texts.iter().any(|t| t == "BOARD · 7")
            && overview_texts
                .iter()
                .any(|t| t.contains("@arch-designer: Posted unified AgentRun + Swarm DTOs")),
        "Desktop Level 1 Overview must render BOARD · 7 + seeded latest_board_preview: {overview_texts:?}"
    );
    // Approvals pinned when >0, above Board; Board strictly above Workers (tree order + layout Y)!
    ensure!(
        overview_texts.iter().any(|t| t == "APPROVALS · 1")
            && overview_texts.iter().any(|t| t == "WORKERS · 3"),
        "Desktop Level 1 Overview must render APPROVALS · 1 and WORKERS · 3: {overview_texts:?}"
    );
    assert_above(
        &mounted,
        "APPROVALS · 1",
        "BOARD · 7",
        "Desktop Level 1 Overview",
    )?;
    assert_above(
        &mounted,
        "BOARD · 7",
        "WORKERS · 3",
        "Desktop Level 1 Overview",
    )?;
    // Strictly 1-line worker rows: NO Level-2 worktree or control buttons leaked into Level 1 Overview body!
    let overview_body = visible_texts_after(&mounted, "···")?;
    for leaked in ["Diff", "Files", ">_", "Steer…", "Interrupt", "Stop"] {
        ensure!(
            !overview_body.iter().any(|t| t == leaked),
            "Desktop Level 1 Overview body must NOT leak Level-2 worker action '{leaked}': {overview_body:?}"
        );
    }
    // Progress strip + collapsed-by-default Plan -> clicking toggle expands checklist!
    ensure!(
        overview_body
            .iter()
            .any(|t| t == "1/3 steps · 2 active · 1 approval")
            && overview_body
                .iter()
                .any(|t| t.contains("Current: Design unified DTOs"))
            && !overview_body
                .iter()
                .any(|t| t.contains("Verify ACP & runtimes"))
            && !overview_body.iter().any(|t| t.contains("Build UI mockups")),
        "Desktop Level 1 Progress strip + collapsed-by-default Plan mismatch: {overview_body:?}"
    );
    mounted.press_text_contains(&mut core, &clock, "Current: Design unified DTOs")?;
    let plan_open_texts = mounted.all_visible_texts();
    ensure!(
        plan_open_texts
            .iter()
            .any(|t| t.contains("Verify ACP & runtimes"))
            && plan_open_texts
                .iter()
                .any(|t| t.contains("Build UI mockups")),
        "clicking Desktop Level 1 Plan toggle must expand checklist: {plan_open_texts:?}"
    );
    // Collapse back to keep Overview compact
    mounted.press_text_contains(&mut core, &clock, "Current: Design unified DTOs")?;
    ensure!(
        !mounted
            .all_visible_texts()
            .iter()
            .any(|t| t.contains("Verify ACP & runtimes")),
        "clicking Desktop Level 1 Plan toggle again must collapse checklist"
    );

    // Narrow OrchestrationDelta while on Level 1 Overview refreshes ONLY swarm.get, NEVER swarm.board.list!
    let swarm_get_before = log.count("swarm.get");
    let board_calls_before = log.count("swarm.board.list");
    mounted.press_label(&mut core, &clock, "probe:emit-delta")?;
    ensure!(
        log.count("swarm.board.list") == board_calls_before
            && log.count("swarm.get") > swarm_get_before,
        "OrchestrationDelta while on Level 1 Overview must refresh ONLY swarm.get, not swarm.board.list"
    );
    ensure!(
        mounted.all_visible_texts().iter().any(|t| t == "BOARD · 9"),
        "OrchestrationDelta board_head_seq=9 must update Overview BOARD · 9 lazily"
    );
    record_coverage_hit("subagent_swarm_ui.orchestration_delta_narrow_refresh");

    // 3. Level 2B (Board Detail): clicking Overview BOARD entry calls swarm.board.list,
    //    renders ‹ {Title} + / Board + Filter: All ▾ + upward pagination ↑ Load older, and ‹ returns to Overview!
    mounted.press_text_exact(&mut core, &clock, "BOARD · 9")?;
    ensure!(
        log.count("swarm.board.list") >= 1,
        "clicking Overview Board entry must fetch swarm.board.list"
    );
    let board_body = visible_texts_after(&mounted, "‹")?;
    ensure!(
        board_body.first().map(String::as_str) == Some("Subagent & Swarm Design")
            && board_body.iter().any(|t| t == "/ Board")
            && board_body.iter().any(|t| t == "Filter: All")
            && board_body.iter().any(|t| t == "▾"),
        "Desktop Level 2B Board header must render ‹ {{Title}} / Board + Filter: All ▾: {board_body:?}"
    );
    ensure!(
        board_body
            .iter()
            .any(|t| t.contains("Posted unified AgentRun")),
        "Desktop Level 2B Board must render latest board message: {board_body:?}"
    );
    ensure!(
        board_body.iter().any(|t| t.contains("↑ Load older")),
        "Desktop Level 2B Board with has_more=true must expose upward pagination"
    );
    // Trigger upward pagination via REAL rendered "↑ Load older" button
    mounted.press_text_contains(&mut core, &clock, "↑ Load older")?;
    let board_calls = log.calls_for("swarm.board.list");
    ensure!(
        board_calls
            .iter()
            .any(|p| p.get("before_seq").and_then(Value::as_u64) == Some(4)),
        "Load older must pass before_seq=4: {board_calls:?}"
    );
    ensure!(
        mounted
            .all_visible_texts()
            .iter()
            .any(|t| t.contains("Swarm initialized")),
        "older board messages must prepend into view"
    );
    // Click ‹ back button -> returns cleanly to Level 1 Overview (InspectorTab::Roster)
    mounted.press_text_exact(&mut core, &clock, "‹")?;
    let back_from_board = mounted.all_visible_texts();
    ensure!(
        back_from_board.iter().any(|t| t == "BOARD · 9")
            && back_from_board.iter().any(|t| t == "WORKERS · 3")
            && !back_from_board.iter().any(|t| t == "Filter: All")
            && !back_from_board.iter().any(|t| t == "/ Board"),
        "clicking ‹ in Level 2B Board must return cleanly to Level 1 Overview: {back_from_board:?}"
    );
    // Re-entering Board when swarm board_head_seq (9) > loaded board head_seq (7) fetches incremental after_seq=7
    mounted.press_text_exact(&mut core, &clock, "BOARD · 9")?;
    let after_calls = log.calls_for("swarm.board.list");
    ensure!(
        after_calls
            .iter()
            .any(|p| p.get("after_seq").and_then(Value::as_u64) == Some(7)),
        "re-entering Board with unread delta must fetch after_seq=7: {after_calls:?}"
    );
    mounted.press_text_exact(&mut core, &clock, "‹")?;
    ensure!(
        mounted
            .all_visible_texts()
            .iter()
            .any(|t| t == "WORKERS · 3"),
        "clicking ‹ after incremental Board refresh must return to Overview"
    );

    // 4. Level 2A (Worker Detail): clicking worker row in Overview opens Worker Detail (agent.run.transcript),
    //    renders ‹ {Title} back button, worker metadata/worktree actions, nested depth>=2 link, and ‹ returns to Overview!
    mounted.press_text_exact(&mut core, &clock, "@arch-designer")?;
    ensure!(
        log.count("agent.run.transcript") >= 1,
        "clicking worker row in Overview must call agent.run.transcript"
    );
    let worker_body = visible_texts_after(&mounted, "‹")?;
    ensure!(
        worker_body.first().map(String::as_str) == Some("Subagent & Swarm Design")
            && worker_body.iter().any(|t| t == "@arch-designer")
            && worker_body.iter().any(|t| t == "claude-opus-4")
            && worker_body.iter().any(|t| t == "share")
            && worker_body.iter().any(|t| t == "6 tools"),
        "Desktop Level 2A Worker Detail must render ‹ {{Title}} back + worker metadata: {worker_body:?}"
    );
    ensure!(
        worker_body.iter().any(|t| t == "Diff")
            && worker_body.iter().any(|t| t == "Files")
            && worker_body.iter().any(|t| t == ">_"),
        "Desktop Level 2A Worker Detail body must render worktree actions (Diff/Files/>_): {worker_body:?}"
    );
    ensure!(
        worker_body
            .iter()
            .any(|t| t.contains("Nested · Schema Helper")),
        "Desktop Level 2A Worker Detail must render nested depth>=2 child link: {worker_body:?}"
    );
    // Drill into nested depth >= 2 run inside Swarm via REAL rendered button -> ancestry breadcrumb renders in inspector pane!
    mounted.press_text_contains(&mut core, &clock, "Nested · Schema Helper")?;
    ensure!(
        mounted.visible_text_node_in_x_range("›", 700.0).is_some()
            && mounted
                .visible_text_node_in_x_range("Schema Helper", 700.0)
                .is_some(),
        "drilling into nested depth>=2 run inside Worker Detail must show ancestry breadcrumb in right inspector"
    );
    // Click ‹ back button -> returns cleanly to Level 1 Overview (and worktree buttons disappear from Level 1 body!)
    mounted.press_text_exact(&mut core, &clock, "‹")?;
    let back_from_worker = visible_texts_after(&mounted, "···")?;
    ensure!(
        back_from_worker.iter().any(|t| t == "WORKERS · 3")
            && !back_from_worker.iter().any(|t| t == "Diff")
            && !back_from_worker.iter().any(|t| t == "Files")
            && !back_from_worker.iter().any(|t| t == ">_"),
        "clicking ‹ in Level 2A Worker Detail must return cleanly to Level 1 Overview: {back_from_worker:?}"
    );

    // 5. Controllable Swarm Worker Detail (runtime with interactive control caps):
    //    verify Interrupt/Stop do NOT leak into Level 1 Overview, DO render in Level 2A Worker Detail, and dispatch agent.run.control!
    {
        let ctrl_log = RecordedRpcLog::default();
        let (mut ccore, cclock, mut cmounted) =
            mount_desktop_probe(SWARM_THREAD_ID, "swarm_controllable", ctrl_log.clone());
        let _cguard = cclock.enter();
        cmounted.press_text_exact(&mut ccore, &cclock, "Subagent & Swarm Design")?;
        let l1_body = visible_texts_after(&cmounted, "···")?;
        for leaked in ["Diff", "Files", ">_", "Steer…", "Interrupt", "Stop"] {
            ensure!(
                !l1_body.iter().any(|t| t == leaked),
                "Controllable Swarm Level 1 Overview body must NOT leak '{leaked}': {l1_body:?}"
            );
        }
        cmounted.press_text_exact(&mut ccore, &cclock, "@arch-designer")?;
        let l2_body = visible_texts_after(&cmounted, "‹")?;
        ensure!(
            l2_body.iter().any(|t| t == "Interrupt")
                && l2_body.iter().any(|t| t == "Stop")
                && l2_body.iter().any(|t| t == "Diff")
                && l2_body.iter().any(|t| t == "Files")
                && l2_body.iter().any(|t| t == ">_"),
            "Controllable Swarm Level 2A Worker Detail body must render Interrupt/Stop + worktree actions: {l2_body:?}"
        );
        cmounted.press_text_exact(&mut ccore, &cclock, "Stop")?;
        let ctrl_calls = ctrl_log.calls_for("agent.run.control");
        ensure!(
            ctrl_calls.iter().any(|p| p["action"] == "cancel"),
            "pressing Stop in Level 2A Worker Detail must dispatch agent.run.control(cancel): {ctrl_calls:?}"
        );
        cmounted.press_text_exact(&mut ccore, &cclock, "‹")?;
        ensure!(
            cmounted
                .all_visible_texts()
                .iter()
                .any(|t| t == "WORKERS · 3"),
            "clicking ‹ in controllable Worker Detail must return cleanly to Overview"
        );
    }

    // 6. Mutual exclusivity: opening Bot Drawer closes Right Workbench Swarm Inspector
    mounted.press_label(&mut core, &clock, "probe:open-drawer")?;
    let after_drawer = mounted.all_visible_texts();
    ensure!(
        !after_drawer.iter().any(|t| t == "WORKERS · 3"),
        "opening Bot Drawer must close Orchestration Inspector: {after_drawer:?}"
    );

    // Re-open via REAL rendered Level 0 anchor, then switch thread -> target clears cleanly!
    mounted.press_text_exact(&mut core, &clock, "Subagent & Swarm Design")?;
    ensure!(
        mounted
            .all_visible_texts()
            .iter()
            .any(|t| t == "WORKERS · 3"),
        "re-opening Swarm Inspector via Level 0 anchor must restore Level 1 Overview"
    );
    mounted.press_label(&mut core, &clock, "probe:switch-thread")?;
    let after_switch = mounted.all_visible_texts();
    ensure!(
        !after_switch.iter().any(|t| t == "WORKERS · 3"),
        "switching threads must clear active Orchestration Inspector target cleanly"
    );

    trace.mix_u64(0x5A01_0001);
    record_coverage_hit("subagent_swarm_ui.full_swarm_desktop_inspector");
    Ok(())
}

fn verify_desktop_codex_claude_coarse_and_pi(trace: &mut EventTrace) -> Result<()> {
    // 1. Codex rich subagent + REAL rendered Stop + REAL rendered Transcript ↗ standalone Inspector
    let codex_log = RecordedRpcLog::default();
    let (mut core, clock, mut mounted) =
        mount_desktop_probe(CODEX_THREAD_ID, "expand_codex", codex_log.clone());
    let _clock = clock.enter();
    let codex_texts = mounted.all_texts();
    ensure!(
        codex_texts.iter().any(|t| t.contains("+2 nested")),
        "Codex subagent must display +2 nested chip: {codex_texts:?}"
    );
    ensure!(
        codex_texts.iter().any(|t| t.contains("Transcript ↗")),
        "Codex subagent must display Transcript ↗ button"
    );
    ensure!(
        codex_texts
            .iter()
            .any(|t| t.contains("11 tools (showing last 4)")),
        "Codex subagent must display bounded step counter"
    );
    ensure!(
        codex_texts.iter().any(|t| t == "Steer…")
            && codex_texts.iter().any(|t| t == "Interrupt")
            && codex_texts.iter().any(|t| t == "Stop"),
        "Codex subagent must display capability-gated control buttons"
    );

    mounted.press_label(&mut core, &clock, "probe:steer-codex")?;
    // Press REAL rendered "Stop" button on the inline Codex subagent footer
    mounted.press_text_exact(&mut core, &clock, "Stop")?;
    let ctrl_calls = codex_log.calls_for("agent.run.control");
    ensure!(
        ctrl_calls
            .iter()
            .any(|p| p["action"] == "steer" && p["text"] == "Focus on normalize.rs")
            && ctrl_calls.iter().any(|p| {
                p["action"] == "cancel"
                    && p["client_request_key"]
                        .as_str()
                        .is_some_and(|k| !k.is_empty())
            }),
        "Codex control actions must dispatch agent.run.control with non-empty client_request_key: {ctrl_calls:?}"
    );

    // Open standalone Subagent Inspector via REAL rendered "Transcript ↗" button (no Roster/Board tabs!)
    mounted.press_text_exact(&mut core, &clock, "Transcript ↗")?;
    ensure!(
        codex_log.count("agent.runs.list") >= 1 && codex_log.count("agent.run.transcript") >= 1,
        "standalone Subagent Inspector must load agent.runs.list(include_nested) and transcript"
    );
    let sub_texts = mounted.all_texts();
    ensure!(
        sub_texts.iter().any(|t| t.contains("Codebase Explorer")),
        "standalone Subagent Inspector header missing: {sub_texts:?}"
    );
    ensure!(
        !sub_texts.iter().any(|t| t == "Roster" || t == "Feed"),
        "standalone Subagent Inspector must omit Roster and Feed tabs"
    );
    ensure!(
        sub_texts.iter().any(|t| t.contains("Nested · Schema Leaf")),
        "standalone Subagent Inspector must surface nested depth>=2 child"
    );
    record_coverage_hit("subagent_swarm_ui.codex_rich_subagent_and_control");

    // 2. Claude nested subagent + inline WaitingPermission approval (auto-expanded, no Steer/Stop)
    let claude_log = RecordedRpcLog::default();
    let (mut core, clock, mut mounted) =
        mount_desktop_probe(CLAUDE_THREAD_ID, "", claude_log.clone());
    let _clock = clock.enter();
    let claude_texts = mounted.all_texts();
    ensure!(
        claude_texts.iter().any(|t| t == "Approval"),
        "Claude waiting_permission subagent must show Approval chip"
    );
    ensure!(
        claude_texts
            .iter()
            .any(|t| t.contains("Run isolated DST regression suite")),
        "Claude waiting_permission subagent must auto-expand task & approval block"
    );
    ensure!(
        claude_texts
            .iter()
            .any(|t| t.contains("@shell-runner · Run DST suite")),
        "Needs You strip must include child source tag: {claude_texts:?}"
    );
    ensure!(
        !claude_texts
            .iter()
            .any(|t| t == "Steer…" || t == "Interrupt" || t == "Stop"),
        "Claude read-only subagent must omit interactive control bar"
    );
    mounted.press_text_exact(&mut core, &clock, "Approve")?;
    ensure!(
        claude_log.count("action.resolve") >= 1,
        "clicking inline Approve must call action.resolve"
    );
    // Synchronized hide: once ui.snapshot marks PendingAction Resolved, inline Approve/Reject disappears
    // immediately even BEFORE any ChatDelta updates ChatContentPart::Subagent.status!
    mounted.press_label(&mut core, &clock, "probe:resolve-claude-action")?;
    let after_resolve = mounted.all_texts();
    ensure!(
        !after_resolve
            .iter()
            .any(|t| t == "Approve" || t == "Reject"),
        "resolved PendingAction must synchronously hide inline Approve/Reject buttons: {after_resolve:?}"
    );
    record_coverage_hit("subagent_swarm_ui.claude_nested_and_inline_approval");

    // 3. Coarse Gemini subagent -> zero empty tools toggle, zero Transcript button, zero controls
    let gemini_log = RecordedRpcLog::default();
    let (_core, _clock, mounted) = mount_desktop_probe(GEMINI_THREAD_ID, "", gemini_log);
    let gemini_texts = mounted.all_texts();
    ensure!(
        gemini_texts
            .iter()
            .any(|t| t.contains("Map all session/update handlers"))
            && gemini_texts
                .iter()
                .any(|t| t.contains("Timeout contacting provider")),
        "Coarse failed subagent must auto-expand task and error"
    );
    ensure!(
        !gemini_texts
            .iter()
            .any(|t| t.contains("0 tools") || t.contains("Transcript") || t == "Steer…"),
        "Coarse subagent must render zero empty tools drawer, zero Transcript button, zero controls: {gemini_texts:?}"
    );
    record_coverage_hit("subagent_swarm_ui.coarse_subagent_zero_empty_chrome");

    // 4. Pi runtime (subagent_support == None, plain tools only) -> zero subagent/swarm chrome
    let pi_log = RecordedRpcLog::default();
    let (_core, _clock, mounted) = mount_desktop_probe(PI_THREAD_ID, "", pi_log);
    let pi_texts = mounted.all_texts();
    ensure!(
        pi_texts
            .iter()
            .any(|t| t.contains("Formatted files cleanly.")),
        "Pi message text must render normally"
    );
    for forbidden in [
        "Subagent",
        "Swarm",
        "Inspect ↗",
        "Transcript ↗",
        "Review ›",
        "BOARD ·",
        "WORKERS ·",
        "Roster",
        "Steer…",
    ] {
        ensure!(
            !pi_texts.iter().any(|t| t.contains(forbidden)),
            "Pi thread must render zero orchestration chrome, found '{forbidden}' in {pi_texts:?}"
        );
    }
    record_coverage_hit("subagent_swarm_ui.pi_zero_orchestration_chrome");
    trace.mix_u64(0x5A01_0002);
    Ok(())
}

fn verify_mobile_orchestration(trace: &mut EventTrace) -> Result<()> {
    // 1. Mobile root Chats list badge parity
    let list_log = RecordedRpcLog::default();
    let (_core, _clock, list_mounted) = mount_mobile_probe("", list_log);
    let list_texts = list_mounted.all_texts();
    ensure!(
        list_texts.iter().any(|t| t == "2") && list_texts.iter().any(|t| t == "2/4"),
        "Mobile Chats list must surface active_orchestration mono counters (2, 2/4): {list_texts:?}"
    );
    record_coverage_hit("subagent_swarm_ui.sidebar_and_mobile_badge_parity");

    // 2. Mobile Claude sticky Needs You strip child source tag parity
    let claude_mob_log = RecordedRpcLog::default();
    let (_c_core, _c_clock, claude_mob) = mount_mobile_probe(CLAUDE_THREAD_ID, claude_mob_log);
    let claude_mob_texts = claude_mob.all_texts();
    ensure!(
        claude_mob_texts
            .iter()
            .any(|t| t.contains("@shell-runner · Run DST suite")),
        "Mobile sticky Needs You strip must include child source tag: {claude_mob_texts:?}"
    );

    // 3a. Mobile Level 0 clean active SwarmAnchor (attention_count == 0): 1 compact row, NO inline expand, NO attention sub-row.
    {
        let clean_mob_log = RecordedRpcLog::default();
        let (_core, _clock, clean_mob) =
            mount_mobile_probe_with(SWARM_THREAD_ID, true, clean_mob_log);
        let clean_mob_texts = clean_mob.all_visible_texts();
        ensure!(
            clean_mob_texts
                .iter()
                .any(|t| t == "Subagent & Swarm Design")
                && clean_mob_texts.iter().any(|t| t == "1 active · 4/7"),
            "Mobile Level 0 clean active SwarmAnchor missing title/summary: {clean_mob_texts:?}"
        );
        for forbidden in [
            "Inspect ›",
            "@arch-designer",
            "Drafting RPC contract",
            "approval needed",
            "Review ›",
        ] {
            ensure!(
                !clean_mob_texts.iter().any(|t| t.contains(forbidden)),
                "Mobile Level 0 clean SwarmAnchor must NOT render '{forbidden}': {clean_mob_texts:?}"
            );
        }
    }

    // 3b. Mobile Level 0 active SwarmAnchor with attention -> tap pushes MobileRoute::Swarm at Level 1 Overview!
    let mob_log = RecordedRpcLog::default();
    let (mut core, clock, mut mounted) = mount_mobile_probe(SWARM_THREAD_ID, mob_log.clone());
    let _clock = clock.enter();
    let chat_texts = mounted.all_visible_texts();
    ensure!(
        chat_texts.iter().any(|t| t == "Subagent & Swarm Design")
            && chat_texts.iter().any(|t| t == "2 active · 4/7"),
        "Mobile Level 0 SwarmAnchor title/summary missing: {chat_texts:?}"
    );
    ensure!(
        chat_texts.iter().any(|t| t == "1 approval needed")
            && chat_texts.iter().any(|t| t == "Review ›"),
        "Mobile Level 0 SwarmAnchor attention sub-row missing: {chat_texts:?}"
    );
    for forbidden in ["Inspect ›", "@arch-designer", "Drafting RPC contract"] {
        ensure!(
            !chat_texts.iter().any(|t| t.contains(forbidden)),
            "Mobile Level 0 SwarmAnchor must NOT inline-expand workers or legacy chrome ('{forbidden}'): {chat_texts:?}"
        );
    }

    // Tap Level 0 anchor -> pushes MobileRoute::Swarm at Level 1 Overview, seeds latest_board_preview, NO swarm.board.list!
    mounted.press_text_exact(&mut core, &clock, "Subagent & Swarm Design")?;
    ensure!(
        mob_log.count("swarm.get") >= 1 && mob_log.count("swarm.board.list") == 0,
        "tapping Mobile Level 0 anchor must push MobileRoute::Swarm, fetch swarm.get, and NOT call swarm.board.list (board calls={})",
        mob_log.count("swarm.board.list")
    );
    let overview_texts = mounted.all_visible_texts();
    for forbidden_seg in ["Roster", "Board", "Transcript"] {
        ensure!(
            !overview_texts.iter().any(|t| t == forbidden_seg),
            "Mobile Level 1 Overview must NOT render segmented control tab '{forbidden_seg}': {overview_texts:?}"
        );
    }
    // Mobile preview parity: seeded latest_board_preview appears immediately on Overview without swarm.board.list!
    ensure!(
        overview_texts.iter().any(|t| t == "BOARD · 7")
            && overview_texts
                .iter()
                .any(|t| t.contains("@arch-designer: Posted unified AgentRun + Swarm DTOs")),
        "Mobile Level 1 Overview must render BOARD · 7 + seeded latest_board_preview: {overview_texts:?}"
    );
    ensure!(
        overview_texts.iter().any(|t| t == "APPROVALS · 1")
            && overview_texts.iter().any(|t| t == "WORKERS · 3"),
        "Mobile Level 1 Overview must render APPROVALS · 1 and WORKERS · 3: {overview_texts:?}"
    );
    // Board entry strictly ABOVE Workers (both tree order & vertical layout Y)!
    assert_above(
        &mounted,
        "APPROVALS · 1",
        "BOARD · 7",
        "Mobile Level 1 Overview",
    )?;
    assert_above(
        &mounted,
        "BOARD · 7",
        "WORKERS · 3",
        "Mobile Level 1 Overview",
    )?;
    // Strictly 1-line worker rows: NO Level-2 buttons leaked!
    for leaked in ["Diff", "Files", ">_", "Interrupt", "Stop"] {
        ensure!(
            !overview_texts.iter().any(|t| t == leaked),
            "Mobile Level 1 Overview must NOT leak Level-2 button '{leaked}': {overview_texts:?}"
        );
    }
    // Collapsed-by-default Plan -> tapping toggle expands checklist!
    ensure!(
        overview_texts
            .iter()
            .any(|t| t.contains("Current: Design unified DTOs"))
            && !overview_texts
                .iter()
                .any(|t| t.contains("Verify ACP & runtimes")),
        "Mobile Level 1 Plan must be collapsed by default: {overview_texts:?}"
    );
    mounted.press_text_contains(&mut core, &clock, "Current: Design unified DTOs")?;
    ensure!(
        mounted
            .all_visible_texts()
            .iter()
            .any(|t| t.contains("Verify ACP & runtimes")),
        "tapping Mobile Level 1 Plan toggle must expand checklist"
    );
    // OrchestrationDelta while on Mobile Overview preserves lazy Board fetch (0 swarm.board.list)!
    let mob_board_before = mob_log.count("swarm.board.list");
    mounted.press_label(&mut core, &clock, "mprobe:emit-swarm-delta")?;
    ensure!(
        mob_log.count("swarm.board.list") == mob_board_before
            && mounted.all_visible_texts().iter().any(|t| t == "BOARD · 9"),
        "OrchestrationDelta while on Mobile Overview must update BOARD · 9 without calling swarm.board.list"
    );

    // Mobile Level 2B (Board Detail): tap Board entry -> swarm.board.list, ‹ Overview back returns to Overview!
    mounted.press_text_exact(&mut core, &clock, "BOARD · 9")?;
    ensure!(
        mob_log.count("swarm.board.list") >= 1,
        "tapping Mobile Board entry must call swarm.board.list"
    );
    let mob_board_texts = mounted.all_visible_texts();
    ensure!(
        mob_board_texts.iter().any(|t| t == "Overview")
            && mob_board_texts.iter().any(|t| t == "Board")
            && mob_board_texts.iter().any(|t| t == "All")
            && mob_board_texts.iter().any(|t| t.contains("↑ Load older")),
        "Mobile Level 2B Board must render Overview back, Board title, All filter, and Load older: {mob_board_texts:?}"
    );
    mounted.press_text_contains(&mut core, &clock, "↑ Load older")?;
    ensure!(
        mounted
            .all_visible_texts()
            .iter()
            .any(|t| t.contains("Swarm initialized")),
        "Mobile Level 2B Load older must prepend older board messages"
    );
    mounted.press_text_exact(&mut core, &clock, "Overview")?;
    ensure!(
        mounted
            .all_visible_texts()
            .iter()
            .any(|t| t == "WORKERS · 3")
            && !mounted
                .all_visible_texts()
                .iter()
                .any(|t| t.contains("↑ Load older")),
        "tapping ‹ Overview in Mobile Level 2B Board must return cleanly to Overview"
    );

    // Mobile seq-ordered preview parity check: older preview (seq=5) MUST NOT downgrade loaded seq=7,
    // while newer preview (seq=11) MUST replace seq=7!
    mounted.press_label(&mut core, &clock, "mprobe:seed-older-preview")?;
    let after_older_preview = mounted.all_visible_texts();
    ensure!(
        !after_older_preview
            .iter()
            .any(|t| t.contains("Stale old preview"))
            && after_older_preview
                .iter()
                .any(|t| t.contains("Posted unified AgentRun + Swarm DTOs")),
        "older seeded preview (seq=5) must NOT overwrite newer board preview (seq=7): {after_older_preview:?}"
    );
    mounted.press_label(&mut core, &clock, "mprobe:seed-newer-preview")?;
    let after_newer_preview = mounted.all_visible_texts();
    ensure!(
        after_newer_preview
            .iter()
            .any(|t| t.contains("@dst-auditor: Holdout chaos sweep green"))
            && after_newer_preview.iter().any(|t| t == "BOARD · 11"),
        "newer seeded preview (seq=11) must supersede older board message (seq=7) on Mobile Overview: {after_newer_preview:?}"
    );

    // Mobile Level 2A (Worker Detail): tap worker row -> agent.run.transcript, ‹ Overview back returns to Overview!
    mounted.press_text_exact(&mut core, &clock, "@arch-designer")?;
    ensure!(
        mob_log.count("agent.run.transcript") >= 1,
        "tapping worker row in Mobile Overview must call agent.run.transcript"
    );
    let mob_worker_texts = mounted.all_visible_texts();
    ensure!(
        mob_worker_texts.iter().any(|t| t == "Overview")
            && mob_worker_texts.iter().any(|t| t == "@arch-designer")
            && mob_worker_texts
                .iter()
                .any(|t| t.contains("claude-opus-4 · Running"))
            && mob_worker_texts
                .iter()
                .any(|t| t.contains("Nested · Schema Helper")),
        "Mobile Level 2A Worker Detail must render Overview back, metadata, and nested link: {mob_worker_texts:?}"
    );
    mounted.press_text_exact(&mut core, &clock, "Overview")?;
    ensure!(
        mounted
            .all_visible_texts()
            .iter()
            .any(|t| t == "WORKERS · 3"),
        "tapping ‹ Overview in Mobile Level 2A Worker Detail must return cleanly to Overview"
    );

    // Dismiss MobileRoute::Swarm via real pushed header back ("Chat") -> pops route AND closes inspector!
    mounted.press_text_exact(&mut core, &clock, "Chat")?;
    let after_pop = mounted.all_visible_texts();
    ensure!(
        after_pop
            .iter()
            .any(|t| t.contains("Starting a 4-agent swarm."))
            && !after_pop.iter().any(|t| t == "WORKERS · 3"),
        "dismissing MobileRoute::Swarm must pop back to chat stream: {after_pop:?}"
    );
    let sw_get_after_pop = mob_log.count("swarm.get");
    let sw_board_after_pop = mob_log.count("swarm.board.list");
    let tx_after_pop = mob_log.count("agent.run.transcript");
    mounted.press_label(&mut core, &clock, "mprobe:emit-swarm-delta")?;
    ensure!(
        mob_log.count("swarm.get") == sw_get_after_pop
            && mob_log.count("swarm.board.list") == sw_board_after_pop
            && mob_log.count("agent.run.transcript") == tx_after_pop,
        "dismissing MobileRoute::Swarm must close Inspector and ignore subsequent OrchestrationDelta"
    );

    // 4. Mobile Codex chat stream -> press REAL rendered "Transcript ›" -> Large Sheet + dismissal cleanup!
    let codex_mob_log = RecordedRpcLog::default();
    let (mut ccore, cclock, mut cmounted) =
        mount_mobile_probe(CODEX_THREAD_ID, codex_mob_log.clone());
    let _cclock_guard = cclock.enter();
    // Expand Codex subagent row via REAL rendered role header, then press REAL rendered "Transcript ›"
    cmounted.press_text_contains(&mut ccore, &cclock, "Codebase Explorer")?;
    cmounted.press_text_exact(&mut ccore, &cclock, "Transcript ›")?;
    ensure!(
        codex_mob_log.count("agent.run.transcript") >= 1,
        "pressing Mobile Transcript › must open MobileSheet::AgentRun and fetch transcript"
    );
    let sheet_texts = cmounted.all_texts();
    ensure!(
        sheet_texts
            .iter()
            .any(|t| t.contains("Subagent · Codebase Explorer")),
        "MobileSheet::AgentRun header missing: {sheet_texts:?}"
    );
    // Dismiss Large Sheet -> MUST close orchestration inspector so subsequent deltas fire 0 RPCs!
    cmounted.press_label(&mut ccore, &cclock, "mprobe:close-sheet")?;
    let tx_before = codex_mob_log.count("agent.run.transcript");
    let runs_before = codex_mob_log.count("agent.runs.list");
    cmounted.press_label(&mut ccore, &cclock, "mprobe:emit-codex-delta")?;
    ensure!(
        codex_mob_log.count("agent.run.transcript") == tx_before
            && codex_mob_log.count("agent.runs.list") == runs_before,
        "dismissing MobileSheet::AgentRun must close Inspector and ignore subsequent OrchestrationDelta"
    );

    let route = MobileRoute::Swarm {
        thread_id: SWARM_THREAD_ID.into(),
        swarm_id: "swarm-1".into(),
        title: "Design".into(),
    };
    ensure!(matches!(route, MobileRoute::Swarm { .. }));

    trace.mix_u64(0x5A01_0003);
    record_coverage_hit("subagent_swarm_ui.mobile_swarm_route_and_agent_sheet");
    Ok(())
}

#[derive(Clone, PartialEq, Props)]
struct HardeningProbeProps {}

#[component]
fn HardeningProbe(_props: HardeningProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let ui = Ui::with_clock(|| NOW_MS);
    let log = current_probe_log();
    let ids = DeterministicIdGen::arc(900);
    // Controllable gates for out-of-order stale RPC and double-click control_busy tests.
    let gate_swarm = Arc::new(Mutex::new(None::<tokio::sync::oneshot::Sender<()>>));
    let gate_worker_a = Arc::new(Mutex::new(None::<tokio::sync::oneshot::Sender<()>>));
    let gate_ctrl = Arc::new(Mutex::new(None::<tokio::sync::oneshot::Sender<()>>));
    let gate_swarm_rpc = Arc::clone(&gate_swarm);
    let gate_worker_a_rpc = Arc::clone(&gate_worker_a);
    let gate_ctrl_rpc = Arc::clone(&gate_ctrl);
    let log_rpc = log.clone();

    ui.set_rpc_dispatcher(ids, move |method, params, _project| {
        let log = log_rpc.clone();
        let gate_swarm = Arc::clone(&gate_swarm_rpc);
        let gate_worker_a = Arc::clone(&gate_worker_a_rpc);
        let gate_ctrl = Arc::clone(&gate_ctrl_rpc);
        async move {
            if method == "swarm.get" && params["swarm_id"] == "swarm-stale" {
                let (tx, rx) = tokio::sync::oneshot::channel();
                *gate_swarm.lock().unwrap() = Some(tx);
                let _ = rx.await;
            } else if method == "agent.run.transcript" && params["run_id"] == "run-arch" {
                let (tx, rx) = tokio::sync::oneshot::channel();
                *gate_worker_a.lock().unwrap() = Some(tx);
                let _ = rx.await;
            } else if method == "agent.run.control" {
                let (tx, rx) = tokio::sync::oneshot::channel();
                *gate_ctrl.lock().unwrap() = Some(tx);
                let _ = rx.await;
            }
            mock_orchestration_rpc(log, method, params)
        }
    });

    let host_a_tid = canban_types::qualify_host_id("host-a", "thread:bot:main");
    let host_b_tid = canban_types::qualify_host_id("host-b", "thread:bot:main");
    let mut snap = build_snapshot();
    // Register remote host-a & host-b threads with colliding bare thread_id ("thread:bot:main")!
    snap.client
        .entity_hosts
        .insert(host_a_tid.clone(), "host-a".to_owned());
    snap.client
        .entity_hosts
        .insert(host_b_tid, "host-b".to_owned());
    ui.snapshot.set(snap);

    let ui_race = ui;
    let ui_worker_race = ui;
    let ui_ctrl = ui;
    let ui_mh = ui;
    let ui_lru = ui;
    let ui_preview = ui;
    let ui_preview_switch = ui;
    let ui_status = ui;
    let gate_swarm_rel = Arc::clone(&gate_swarm);
    let gate_worker_a_rel = Arc::clone(&gate_worker_a);
    let gate_ctrl_rel = Arc::clone(&gate_ctrl);

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .label("hprobe:race-swarm-to-subagent")
                .on_press(move || {
                    // Start Swarm A (held on gate_swarm), then immediately switch to Subagent X!
                    open_swarm_inspector(
                        ui_race,
                        SWARM_THREAD_ID.to_owned(),
                        "swarm-stale".to_owned(),
                        "Stale Swarm".to_owned(),
                        InspectorTab::Roster,
                        None,
                    );
                    open_subagent_inspector(
                        ui_race,
                        CODEX_THREAD_ID.to_owned(),
                        "run-codex-1".to_owned(),
                        "Codebase Explorer".to_owned(),
                        Some("msg-codex-1".to_owned()),
                    );
                }),
        )
        .child(
            view()
                .absolute()
                .label("hprobe:release-stale-swarm")
                .on_press(move || {
                    if let Some(tx) = gate_swarm_rel.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                }),
        )
        .child(
            view()
                .absolute()
                .label("hprobe:race-worker-a-to-b")
                .on_press(move || {
                    open_swarm_inspector(
                        ui_worker_race,
                        SWARM_THREAD_ID.to_owned(),
                        "swarm-1".to_owned(),
                        "Swarm".to_owned(),
                        InspectorTab::Transcript,
                        Some("run-arch".to_owned()),
                    );
                    select_transcript_worker(ui_worker_race, "run-codex-1".to_owned());
                }),
        )
        .child(
            view()
                .absolute()
                .label("hprobe:release-worker-a")
                .on_press(move || {
                    if let Some(tx) = gate_worker_a_rel.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                }),
        )
        .child(
            view()
                .absolute()
                .label("hprobe:double-click-control")
                .on_press(move || {
                    orchestration::send_run_control(
                        ui_ctrl,
                        CODEX_THREAD_ID.to_owned(),
                        "run-codex-1".to_owned(),
                        canban_types::AgentRunControlAction::Cancel,
                    );
                    // Immediate second click while control_busy holds run-codex-1 -> MUST be ignored!
                    orchestration::send_run_control(
                        ui_ctrl,
                        CODEX_THREAD_ID.to_owned(),
                        "run-codex-1".to_owned(),
                        canban_types::AgentRunControlAction::Cancel,
                    );
                }),
        )
        .child(
            view()
                .absolute()
                .label("hprobe:release-control")
                .on_press(move || {
                    if let Some(tx) = gate_ctrl_rel.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                }),
        )
        .child(
            view()
                .absolute()
                .label("hprobe:multihost-delta-isolation")
                .on_press(move || {
                    open_swarm_inspector(
                        ui_mh,
                        host_a_tid.clone(),
                        "swarm-mh".to_owned(),
                        "Host A Swarm".to_owned(),
                        InspectorTab::Roster,
                        None,
                    );
                    // Delta from host-b with same bare thread_id MUST be ignored!
                    apply_orchestration_delta(
                        ui_mh,
                        "host-b",
                        1,
                        "thread:bot:main",
                        Some("swarm-mh"),
                        None,
                        Some(42),
                    );
                }),
        )
        .child(
            view()
                .absolute()
                .label("hprobe:multihost-delta-host-a")
                .on_press(move || {
                    apply_orchestration_delta(
                        ui_mh,
                        "host-a",
                        2,
                        "thread:bot:main",
                        Some("swarm-mh"),
                        None,
                        Some(43),
                    );
                }),
        )
        .child(
            view()
                .absolute()
                .label("hprobe:lru-eviction")
                .on_press(move || {
                    for i in 0..270 {
                        toggle_pinned_expansion(ui_lru, &format!("msg:sub:{i}"), false);
                    }
                }),
        )
        .child(
            view()
                .absolute()
                .label("hprobe:preview-seed-order")
                .on_press(move || {
                    open_swarm_inspector(
                        ui_preview,
                        SWARM_THREAD_ID.to_owned(),
                        "swarm-1".to_owned(),
                        "Swarm 1".to_owned(),
                        InspectorTab::Roster,
                        None,
                    );
                    seed_swarm_board_preview(
                        ui_preview,
                        "swarm-1",
                        Some(SwarmBoardPreview {
                            seq: 7,
                            sender: "arch-designer".to_owned(),
                            text: "Newer preview".to_owned(),
                            at: NOW_MS - 1_000,
                        }),
                        7,
                    );
                    // Attempt to downgrade with older seq=5 -> MUST be ignored!
                    seed_swarm_board_preview(
                        ui_preview,
                        "swarm-1",
                        Some(SwarmBoardPreview {
                            seq: 5,
                            sender: "stale-bot".to_owned(),
                            text: "Older preview".to_owned(),
                            at: NOW_MS - 10_000,
                        }),
                        5,
                    );
                }),
        )
        .child(
            view()
                .absolute()
                .label("hprobe:preview-switch-empty")
                .on_press(move || {
                    open_swarm_inspector(
                        ui_preview_switch,
                        SWARM_THREAD_ID.to_owned(),
                        "swarm-empty".to_owned(),
                        "Empty Swarm".to_owned(),
                        InspectorTab::Roster,
                        None,
                    );
                    seed_swarm_board_preview(ui_preview_switch, "swarm-empty", None, 0);
                }),
        )
        .child(dynamic(move || {
            let orch = ui_status.chats.orchestration;
            let sw = orch.swarm_data.get();
            let td = orch.transcript_data.get();
            let busy_count = orch.control_busy.with(BTreeSet::len);
            let delta_ep = orch.delta_epoch.get();
            let lru_len = ui_status.chats.expanded_tools.with(BTreeSet::len);
            let has_oldest = ui_status
                .chats
                .expanded_tools
                .with(|s| s.contains(&pin_open_key("msg:sub:0")));
            let has_newest = ui_status
                .chats
                .expanded_tools
                .with(|s| s.contains(&pin_open_key("msg:sub:269")));
            let preview_tag = sw
                .latest_board_preview
                .as_ref()
                .map(|p| format!("{}:{}", p.seq, p.sender))
                .unwrap_or_else(|| "none".to_owned());
            let summary = format!(
                "STATE|swarm_id={}|swarm_head={}|preview={}|tx_run={}|tx_nested={}|busy={}|delta={}|lru={}|old0={}|new269={}",
                sw.swarm_id,
                sw.board_head_seq,
                preview_tag,
                td.run.as_ref().map(|r| r.id.as_str()).unwrap_or(""),
                td.nested_runs
                    .iter()
                    .map(|r| r.id.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
                busy_count,
                delta_ep,
                lru_len,
                has_oldest,
                has_newest,
            );
            text(summary)
        }))
}

fn verify_hardening_and_concurrency(trace: &mut EventTrace) -> Result<()> {
    let log = RecordedRpcLog::default();
    PROBE_LOG.with(|cell| *cell.borrow_mut() = Some(log.clone()));
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
        800.0,
        600.0,
        NOW_MS,
        &Root::new::<HardeningProbe>(|| HardeningProbeProps {}),
    )
    .into_parts();
    let _clock = clock.enter();

    let read_state = |m: &SimMountedTree| -> String {
        m.all_texts()
            .into_iter()
            .find(|t| t.starts_with("STATE|"))
            .unwrap_or_default()
    };

    // 1. Stale swarm.get race (BLOCKER #2): Swarm A -> Subagent X, then release Swarm A
    mounted.press_label(&mut core, &clock, "hprobe:race-swarm-to-subagent")?;
    mounted.press_label(&mut core, &clock, "hprobe:release-stale-swarm")?;
    let s1 = read_state(&mounted);
    ensure!(
        s1.contains("swarm_id=|") && s1.contains("tx_run=run-codex-1|") && !s1.contains("run-arch"),
        "stale Swarm A response must NOT overwrite Subagent X state: {s1}"
    );

    // 2. Stale worker transcript race (BLOCKER #2): Worker A -> Worker B, then release Worker A
    mounted.press_label(&mut core, &clock, "hprobe:race-worker-a-to-b")?;
    mounted.press_label(&mut core, &clock, "hprobe:release-worker-a")?;
    let s2 = read_state(&mounted);
    ensure!(
        s2.contains("tx_run=run-codex-1|"),
        "stale Worker A transcript must NOT overwrite Worker B: {s2}"
    );

    // 3. Double-click control_busy idempotency (MAJOR #8)
    let ctrl_before = log.count("agent.run.control");
    mounted.press_label(&mut core, &clock, "hprobe:double-click-control")?;
    let s3_busy = read_state(&mounted);
    ensure!(
        s3_busy.contains("busy=1|"),
        "in-flight control request must hold control_busy: state={s3_busy}"
    );
    mounted.press_label(&mut core, &clock, "hprobe:release-control")?;
    let s3_done = read_state(&mounted);
    ensure!(
        log.count("agent.run.control") == ctrl_before + 1 && s3_done.contains("busy=0|"),
        "double-click while control_busy must dispatch exactly 1 RPC and clear busy: calls={} state={s3_done}",
        log.count("agent.run.control") - ctrl_before
    );

    // 4. Multi-host OrchestrationDelta isolation (MAJOR #4)
    mounted.press_label(&mut core, &clock, "hprobe:multihost-delta-isolation")?;
    let s4_host_b = read_state(&mounted);
    ensure!(
        s4_host_b.contains("delta=0|") && !s4_host_b.contains("swarm_head=42"),
        "OrchestrationDelta from host-b must NOT affect host-a Inspector: {s4_host_b}"
    );
    mounted.press_label(&mut core, &clock, "hprobe:multihost-delta-host-a")?;
    let s4_host_a = read_state(&mounted);
    ensure!(
        s4_host_a.contains("delta=1|") && s4_host_a.contains("swarm_head=43"),
        "OrchestrationDelta from host-a must refresh host-a Inspector: {s4_host_a}"
    );

    // 5. expanded_tools 256-entry LRU eviction (MAJOR #6)
    mounted.press_label(&mut core, &clock, "hprobe:lru-eviction")?;
    let s5 = read_state(&mounted);
    ensure!(
        s5.contains("lru=256|") && s5.contains("old0=false|") && s5.contains("new269=true"),
        "expanded_tools manual pins must enforce 256-entry LRU cap: {s5}"
    );

    // 6. Seeded board preview seq ordering & zero stale preview leak across swarm switches
    mounted.press_label(&mut core, &clock, "hprobe:preview-seed-order")?;
    let s6_same = read_state(&mounted);
    ensure!(
        s6_same.contains("swarm_id=swarm-1|")
            && s6_same.contains("swarm_head=7|")
            && s6_same.contains("preview=7:arch-designer|"),
        "seed_swarm_board_preview must retain higher seq=7 over older seq=5: {s6_same}"
    );
    mounted.press_label(&mut core, &clock, "hprobe:preview-switch-empty")?;
    let s6_switched = read_state(&mounted);
    ensure!(
        s6_switched.contains("swarm_id=swarm-empty|")
            && s6_switched.contains("swarm_head=0|")
            && s6_switched.contains("preview=none|"),
        "switching swarms must clear previous latest_board_preview with zero stale leak: {s6_switched}"
    );

    // 7. Narrow viewport full-width Inspector render (MAJOR #7)
    let narrow_log = RecordedRpcLog::default();
    PROBE_LOG.with(|cell| *cell.borrow_mut() = Some(narrow_log));
    let (mut ncore, mut nmounted, nclock) = MountedProbeSession::mount_standard(
        480.0,
        844.0,
        NOW_MS,
        &Root::new::<DesktopOrchProbe>(|| DesktopOrchProbeProps {
            thread_id: SWARM_THREAD_ID.to_owned().into(),
            mode: "narrow_swarm".to_owned().into(),
        }),
    )
    .into_parts();
    let _nclock = nclock.enter();
    nmounted.press_text_exact(&mut ncore, &nclock, "Subagent & Swarm Design")?;
    ensure!(
        nmounted
            .all_visible_texts()
            .iter()
            .any(|t| t == "BOARD · 7")
            && nmounted
                .all_visible_texts()
                .iter()
                .any(|t| t == "WORKERS · 3"),
        "narrow viewport Inspector must render Level 1 Overview cleanly"
    );
    assert_above(
        &nmounted,
        "BOARD · 7",
        "WORKERS · 3",
        "Narrow viewport Level 1 Overview",
    )?;

    record_coverage_hit("subagent_swarm_ui.hardening_races_lru_and_multihost");
    trace.mix_u64(0x5A01_0004);
    Ok(())
}

fn verify_session_scoped_workbench_and_codex_subagents(trace: &mut EventTrace) -> Result<()> {
    // 1. Canonical thread equality (`same_session_thread`) & Task/Board/Conversation/Bot resolution
    ensure!(
        same_session_thread("thread:main", "thread:bot:main")
            && same_session_thread("thread:bot:chief", "thread:bot:main")
            && same_session_thread("thread:main", "thread:bot:chief")
            && same_session_thread("host::local::thread:bot:main", "thread:bot:main")
            && same_session_thread("host::local::thread:main", "thread:bot:chief")
            && same_session_thread("host::local::thread:card:card-1", "thread:card:card-1")
            && same_session_thread(
                "host::remote-a::thread:main",
                "host::remote-a::thread:bot:main"
            )
            && same_session_thread(
                "host::remote-a::thread:bot:chief",
                "host::remote-a::thread:bot:main"
            ),
        "same_session_thread must normalize canonical local/main aliases and same-host aliases"
    );
    ensure!(
        !same_session_thread(
            "host::remote-a::thread:bot:main",
            "host::remote-b::thread:bot:main"
        ) && !same_session_thread("host::remote-a::thread:bot:main", "thread:bot:main")
            && !same_session_thread(
                "host::remote-a::thread:card:card-1",
                "host::remote-b::thread:card:card-1"
            )
            && !same_session_thread("", "")
            && !same_session_thread("   ", "thread:bot:main"),
        "same_session_thread must NEVER cross-match distinct remote hosts, remote vs local, or empty IDs"
    );

    let mut snap = build_snapshot();
    let active_card: Card = serde_json::from_value(json!({
        "id": "card-active",
        "project_id": "proj-1",
        "number": 1,
        "title": "Active task card",
        "body": "Task body",
        "stage": "in_progress",
        "revision": 1,
        "created_at": NOW_MS - 30_000,
    }))
    .context("active card fixture")?;
    let removed_card: Card = serde_json::from_value(json!({
        "id": "card-removed",
        "project_id": "proj-1",
        "number": 2,
        "title": "Removed task card",
        "body": "Removed task body",
        "stage": "done",
        "revision": 2,
        "created_at": NOW_MS - 40_000,
        "removed_at": NOW_MS - 2_000,
    }))
    .context("removed card fixture")?;
    snap.cards.push(active_card);
    snap.cards.push(removed_card);
    snap.chat_threads.push(ChatThreadSummary {
        id: "thread:conv:conv-1".to_owned(),
        owner: ThreadOwner::conversation("conv-1", "proj-1"),
        bot_id: Some(MAIN_BOT_ID.to_owned()),
        scope_id: Some("proj-1".to_owned()),
        title: "Architecture Conv".to_owned(),
        archived: false,
        pinned: false,
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        external_channel: None,
        last_sequence: 1,
        last_read_sequence: 1,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        last_message_at: NOW_MS - 5_000,
        active_acp_state: None,
        active_orchestration: None,
        selected_worktree_path: None,
        created_at: NOW_MS - 30_000,
    });
    snap.chat_threads.push(ChatThreadSummary {
        id: "thread:card:card-active".to_owned(),
        owner: ThreadOwner::Resource(canban_types::ResourceRef::new(
            "card",
            "card-active",
            Some("proj-1".to_owned()),
        )),
        bot_id: None,
        scope_id: Some("proj-1".to_owned()),
        title: "Active task card".to_owned(),
        archived: false,
        pinned: false,
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        external_channel: None,
        last_sequence: 1,
        last_read_sequence: 1,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        last_message_at: NOW_MS - 4_000,
        active_acp_state: None,
        active_orchestration: None,
        selected_worktree_path: None,
        created_at: NOW_MS - 30_000,
    });

    ensure!(
        resolve_active_session_thread_id(&snap, "chats", SWARM_THREAD_ID, "", None).as_deref()
            == Some(SWARM_THREAD_ID),
        "Bot primary thread resolution failed"
    );
    ensure!(
        resolve_active_session_thread_id(&snap, "chats", "thread:conv:conv-1", "", None).as_deref()
            == Some("thread:conv:conv-1"),
        "Conversation thread resolution failed"
    );
    ensure!(
        resolve_active_session_thread_id(&snap, "chats", "thread:card:card-active", "", None)
            .as_deref()
            == Some("thread:card:card-active"),
        "Task chat thread resolution in Chats failed"
    );
    for page in ["board", "card", "review"] {
        ensure!(
            resolve_active_session_thread_id(&snap, page, "", "card-active", None).as_deref()
                == Some("thread:card:card-active"),
            "page={page} card thread resolution failed"
        );
    }
    ensure!(
        resolve_active_session_thread_id(&snap, "board", "", "card-removed", Some("card-active"))
            .as_deref()
            == Some("thread:card:card-active"),
        "drilled_card_id must take precedence over pane_card_id"
    );
    ensure!(
        resolve_active_session_thread_id(&snap, "card", "", "card-removed", None).is_none(),
        "removed card must resolve to None"
    );
    ensure!(
        resolve_active_session_thread_id(&snap, "overview", SWARM_THREAD_ID, "", None).is_none(),
        "overview page without drilled card must resolve to None"
    );

    // 2. Pure session-scoped Swarm & Codex multi-subagent projection checks
    let swarm_a = SwarmGroupRecord {
        id: "swarm-1".to_owned(),
        thread_id: SWARM_THREAD_ID.to_owned(),
        message_id: "msg-swarm-1".to_owned(),
        provider_swarm_ref: "agy-swarm-1".to_owned(),
        title: "AGY Session A Swarm".to_owned(),
        status: SwarmStatus::Active,
        plan_steps: vec![],
        board_head_seq: 7,
        started_at: NOW_MS - 90_000,
        finished_at: None,
        updated_at: NOW_MS - 1_000,
    };
    let foreign_swarm = SwarmGroupRecord {
        id: "swarm-foreign".to_owned(),
        thread_id: GEMINI_THREAD_ID.to_owned(),
        message_id: "msg-swarm-foreign".to_owned(),
        provider_swarm_ref: "agy-swarm-foreign".to_owned(),
        title: "Foreign Swarm".to_owned(),
        status: SwarmStatus::Active,
        plan_steps: vec![],
        board_head_seq: 2,
        started_at: NOW_MS - 50_000,
        finished_at: None,
        updated_at: NOW_MS - 500,
    };
    let list_thread_a = SwarmListData {
        thread_id: SWARM_THREAD_ID.to_owned(),
        swarms: vec![swarm_a.clone(), foreign_swarm.clone()],
        subagent_runs: vec![],
        loading: false,
        loaded_once: true,
    };
    let badge_a =
        compute_session_swarm_tab_badge(&snap, Some(SWARM_THREAD_ID), &list_thread_a, None);
    ensure!(
        badge_a.visible
            && badge_a.working == 2
            && badge_a.total == 4
            && badge_a.waiting_permission == 1,
        "Thread A AGY swarm badge mismatch: {badge_a:?}"
    );
    let badge_a_alias = compute_session_swarm_tab_badge(
        &snap,
        Some("host::local::thread:bot:chief"),
        &list_thread_a,
        None,
    );
    ensure!(
        badge_a_alias == badge_a,
        "canonical alias 'host::local::thread:bot:chief' must match Thread A badge: {badge_a_alias:?}"
    );
    let badge_remote_a = compute_session_swarm_tab_badge(
        &snap,
        Some("host::remote-a::thread:bot:main"),
        &list_thread_a,
        None,
    );
    ensure!(
        !badge_remote_a.visible,
        "remote host thread must NEVER match local Thread A swarm: {badge_remote_a:?}"
    );
    let entries_a =
        collect_session_orchestration_entries(&snap, Some(SWARM_THREAD_ID), &list_thread_a);
    ensure!(
        entries_a.len() == 1 && entries_a[0].stable_id() == "swarm-1",
        "Thread A entries must include ONLY Thread A's swarm (exclude foreign): {entries_a:?}"
    );
    let default_target_a =
        select_default_session_target(&snap, Some(SWARM_THREAD_ID), &list_thread_a)
            .context("Thread A must select default Swarm target")?;
    ensure!(
        matches!(
            &default_target_a,
            InspectorTarget::Swarm { swarm_id, .. } if swarm_id == "swarm-1"
        ),
        "unexpected Thread A default target: {default_target_a:?}"
    );
    ensure!(
        !should_clear_target_for_session(Some(&default_target_a), Some("host::local::thread:main")),
        "canonical alias for same session must NOT clear target"
    );

    // Thread B (PI_THREAD_ID) has zero swarms/subagents: must hide tab & clear stale Thread A target!
    let badge_b = compute_session_swarm_tab_badge(
        &snap,
        Some(PI_THREAD_ID),
        &list_thread_a,
        Some(&default_target_a),
    );
    ensure!(
        !badge_b.visible && badge_b.total == 0 && badge_b.subagents == 0,
        "empty Thread B must hide Swarm tab even when stale Thread A list/target exist: {badge_b:?}"
    );
    ensure!(
        collect_session_orchestration_entries(&snap, Some(PI_THREAD_ID), &list_thread_a).is_empty(),
        "empty Thread B must list ZERO swarms"
    );
    ensure!(
        select_default_session_target(&snap, Some(PI_THREAD_ID), &list_thread_a).is_none(),
        "empty Thread B must select None (never fallback to Thread A)"
    );
    ensure!(
        should_clear_target_for_session(Some(&default_target_a), Some(PI_THREAD_ID)),
        "switching to Thread B must immediately clear Thread A target"
    );
    ensure!(
        should_clear_target_for_session(
            Some(&default_target_a),
            Some("host::remote-a::thread:bot:main")
        ),
        "switching to remote host must immediately clear local target"
    );

    record_coverage_hit("subagent_swarm_ui.session_thread_resolution_and_canonical_aliases");

    // Thread C (CODEX_THREAD_ID): 2 standalone Codex subagents (`swarm_id: None`) + swarm worker + nested + foreign
    let codex_sib_1 = AgentRunRecord {
        id: "run-codex-sib-1".to_owned(),
        thread_id: CODEX_THREAD_ID.to_owned(),
        message_id: "msg-codex-1".to_owned(),
        provider_run_key: "codex-sib-1".to_owned(),
        provider_session_id: Some("codex-sess-1".to_owned()),
        origin: AgentRunOrigin::ChildSession,
        role: "Codex Researcher".to_owned(),
        model: Some("gpt-5.4".to_owned()),
        status: AgentRunStatus::Completed,
        depth: 1,
        step_count: 5,
        has_transcript: true,
        visibility_tier: SubagentVisibilityTier::FullTranscript,
        started_at: NOW_MS - 30_000,
        finished_at: Some(NOW_MS - 10_000),
        updated_at: NOW_MS - 10_000,
        ..Default::default()
    };
    let codex_sib_2 = AgentRunRecord {
        id: "run-codex-sib-2".to_owned(),
        thread_id: CODEX_THREAD_ID.to_owned(),
        message_id: "msg-codex-1".to_owned(),
        provider_run_key: "codex-sib-2".to_owned(),
        provider_session_id: Some("codex-sess-2".to_owned()),
        origin: AgentRunOrigin::ChildSession,
        role: "Codex Verifier".to_owned(),
        model: Some("gpt-5.4".to_owned()),
        status: AgentRunStatus::Running,
        depth: 1,
        step_count: 3,
        has_transcript: true,
        visibility_tier: SubagentVisibilityTier::FullTranscript,
        started_at: NOW_MS - 12_000,
        updated_at: NOW_MS - 1_000,
        ..Default::default()
    };
    let codex_nested = AgentRunRecord {
        id: "run-codex-nested-leaf".to_owned(),
        thread_id: CODEX_THREAD_ID.to_owned(),
        message_id: "msg-codex-1".to_owned(),
        parent_run_id: Some("run-codex-sib-2".to_owned()),
        provider_run_key: "codex-nested-leaf".to_owned(),
        origin: AgentRunOrigin::ChildSession,
        role: "Nested Leaf".to_owned(),
        status: AgentRunStatus::Running,
        depth: 2,
        has_transcript: true,
        visibility_tier: SubagentVisibilityTier::FullTranscript,
        started_at: NOW_MS - 5_000,
        updated_at: NOW_MS - 500,
        ..Default::default()
    };
    let leaked_swarm_worker = AgentRunRecord {
        id: "run-swarm-worker-leak".to_owned(),
        thread_id: CODEX_THREAD_ID.to_owned(),
        message_id: "msg-codex-1".to_owned(),
        swarm_id: Some("swarm-1".to_owned()),
        provider_run_key: "swarm-worker-leak".to_owned(),
        origin: AgentRunOrigin::SwarmWorker,
        role: "Swarm Worker".to_owned(),
        roster_name: Some("arch-designer".to_owned()),
        status: AgentRunStatus::Running,
        depth: 1,
        has_transcript: true,
        visibility_tier: SubagentVisibilityTier::FullTranscript,
        started_at: NOW_MS - 8_000,
        updated_at: NOW_MS - 200,
        ..Default::default()
    };
    let foreign_subagent = AgentRunRecord {
        id: "run-foreign-claude".to_owned(),
        thread_id: CLAUDE_THREAD_ID.to_owned(),
        message_id: "msg-claude-1".to_owned(),
        provider_run_key: "claude-child-1".to_owned(),
        origin: AgentRunOrigin::ChildSession,
        role: "Foreign Subagent".to_owned(),
        status: AgentRunStatus::Running,
        depth: 1,
        started_at: NOW_MS - 6_000,
        updated_at: NOW_MS - 100,
        ..Default::default()
    };
    let list_thread_c = SwarmListData {
        thread_id: CODEX_THREAD_ID.to_owned(),
        swarms: vec![],
        subagent_runs: vec![
            codex_sib_1.clone(),
            codex_sib_2.clone(),
            codex_nested.clone(),
            leaked_swarm_worker.clone(),
            foreign_subagent.clone(),
        ],
        loading: false,
        loaded_once: true,
    };
    let badge_c =
        compute_session_swarm_tab_badge(&snap, Some(CODEX_THREAD_ID), &list_thread_c, None);
    ensure!(
        badge_c.visible && badge_c.subagents == 2 && badge_c.total == 0 && badge_c.working == 0,
        "Thread C Codex multi-subagent badge mismatch: {badge_c:?}"
    );
    let entries_c =
        collect_session_orchestration_entries(&snap, Some(CODEX_THREAD_ID), &list_thread_c);
    ensure!(
        entries_c.len() == 2
            && entries_c[0].stable_id() == "run-codex-sib-2"
            && entries_c[1].stable_id() == "run-codex-sib-1"
            && entries_c
                .iter()
                .all(|e| matches!(e.kind, SessionOrchestrationKind::Subagent { .. })),
        "Thread C must list ONLY both top-level standalone Codex subagents (active/latest first, excluding swarm workers, nested, and foreign): {entries_c:?}"
    );
    let default_target_c =
        select_default_session_target(&snap, Some(CODEX_THREAD_ID), &list_thread_c)
            .context("Thread C must auto-select active/latest Codex subagent")?;
    ensure!(
        matches!(
            &default_target_c,
            InspectorTarget::Subagent { run_id, .. } if run_id == "run-codex-sib-2"
        ),
        "Thread C default target must auto-select active/latest Codex subagent run-codex-sib-2, got {default_target_c:?}"
    );

    // 3. Live mounted Workbench right-sidebar probe across Thread A -> Thread B (swarm_pinned=true) -> Thread C -> Thread B mid-session refresh
    #[derive(Clone, PartialEq, Props)]
    struct LiveWorkbenchProbeProps {}

    #[component]
    fn LiveWorkbenchProbe(_props: LiveWorkbenchProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let log = PROBE_LOG.with(|cell| cell.borrow().clone().expect("probe log"));
        let snap_init = build_snapshot();
        let ui = Ui::with_clock(move || NOW_MS);
        ui.onboarded.set(true);
        ui.snapshot_ready.set(true);
        ui.page.set("chats".to_owned());
        ui.project.set("proj-1".to_owned());
        ui.chats.selected_thread.set(SWARM_THREAD_ID.to_owned());
        ui.chats.acp_runtimes.set(build_runtimes_state());
        ui.snapshot.set(snap_init.clone());
        let hosts: Vec<HostSummary> = snap_init.client.host_summaries.values().cloned().collect();
        ui.apply_hosts(hosts);
        // Pin swarm & open Workbench directly on Swarm tab so we verify swarm_pinned=true
        // NEVER forces Swarm tab visibility or leaks across sessions.
        workbench_sidebar::set_swarm_pinned(ui, true);
        workbench_sidebar::open_tab(ui, WorkbenchTab::Swarm);

        let rpc_log = log.clone();
        ui.set_rpc_dispatcher(
            Arc::new(DeterministicIdGen::new(0x5E55_0001)),
            move |method, params, _project| {
                let log = rpc_log.clone();
                async move {
                    log.record(method, params.clone());
                    match method {
                        "swarm.list" => {
                            let tid = params["thread_id"].as_str().unwrap_or("");
                            let swarms = if same_session_thread(tid, SWARM_THREAD_ID) {
                                vec![SwarmGroupRecord {
                                    id: "swarm-1".to_owned(),
                                    thread_id: SWARM_THREAD_ID.to_owned(),
                                    message_id: "msg-swarm-1".to_owned(),
                                    provider_swarm_ref: "agy-swarm-1".to_owned(),
                                    title: "Subagent & Swarm Design".to_owned(),
                                    status: SwarmStatus::Active,
                                    plan_steps: vec![],
                                    board_head_seq: 7,
                                    started_at: NOW_MS - 134_000,
                                    finished_at: None,
                                    updated_at: NOW_MS - 1_000,
                                }]
                            } else {
                                Vec::new()
                            };
                            Ok(json!({ "swarms": swarms }))
                        }
                        "agent.runs.list" => {
                            let tid = params["thread_id"].as_str().unwrap_or("");
                            if let Some(swarm_id) = params.get("swarm_id").and_then(Value::as_str) {
                                return Ok(json!({ "runs": mock_swarm_roster(tid, swarm_id) }));
                            }
                            let runs = if same_session_thread(tid, CODEX_THREAD_ID) {
                                vec![
                                    AgentRunRecord {
                                        id: "run-codex-sib-1".to_owned(),
                                        thread_id: CODEX_THREAD_ID.to_owned(),
                                        message_id: "msg-codex-1".to_owned(),
                                        provider_run_key: "codex-sib-1".to_owned(),
                                        provider_session_id: Some("codex-sess-1".to_owned()),
                                        origin: AgentRunOrigin::ChildSession,
                                        role: "Codex Researcher".to_owned(),
                                        model: Some("gpt-5.4".to_owned()),
                                        status: AgentRunStatus::Completed,
                                        depth: 1,
                                        step_count: 5,
                                        has_transcript: true,
                                        visibility_tier: SubagentVisibilityTier::FullTranscript,
                                        started_at: NOW_MS - 30_000,
                                        finished_at: Some(NOW_MS - 10_000),
                                        updated_at: NOW_MS - 10_000,
                                        ..Default::default()
                                    },
                                    AgentRunRecord {
                                        id: "run-codex-sib-2".to_owned(),
                                        thread_id: CODEX_THREAD_ID.to_owned(),
                                        message_id: "msg-codex-1".to_owned(),
                                        provider_run_key: "codex-sib-2".to_owned(),
                                        provider_session_id: Some("codex-sess-2".to_owned()),
                                        origin: AgentRunOrigin::ChildSession,
                                        role: "Codex Verifier".to_owned(),
                                        model: Some("gpt-5.4".to_owned()),
                                        status: AgentRunStatus::Running,
                                        depth: 1,
                                        step_count: 3,
                                        has_transcript: true,
                                        visibility_tier: SubagentVisibilityTier::FullTranscript,
                                        started_at: NOW_MS - 12_000,
                                        updated_at: NOW_MS - 1_000,
                                        ..Default::default()
                                    },
                                    AgentRunRecord {
                                        id: "run-swarm-worker-leak".to_owned(),
                                        thread_id: CODEX_THREAD_ID.to_owned(),
                                        message_id: "msg-codex-1".to_owned(),
                                        swarm_id: Some("swarm-1".to_owned()),
                                        provider_run_key: "swarm-worker-leak".to_owned(),
                                        origin: AgentRunOrigin::SwarmWorker,
                                        role: "Swarm Worker".to_owned(),
                                        roster_name: Some("arch-designer".to_owned()),
                                        status: AgentRunStatus::Running,
                                        depth: 1,
                                        has_transcript: true,
                                        visibility_tier: SubagentVisibilityTier::FullTranscript,
                                        started_at: NOW_MS - 8_000,
                                        updated_at: NOW_MS - 200,
                                        ..Default::default()
                                    },
                                    AgentRunRecord {
                                        id: "run-codex-nested-leaf".to_owned(),
                                        thread_id: CODEX_THREAD_ID.to_owned(),
                                        message_id: "msg-codex-1".to_owned(),
                                        parent_run_id: Some("run-codex-sib-2".to_owned()),
                                        provider_run_key: "codex-nested-leaf".to_owned(),
                                        origin: AgentRunOrigin::ChildSession,
                                        role: "Nested Leaf".to_owned(),
                                        status: AgentRunStatus::Running,
                                        depth: 2,
                                        has_transcript: true,
                                        visibility_tier: SubagentVisibilityTier::FullTranscript,
                                        started_at: NOW_MS - 5_000,
                                        updated_at: NOW_MS - 500,
                                        ..Default::default()
                                    },
                                ]
                            } else {
                                Vec::new()
                            };
                            Ok(json!({ "runs": runs }))
                        }
                        "agent.run.transcript"
                            if params["run_id"].as_str() == Some("run-codex-sib-2") =>
                        {
                            let run = AgentRunRecord {
                                id: "run-codex-sib-2".to_owned(),
                                thread_id: CODEX_THREAD_ID.to_owned(),
                                message_id: "msg-codex-1".to_owned(),
                                provider_run_key: "codex-sib-2".to_owned(),
                                provider_session_id: Some("codex-sess-2".to_owned()),
                                origin: AgentRunOrigin::ChildSession,
                                role: "Codex Verifier".to_owned(),
                                model: Some("gpt-5.4".to_owned()),
                                status: AgentRunStatus::Running,
                                depth: 1,
                                step_count: 3,
                                has_transcript: true,
                                visibility_tier: SubagentVisibilityTier::FullTranscript,
                                started_at: NOW_MS - 12_000,
                                updated_at: NOW_MS - 1_000,
                                ..Default::default()
                            };
                            Ok(json!({
                                "run": run,
                                "items": [
                                    ChildTranscriptItem {
                                        sequence: 1,
                                        kind: "text".to_owned(),
                                        text: Some("Codex Verifier checking invariants".to_owned()),
                                        created_at: NOW_MS - 2_000,
                                        ..Default::default()
                                    }
                                ],
                                "has_more": false,
                                "source": "local_db",
                            }))
                        }
                        _ => mock_orchestration_rpc(log, method, params),
                    }
                }
            },
        );

        let ui_sw_a = ui;
        let ui_sw_b = ui;
        let ui_sw_c = ui;
        let ui_mid_b = ui;
        let ui_obs = ui;
        view()
            .w(px(440.0))
            .h(px(900.0))
            .flex_col()
            .child(
                view()
                    .h(px(0.0))
                    .overflow_hidden()
                    .child(
                        view()
                            .label("wb:switch-thread-a")
                            .on_press(move |_: &()| {
                                ui_sw_a.chats.selected_thread.set(SWARM_THREAD_ID.to_owned());
                                workbench_sidebar::open_tab(ui_sw_a, WorkbenchTab::Swarm);
                            }),
                    )
                    .child(
                        view()
                            .label("wb:switch-thread-b")
                            .on_press(move |_: &()| {
                                ui_sw_b.chats.selected_thread.set(PI_THREAD_ID.to_owned());
                            }),
                    )
                    .child(
                        view()
                            .label("wb:switch-thread-c")
                            .on_press(move |_: &()| {
                                ui_sw_c.chats.selected_thread.set(CODEX_THREAD_ID.to_owned());
                            }),
                    )
                    .child(
                        view()
                            .label("wb:mid-session-swarm-b")
                            .on_press(move |_: &()| {
                                ui_mid_b.snapshot.update(|s| {
                                    if let Some(t) =
                                        s.chat_threads.iter_mut().find(|t| t.id == PI_THREAD_ID)
                                    {
                                        t.active_orchestration = Some(ThreadOrchestrationBadge {
                                            active_subagents: 0,
                                            waiting_permission_count: 0,
                                            active_swarm_id: Some("swarm-b-mid".to_owned()),
                                            swarm_working: 1,
                                            swarm_total: 2,
                                        });
                                    }
                                });
                            }),
                    )
                    .child(dynamic(move || {
                        let tab = workbench_sidebar::active_tab(ui_obs);
                        let is_open = workbench_sidebar::is_open(ui_obs);
                        let pinned = workbench_sidebar::is_swarm_pinned(ui_obs);
                        let tid = ui_obs.chats.selected_thread.get();
                        let target_desc = ui_obs.chats.orchestration.target.with(|t| match t {
                            None => "none".to_owned(),
                            Some(InspectorTarget::Swarm {
                                thread_id,
                                swarm_id,
                                ..
                            }) => format!("swarm:{thread_id}:{swarm_id}"),
                            Some(InspectorTarget::Subagent {
                                thread_id, run_id, ..
                            }) => format!("subagent:{thread_id}:{run_id}"),
                        });
                        let entry_ids: Vec<String> = ui_obs.snapshot.with(|s| {
                            ui_obs.chats.orchestration.swarm_list.with(|l| {
                                collect_session_orchestration_entries(s, Some(&tid), l)
                                    .into_iter()
                                    .map(|e| e.stable_id().to_owned())
                                    .collect()
                            })
                        });
                        text(format!(
                            "WBSTATE|tab={tab:?}|open={is_open}|pinned={pinned}|tid={tid}|target={target_desc}|entries={}",
                            entry_ids.join(",")
                        ))
                    })),
            )
            .child(workbench_sidebar::workbench_panel(ui))
    }

    let wb_log = RecordedRpcLog::default();
    PROBE_LOG.with(|cell| *cell.borrow_mut() = Some(wb_log.clone()));
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
        440.0,
        900.0,
        NOW_MS,
        &Root::new::<LiveWorkbenchProbe>(|| LiveWorkbenchProbeProps {}),
    )
    .into_parts();
    let _clock = clock.enter();

    let read_wb = |m: &SimMountedTree| -> String {
        m.all_texts()
            .into_iter()
            .find(|t| t.starts_with("WBSTATE|"))
            .unwrap_or_default()
    };

    // Step 1: Thread A (AGY native Swarm) -> Swarm tab visible, ONLY Thread A's swarm listed & selected
    let st_a = read_wb(&mounted);
    let vis_a = mounted.all_visible_texts();
    ensure!(
        vis_a.iter().any(|t| t == "Swarm")
            && st_a.contains("tab=Swarm|")
            && st_a.contains("open=true|")
            && st_a.contains("pinned=true|")
            && st_a.contains("target=swarm:thread:bot:main:swarm-1|")
            && st_a.contains("entries=swarm-1"),
        "Thread A live workbench must show Swarm tab and select ONLY swarm-1: state={st_a} visible={vis_a:?}"
    );

    // Step 2: Switch to Thread B (PI_THREAD_ID, empty) while swarm_pinned == true -> tab HIDDEN, target cleared, zero swarms!
    mounted.press_label(&mut core, &clock, "wb:switch-thread-b")?;
    let st_b = read_wb(&mounted);
    let vis_b = mounted.all_visible_texts();
    ensure!(
        !vis_b.iter().any(|t| t == "Swarm")
            && st_b.contains("tab=Board|")
            && st_b.contains("open=true|")
            && st_b.contains("pinned=true|")
            && st_b.contains("target=none|")
            && st_b.ends_with("entries="),
        "switching to empty Thread B must hide Swarm tab, clear target, fallback to Board, and list ZERO swarms even when swarm_pinned=true: state={st_b} visible={vis_b:?}"
    );

    // Step 3a: Switch to Thread C (Codex 2 standalone subagents) while still on Board tab -> Swarm tab + badge "2" appear automatically in DOM!
    mounted.press_label(&mut core, &clock, "wb:switch-thread-c")?;
    let st_c_tab = read_wb(&mounted);
    let vis_c_tab = mounted.all_visible_texts();
    ensure!(
        st_c_tab.contains("tab=Board|")
            && vis_c_tab.iter().any(|t| t == "Swarm")
            && vis_c_tab.iter().any(|t| t == "2"),
        "switching to Codex Thread C must immediately surface Swarm tab with subagent badge '2' while on Board: state={st_c_tab} visible={vis_c_tab:?}"
    );

    // Step 3b: Click the visible 'Swarm' tab -> auto-selects active/latest Codex subagent and renders 'Codex Verifier' (zero Thread A swarm / Swarm Worker leak)!
    mounted.press_text_exact(&mut core, &clock, "Swarm")?;
    let st_c = read_wb(&mounted);
    let vis_c = mounted.all_visible_texts();
    ensure!(
        vis_c.iter().any(|t| t == "Swarm")
            && vis_c.iter().any(|t| t == "2")
            && vis_c.iter().any(|t| t.contains("Codex Verifier"))
            && !vis_c.iter().any(|t| t.contains("Subagent & Swarm Design"))
            && !vis_c.iter().any(|t| t.contains("Swarm Worker"))
            && st_c.contains("tab=Swarm|")
            && st_c.contains("target=subagent:thread:bot:codex-bot:run-codex-sib-2|")
            && st_c.contains("entries=run-codex-sib-2,run-codex-sib-1")
            && !st_c.contains("run-swarm-worker-leak")
            && !st_c.contains("run-codex-nested-leaf"),
        "Thread C live workbench must render 'Codex Verifier', list both Codex siblings (excluding swarm workers & nested), and never leak Thread A's swarm: state={st_c} visible={vis_c:?}"
    );

    // Step 4: Switch back to Thread B -> clears Codex subagent target & hides Swarm tab; then mid-session swarm arrives -> tab appears!
    mounted.press_label(&mut core, &clock, "wb:switch-thread-b")?;
    let st_b2 = read_wb(&mounted);
    ensure!(
        st_b2.contains("tab=Board|")
            && st_b2.contains("target=none|")
            && !mounted.all_visible_texts().iter().any(|t| t == "Swarm"),
        "switching from Codex Thread C back to empty Thread B must clear subagent target & hide Swarm tab: {st_b2}"
    );
    let list_calls_before_mid = wb_log.count("swarm.list");
    mounted.press_label(&mut core, &clock, "wb:mid-session-swarm-b")?;
    let st_b_mid = read_wb(&mounted);
    let vis_b_mid = mounted.all_visible_texts();
    ensure!(
        vis_b_mid.iter().any(|t| t == "Swarm")
            && vis_b_mid.iter().any(|t| t == "1/2")
            && st_b_mid.contains("entries=swarm-b-mid")
            && wb_log.count("swarm.list") > list_calls_before_mid,
        "mid-session swarm arrival on Thread B must refresh and show Swarm tab with 1/2 badge: state={st_b_mid} visible={vis_b_mid:?}"
    );

    record_coverage_hit("subagent_swarm_ui.session_scoped_workbench_swarm_isolation");
    record_coverage_hit("subagent_swarm_ui.codex_multi_subagent_session_workbench");
    trace.mix_u64(0x5A01_0005);
    Ok(())
}

fn verify_transcript_chat_parity_projection_and_dom(trace: &mut EventTrace) -> Result<()> {
    // 1. AGY rich payload: user_input wrapper stripping, short + long system_message,
    //    planner_response (thinking + tool_call_details) + 1-to-1 generic pairing + failing exit_code,
    //    and merged consecutive assistant turn with final prose.
    let agy_items = vec![
        ChildTranscriptItem {
            sequence: 1,
            kind: "user_input".to_owned(),
            role: Some("user_explicit".to_owned()),
            text: Some(
                "<ADDITIONAL_METADATA>cwd=/sim</ADDITIONAL_METADATA>\n<USER_REQUEST>\nFix hover flicker\n</USER_REQUEST>\n<USER_SETTINGS_CHANGE>theme=dark</USER_SETTINGS_CHANGE>"
                    .to_owned(),
            ),
            created_at: NOW_MS - 60_000,
            ..Default::default()
        },
        ChildTranscriptItem {
            sequence: 2,
            kind: "system_message".to_owned(),
            role: Some("system".to_owned()),
            text: Some("Worker initialized".to_owned()),
            created_at: NOW_MS - 59_000,
            ..Default::default()
        },
        ChildTranscriptItem {
            sequence: 3,
            kind: "system_message".to_owned(),
            role: Some("system".to_owned()),
            text: Some(
                "# Task\nEliminate hover background flicker across Swarm Roster and Worker Transcript.\n\n## Rules\nKeep flat hierarchy and zero nested borders."
                    .to_owned(),
            ),
            created_at: NOW_MS - 58_000,
            ..Default::default()
        },
        ChildTranscriptItem {
            sequence: 4,
            kind: "planner_response".to_owned(),
            role: Some("model".to_owned()),
            text: None,
            payload: json!({
                "model": "claude-opus-4",
                "thinking": "Inspect inspector_roster.rs first to locate coarse dynamic.",
                "tool_calls": ["read_file", "run_command"],
                "tool_call_details": [
                    {"name": "read_file", "args": {"Path": "crates/ui/src/chats/orchestration/inspector_roster.rs"}},
                    {"name": "run_command", "args": {"CommandLine": "cargo check -p canban-ui", "toolSummary": "Check UI compilation"}}
                ]
            }),
            created_at: NOW_MS - 50_000,
            ..Default::default()
        },
        ChildTranscriptItem {
            sequence: 5,
            kind: "generic".to_owned(),
            role: Some("model".to_owned()),
            text: Some("RAW_GENERIC_STDOUT_HIDDEN_UNTIL_EXPANDED".to_owned()),
            payload: json!({"exit_code": 0}),
            created_at: NOW_MS - 49_000,
            ..Default::default()
        },
        ChildTranscriptItem {
            sequence: 6,
            kind: "generic".to_owned(),
            role: Some("model".to_owned()),
            text: Some("error[E0597]: borrowed value does not live long enough".to_owned()),
            payload: json!({"exit_code": 1}),
            created_at: NOW_MS - 48_000,
            ..Default::default()
        },
        ChildTranscriptItem {
            sequence: 7,
            kind: "planner_response".to_owned(),
            role: Some("model".to_owned()),
            text: Some("Swarm hover flicker resolved.".to_owned()),
            payload: json!({"model": "claude-opus-4"}),
            created_at: NOW_MS - 40_000,
            ..Default::default()
        },
    ];

    let msgs = project_transcript_to_messages("run-agy-1", SWARM_THREAD_ID, &agy_items, false);
    ensure!(
        msgs.len() == 4,
        "AGY transcript must project to 4 messages (user, short system, brief system, merged bot), got {}",
        msgs.len()
    );
    ensure!(
        msgs.iter().all(|m| m.id.starts_with("worker:run-agy-1:")),
        "all projected transcript message IDs must use worker:{{run_id}}: prefix"
    );
    ensure!(
        msgs[0].sender_kind == ChatSenderKind::User
            && matches!(
                msgs[0].parts.as_slice(),
                [ChatContentPart::Text { text }] if text == "Fix hover flicker"
            ),
        "AGY user_input must strip XML metadata and USER_REQUEST wrappers cleanly: {:?}",
        msgs[0].parts
    );
    ensure!(
        msgs[1].sender_kind == ChatSenderKind::System && msgs[1].client_request_key.is_none(),
        "short 1-line system_message must render as plain system notice"
    );
    ensure!(
        msgs[2].sender_kind == ChatSenderKind::System
            && msgs[2].client_request_key.as_deref() == Some("wf:worker:brief"),
        "long system_message must carry wf:worker:brief collapsible marker"
    );
    ensure!(
        msgs[3].sender_kind == ChatSenderKind::Bot
            && msgs[3].status == ChatMessageStatus::Completed,
        "inactive AGY assistant turn must be Completed Bot message"
    );
    ensure!(
        msgs[3].parts.len() == 4,
        "merged assistant turn must contain Thinking + 2 ToolCalls + final Text, got {:?}",
        msgs[3].parts
    );
    ensure!(
        matches!(&msgs[3].parts[0], ChatContentPart::Thinking { text } if text.contains("inspector_roster.rs")),
        "payload.thinking must project to ChatContentPart::Thinking"
    );
    ensure!(
        matches!(
            &msgs[3].parts[1],
            ChatContentPart::ToolCall { id, name, status, output: Some(Value::String(out)), error: None, .. }
            if id == "run-agy-1:4:tc:0" && name == "read_file" && status == "completed" && out == "RAW_GENERIC_STDOUT_HIDDEN_UNTIL_EXPANDED"
        ),
        "first tool call must pair 1-to-1 with first generic step: {:?}",
        msgs[3].parts[1]
    );
    ensure!(
        matches!(
            &msgs[3].parts[2],
            ChatContentPart::ToolCall { id, name, status, output: Some(Value::String(out)), error: Some(err), .. }
            if id == "run-agy-1:4:tc:1" && name == "run_command" && status == "failed" && out.contains("E0597") && err == "Exit code 1"
        ),
        "second tool call must pair 1-to-1 with failing generic step: {:?}",
        msgs[3].parts[2]
    );
    ensure!(
        matches!(&msgs[3].parts[3], ChatContentPart::Text { text } if text == "Swarm hover flicker resolved."),
        "final planner_response prose must follow grouped tools: {:?}",
        msgs[3].parts[3]
    );

    // 1b. Unclosed or mid-prose XML tag mentions must NOT delete user text to EOF (MINOR #5),
    //     and single-line system notices > 60 chars must collapse via wf:worker:brief (MINOR #6).
    let unclosed_res = orchestration::strip_agy_user_input_wrappers(
        "Please fix `<ADDITIONAL_METADATA>` handling and keep trailing text intact.",
    );
    ensure!(
        unclosed_res
            == "Please fix `<ADDITIONAL_METADATA>` handling and keep trailing text intact.",
        "unclosed/mid-prose XML mention must never truncate user text: {unclosed_res:?}"
    );
    let long_single_line_sys = project_transcript_to_messages(
        "run-sys-1",
        SWARM_THREAD_ID,
        &[ChildTranscriptItem {
            sequence: 1,
            kind: "system_message".to_owned(),
            role: Some("system".to_owned()),
            text: Some(
                "This single-line worker notice exceeds sixty characters and should collapse cleanly in narrow workbench."
                    .to_owned(),
            ),
            created_at: NOW_MS - 1_000,
            ..Default::default()
        }],
        false,
    );
    ensure!(
        long_single_line_sys.len() == 1
            && long_single_line_sys[0].client_request_key.as_deref() == Some("wf:worker:brief"),
        "single-line system_message > 60 chars must use collapsible wf:worker:brief"
    );

    // 2. Legacy `tool_calls` string array fallback + active streaming unpaired trailing tool call
    let legacy_active_items = vec![
        ChildTranscriptItem {
            sequence: 10,
            kind: "planner_response".to_owned(),
            role: Some("model".to_owned()),
            payload: json!({
                "tool_calls": ["grep", "edit_file"]
            }),
            created_at: NOW_MS - 10_000,
            ..Default::default()
        },
        ChildTranscriptItem {
            sequence: 11,
            kind: "generic".to_owned(),
            role: Some("model".to_owned()),
            text: Some("crates/ui/src/chats/view.rs:2835".to_owned()),
            created_at: NOW_MS - 9_000,
            ..Default::default()
        },
    ];
    let active_msgs =
        project_transcript_to_messages("run-agy-2", SWARM_THREAD_ID, &legacy_active_items, true);
    ensure!(
        active_msgs.len() == 1
            && active_msgs[0].status == ChatMessageStatus::Streaming
            && matches!(
                &active_msgs[0].parts[0],
                ChatContentPart::ToolCall { name, status, output: Some(_), .. }
                if name == "grep" && status == "completed"
            )
            && matches!(
                &active_msgs[0].parts[1],
                ChatContentPart::ToolCall { name, status, output: None, .. }
                if name == "edit_file" && status == "running"
            ),
        "legacy tool_calls fallback + active unpaired trailing tool call must stream with status=running: {:?}",
        active_msgs
    );
    let inactive_msgs =
        project_transcript_to_messages("run-agy-2", SWARM_THREAD_ID, &legacy_active_items, false);
    ensure!(
        inactive_msgs[0].status == ChatMessageStatus::Completed
            && matches!(
                &inactive_msgs[0].parts[1],
                ChatContentPart::ToolCall { status, .. } if status == "completed"
            ),
        "inactive run must not leave trailing unpaired tool call stuck in running state"
    );

    // 3. Orphan/unpaired `generic` item (e.g. pagination cut off preceding planner_response)
    let orphan_items = vec![ChildTranscriptItem {
        sequence: 20,
        kind: "generic".to_owned(),
        role: Some("model".to_owned()),
        text: Some("ORPHAN_GENERIC_STDOUT_HIDDEN".to_owned()),
        created_at: NOW_MS - 5_000,
        ..Default::default()
    }];
    let orphan_msgs =
        project_transcript_to_messages("run-agy-3", SWARM_THREAD_ID, &orphan_items, false);
    ensure!(
        orphan_msgs.len() == 1
            && matches!(
                orphan_msgs[0].parts.as_slice(),
                [ChatContentPart::ToolCall { name, output: Some(Value::String(out)), .. }]
                if name == "output" && out == "ORPHAN_GENERIC_STDOUT_HIDDEN"
            ),
        "orphan generic step must project to collapsible ToolCall, never raw Text prose: {:?}",
        orphan_msgs
    );

    // 4. Codex transcript items
    let codex_items = vec![
        ChildTranscriptItem {
            sequence: 1,
            kind: "user_message".to_owned(),
            role: Some("user".to_owned()),
            text: Some("Audit ACP schema".to_owned()),
            created_at: NOW_MS - 30_000,
            ..Default::default()
        },
        ChildTranscriptItem {
            sequence: 2,
            kind: "reasoning".to_owned(),
            role: Some("assistant".to_owned()),
            text: Some("Check codex_app_server.rs normalization.".to_owned()),
            created_at: NOW_MS - 29_000,
            ..Default::default()
        },
        ChildTranscriptItem {
            sequence: 3,
            kind: "command_execution".to_owned(),
            name: Some("rg -n ChildTranscriptItem crates/acp".to_owned()),
            status: Some("completed".to_owned()),
            text: Some("crates/acp/src/codex_app_server.rs:2702".to_owned()),
            detail: Some("rg -n ChildTranscriptItem crates/acp".to_owned()),
            payload: json!({"command": "rg -n ChildTranscriptItem crates/acp", "cwd": "/sim"}),
            created_at: NOW_MS - 28_000,
            ..Default::default()
        },
        ChildTranscriptItem {
            sequence: 4,
            kind: "file_change".to_owned(),
            name: Some("fileChange".to_owned()),
            status: Some("completed".to_owned()),
            detail: Some("crates/ui/src/chats/orchestration/model.rs".to_owned()),
            created_at: NOW_MS - 27_000,
            ..Default::default()
        },
        ChildTranscriptItem {
            sequence: 5,
            kind: "plan".to_owned(),
            role: Some("assistant".to_owned()),
            payload: json!({
                "steps": [
                    {"label": "Normalize Codex items", "status": "completed"},
                    {"label": "Verify DOM rendering", "status": "running"}
                ]
            }),
            created_at: NOW_MS - 26_000,
            ..Default::default()
        },
        ChildTranscriptItem {
            sequence: 6,
            kind: "agent_message".to_owned(),
            role: Some("assistant".to_owned()),
            text: Some("Audit complete.".to_owned()),
            created_at: NOW_MS - 25_000,
            ..Default::default()
        },
    ];
    let codex_msgs =
        project_transcript_to_messages("run-codex-9", CODEX_THREAD_ID, &codex_items, false);
    ensure!(
        codex_msgs.len() == 2
            && codex_msgs[0].sender_kind == ChatSenderKind::User
            && codex_msgs[1].sender_kind == ChatSenderKind::Bot
            && codex_msgs[1].parts.len() == 5
            && matches!(&codex_msgs[1].parts[0], ChatContentPart::Thinking { .. })
            && matches!(
                &codex_msgs[1].parts[1],
                ChatContentPart::ToolCall { name, arguments, output: Some(_), .. }
                if name == "command_execution" && arguments["command"] == "rg -n ChildTranscriptItem crates/acp"
            )
            && matches!(
                &codex_msgs[1].parts[2],
                ChatContentPart::ToolCall { name, arguments, .. }
                if name == "file_change" && arguments["path"] == "crates/ui/src/chats/orchestration/model.rs"
            )
            && matches!(&codex_msgs[1].parts[3], ChatContentPart::Plan { steps } if steps.len() == 2)
            && matches!(&codex_msgs[1].parts[4], ChatContentPart::Text { text } if text == "Audit complete."),
        "Codex transcript items must project cleanly into Thinking/ToolCall/Plan/Text: {:?}",
        codex_msgs
    );

    // 5. Rendered Desktop Worker Transcript DOM verification:
    //    GENERIC stdout must NOT dump as raw top-level prose, and tool calls must group cleanly!
    let mut dom_items = vec![ChildTranscriptItem {
        sequence: 0,
        kind: "generic".to_owned(),
        role: Some("model".to_owned()),
        text: Some("ORPHAN_GENERIC_STDOUT_HIDDEN".to_owned()),
        created_at: NOW_MS - 65_000,
        ..Default::default()
    }];
    dom_items.extend(agy_items);

    #[derive(Clone, PartialEq, Props)]
    struct TranscriptDomProbeProps {
        #[prop(default)]
        items: Prop<crate::ui_probe::SimPropHandle<Vec<ChildTranscriptItem>>>,
    }

    #[component]
    fn TranscriptDomProbe(props: TranscriptDomProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let items_vec = props.items.get_untracked().lock().clone();
        let ui = Ui::with_clock(|| NOW_MS);
        ui.snapshot.set(build_snapshot());
        ui.snapshot_ready.set(true);
        ui.chats.acp_runtimes.set(build_runtimes_state());
        ui.chats.selected_thread.set(SWARM_THREAD_ID.to_owned());
        ui.set_rpc_dispatcher(
            Arc::new(DeterministicIdGen::new(0x5A02)),
            move |method, _params, _project| {
                let resp = match method {
                    "swarm.get" => Ok(json!({
                        "swarm": SwarmGroupRecord {
                            id: "swarm-tx-dom".to_owned(),
                            thread_id: SWARM_THREAD_ID.to_owned(),
                            message_id: "msg-1".to_owned(),
                            provider_swarm_ref: "agy-tx-dom".to_owned(),
                            title: "Transcript Parity Swarm".to_owned(),
                            status: SwarmStatus::Completed,
                            plan_steps: vec![],
                            board_head_seq: 0,
                            started_at: NOW_MS - 70_000,
                            finished_at: Some(NOW_MS - 1_000),
                            updated_at: NOW_MS - 1_000,
                        },
                        "roster": [AgentRunRecord {
                            id: "run-tx-dom".to_owned(),
                            thread_id: SWARM_THREAD_ID.to_owned(),
                            message_id: "msg-1".to_owned(),
                            swarm_id: Some("swarm-tx-dom".to_owned()),
                            provider_run_key: "ui-worker".to_owned(),
                            origin: AgentRunOrigin::SwarmWorker,
                            role: "UI Worker".to_owned(),
                            roster_name: Some("ui-worker".to_owned()),
                            model: Some("claude-opus-4".to_owned()),
                            status: AgentRunStatus::Completed,
                            depth: 1,
                            step_count: 3,
                            has_transcript: true,
                            visibility_tier: SubagentVisibilityTier::FullTranscript,
                            started_at: NOW_MS - 70_000,
                            finished_at: Some(NOW_MS - 1_000),
                            updated_at: NOW_MS - 1_000,
                            ..Default::default()
                        }],
                        "plan_steps": [],
                        "board_head_seq": 0,
                    })),
                    "swarm.list" => Ok(json!({ "swarms": [] })),
                    "agent.runs.list" => Ok(json!({ "runs": [] })),
                    "agent.run.transcript" => Ok(json!({
                        "run": AgentRunRecord {
                            id: "run-tx-dom".to_owned(),
                            thread_id: SWARM_THREAD_ID.to_owned(),
                            message_id: "msg-1".to_owned(),
                            swarm_id: Some("swarm-tx-dom".to_owned()),
                            provider_run_key: "ui-worker".to_owned(),
                            origin: AgentRunOrigin::SwarmWorker,
                            role: "UI Worker".to_owned(),
                            roster_name: Some("ui-worker".to_owned()),
                            model: Some("claude-opus-4".to_owned()),
                            status: AgentRunStatus::Completed,
                            depth: 1,
                            step_count: 3,
                            has_transcript: true,
                            visibility_tier: SubagentVisibilityTier::FullTranscript,
                            started_at: NOW_MS - 70_000,
                            finished_at: Some(NOW_MS - 1_000),
                            updated_at: NOW_MS - 1_000,
                            ..Default::default()
                        },
                        "items": items_vec.clone(),
                        "has_more": false,
                        "source": "agy_jsonl",
                    })),
                    other => Err(anyhow::anyhow!(
                        "unexpected RPC in TranscriptDomProbe: {other}"
                    )),
                };
                Box::pin(async move { resp })
            },
        );
        open_swarm_inspector(
            ui,
            SWARM_THREAD_ID.to_owned(),
            "swarm-tx-dom".to_owned(),
            "Transcript Parity Swarm".to_owned(),
            InspectorTab::Transcript,
            Some("run-tx-dom".to_owned()),
        );
        view()
            .w(px(460.))
            .h(px(900.))
            .child(orchestration::render_inspector_pane(ui))
    }

    let items_handle = crate::ui_probe::SimPropHandle::new(dom_items);
    let handle_clone = items_handle.clone();
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
        460.0,
        900.0,
        NOW_MS,
        &Root::new::<TranscriptDomProbe>(move || TranscriptDomProbeProps {
            items: handle_clone.clone().into(),
        }),
    )
    .into_parts();
    let _clock = clock.enter();

    let vis = mounted.all_visible_texts();
    ensure!(
        vis.iter().any(|t| t.contains("Fix hover flicker"))
            && !vis.iter().any(|t| t.contains("ADDITIONAL_METADATA"))
            && !vis.iter().any(|t| t.contains("USER_REQUEST")),
        "rendered Worker Transcript must show clean user prompt without XML wrappers: {vis:?}"
    );
    ensure!(
        vis.iter().any(|t| t.starts_with("Brief")) && vis.iter().any(|t| t == "Prompt ▸"),
        "rendered Worker Transcript must collapse long system brief cleanly: {vis:?}"
    );
    ensure!(
        !vis.iter()
            .any(|t| t.contains("RAW_GENERIC_STDOUT_HIDDEN_UNTIL_EXPANDED"))
            && !vis
                .iter()
                .any(|t| t.contains("ORPHAN_GENERIC_STDOUT_HIDDEN")),
        "rendered Worker Transcript must NEVER dump GENERIC stdout as top-level prose: {vis:?}"
    );
    ensure!(
        vis.iter().any(|t| t == "Ran 1 tool") && vis.iter().any(|t| t == "Ran 2 tools (1 failed)"),
        "rendered Worker Transcript must group tool calls into collapsed chat tool groups: {vis:?}"
    );
    ensure!(
        vis.iter()
            .any(|t| t.contains("Swarm hover flicker resolved.")),
        "rendered Worker Transcript must render final Markdown prose: {vis:?}"
    );

    // Expanding the collapsed tool group reveals individual tool names & AGY PascalCase inline path/command summaries!
    mounted.press_text_exact(&mut core, &clock, "Ran 2 tools (1 failed)")?;
    let expanded_vis = mounted.all_visible_texts();
    ensure!(
        expanded_vis.iter().any(|t| t == "Read file")
            && expanded_vis.iter().any(|t| t == "Run command")
            && expanded_vis
                .iter()
                .any(|t| t.contains("crates/ui/src/chats/orchestration/inspector_roster.rs"))
            && expanded_vis
                .iter()
                .any(|t| t.contains("Check UI compilation")),
        "expanding Worker Transcript tool group must reveal grouped tool rows AND AGY PascalCase inline summaries: {expanded_vis:?}"
    );

    trace.mix_u64(0x5A01_0006);
    Ok(())
}

fn verify_ui_parity_and_approval_regressions(trace: &mut EventTrace) -> Result<()> {
    // 1. Historical ActionCards with live == None and terminal statuses
    //    ("declined", "completed", "allowed", "accepted") must render collapsed with NO Approve/Deny buttons.
    #[component]
    fn TerminalActionCardsProbe() -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let ui = Ui::with_clock(|| NOW_MS);
        ui.snapshot.set(build_snapshot());
        ui.snapshot_ready.set(true);

        let make_card = |id: &str, title: &str, status: &str| canban_types::ActionCard {
            action_id: id.to_owned(),
            kind: "permission".to_owned(),
            title: title.to_owned(),
            body: "policy requires approval for capability domain 'dispatch'".to_owned(),
            status: status.to_owned(),
            options: vec![
                canban_types::ActionCardOption {
                    id: "approve".to_owned(),
                    label: "Approve".to_owned(),
                    style: Some("primary".to_owned()),
                },
                canban_types::ActionCardOption {
                    id: "deny".to_owned(),
                    label: "Deny".to_owned(),
                    style: Some("danger".to_owned()),
                },
            ],
            payload: json!({}),
            resource_ref: None,
        };

        let mut col = view().w(px(460.)).h(px(600.)).gap_2();
        for (idx, status_str) in ["declined", "completed", "allowed", "accepted"]
            .iter()
            .enumerate()
        {
            let card = make_card(
                &format!("act-term-{idx}"),
                &format!("Action {status_str}"),
                status_str,
            );
            let density = if idx % 2 == 0 {
                chats::parts::ChatDensity::Desktop
            } else {
                chats::parts::ChatDensity::Mobile
            };
            col = col.child(chats::parts::render_action_card(
                ui,
                density,
                &card,
                None,
                None,
                std::rc::Rc::new(|_| {}),
            ));
        }
        col
    }

    {
        let (_core, mounted, _clock) = MountedProbeSession::mount_standard(
            460.0,
            600.0,
            NOW_MS,
            &Root::new::<TerminalActionCardsProbe>(|| ()),
        )
        .into_parts();

        let vis = mounted.all_visible_texts();
        ensure!(
            vis.iter().any(|t| t == "Denied") && vis.iter().any(|t| t == "Approved"),
            "historical terminal ActionCards must render collapsed Denied/Approved labels: {vis:?}"
        );
        ensure!(
            !vis.iter()
                .any(|t| matches!(t.as_str(), "Approve" | "Deny" | "Reject")),
            "historical terminal ActionCards with live == None must NEVER render Approve/Deny/Reject buttons: {vis:?}"
        );
    }

    // 2. Desktop Swarm Roster approval row with raw MCP tool name + internal policy reason
    //    must render clean "Create pull request" and suppress both raw tool name and policy reason.
    #[component]
    fn RosterApprovalProbe() -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let ui = Ui::with_clock(|| NOW_MS);
        let mut snap = build_snapshot();
        snap.pending_actions.push(
            serde_json::from_value(json!({
                "id": "pa-roster-pr",
                "kind": "mcp_approval",
                "title": "Permission required: mcp__canban__canban_pr_create",
                "status": "open",
                "thread_id": SWARM_THREAD_ID,
                "message_id": "msg-roster-1",
                "payload": {
                    "body": "policy requires approval for capability domain 'dispatch'",
                },
                "created_at": NOW_MS - 2_000,
                "host_offline": false,
            }))
            .expect("pending action fixture"),
        );
        ui.snapshot.set(snap);
        ui.snapshot_ready.set(true);
        ui.chats.acp_runtimes.set(build_runtimes_state());
        ui.chats.selected_thread.set(SWARM_THREAD_ID.to_owned());
        ui.set_rpc_dispatcher(
            Arc::new(DeterministicIdGen::new(0x5A03)),
            move |method, _params, _project| {
                let resp = match method {
                    "swarm.get" => Ok(json!({
                        "swarm": SwarmGroupRecord {
                            id: "swarm-roster-pr".to_owned(),
                            thread_id: SWARM_THREAD_ID.to_owned(),
                            message_id: "msg-roster-1".to_owned(),
                            provider_swarm_ref: "agy-roster-pr".to_owned(),
                            title: "PR Approval Swarm".to_owned(),
                            status: SwarmStatus::Active,
                            plan_steps: vec![],
                            board_head_seq: 0,
                            started_at: NOW_MS - 10_000,
                            finished_at: None,
                            updated_at: NOW_MS - 1_000,
                        },
                        "roster": [AgentRunRecord {
                            id: "run-pr-worker".to_owned(),
                            thread_id: SWARM_THREAD_ID.to_owned(),
                            message_id: "msg-roster-1".to_owned(),
                            swarm_id: Some("swarm-roster-pr".to_owned()),
                            provider_run_key: "pr-worker".to_owned(),
                            origin: AgentRunOrigin::SwarmWorker,
                            role: "PR Worker".to_owned(),
                            roster_name: Some("pr-worker".to_owned()),
                            status: AgentRunStatus::WaitingPermission,
                            pending_action_id: Some("pa-roster-pr".to_owned()),
                            depth: 1,
                            step_count: 1,
                            has_transcript: true,
                            visibility_tier: SubagentVisibilityTier::FullTranscript,
                            started_at: NOW_MS - 10_000,
                            updated_at: NOW_MS - 1_000,
                            ..Default::default()
                        }],
                        "plan_steps": [],
                        "board_head_seq": 0,
                    })),
                    "swarm.list" => Ok(json!({ "swarms": [] })),
                    "agent.runs.list" => Ok(json!({ "runs": [] })),
                    other => Err(anyhow::anyhow!(
                        "unexpected RPC in RosterApprovalProbe: {other}"
                    )),
                };
                Box::pin(async move { resp })
            },
        );
        open_swarm_inspector(
            ui,
            SWARM_THREAD_ID.to_owned(),
            "swarm-roster-pr".to_owned(),
            "PR Approval Swarm".to_owned(),
            InspectorTab::Roster,
            None,
        );
        view()
            .w(px(460.))
            .h(px(700.))
            .child(orchestration::render_inspector_pane(ui))
    }

    {
        let (_core, mounted, _clock) = MountedProbeSession::mount_standard(
            460.0,
            700.0,
            NOW_MS,
            &Root::new::<RosterApprovalProbe>(|| ()),
        )
        .into_parts();

        let vis = mounted.all_visible_texts();
        ensure!(
            vis.iter().any(|t| t == "Create pull request"),
            "Desktop Swarm Roster approval row must render cleaned title 'Create pull request': {vis:?}"
        );
        ensure!(
            !vis.iter().any(|t| {
                t.contains("mcp__canban__canban_pr_create")
                    || t.contains("Permission required:")
                    || t.contains("policy requires approval")
            }),
            "Desktop Swarm Roster approval row must NOT leak raw tool name or internal policy reason: {vis:?}"
        );
    }

    // 3. Mobile Card Embed must render project name, rich status ("Needs you"), and PR status pill.
    #[component]
    fn MobileCardEmbedProbe() -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let ui = Ui::with_clock(|| NOW_MS);
        let mut snap = build_snapshot();
        snap.projects.push(Project {
            id: "proj-alpha".to_owned(),
            name: "Alpha Project".to_owned(),
            directory: "/workspace/alpha".to_owned(),
            target_branch: Some("main".to_owned()),
            workflow: Default::default(),
            autopilot_card_cap: None,
            created_at: NOW_MS - 100_000,
            github: None,
            detected_github: None,
            github_disconnected: false,
            delivery_mode: Default::default(),
            agent_overrides: std::collections::BTreeMap::new(),
            tags: Vec::new(),
        });
        let mut card: Card = serde_json::from_value(json!({
            "id": "card-mobile-pr-1",
            "project_id": "proj-alpha",
            "number": 42,
            "title": "Ship Mobile Embed Parity",
            "body": "",
            "stage": "review",
            "attention": "Review PR before merge",
            "revision": 1,
            "created_at": NOW_MS - 50_000,
        }))
        .expect("card fixture");
        card.pull_request = Some(canban_types::GitHubPr {
            review_summary: String::new(),
            repository: "org/alpha".to_owned(),
            repository_id: 1,
            number: 88,
            url: "https://github.com/org/alpha/pull/88".to_owned(),
            state: "open".to_owned(),
            head: "deadbeef".to_owned(),
            head_branch: "feat/mobile-embed".to_owned(),
            base_branch: "main".to_owned(),
            merged: false,
            checks: "success".to_owned(),
            checks_summary: None,
            workspace: canban_types::WorkspaceBinding {
                directory: "/tmp/alpha".to_owned(),
                path: "/tmp/alpha-wt".to_owned(),
                branch: Some("feat/mobile-embed".to_owned()),
                base_commit: None,
                target_branch: Some("main".to_owned()),
            },
        });
        snap.cards.push(card);
        ui.snapshot.set(snap);
        ui.snapshot_ready.set(true);

        let embed = canban_types::RichEmbed {
            kind: "card".to_owned(),
            title: "Ship Mobile Embed Parity".to_owned(),
            subtitle: None,
            status: Some("review".to_owned()),
            fields: vec![],
            resource_ref: Some(canban_types::ResourceRef {
                kind: "card".to_owned(),
                id: "card-mobile-pr-1".to_owned(),
                scope_id: Some("proj-alpha".to_owned()),
            }),
            payload: json!({
                "card_id": "card-mobile-pr-1",
                "number": 42,
            }),
        };
        let live_info = chats::parts::resolve_card_embed_vm(ui, &embed, true);
        view()
            .w(px(390.))
            .h(px(200.))
            .child(chats::parts::render_card_embed(
                ui,
                chats::parts::ChatDensity::Mobile,
                live_info,
                true,
                || {},
            ))
    }

    {
        let (_core, mounted, _clock) = MountedProbeSession::mount_standard(
            390.0,
            200.0,
            NOW_MS,
            &Root::new::<MobileCardEmbedProbe>(|| ()),
        )
        .into_parts();

        let vis = mounted.all_visible_texts();
        ensure!(
            vis.iter().any(|t| t == "Alpha Project"),
            "Mobile Card Embed must render project_name 'Alpha Project': {vis:?}"
        );
        ensure!(
            vis.iter().any(|t| t == "Needs you"),
            "Mobile Card Embed must render rich status 'Needs you': {vis:?}"
        );
        ensure!(
            vis.iter().any(|t| t.contains("#88")),
            "Mobile Card Embed must render PR status pill for PR #88: {vis:?}"
        );
        ensure!(
            vis.iter().any(|t| t == "#42") && vis.iter().any(|t| t == "Ship Mobile Embed Parity"),
            "Mobile Card Embed must render card number and title: {vis:?}"
        );
    }

    record_coverage_hit("subagent_swarm_ui.ui_parity_and_approval_regressions");
    trace.mix_u64(0x5A01_0007);
    Ok(())
}

pub fn run(seed: u64) -> Result<u64> {
    let mut trace = EventTrace::new(seed, "subagent_swarm_ui");
    record_coverage_hit("sim.scenario.subagent_swarm_ui");
    verify_pure_rules(&mut trace)?;
    verify_desktop_full_swarm_and_inspector(&mut trace)?;
    verify_desktop_codex_claude_coarse_and_pi(&mut trace)?;
    verify_mobile_orchestration(&mut trace)?;
    verify_hardening_and_concurrency(&mut trace)?;
    verify_session_scoped_workbench_and_codex_subagents(&mut trace)?;
    verify_transcript_chat_parity_projection_and_dom(&mut trace)?;
    verify_ui_parity_and_approval_regressions(&mut trace)?;
    trace.mix_u64(seed);
    Ok(trace.digest())
}
