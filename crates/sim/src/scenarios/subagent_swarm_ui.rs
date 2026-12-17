//! Deterministic Simulation Testing scenario for Desktop Native + Mobile Subagent & Swarm UI:
//! verifies all 5 runtime tiers (Full Swarm, Codex rich subagent + control, Claude nested +
//! inline approval, Coarse zero-empty-chrome, `pi` zero-chrome), Desktop `reveal_split` Inspector
//! (Roster | Board | Transcript, upward pagination, unread board counter, narrow `OrchestrationDelta`
//! refresh without full `app.state` reload, mutual exclusivity with Bot Drawer & Workbench),
//! Mobile pushed `MobileRoute::Swarm` + `MobileSheet::AgentRun` Large Sheet, auto-collapse/pin
//! semantics, and Desktop/Mobile sidebar `active_orchestration` badge parity.

use super::mobile_ui::Mounted;
use crate::trace::{EventTrace, record_coverage_hit};
use anyhow::{Context, Result, ensure};
use canban_runtimes::{InteractiveControlCaps, RuntimeOrchestrationCaps};
use canban_types::{
    AgentRunOrigin, AgentRunRecord, AgentRunStatus, Bot, ChatContentPart, ChatMessage,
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
            self, InspectorTab, apply_orchestration_delta, board_unread_count,
            control_caps_for_run, format_subagent_group_header, format_subagent_steps_label,
            format_thread_orchestration_counter, is_subagent_group_expanded,
            is_subagent_row_expanded, is_swarm_anchor_expanded, open_subagent_inspector,
            open_swarm_inspector, pin_closed_key, pin_open_key, select_inspector_tab,
            should_render_orchestration_chrome, should_show_subagent_steps,
            should_show_transcript_action,
        },
        state::{AcpRuntimeEntry, AcpRuntimesState, ThreadMessagesState},
    },
    mobile::{self, MobileRoute, MobileSheet, MobileState},
    plan_backend_events,
    presenter::Ui,
    rail::{self, ThreadIndicator, resolve_thread_indicator},
};
use nsh_core::{ApproxTextEngine, Core, element::Root, geometry::size, prelude::*, time::Clock};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::{Duration, UNIX_EPOCH},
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
    snap.host_summaries.insert("local".to_owned(), host_summary);
    snap.projects.push(Project {
        id: "proj-1".to_owned(),
        name: "Canban".to_owned(),
        directory: "/workspace/canban".to_owned(),
        target_branch: Some("main".to_owned()),
        workflow: Default::default(),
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
                        } else {
                            "completed"
                        }
                        .to_owned(),
                        model: Some("gpt-5.4".to_owned()),
                        latest_activity: Some("Write sim fixture".to_owned()),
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

fn mock_orchestration_rpc(
    log: RecordedRpcLog,
    method: &'static str,
    params: Value,
) -> Result<Value> {
    log.record(method, params.clone());
    match method {
        "swarm.get" => {
            let swarm_id = params["swarm_id"].as_str().unwrap_or("swarm-1");
            let thread_id = params["thread_id"].as_str().unwrap_or(SWARM_THREAD_ID);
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
            let roster = vec![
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
                    has_transcript: true,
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
            ];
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
                model: Some("gpt-5.4".to_owned()),
                status: AgentRunStatus::Running,
                depth: 1,
                has_transcript: true,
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
        ) == ThreadIndicator::Thinking
            && format_thread_orchestration_counter(codex_thread.active_orchestration.as_ref())
                .as_deref()
                == Some("2"),
        "active subagent thread must show Thinking indicator + subagent count"
    );
    ensure!(
        resolve_thread_indicator(
            &snap,
            Some(gemini_thread),
            GEMINI_THREAD_ID,
            false,
            false,
            None
        ) == ThreadIndicator::Thinking
            && format_thread_orchestration_counter(gemini_thread.active_orchestration.as_ref())
                .as_deref()
                == Some("2/4"),
        "active swarm thread without permission wait must show Thinking + 2/4 counter"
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

    let snap = build_snapshot();
    let hosts = snap.host_summaries.values().cloned().collect();
    let tid = props.thread_id.get_untracked();
    let mode = props.mode.get_untracked();

    batch(move || {
        ui.runtime_clock.set(NOW_MS);
        ui.apply_hosts(hosts);
        ui.snapshot.set(snap);
        ui.chats.acp_runtimes.set(build_runtimes_state());
        ui.chats.selected_thread.set(tid.clone());
        ui.page.set("chats".to_owned());

        let msgs = match tid.as_str() {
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
                    error: String::new(),
                },
            );
        });
        if mode == "expand_codex" {
            ui.chats.expanded_tools.update(|set| {
                set.insert(pin_open_key("msg-codex-1:subagent:0:run-codex-1"));
            });
        }
    });

    let ui_open_swarm = ui;
    let ui_tab_board = ui;
    let ui_tab_roster = ui;
    let ui_tab_transcript = ui;
    let ui_delta = ui;
    let ui_open_subagent = ui;
    let ui_open_drawer = ui;
    let ui_steer_codex = ui;
    let ui_stop_codex = ui;

    view()
        .size_full()
        .flex_row()
        .child(
            view()
                .absolute()
                .label("probe:open-swarm")
                .on_press(move || {
                    open_swarm_inspector(
                        ui_open_swarm,
                        SWARM_THREAD_ID.to_owned(),
                        "swarm-1".to_owned(),
                        "Subagent & Swarm Design".to_owned(),
                        InspectorTab::Roster,
                        None,
                    );
                }),
        )
        .child(
            view()
                .absolute()
                .label("probe:tab-board")
                .on_press(move || {
                    select_inspector_tab(ui_tab_board, InspectorTab::Board);
                }),
        )
        .child(
            view()
                .absolute()
                .label("probe:tab-roster")
                .on_press(move || {
                    select_inspector_tab(ui_tab_roster, InspectorTab::Roster);
                }),
        )
        .child(
            view()
                .absolute()
                .label("probe:tab-transcript")
                .on_press(move || {
                    select_inspector_tab(ui_tab_transcript, InspectorTab::Transcript);
                }),
        )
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
                .label("probe:open-subagent")
                .on_press(move || {
                    open_subagent_inspector(
                        ui_open_subagent,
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
                .label("probe:open-drawer")
                .on_press(move || {
                    chats::state::open_drawer(ui_open_drawer, chats::state::DrawerTab::General);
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
        .child(
            view()
                .absolute()
                .label("probe:stop-codex")
                .on_press(move || {
                    orchestration::send_run_control(
                        ui_stop_codex,
                        CODEX_THREAD_ID.to_owned(),
                        "run-codex-1".to_owned(),
                        canban_types::AgentRunControlAction::Cancel,
                    );
                }),
        )
        .child(rail::sidebar(ui))
        .child(chats::screen(ui))
}

#[derive(Clone, PartialEq, Props)]
struct MobileOrchProbeProps {
    #[prop(default)]
    push_chat_thread: Prop<String>,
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

    let snap = build_snapshot();
    let hosts = snap.host_summaries.values().cloned().collect();
    let push_tid = props.push_chat_thread.get_untracked();
    batch(move || {
        ui.runtime_clock.set(NOW_MS);
        ui.apply_hosts(hosts);
        ui.snapshot.set(snap);
        ui.chats.acp_runtimes.set(build_runtimes_state());
        ui.chats.threads.update(|map| {
            map.insert(
                SWARM_THREAD_ID.to_owned(),
                ThreadMessagesState {
                    messages: vec![swarm_anchor_message("active", 1)],
                    loading: false,
                    initialized: true,
                    highwater_sequence: 1,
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
                    error: String::new(),
                },
            );
        });
    });

    if !push_tid.is_empty() {
        state.push_chat(push_tid);
    }

    let state_swarm = state;
    let state_sheet = state;
    let state_pop = state;
    let ui_swarm = ui;
    let ui_sheet = ui;

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .label("mprobe:push-swarm")
                .on_press(move || {
                    open_swarm_inspector(
                        ui_swarm,
                        SWARM_THREAD_ID.to_owned(),
                        "swarm-1".to_owned(),
                        "Subagent & Swarm Design".to_owned(),
                        InspectorTab::Roster,
                        None,
                    );
                    state_swarm.push_swarm(
                        SWARM_THREAD_ID.to_owned(),
                        "swarm-1".to_owned(),
                        "Subagent & Swarm Design".to_owned(),
                    );
                }),
        )
        .child(
            view()
                .absolute()
                .label("mprobe:open-sheet")
                .on_press(move || {
                    open_subagent_inspector(
                        ui_sheet,
                        CODEX_THREAD_ID.to_owned(),
                        "run-codex-1".to_owned(),
                        "Codebase Explorer".to_owned(),
                        Some("msg-codex-1".to_owned()),
                    );
                    state_sheet.open_sheet(MobileSheet::AgentRun {
                        thread_id: CODEX_THREAD_ID.to_owned(),
                        run_id: "run-codex-1".to_owned(),
                        role: "Codebase Explorer".to_owned(),
                    });
                }),
        )
        .child(view().absolute().label("mprobe:pop").on_press(move || {
            state_pop.pop();
        }))
        .child(mobile::screen(ui, state))
}

fn mount_desktop_probe(
    thread_id: &str,
    mode: &str,
    log: RecordedRpcLog,
) -> (Core<ApproxTextEngine>, Clock, Mounted) {
    PROBE_LOG.with(|cell| *cell.borrow_mut() = Some(log));
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(NOW_MS));
    let _enter = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(1360.0), px(900.0)));
    core.set_components(nsh_base::registry());
    let tid = thread_id.to_owned();
    let mode_owned = mode.to_owned();
    core.mount_root(&Root::new::<DesktopOrchProbe>(move || {
        DesktopOrchProbeProps {
            thread_id: tid.clone().into(),
            mode: mode_owned.clone().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock);
    (core, clock, mounted)
}

fn mount_mobile_probe(
    push_chat_thread: &str,
    log: RecordedRpcLog,
) -> (Core<ApproxTextEngine>, Clock, Mounted) {
    PROBE_LOG.with(|cell| *cell.borrow_mut() = Some(log));
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(NOW_MS));
    let _enter = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(390.0), px(844.0)));
    core.set_components(nsh_base::registry());
    let tid = push_chat_thread.to_owned();
    core.mount_root(&Root::new::<MobileOrchProbe>(move || {
        MobileOrchProbeProps {
            push_chat_thread: tid.clone().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock);
    (core, clock, mounted)
}

fn verify_desktop_full_swarm_and_inspector(trace: &mut EventTrace) -> Result<()> {
    let log = RecordedRpcLog::default();
    let (mut core, clock, mut mounted) = mount_desktop_probe(SWARM_THREAD_ID, "", log.clone());
    let _clock = clock.enter();

    let texts = mounted.all_texts();
    ensure!(
        texts
            .iter()
            .any(|t| t.contains("Swarm · Subagent & Swarm Design")),
        "inline SwarmAnchor title missing: {texts:?}"
    );
    ensure!(
        texts.iter().any(|t| t.contains("4/7 plan")),
        "inline SwarmAnchor plan progress missing"
    );
    ensure!(
        texts.iter().any(|t| t.contains("@arch-designer"))
            && texts.iter().any(|t| t.contains("@dst-auditor")),
        "inline SwarmAnchor roster preview missing"
    );
    ensure!(
        texts.iter().any(|t| t.contains("Board (7)")),
        "inline SwarmAnchor board preview missing"
    );
    ensure!(
        texts.iter().any(|t| t.contains("1 approval pending")),
        "inline SwarmAnchor attention banner missing"
    );
    ensure!(
        texts.iter().any(|t| t.contains("Inspect ↗")),
        "inline SwarmAnchor Inspect trigger missing"
    );
    // Sidebar badge parity on Desktop: Codex Bot ("2") & Gemini Bot ("2/4")
    ensure!(
        texts.iter().any(|t| t == "2") && texts.iter().any(|t| t == "2/4"),
        "Desktop sidebar active_orchestration mono counters missing: {texts:?}"
    );

    // Open Swarm Inspector via probe action (also validates mutual exclusivity)
    mounted.press_label(&mut core, &clock, "probe:open-swarm")?;
    ensure!(
        log.count("swarm.get") >= 1,
        "opening Swarm Inspector must call swarm.get"
    );
    let roster_texts = mounted.all_texts();
    ensure!(
        roster_texts.iter().any(|t| t.contains("WORKERS (3)")),
        "Inspector Roster tab must render WORKERS count: {roster_texts:?}"
    );
    ensure!(
        roster_texts.iter().any(|t| t.contains("PLAN (1/3)")),
        "Inspector Roster tab must render PLAN progress"
    );

    // Switch to Board tab -> fetches swarm.board.list
    mounted.press_label(&mut core, &clock, "probe:tab-board")?;
    ensure!(
        log.count("swarm.board.list") >= 1,
        "switching to Board tab must call swarm.board.list"
    );
    let board_texts = mounted.all_texts();
    ensure!(
        board_texts
            .iter()
            .any(|t| t.contains("Posted unified AgentRun")),
        "Board tab must render latest board message"
    );
    ensure!(
        board_texts.iter().any(|t| t.contains("↑ Load older")),
        "Board tab with has_more=true must expose upward pagination"
    );

    // Trigger upward pagination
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
            .all_texts()
            .iter()
            .any(|t| t.contains("Swarm initialized")),
        "older board messages must prepend into view"
    );

    // Switch back to Roster, emit OrchestrationDelta with board_head_seq=9 -> Board · 2 unread badge!
    mounted.press_label(&mut core, &clock, "probe:tab-roster")?;
    let board_calls_before = log.count("swarm.board.list");
    mounted.press_label(&mut core, &clock, "probe:emit-delta")?;
    ensure!(
        log.count("swarm.board.list") == board_calls_before,
        "OrchestrationDelta while on Roster tab must refresh ONLY Roster, not Board"
    );
    let unread_texts = mounted.all_texts();
    ensure!(
        unread_texts.iter().any(|t| t.contains("Board · 2")),
        "OrchestrationDelta board_head_seq=9 must show Board · 2 unread counter: {unread_texts:?}"
    );
    record_coverage_hit("subagent_swarm_ui.orchestration_delta_narrow_refresh");

    // Switching back to Board tab clears unread count and fetches after_seq=7
    mounted.press_label(&mut core, &clock, "probe:tab-board")?;
    let after_calls = log.calls_for("swarm.board.list");
    ensure!(
        after_calls
            .iter()
            .any(|p| p.get("after_seq").and_then(Value::as_u64) == Some(7)),
        "switching to Board tab with unread delta must fetch after_seq=7: {after_calls:?}"
    );

    // Switch to Transcript tab -> calls agent.run.transcript and renders nested child link
    mounted.press_label(&mut core, &clock, "probe:tab-transcript")?;
    ensure!(
        log.count("agent.run.transcript") >= 1,
        "Transcript tab must call agent.run.transcript"
    );
    let tx_texts = mounted.all_texts();
    ensure!(
        tx_texts
            .iter()
            .any(|t| t.contains("Nested · Schema Helper")),
        "Swarm Transcript tab must render nested depth>=2 child link: {tx_texts:?}"
    );

    // Mutual exclusivity: opening Bot Drawer closes Orchestration Inspector
    mounted.press_label(&mut core, &clock, "probe:open-drawer")?;
    let after_drawer = mounted.all_texts();
    ensure!(
        !after_drawer.iter().any(|t| t.contains("WORKERS (3)")),
        "opening Bot Drawer must close Orchestration Inspector"
    );

    trace.mix_u64(0x5A01_0001);
    record_coverage_hit("subagent_swarm_ui.full_swarm_desktop_inspector");
    Ok(())
}

fn verify_desktop_codex_claude_coarse_and_pi(trace: &mut EventTrace) -> Result<()> {
    // 1. Codex rich subagent + control + standalone Subagent Inspector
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
    mounted.press_label(&mut core, &clock, "probe:stop-codex")?;
    let ctrl_calls = codex_log.calls_for("agent.run.control");
    ensure!(
        ctrl_calls
            .iter()
            .any(|p| p["action"] == "steer" && p["text"] == "Focus on normalize.rs")
            && ctrl_calls.iter().any(|p| p["action"] == "cancel"),
        "Codex control actions must dispatch agent.run.control: {ctrl_calls:?}"
    );

    // Open standalone Subagent Inspector (no Roster/Board tabs!)
    mounted.press_label(&mut core, &clock, "probe:open-subagent")?;
    ensure!(
        codex_log.count("agent.runs.list") >= 1 && codex_log.count("agent.run.transcript") >= 1,
        "standalone Subagent Inspector must load agent.runs.list(include_nested) and transcript"
    );
    let sub_texts = mounted.all_texts();
    ensure!(
        sub_texts
            .iter()
            .any(|t| t.contains("Subagent · Codebase Explorer")),
        "standalone Subagent Inspector header missing"
    );
    ensure!(
        !sub_texts.iter().any(|t| t == "Roster" || t == "Board"),
        "standalone Subagent Inspector must omit Roster and Board tabs"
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
    mounted.press_text_contains(&mut core, &clock, "Approve")?;
    ensure!(
        claude_log.count("action.resolve") >= 1,
        "clicking inline Approve must call action.resolve"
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

    // 2. Mobile Swarm chat stream + pushed MobileRoute::Swarm + MobileSheet::AgentRun Large Sheet
    let mob_log = RecordedRpcLog::default();
    let (mut core, clock, mut mounted) = mount_mobile_probe(SWARM_THREAD_ID, mob_log.clone());
    let _clock = clock.enter();
    let chat_texts = mounted.all_texts();
    ensure!(
        chat_texts
            .iter()
            .any(|t| t.contains("Swarm · Subagent & Swarm Design")),
        "Mobile inline SwarmAnchor title missing: {chat_texts:?}"
    );
    ensure!(
        chat_texts.iter().any(|t| t.contains("Inspect ›")),
        "Mobile inline SwarmAnchor Inspect › missing"
    );

    // Push MobileRoute::Swarm
    mounted.press_label(&mut core, &clock, "mprobe:push-swarm")?;
    ensure!(
        mob_log.count("swarm.get") >= 1,
        "MobileRoute::Swarm must fetch swarm.get"
    );
    let swarm_page_texts = mounted.all_texts();
    ensure!(
        swarm_page_texts.iter().any(|t| t == "Roster")
            && swarm_page_texts.iter().any(|t| t == "Board")
            && swarm_page_texts.iter().any(|t| t == "Transcript"),
        "MobileRoute::Swarm must render Roster | Board | Transcript segmented control"
    );

    // Pop back to chat and open MobileSheet::AgentRun (Large Sheet)
    mounted.press_label(&mut core, &clock, "mprobe:pop")?;
    mounted.press_label(&mut core, &clock, "mprobe:open-sheet")?;
    ensure!(
        mob_log.count("agent.run.transcript") >= 1,
        "MobileSheet::AgentRun must fetch agent.run.transcript"
    );
    let sheet_texts = mounted.all_texts();
    ensure!(
        sheet_texts
            .iter()
            .any(|t| t.contains("Subagent · Codebase Explorer")),
        "MobileSheet::AgentRun header missing"
    );
    // Sanity check MobileRoute / MobileSheet variants directly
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

pub fn run(seed: u64) -> Result<u64> {
    let mut trace = EventTrace::new(seed, "subagent_swarm_ui");
    record_coverage_hit("sim.scenario.subagent_swarm_ui");
    verify_pure_rules(&mut trace)?;
    verify_desktop_full_swarm_and_inspector(&mut trace)?;
    verify_desktop_codex_claude_coarse_and_pi(&mut trace)?;
    verify_mobile_orchestration(&mut trace)?;
    trace.mix_u64(seed);
    Ok(trace.digest())
}
