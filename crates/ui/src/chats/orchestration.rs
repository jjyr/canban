//! Unified Subagent & Swarm Orchestration UI state, pure projection helpers,
//! narrow `OrchestrationDelta` refresh handling, and Desktop Native chat/inspector views.
//!
//! Design contract:
//! - Flat hierarchy, zero nested borders (`2px` left semantic rails + `1px` `BORDER` hairlines).
//! - Strictly English-only UI copy, zero explanatory prose or empty-feature disclaimers.
//! - Bounded inline summaries with on-demand paginated drill-down (`agent.runs.list`,
//!   `agent.run.transcript`, `swarm.get`, `swarm.board.list`, `agent.run.control`).
//! - Narrow `OrchestrationDelta` refreshes only the open Inspector's active tab without
//!   triggering full chat list or `app.state` reloads.

use super::state::{self, AcpRuntimesState};
use crate::backend::{
    AgentRunControlResponse, AgentRunTranscriptResponse, AgentRunsListResponse,
    SwarmBoardListResponse, SwarmGetResponse, agent_run_control_params,
    agent_run_transcript_params, agent_runs_list_params, swarm_board_list_params, swarm_get_params,
};
use crate::presenter::Ui;
use canban_runtimes::{
    InteractiveControlCaps, RuntimeOrchestrationCaps, SubagentSupport, SwarmSupport,
};
#[cfg(not(target_arch = "wasm32"))]
use canban_types::SwarmBoardPreview;
use canban_types::{
    AgentRunControlAction, AgentRunRecord, AgentRunStatus, ChatContentPart, ChildTranscriptItem,
    PendingAction, SubagentVisibilityTier, SwarmBoardMessageRecord, SwarmGroupRecord,
    SwarmPlanProgress, SwarmPlanStep, SwarmStatus, SwarmWorkerSummary, ThreadOrchestrationBadge,
};
use canban_ui_kit::tokens::*;
use nsh_core::prelude::*;
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[cfg(not(target_arch = "wasm32"))]
use canban_ui_kit::*;
#[cfg(not(target_arch = "wasm32"))]
use nsh_core::element::desktop::{MenuItem, popup_menu_at};

/// Maximum inline roster rows shown inside `SwarmAnchor` before `+N more`.
pub const MAX_INLINE_SWARM_VISIBLE_WORKERS: usize = 6;

/// Default page size for paginated `swarm.board.list` and `agent.run.transcript` RPCs.
pub const ORCHESTRATION_PAGE_LIMIT: usize = 50;

/// Default width (in points) for the Desktop Orchestration Inspector right pane (min 340pt).
pub const DEFAULT_INSPECTOR_LEFT_WIDTH: f32 = 400.0;

// ---------------------------------------------------------------------------
// State Model
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InspectorTab {
    #[default]
    Roster,
    Board,
    Transcript,
}

impl InspectorTab {
    pub fn index(self) -> usize {
        match self {
            Self::Roster => 0,
            Self::Board => 1,
            Self::Transcript => 2,
        }
    }

    pub fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::Board,
            2 => Self::Transcript,
            _ => Self::Roster,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InspectorTarget {
    Swarm {
        thread_id: String,
        swarm_id: String,
        title: String,
    },
    Subagent {
        thread_id: String,
        run_id: String,
        role: String,
        message_id: Option<String>,
    },
}

impl InspectorTarget {
    pub fn thread_id(&self) -> &str {
        match self {
            Self::Swarm { thread_id, .. } | Self::Subagent { thread_id, .. } => thread_id,
        }
    }

    pub fn is_swarm(&self) -> bool {
        matches!(self, Self::Swarm { .. })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SwarmInspectorData {
    pub thread_id: String,
    pub swarm_id: String,
    pub loading: bool,
    pub error: String,
    pub swarm: Option<SwarmGroupRecord>,
    pub roster: Vec<AgentRunRecord>,
    pub plan_steps: Vec<SwarmPlanStep>,
    pub board_head_seq: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardInspectorData {
    pub swarm_id: String,
    pub loading: bool,
    pub loading_older: bool,
    pub error: String,
    pub messages: Vec<SwarmBoardMessageRecord>,
    pub head_seq: u64,
    pub has_more: bool,
    pub last_seen_seq: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TranscriptInspectorData {
    pub thread_id: String,
    pub root_run_id: String,
    pub selected_run_id: String,
    pub loading: bool,
    pub loading_older: bool,
    pub error: String,
    pub run: Option<AgentRunRecord>,
    pub nested_runs: Vec<AgentRunRecord>,
    pub items: Vec<ChildTranscriptItem>,
    pub has_more: bool,
    pub source: String,
    pub target_thread_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SwarmListData {
    pub loading: bool,
    pub loaded_once: bool,
    pub swarms: Vec<SwarmGroupRecord>,
}

#[derive(Debug, Default, Deserialize)]
struct SwarmListRpcResponse {
    #[serde(default)]
    swarms: Vec<SwarmGroupRecord>,
}

#[derive(Clone, Copy)]
pub struct OrchestrationInspectorState {
    pub target: Signal<Option<InspectorTarget>>,
    pub tab: Signal<InspectorTab>,
    pub pane_width: Signal<f32>,
    pub swarm_list: Signal<SwarmListData>,
    pub swarm_data: Signal<SwarmInspectorData>,
    pub board_data: Signal<BoardInspectorData>,
    pub transcript_data: Signal<TranscriptInspectorData>,
    pub board_worker_filter: Signal<Option<String>>,
    pub swarm_steer_draft: Signal<String>,
    pub expanded_trace_items: Signal<BTreeSet<String>>,
    pub board_follow: Stored<bool>,
    pub transcript_follow: Stored<bool>,
    pub steer_draft: Signal<String>,
    pub control_busy: Signal<BTreeSet<String>>,
    pub control_error: Signal<String>,
    pub inline_steer_open: Signal<Option<String>>,
    pub inline_steer_draft: Signal<String>,
    pub delta_epoch: Signal<u64>,
    swarm_list_gen: Stored<u64>,
    swarm_gen: Stored<u64>,
    board_gen: Stored<u64>,
    nested_gen: Stored<u64>,
    transcript_gen: Stored<u64>,
}

impl Default for OrchestrationInspectorState {
    fn default() -> Self {
        Self::new()
    }
}

impl OrchestrationInspectorState {
    pub fn new() -> Self {
        Self {
            target: signal(None),
            tab: signal(InspectorTab::Board),
            pane_width: signal(DEFAULT_INSPECTOR_LEFT_WIDTH),
            swarm_list: signal(SwarmListData::default()),
            swarm_data: signal(SwarmInspectorData::default()),
            board_data: signal(BoardInspectorData::default()),
            transcript_data: signal(TranscriptInspectorData::default()),
            board_worker_filter: signal(None),
            swarm_steer_draft: signal(String::new()),
            expanded_trace_items: signal(BTreeSet::new()),
            board_follow: stored(true),
            transcript_follow: stored(true),
            steer_draft: signal(String::new()),
            control_busy: signal(BTreeSet::new()),
            control_error: signal(String::new()),
            inline_steer_open: signal(None),
            inline_steer_draft: signal(String::new()),
            delta_epoch: signal(0),
            swarm_list_gen: stored(0),
            swarm_gen: stored(0),
            board_gen: stored(0),
            nested_gen: stored(0),
            transcript_gen: stored(0),
        }
    }

    pub fn for_pane(self) -> Self {
        Self::new()
    }

    pub fn is_open(self) -> bool {
        self.target.with(Option::is_some)
    }

    pub fn is_open_untracked(self) -> bool {
        self.target.with_untracked(Option::is_some)
    }

    pub fn close(self) {
        self.bump_all_gens();
        batch(move || {
            let _ = self.target.try_set(None);
            let _ = self.control_error.try_set(String::new());
            let _ = self.inline_steer_open.try_set(None);
            let _ = self.board_worker_filter.try_set(None);
            let _ = self.swarm_steer_draft.try_set(String::new());
            let _ = self.expanded_trace_items.try_set(BTreeSet::new());
            let _ = self.swarm_data.try_set(SwarmInspectorData::default());
            let _ = self.board_data.try_set(BoardInspectorData::default());
            let _ = self
                .transcript_data
                .try_set(TranscriptInspectorData::default());
        });
        self.board_follow.replace(true);
        self.transcript_follow.replace(true);
    }

    fn bump_swarm_list_gen(self) -> u64 {
        let next = self.swarm_list_gen.with(|g| g.wrapping_add(1));
        self.swarm_list_gen.replace(next);
        next
    }

    fn bump_swarm_gen(self) -> u64 {
        let next = self.swarm_gen.with(|g| g.wrapping_add(1));
        self.swarm_gen.replace(next);
        next
    }

    fn bump_board_gen(self) -> u64 {
        let next = self.board_gen.with(|g| g.wrapping_add(1));
        self.board_gen.replace(next);
        next
    }

    fn bump_nested_gen(self) -> u64 {
        let next = self.nested_gen.with(|g| g.wrapping_add(1));
        self.nested_gen.replace(next);
        next
    }

    fn bump_transcript_gen(self) -> u64 {
        let next = self.transcript_gen.with(|g| g.wrapping_add(1));
        self.transcript_gen.replace(next);
        next
    }

    fn bump_all_gens(self) {
        let _ = self.bump_swarm_gen();
        let _ = self.bump_board_gen();
        let _ = self.bump_nested_gen();
        let _ = self.bump_transcript_gen();
    }
}

// ---------------------------------------------------------------------------
// Pure Visual Semantics & State-Transition Helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentRunVisualState {
    Running,
    Waiting,
    WaitingPermission,
    Completed,
    Failed,
    Stopped,
    Delegated,
    Cancelled,
}

pub fn classify_agent_run_status(status: &str) -> AgentRunVisualState {
    classify_agent_run_enum(AgentRunStatus::from_str_lossy(status))
}

pub fn classify_agent_run_enum(status: AgentRunStatus) -> AgentRunVisualState {
    match status {
        AgentRunStatus::PendingInit | AgentRunStatus::Running => AgentRunVisualState::Running,
        AgentRunStatus::Waiting => AgentRunVisualState::Waiting,
        AgentRunStatus::WaitingPermission => AgentRunVisualState::WaitingPermission,
        AgentRunStatus::Completed => AgentRunVisualState::Completed,
        AgentRunStatus::Failed => AgentRunVisualState::Failed,
        AgentRunStatus::Stopped => AgentRunVisualState::Stopped,
        AgentRunStatus::Delegated => AgentRunVisualState::Delegated,
        AgentRunStatus::Cancelled => AgentRunVisualState::Cancelled,
    }
}

pub fn agent_run_rail_color(state: AgentRunVisualState) -> ThemeColor {
    match state {
        AgentRunVisualState::Running => ACCENT,
        AgentRunVisualState::WaitingPermission => ATTENTION,
        AgentRunVisualState::Failed => DANGER,
        AgentRunVisualState::Completed
        | AgentRunVisualState::Waiting
        | AgentRunVisualState::Stopped
        | AgentRunVisualState::Delegated
        | AgentRunVisualState::Cancelled => BORDER,
    }
}

pub fn agent_run_glyph(state: AgentRunVisualState) -> (&'static str, ThemeColor) {
    match state {
        AgentRunVisualState::Running => ("●", ACCENT),
        AgentRunVisualState::Waiting => ("◌", MUTED),
        AgentRunVisualState::WaitingPermission => ("◉", ATTENTION),
        AgentRunVisualState::Completed => ("✓", SUCCESS),
        AgentRunVisualState::Failed => ("×", DANGER),
        AgentRunVisualState::Stopped => ("‖", MUTED),
        AgentRunVisualState::Delegated => ("→", MUTED),
        AgentRunVisualState::Cancelled => ("–", MUTED),
    }
}

pub fn agent_run_status_label(state: AgentRunVisualState) -> &'static str {
    match state {
        AgentRunVisualState::Running => "Running",
        AgentRunVisualState::Waiting => "Waiting",
        AgentRunVisualState::WaitingPermission => "Approval",
        AgentRunVisualState::Completed => "Done",
        AgentRunVisualState::Failed => "Failed",
        AgentRunVisualState::Stopped => "Stopped",
        AgentRunVisualState::Delegated => "Delegated",
        AgentRunVisualState::Cancelled => "Cancelled",
    }
}

pub fn swarm_rail_color(status: SwarmStatus, attention_count: u16) -> ThemeColor {
    if attention_count > 0 || status == SwarmStatus::Failed {
        ATTENTION
    } else {
        match status {
            SwarmStatus::Active => ACCENT,
            SwarmStatus::Waiting => BORDER,
            SwarmStatus::Completed => SUCCESS,
            SwarmStatus::Failed => ATTENTION,
            SwarmStatus::Cancelled => BORDER,
        }
    }
}

pub fn swarm_status_label(status: SwarmStatus) -> &'static str {
    match status {
        SwarmStatus::Active => "ACTIVE",
        SwarmStatus::Waiting => "WAITING",
        SwarmStatus::Completed => "COMPLETED",
        SwarmStatus::Failed => "FAILED",
        SwarmStatus::Cancelled => "CANCELLED",
    }
}

pub fn truncate_inline(raw: &str, max_chars: usize) -> String {
    let compact = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= max_chars {
        compact
    } else {
        let prefix: String = compact.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

/// Pure plan progress computation matching backend `compute_plan_progress`
/// (counts `completed`, `done`, and `skipped` steps toward completion).
pub fn compute_swarm_plan_progress(steps: &[SwarmPlanStep]) -> Option<SwarmPlanProgress> {
    if steps.is_empty() {
        return None;
    }
    let total = steps.len().min(u16::MAX as usize) as u16;
    let done = steps
        .iter()
        .filter(|s| {
            matches!(
                s.status.trim().to_ascii_lowercase().as_str(),
                "completed" | "done" | "skipped"
            )
        })
        .count()
        .min(u16::MAX as usize) as u16;
    Some(SwarmPlanProgress { done, total })
}

pub fn plan_step_glyph_and_color(status: &str) -> (&'static str, ThemeColor) {
    match status.trim().to_ascii_lowercase().as_str() {
        "done" | "completed" => ("✓", SUCCESS),
        "running" | "in_progress" => ("●", ACCENT),
        "failed" | "error" => ("!", DANGER),
        "skipped" => ("–", MUTED),
        _ => ("○", MUTED),
    }
}

pub fn normalize_handle(raw: &str) -> String {
    raw.trim().trim_start_matches('@').to_ascii_lowercase()
}

pub fn board_message_is_done(msg: &SwarmBoardMessageRecord) -> bool {
    let kind = msg.kind.trim().to_ascii_lowercase();
    if matches!(kind.as_str(), "done" | "completed" | "result") {
        return true;
    }
    let lower = msg.text.to_ascii_lowercase();
    lower.starts_with("[done]") || lower.contains(" [done]") || lower.contains("\n[done]")
}

pub fn board_message_is_attention(msg: &SwarmBoardMessageRecord) -> bool {
    let kind = msg.kind.trim().to_ascii_lowercase();
    if matches!(
        kind.as_str(),
        "error" | "approval" | "alert" | "warning" | "blocked" | "failed"
    ) {
        return true;
    }
    let lower = msg.text.to_ascii_lowercase();
    lower.contains("[error]") || lower.contains("[blocked]") || lower.contains("[approval]")
}

pub fn board_message_is_coordinator_or_all(msg: &SwarmBoardMessageRecord) -> bool {
    if normalize_handle(&msg.sender) == "coordinator" {
        return true;
    }
    msg.mentions
        .iter()
        .any(|m| matches!(normalize_handle(m).as_str(), "coordinator" | "all"))
}

pub fn board_message_rail_color(msg: &SwarmBoardMessageRecord) -> ThemeColor {
    if board_message_is_attention(msg) {
        ATTENTION
    } else if board_message_is_done(msg) {
        SUCCESS
    } else if board_message_is_coordinator_or_all(msg) {
        ACCENT
    } else {
        BORDER
    }
}

pub fn board_message_matches_worker_filter(
    msg: &SwarmBoardMessageRecord,
    filter: Option<&str>,
) -> bool {
    let Some(f) = filter.map(normalize_handle).filter(|s| !s.is_empty()) else {
        return true;
    };
    normalize_handle(&msg.sender) == f || msg.mentions.iter().any(|m| normalize_handle(m) == f)
}

// ---------------------------------------------------------------------------
// Pin-Aware Expand / Collapse Defaults (#8 Section 3A)
// ---------------------------------------------------------------------------

pub fn pin_open_key(base_key: &str) -> String {
    format!("{base_key}:pin-open")
}

pub fn pin_closed_key(base_key: &str) -> String {
    format!("{base_key}:pin-closed")
}

/// Single subagent row expansion:
/// - Manual pin in `expanded_keys` always wins (never overridden by auto-collapse).
/// - Otherwise auto-expanded on `WaitingPermission` or `Failed`, collapsed on `Running`/`Waiting`/`Completed`/etc.
pub fn is_subagent_row_expanded(
    row_key: &str,
    status: &str,
    expanded_keys: &BTreeSet<String>,
) -> bool {
    if expanded_keys.contains(&pin_open_key(row_key)) || expanded_keys.contains(row_key) {
        return true;
    }
    if expanded_keys.contains(&pin_closed_key(row_key)) {
        return false;
    }
    matches!(
        classify_agent_run_status(status),
        AgentRunVisualState::WaitingPermission | AgentRunVisualState::Failed
    )
}

pub fn toggle_pinned_expansion(ui: Ui, base_key: &str, currently_expanded: bool) {
    state::set_tool_pin_expanded(
        ui,
        pin_open_key(base_key),
        pin_closed_key(base_key),
        base_key.to_owned(),
        currently_expanded,
    );
}

pub fn toggle_pinned_expansion_in_set(
    keys: Signal<BTreeSet<String>>,
    base_key: &str,
    currently_expanded: bool,
) {
    let open_k = pin_open_key(base_key);
    let closed_k = pin_closed_key(base_key);
    let legacy_k = base_key.to_owned();
    keys.update(|set| {
        set.remove(&legacy_k);
        if currently_expanded {
            set.remove(&open_k);
            set.insert(closed_k.clone());
        } else {
            set.remove(&closed_k);
            set.insert(open_k.clone());
        }
        while set.len() > 256 {
            if let Some(first) = set.iter().next().cloned() {
                set.remove(&first);
            } else {
                break;
            }
        }
    });
}

/// Parallel subagent group (`N >= 2`) expansion:
/// - Manual group pin always wins.
/// - If any child row in this group is explicitly pinned open (and the group was not pinned closed),
///   keep the group expanded so the user's pinned child never vanishes on completion.
/// - Active (`Running`/`Waiting`/`WaitingPermission`), `Failed`, or while parent message is still streaming -> expanded.
/// - Clean completion after parent message finishes streaming -> auto-collapsed.
pub fn is_subagent_group_expanded(
    group_key: &str,
    parts: &[ChatContentPart],
    parent_msg_streaming: bool,
    expanded_keys: &BTreeSet<String>,
) -> bool {
    if expanded_keys.contains(&pin_open_key(group_key)) {
        return true;
    }
    if expanded_keys.contains(&pin_closed_key(group_key)) || expanded_keys.contains(group_key) {
        return false;
    }
    if let Some((msg_prefix, start_str)) = group_key.rsplit_once(":subagent-group:")
        && let Ok(start_idx) = start_str.parse::<usize>()
    {
        for (offset, part) in parts.iter().enumerate() {
            if let ChatContentPart::Subagent { id, .. } = part {
                let idx = start_idx + offset;
                let row_key = if id.is_empty() {
                    format!("{msg_prefix}:subagent:{idx}")
                } else {
                    format!("{msg_prefix}:subagent:{idx}:{id}")
                };
                if expanded_keys.contains(&pin_open_key(&row_key))
                    || expanded_keys.contains(&row_key)
                {
                    return true;
                }
            }
        }
    }
    if parent_msg_streaming {
        return true;
    }
    parts.iter().any(|part| {
        if let ChatContentPart::Subagent { status, .. } = part {
            matches!(
                classify_agent_run_status(status),
                AgentRunVisualState::Running
                    | AgentRunVisualState::Waiting
                    | AgentRunVisualState::WaitingPermission
                    | AgentRunVisualState::Failed
            )
        } else {
            false
        }
    })
}

/// Inline `SwarmAnchor` expansion:
/// - Manual pin always wins.
/// - Active (`Active`/`Waiting`), `attention_count > 0`, or `Failed` -> expanded.
/// - Clean `Completed` (or `Cancelled` with 0 attention) -> auto-collapsed to 1-line summary.
pub fn is_swarm_anchor_expanded(
    anchor_key: &str,
    status: &str,
    attention_count: u16,
    expanded_keys: &BTreeSet<String>,
) -> bool {
    if expanded_keys.contains(&pin_open_key(anchor_key)) {
        return true;
    }
    if expanded_keys.contains(&pin_closed_key(anchor_key)) {
        return false;
    }
    let st = SwarmStatus::from_str_lossy(status);
    st.is_active() || attention_count > 0 || st == SwarmStatus::Failed
}

// ---------------------------------------------------------------------------
// Visibility Tier, Capability Gating & Formatting Helpers
// ---------------------------------------------------------------------------

/// Only render the inline tool steps drawer when the visibility tier supports streaming/transcripts
/// AND there is at least one recorded step. Never renders an empty "0 tools" drawer on Coarse/Opaque.
pub fn should_show_subagent_steps(
    visibility_tier: SubagentVisibilityTier,
    step_count: u32,
    inline_steps_len: usize,
) -> bool {
    matches!(
        visibility_tier,
        SubagentVisibilityTier::StreamingSteps | SubagentVisibilityTier::FullTranscript
    ) && (step_count > 0 || inline_steps_len > 0)
}

pub fn format_subagent_steps_label(step_count: u32, inline_steps_len: usize) -> String {
    let total = (step_count as usize).max(inline_steps_len);
    if total > inline_steps_len && inline_steps_len > 0 {
        format!("{total} tools (showing last {inline_steps_len})")
    } else if total == 1 {
        "1 tool".to_owned()
    } else {
        format!("{total} tools")
    }
}

/// Only render the `Transcript ↗` / `Transcript ›` drill-down when the backend reports an actual
/// transcript is available (`has_transcript == true`) and visibility is not Coarse/Opaque without transcript.
pub fn should_show_transcript_action(
    visibility_tier: SubagentVisibilityTier,
    has_transcript: bool,
) -> bool {
    has_transcript
        && matches!(
            visibility_tier,
            SubagentVisibilityTier::StreamingSteps | SubagentVisibilityTier::FullTranscript
        )
}

/// Resolve the effective `RuntimeOrchestrationCaps` for a thread using loaded `acp.runtimes.list`
/// metadata with deterministic fallback to `RuntimeOrchestrationCaps::for_catalog_id`.
pub fn runtime_orchestration_caps_for_thread(ui: Ui, thread_id: &str) -> RuntimeOrchestrationCaps {
    let agent = ui.snapshot.with_untracked(|snap| {
        ui.chats
            .acp_runtimes
            .with_untracked(|rt| state::effective_acp_agent_for_thread(snap, thread_id, rt))
    });
    ui.chats
        .acp_runtimes
        .with_untracked(|rt| runtime_orchestration_caps_for_agent(rt, &agent))
}

pub fn runtime_orchestration_caps_for_agent(
    runtimes: &AcpRuntimesState,
    agent_id: &str,
) -> RuntimeOrchestrationCaps {
    if let Some(entry) = runtimes.runtime(agent_id) {
        entry.effective_orchestration_caps()
    } else {
        RuntimeOrchestrationCaps::for_catalog_id(agent_id)
    }
}

/// Gate interactive control buttons (`Steer`, `Interrupt`, `Stop`, `Resume`) strictly on
/// runtime capabilities + addressable child session + run status.
pub fn control_caps_for_run(
    runtime_caps: RuntimeOrchestrationCaps,
    status: AgentRunStatus,
    has_child_session: bool,
) -> InteractiveControlCaps {
    if !has_child_session || !runtime_caps.interactive_control.any() {
        return InteractiveControlCaps::none();
    }
    let active = matches!(
        status,
        AgentRunStatus::PendingInit
            | AgentRunStatus::Running
            | AgentRunStatus::Waiting
            | AgentRunStatus::WaitingPermission
    );
    let revivable = matches!(
        status,
        AgentRunStatus::Stopped
            | AgentRunStatus::Cancelled
            | AgentRunStatus::Completed
            | AgentRunStatus::Failed
    );
    InteractiveControlCaps {
        steer: active && runtime_caps.interactive_control.steer,
        interrupt: active && runtime_caps.interactive_control.interrupt,
        kill: active && runtime_caps.interactive_control.kill,
        resume: revivable && runtime_caps.interactive_control.resume,
    }
}

/// Graceful zero-chrome guard (e.g. `pi` where `subagent_support == None` and `swarm_support == None`).
pub fn should_render_orchestration_chrome(
    runtime_caps: RuntimeOrchestrationCaps,
    has_orchestration_parts: bool,
) -> bool {
    has_orchestration_parts
        || !matches!(runtime_caps.subagent_support, SubagentSupport::None)
        || !matches!(runtime_caps.swarm_support, SwarmSupport::None)
}

/// Format compact sidebar / mobile list counter from `ChatThreadSummary.active_orchestration`.
/// Priority: `waiting_permission_count > 0` is surfaced via `ATTENTION` permission indicator (returns `None` here);
/// else returns compact swarm (`2/4`) or active subagent (`2`) count.
pub fn format_thread_orchestration_counter(
    badge: Option<&ThreadOrchestrationBadge>,
) -> Option<String> {
    let badge = badge?;
    if badge.waiting_permission_count > 0 {
        return None;
    }
    if badge.swarm_total > 0 && badge.swarm_working > 0 {
        Some(format!("{}/{}", badge.swarm_working, badge.swarm_total))
    } else if badge.active_subagents > 0 {
        Some(badge.active_subagents.to_string())
    } else {
        None
    }
}

/// Unread board counter shown on the `Board` tab while viewing `Roster` or `Transcript`.
pub fn board_unread_count(tab: InspectorTab, board_head_seq: u64, last_seen_seq: u64) -> u64 {
    if tab == InspectorTab::Board {
        0
    } else {
        board_head_seq.saturating_sub(last_seen_seq)
    }
}

pub fn format_subagent_group_header(parts: &[ChatContentPart]) -> (String, AgentRunVisualState) {
    let mut running = 0usize;
    let mut waiting = 0usize;
    let mut approval = 0usize;
    let mut done = 0usize;
    let mut failed = 0usize;
    let mut stopped = 0usize;
    let mut delegated = 0usize;
    let mut cancelled = 0usize;
    for part in parts {
        if let ChatContentPart::Subagent { status, .. } = part {
            match classify_agent_run_status(status) {
                AgentRunVisualState::Running => running += 1,
                AgentRunVisualState::Waiting => waiting += 1,
                AgentRunVisualState::WaitingPermission => approval += 1,
                AgentRunVisualState::Completed => done += 1,
                AgentRunVisualState::Failed => failed += 1,
                AgentRunVisualState::Stopped => stopped += 1,
                AgentRunVisualState::Delegated => delegated += 1,
                AgentRunVisualState::Cancelled => cancelled += 1,
            }
        }
    }
    let mut segments = Vec::new();
    if approval > 0 {
        segments.push(format!("{approval} approval"));
    }
    if running > 0 {
        segments.push(format!("{running} running"));
    }
    if waiting > 0 {
        segments.push(format!("{waiting} waiting"));
    }
    if done > 0 {
        segments.push(format!("{done} done"));
    }
    if failed > 0 {
        segments.push(format!("{failed} failed"));
    }
    if stopped > 0 {
        segments.push(format!("{stopped} stopped"));
    }
    if delegated > 0 {
        segments.push(format!("{delegated} delegated"));
    }
    if cancelled > 0 {
        segments.push(format!("{cancelled} cancelled"));
    }
    let summary = if segments.is_empty() {
        format!("Subagents · {}", parts.len())
    } else {
        format!("Subagents · {}", segments.join(", "))
    };
    let group_state = if approval > 0 {
        AgentRunVisualState::WaitingPermission
    } else if running > 0 {
        AgentRunVisualState::Running
    } else if failed > 0 {
        AgentRunVisualState::Failed
    } else if waiting > 0 {
        AgentRunVisualState::Waiting
    } else if done > 0 {
        AgentRunVisualState::Completed
    } else if stopped > 0 {
        AgentRunVisualState::Stopped
    } else if delegated > 0 {
        AgentRunVisualState::Delegated
    } else {
        AgentRunVisualState::Cancelled
    };
    (summary, group_state)
}

pub fn format_swarm_collapsed_summary(
    roster: &[SwarmWorkerSummary],
    board_message_count: u32,
    plan_progress: Option<SwarmPlanProgress>,
) -> String {
    let mut parts = Vec::new();
    if !roster.is_empty() {
        let done = roster
            .iter()
            .filter(|w| classify_agent_run_status(&w.status) == AgentRunVisualState::Completed)
            .count();
        parts.push(format!("{done}/{} done", roster.len()));
    } else if let Some(plan) = plan_progress
        && plan.total > 0
    {
        parts.push(format!("{}/{} plan", plan.done, plan.total));
    }
    if board_message_count > 0 {
        parts.push(format!("{board_message_count} board"));
    }
    parts.join(" · ")
}

/// Derive compact worker breakdown counters for mobile inline `SwarmAnchor`.
pub fn format_mobile_swarm_counts(roster: &[SwarmWorkerSummary], attention_count: u16) -> String {
    let mut running = 0usize;
    let mut waiting = 0usize;
    let mut done = 0usize;
    let mut failed = 0usize;
    let mut approval = 0usize;
    for w in roster {
        match classify_agent_run_status(&w.status) {
            AgentRunVisualState::Running => running += 1,
            AgentRunVisualState::Waiting => waiting += 1,
            AgentRunVisualState::Completed => done += 1,
            AgentRunVisualState::Failed => failed += 1,
            AgentRunVisualState::WaitingPermission => approval += 1,
            _ => {}
        }
    }
    let mut segs = Vec::new();
    if running > 0 {
        segs.push(format!("● {running}"));
    }
    if waiting > 0 {
        segs.push(format!("◌ {waiting}"));
    }
    if done > 0 {
        segs.push(format!("✓ {done}"));
    }
    if failed > 0 {
        segs.push(format!("! {failed}"));
    }
    let attn = approval.max(attention_count as usize);
    if attn > 0 {
        segs.push(format!("◉ {attn} approval"));
    }
    if segs.is_empty() {
        format!("{} workers", roster.len())
    } else {
        segs.join("  ")
    }
}

/// Extract an optional child subagent/worker source tag (e.g. `@dst-auditor`) for a `PendingAction`
/// in the sticky `Needs You` strip.
pub fn pending_action_source_tag(action: &PendingAction) -> Option<String> {
    let payload = &action.payload;
    if let Some(name) = payload
        .get("roster_name")
        .or_else(|| payload.get("worker_name"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(format!("@{}", name.trim_start_matches('@')));
    }
    if let Some(role) = payload
        .get("agent_run_role")
        .or_else(|| payload.get("subagent_role"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(role.to_owned());
    }
    None
}

/// Build an ordered ancestry trail from root to `selected_run_id` using `parent_run_id` links.
pub fn build_nested_run_trail(
    runs: &[AgentRunRecord],
    selected_run_id: &str,
) -> Vec<AgentRunRecord> {
    let by_id: BTreeMap<&str, &AgentRunRecord> = runs.iter().map(|r| (r.id.as_str(), r)).collect();
    let mut trail = Vec::new();
    let mut seen = BTreeSet::new();
    let mut cur = by_id.get(selected_run_id).copied();
    while let Some(run) = cur {
        if !seen.insert(run.id.as_str()) {
            break;
        }
        trail.push(run.clone());
        cur = run
            .parent_run_id
            .as_deref()
            .and_then(|pid| by_id.get(pid).copied());
    }
    trail.reverse();
    trail
}

pub fn run_display_label(run: &AgentRunRecord) -> String {
    if let Some(roster) = run
        .roster_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        format!("@{}", roster.trim_start_matches('@'))
    } else if !run.role.trim().is_empty() {
        run.role.trim().to_owned()
    } else {
        "Subagent".to_owned()
    }
}

/// Qualifies a raw `target_thread_id` (from a delegated Bot or Subagent run) with the host prefix
/// of `parent_thread_id` when running against a remote host.
pub(crate) fn qualify_thread_id_for_parent(
    ui: Ui,
    parent_thread_id: &str,
    raw_target_thread_id: &str,
) -> String {
    let raw_tid = raw_target_thread_id.trim();
    if raw_tid.is_empty() {
        return String::new();
    }
    if canban_types::split_qualified_host_id(raw_tid).is_some() {
        return raw_tid.to_owned();
    }
    let parent_host = ui.snapshot.with_untracked(|s| {
        canban_types::split_qualified_host_id(parent_thread_id)
            .map(|(h, _)| h.to_owned())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| s.host_of(parent_thread_id).to_owned())
    });
    if !parent_host.is_empty() && parent_host != "local" {
        canban_types::qualify_host_id(&parent_host, raw_tid)
    } else {
        raw_tid.to_owned()
    }
}

/// Exact host-aware thread matching for `PendingAction.thread_id` vs `InspectorTarget.thread_id()`.
/// Both IDs carry their host prefix in multi-host snapshots; never matches across different hosts.
pub(crate) fn pending_action_matches_thread(
    action_thread_id: &str,
    target_thread_id: &str,
) -> bool {
    let a = action_thread_id.trim();
    let b = target_thread_id.trim();
    if a == b {
        return true;
    }
    let a_host = canban_types::split_qualified_host_id(a).map(|(h, _)| h);
    let b_host = canban_types::split_qualified_host_id(b).map(|(h, _)| h);
    match (a_host, b_host) {
        (Some(ha), Some(hb)) => {
            ha == hb && state::strip_host_prefix(a) == state::strip_host_prefix(b)
        }
        (None, None) => a == b,
        // Never allow an unqualified local thread to collide with a remote host's thread.
        _ => false,
    }
}

/// Resolves whether an inline approval block should be displayed for `action_id`.
/// - `Some(Some(pa))` -> action is present and Open in snapshot (render real options).
/// - `Some(None)` -> action not yet hydrated in snapshot (render fallback Approve/Reject).
/// - `None` -> action exists in snapshot with non-Open status (`Resolved` / `Dismissed` / `Expired`),
///   so the inline approval block MUST hide immediately in sync with the `Needs You` strip.
pub(crate) fn lookup_inline_pending_action(
    snapshot_actions: &[PendingAction],
    action_id: &str,
) -> Option<Option<PendingAction>> {
    match snapshot_actions.iter().find(|a| a.id == action_id) {
        Some(a) if a.status.is_open() => Some(Some(a.clone())),
        Some(_) => None,
        None => Some(None),
    }
}

// ---------------------------------------------------------------------------
// Inspector Actions, RPC Loading & Narrow OrchestrationDelta Refresh
// ---------------------------------------------------------------------------

pub fn close_inspector(ui: Ui) {
    ui.chats.orchestration.close();
    #[cfg(not(target_arch = "wasm32"))]
    if !ui.files.swarm_pinned.get_untracked()
        && ui.files.sidebar_open.get_untracked()
        && ui.files.workbench_tab.get_untracked() == crate::files::sidebar::WorkbenchTab::Swarm
    {
        crate::files::sidebar::close(ui);
    }
}

pub fn open_swarm_inspector(
    ui: Ui,
    thread_id: String,
    swarm_id: String,
    title: String,
    initial_tab: InspectorTab,
    initial_worker_run_id: Option<String>,
) {
    let orch = ui.chats.orchestration;
    let clean_title = if title.trim().is_empty() {
        "Swarm".to_owned()
    } else {
        title.trim().to_owned()
    };
    let initial_worker_for_batch = initial_worker_run_id.clone();
    orch.bump_all_gens();
    batch(move || {
        orch.target.set(Some(InspectorTarget::Swarm {
            thread_id: thread_id.clone(),
            swarm_id: swarm_id.clone(),
            title: clean_title,
        }));
        // Mutual exclusion with Bot Settings drawer; host inside Right Workbench Swarm tab.
        ui.chats.drawer_open.set(false);
        #[cfg(not(target_arch = "wasm32"))]
        {
            ui.focused_pane().chats.drawer_open.set(false);
            crate::files::sidebar::open_tab(ui, crate::files::sidebar::WorkbenchTab::Swarm);
        }
        orch.tab.set(initial_tab);
        orch.control_error.set(String::new());
        let switching_swarm = orch
            .swarm_data
            .with_untracked(|d| d.swarm_id != swarm_id || d.thread_id != thread_id);
        if switching_swarm {
            orch.board_worker_filter.set(None);
            orch.expanded_trace_items.set(BTreeSet::new());
        }
        orch.swarm_data.update(|d| {
            if d.swarm_id != swarm_id || d.thread_id != thread_id {
                *d = SwarmInspectorData {
                    thread_id: thread_id.clone(),
                    swarm_id: swarm_id.clone(),
                    loading: true,
                    ..Default::default()
                };
            } else {
                d.loading = true;
                d.error.clear();
            }
        });
        orch.board_data.update(|b| {
            if b.swarm_id != swarm_id {
                *b = BoardInspectorData {
                    swarm_id: swarm_id.clone(),
                    loading: initial_tab == InspectorTab::Board,
                    ..Default::default()
                };
                orch.board_follow.replace(true);
            } else if initial_tab == InspectorTab::Board {
                b.last_seen_seq = b.head_seq.max(b.last_seen_seq);
            }
        });
        if let Some(ref wid) = initial_worker_for_batch {
            orch.transcript_data.update(|t| {
                if t.selected_run_id != *wid || t.thread_id != thread_id {
                    *t = TranscriptInspectorData {
                        thread_id: thread_id.clone(),
                        root_run_id: wid.clone(),
                        selected_run_id: wid.clone(),
                        loading: true,
                        ..Default::default()
                    };
                    orch.transcript_follow.replace(true);
                }
            });
        } else {
            orch.transcript_data.update(|t| {
                if t.thread_id != thread_id {
                    *t = TranscriptInspectorData {
                        thread_id: thread_id.clone(),
                        ..Default::default()
                    };
                    orch.transcript_follow.replace(true);
                }
            });
        }
    });

    let tid = orch
        .target
        .with_untracked(|t| t.as_ref().map(|x| x.thread_id().to_owned()))
        .unwrap_or_default();
    let sid = orch.swarm_data.with_untracked(|d| d.swarm_id.clone());
    fetch_swarm_get(ui, tid.clone(), sid.clone());
    fetch_swarm_list(ui, Some(tid.clone()), true);
    if initial_tab == InspectorTab::Board {
        fetch_swarm_board_page(ui, tid.clone(), sid, None, None);
    } else if initial_tab == InspectorTab::Transcript
        && let Some(wid) = initial_worker_run_id
    {
        fetch_run_transcript_page(ui, tid.clone(), wid, None, None);
        fetch_nested_runs(
            ui,
            tid,
            None,
            Some(orch.swarm_data.with_untracked(|d| d.swarm_id.clone())),
        );
    }
}

pub fn open_subagent_inspector(
    ui: Ui,
    thread_id: String,
    run_id: String,
    role: String,
    message_id: Option<String>,
) {
    let orch = ui.chats.orchestration;
    let clean_role = if role.trim().is_empty() {
        "Subagent".to_owned()
    } else {
        role.trim().to_owned()
    };
    orch.bump_all_gens();
    batch(move || {
        orch.target.set(Some(InspectorTarget::Subagent {
            thread_id: thread_id.clone(),
            run_id: run_id.clone(),
            role: clean_role,
            message_id: message_id.clone(),
        }));
        // Mutual exclusion with Bot Settings drawer; host inside Right Workbench Swarm tab.
        ui.chats.drawer_open.set(false);
        #[cfg(not(target_arch = "wasm32"))]
        {
            ui.focused_pane().chats.drawer_open.set(false);
            crate::files::sidebar::open_tab(ui, crate::files::sidebar::WorkbenchTab::Swarm);
        }
        orch.tab.set(InspectorTab::Transcript);
        orch.control_error.set(String::new());
        orch.swarm_data.set(SwarmInspectorData::default());
        orch.board_data.set(BoardInspectorData::default());
        orch.transcript_data.set(TranscriptInspectorData {
            thread_id: thread_id.clone(),
            root_run_id: run_id.clone(),
            selected_run_id: run_id.clone(),
            loading: true,
            ..Default::default()
        });
        orch.board_follow.replace(true);
        orch.transcript_follow.replace(true);
    });

    let (tid, rid, mid) = orch.target.with_untracked(|t| match t {
        Some(InspectorTarget::Subagent {
            thread_id,
            run_id,
            message_id,
            ..
        }) => (thread_id.clone(), run_id.clone(), message_id.clone()),
        _ => (String::new(), String::new(), None),
    });
    if !tid.is_empty() && !rid.is_empty() {
        fetch_run_transcript_page(ui, tid.clone(), rid, None, None);
        fetch_nested_runs(ui, tid, mid, None);
    }
}

pub fn select_inspector_tab(ui: Ui, tab: InspectorTab) {
    let orch = ui.chats.orchestration;
    orch.tab.set(tab);
    let target = orch.target.get_untracked();
    let Some(InspectorTarget::Swarm {
        thread_id,
        swarm_id,
        ..
    }) = target
    else {
        return;
    };
    match tab {
        InspectorTab::Roster => {
            fetch_swarm_get(ui, thread_id, swarm_id);
        }
        InspectorTab::Board => {
            let head = orch.swarm_data.with_untracked(|s| s.board_head_seq);
            let existing_head = orch.board_data.with_untracked(|b| {
                if b.swarm_id == swarm_id && !b.messages.is_empty() {
                    Some(b.head_seq)
                } else {
                    None
                }
            });
            orch.board_data.update(|b| {
                b.last_seen_seq = b.last_seen_seq.max(head).max(b.head_seq);
            });
            match existing_head {
                Some(after) if head > after => {
                    fetch_swarm_board_page(ui, thread_id, swarm_id, None, Some(after));
                }
                None => {
                    fetch_swarm_board_page(ui, thread_id, swarm_id, None, None);
                }
                _ => {}
            }
        }
        InspectorTab::Transcript => {
            let current_selected = orch
                .transcript_data
                .with_untracked(|t| t.selected_run_id.clone());
            let target_run = if !current_selected.is_empty() {
                Some(current_selected)
            } else {
                orch.swarm_data
                    .with_untracked(|s| s.roster.first().map(|r| r.id.clone()))
            };
            if let Some(rid) = target_run {
                select_transcript_worker(ui, rid);
            }
        }
    }
}

pub fn select_transcript_worker(ui: Ui, run_id: String) {
    if run_id.trim().is_empty() {
        return;
    }
    let orch = ui.chats.orchestration;
    let Some(target) = orch.target.get_untracked() else {
        return;
    };
    let thread_id = target.thread_id().to_owned();
    let active_status = orch.swarm_data.with_untracked(|s| {
        s.roster
            .iter()
            .find(|r| r.id == run_id)
            .map(|r| r.status.is_active())
    });
    let nested_status = orch.transcript_data.with_untracked(|t| {
        t.nested_runs
            .iter()
            .find(|r| r.id == run_id)
            .map(|r| r.status.is_active())
    });
    let follow = active_status.or(nested_status).unwrap_or(true);
    let preserved_nested = orch
        .transcript_data
        .with_untracked(|t| t.nested_runs.clone());
    let root_id = orch.transcript_data.with_untracked(|t| {
        if t.root_run_id.is_empty() {
            run_id.clone()
        } else {
            t.root_run_id.clone()
        }
    });
    let _ = orch.bump_transcript_gen();
    orch.transcript_follow.replace(follow);
    orch.transcript_data.set(TranscriptInspectorData {
        thread_id: thread_id.clone(),
        root_run_id: root_id,
        selected_run_id: run_id.clone(),
        loading: true,
        nested_runs: preserved_nested,
        ..Default::default()
    });
    if target.is_swarm() {
        orch.tab.set(InspectorTab::Transcript);
    }
    fetch_run_transcript_page(ui, thread_id, run_id, None, None);
}

pub fn load_older_board_messages(ui: Ui) {
    let orch = ui.chats.orchestration;
    let Some(InspectorTarget::Swarm {
        thread_id,
        swarm_id,
        ..
    }) = orch.target.get_untracked()
    else {
        return;
    };
    let oldest = orch.board_data.with_untracked(|b| {
        if b.loading_older || !b.has_more {
            None
        } else {
            b.messages.first().map(|m| m.seq)
        }
    });
    if let Some(before_seq) = oldest {
        fetch_swarm_board_page(ui, thread_id, swarm_id, Some(before_seq), None);
    }
}

pub fn load_older_transcript_items(ui: Ui) {
    let orch = ui.chats.orchestration;
    let Some(target) = orch.target.get_untracked() else {
        return;
    };
    let thread_id = target.thread_id().to_owned();
    let (run_id, oldest) = orch.transcript_data.with_untracked(|t| {
        if t.loading_older || !t.has_more || t.selected_run_id.is_empty() {
            (String::new(), None)
        } else {
            (
                t.selected_run_id.clone(),
                t.items.first().map(|i| i.sequence),
            )
        }
    });
    if let Some(before_sequence) = oldest {
        fetch_run_transcript_page(ui, thread_id, run_id, Some(before_sequence), None);
    }
}

/// Handle a lightweight `BackendEvent::OrchestrationDelta` push narrowly:
/// ONLY refreshes the currently open Inspector's active tab, NEVER triggers
/// `ui.chats.epoch` bump or `app.state` snapshot reload!
pub fn apply_orchestration_delta(
    ui: Ui,
    host_id: &str,
    _seq: u64,
    thread_id: &str,
    swarm_id: Option<&str>,
    run_id: Option<&str>,
    board_head_seq: Option<u64>,
) {
    let orch = ui.chats.orchestration;
    let Some(target) = orch.target.get_untracked() else {
        return;
    };
    let qualified_tid = ui.snapshot.with_untracked(|snap| {
        ui.chats.threads.with_untracked(|cached| {
            state::resolve_chat_delta_thread_key(
                snap,
                cached,
                target.thread_id(),
                host_id,
                thread_id,
            )
        })
    });
    if target.thread_id() != qualified_tid {
        return;
    }
    orch.delta_epoch.update(|e| *e = e.wrapping_add(1));

    match target {
        InspectorTarget::Swarm {
            thread_id: target_tid,
            swarm_id: target_sid,
            ..
        } => {
            if swarm_id.is_some_and(|sid| sid != target_sid) {
                return;
            }
            if let Some(head) = board_head_seq {
                orch.swarm_data.update(|s| {
                    if s.swarm_id == target_sid {
                        s.board_head_seq = s.board_head_seq.max(head);
                    }
                });
            }
            match orch.tab.get_untracked() {
                InspectorTab::Roster => {
                    fetch_swarm_get(ui, target_tid, target_sid);
                }
                InspectorTab::Board => {
                    let after_seq = orch.board_data.with_untracked(|b| {
                        if b.swarm_id == target_sid && b.head_seq > 0 {
                            Some(b.head_seq)
                        } else {
                            None
                        }
                    });
                    fetch_swarm_board_page(ui, target_tid, target_sid, None, after_seq);
                }
                InspectorTab::Transcript => {
                    let selected_run = orch
                        .transcript_data
                        .with_untracked(|t| t.selected_run_id.clone());
                    if !selected_run.is_empty() && run_id.is_none_or(|rid| rid == selected_run) {
                        let after_seq = orch
                            .transcript_data
                            .with_untracked(|t| t.items.last().map(|i| i.sequence));
                        fetch_run_transcript_page(ui, target_tid, selected_run, None, after_seq);
                    }
                }
            }
        }
        InspectorTarget::Subagent {
            thread_id: target_tid,
            run_id: root_run_id,
            message_id,
            ..
        } => {
            let selected_run = orch.transcript_data.with_untracked(|t| {
                if t.selected_run_id.is_empty() {
                    root_run_id.clone()
                } else {
                    t.selected_run_id.clone()
                }
            });
            if run_id.is_none_or(|rid| rid == selected_run || rid == root_run_id) {
                let after_seq = orch
                    .transcript_data
                    .with_untracked(|t| t.items.last().map(|i| i.sequence));
                fetch_run_transcript_page(ui, target_tid.clone(), selected_run, None, after_seq);
                fetch_nested_runs(ui, target_tid, message_id, None);
            }
        }
    }
}

pub fn fetch_swarm_list(ui: Ui, thread_id: Option<String>, include_completed: bool) {
    if !ui.has_rpc_dispatcher() {
        return;
    }
    let orch = ui.chats.orchestration;
    let req_gen = orch.bump_swarm_list_gen();
    orch.swarm_list.update(|d| {
        d.loading = true;
    });
    let thread_id = thread_id
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    ui.spawn(async move {
        let mut merged: BTreeMap<(String, String), SwarmGroupRecord> = BTreeMap::new();
        let workspace_res = ui
            .call_pane_rpc(
                "swarm.list",
                json!({
                    "include_completed": include_completed,
                    "limit": ORCHESTRATION_PAGE_LIMIT,
                }),
            )
            .await;
        if let Ok(Ok(resp)) = workspace_res.map(serde_json::from_value::<SwarmListRpcResponse>) {
            for sw in resp.swarms {
                let key = (sw.thread_id.clone(), sw.id.clone());
                merged
                    .entry(key)
                    .and_modify(|cur| {
                        if sw.updated_at >= cur.updated_at {
                            *cur = sw.clone();
                        }
                    })
                    .or_insert(sw);
            }
        }
        if let Some(ref tid) = thread_id {
            let thread_res = ui
                .call_pane_rpc(
                    "swarm.list",
                    json!({
                        "thread_id": tid,
                        "include_completed": include_completed,
                        "limit": ORCHESTRATION_PAGE_LIMIT,
                    }),
                )
                .await;
            if let Ok(Ok(resp)) = thread_res.map(serde_json::from_value::<SwarmListRpcResponse>) {
                for mut sw in resp.swarms {
                    if sw.thread_id.trim().is_empty() {
                        sw.thread_id = tid.clone();
                    } else if canban_types::split_qualified_host_id(&sw.thread_id).is_none()
                        && let Some((host, _)) = canban_types::split_qualified_host_id(tid)
                        && !host.is_empty()
                        && host != "local"
                    {
                        sw.thread_id = canban_types::qualify_host_id(host, &sw.thread_id);
                    }
                    let key = (sw.thread_id.clone(), sw.id.clone());
                    merged
                        .entry(key)
                        .and_modify(|cur| {
                            if sw.updated_at >= cur.updated_at {
                                *cur = sw.clone();
                            }
                        })
                        .or_insert(sw);
                }
            }
        }
        if orch.swarm_list_gen.with(|g| *g) != req_gen {
            return;
        }
        let mut swarms: Vec<SwarmGroupRecord> = merged.into_values().collect();
        swarms.sort_by(|a, b| {
            (!a.status.is_active())
                .cmp(&!b.status.is_active())
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        orch.swarm_list.update(|d| {
            d.loading = false;
            d.loaded_once = true;
            d.swarms = swarms;
        });
    });
}

pub fn fetch_swarm_get(ui: Ui, thread_id: String, swarm_id: String) {
    if !ui.has_rpc_dispatcher() || thread_id.is_empty() || swarm_id.is_empty() {
        return;
    }
    let orch = ui.chats.orchestration;
    let req_gen = orch.bump_swarm_gen();
    orch.swarm_data.update(|d| {
        d.thread_id = thread_id.clone();
        d.swarm_id = swarm_id.clone();
        if d.swarm.is_none() {
            d.loading = true;
        }
        d.error.clear();
    });
    ui.spawn(async move {
        let res = ui
            .call_pane_rpc("swarm.get", swarm_get_params(&thread_id, &swarm_id))
            .await;
        let still_current = orch.swarm_gen.with(|g| *g) == req_gen
            && matches!(
                orch.target.get_untracked(),
                Some(InspectorTarget::Swarm {
                    thread_id: ref cur_tid,
                    swarm_id: ref cur_sid,
                    ..
                }) if cur_tid == &thread_id && cur_sid == &swarm_id
            );
        if !still_current {
            return;
        }
        match res.and_then(|v| Ok(serde_json::from_value::<SwarmGetResponse>(v)?)) {
            Ok(resp) => {
                let head = resp.board_head_seq;
                let default_worker = resp.roster.first().map(|r| r.id.clone());
                let nested_copy = resp.roster.clone();
                batch(move || {
                    orch.swarm_data.update(|d| {
                        d.loading = false;
                        d.error.clear();
                        d.swarm = Some(resp.swarm);
                        d.roster = resp.roster;
                        d.plan_steps = resp.plan_steps;
                        d.board_head_seq = d.board_head_seq.max(head);
                    });
                    orch.transcript_data.update(|t| {
                        t.thread_id = thread_id;
                        t.nested_runs = nested_copy;
                        if t.selected_run_id.is_empty()
                            && let Some(wid) = default_worker
                        {
                            t.selected_run_id = wid;
                        }
                    });
                });
            }
            Err(err) => {
                orch.swarm_data.update(|d| {
                    d.loading = false;
                    d.error = err.to_string();
                });
            }
        }
    });
}

pub fn fetch_swarm_board_page(
    ui: Ui,
    thread_id: String,
    swarm_id: String,
    before_seq: Option<u64>,
    after_seq: Option<u64>,
) {
    if !ui.has_rpc_dispatcher() || thread_id.is_empty() || swarm_id.is_empty() {
        return;
    }
    let orch = ui.chats.orchestration;
    let req_gen = orch.bump_board_gen();
    orch.board_data.update(|b| {
        b.swarm_id = swarm_id.clone();
        if before_seq.is_some() {
            b.loading_older = true;
        } else if b.messages.is_empty() {
            b.loading = true;
        }
        b.error.clear();
    });
    ui.spawn(async move {
        let res = ui
            .call_pane_rpc(
                "swarm.board.list",
                swarm_board_list_params(
                    &thread_id,
                    &swarm_id,
                    before_seq,
                    after_seq,
                    Some(ORCHESTRATION_PAGE_LIMIT),
                ),
            )
            .await;
        let still_current = orch.board_gen.with(|g| *g) == req_gen
            && matches!(
                orch.target.get_untracked(),
                Some(InspectorTarget::Swarm {
                    thread_id: ref cur_tid,
                    swarm_id: ref cur_sid,
                    ..
                }) if cur_tid == &thread_id && cur_sid == &swarm_id
            );
        if !still_current {
            return;
        }
        match res.and_then(|v| Ok(serde_json::from_value::<SwarmBoardListResponse>(v)?)) {
            Ok(resp) => {
                let on_board_tab = orch.tab.get_untracked() == InspectorTab::Board;
                batch(move || {
                    orch.board_data.update(|b| {
                        b.loading = false;
                        b.loading_older = false;
                        b.error.clear();
                        merge_board_messages(&mut b.messages, resp.messages);
                        b.head_seq = b.head_seq.max(resp.head_seq);
                        if on_board_tab {
                            b.last_seen_seq = b.last_seen_seq.max(b.head_seq);
                        }
                        if before_seq.is_some() || after_seq.is_none() {
                            b.has_more = resp.has_more;
                        }
                    });
                    orch.swarm_data.update(|s| {
                        if s.swarm_id == swarm_id {
                            s.board_head_seq = s.board_head_seq.max(resp.head_seq);
                        }
                    });
                });
            }
            Err(err) => {
                orch.board_data.update(|b| {
                    b.loading = false;
                    b.loading_older = false;
                    b.error = err.to_string();
                });
            }
        }
    });
}

pub fn fetch_nested_runs(
    ui: Ui,
    thread_id: String,
    message_id: Option<String>,
    swarm_id: Option<String>,
) {
    if !ui.has_rpc_dispatcher() || thread_id.is_empty() {
        return;
    }
    let orch = ui.chats.orchestration;
    let req_gen = orch.bump_nested_gen();
    let expected_target = orch.target.get_untracked();
    ui.spawn(async move {
        let res = ui
            .call_pane_rpc(
                "agent.runs.list",
                agent_runs_list_params(
                    &thread_id,
                    message_id.as_deref(),
                    swarm_id.as_deref(),
                    true,
                ),
            )
            .await;
        let still_current = orch.nested_gen.with(|g| *g) == req_gen
            && orch.target.get_untracked() == expected_target
            && expected_target.is_some();
        if !still_current {
            return;
        }
        if let Ok(Ok(resp)) = res.map(serde_json::from_value::<AgentRunsListResponse>) {
            orch.transcript_data.update(|t| {
                if t.thread_id == thread_id {
                    t.nested_runs = resp.runs;
                }
            });
        }
    });
}

pub fn fetch_run_transcript_page(
    ui: Ui,
    thread_id: String,
    run_id: String,
    before_sequence: Option<u64>,
    after_sequence: Option<u64>,
) {
    if !ui.has_rpc_dispatcher() || thread_id.is_empty() || run_id.is_empty() {
        return;
    }
    let orch = ui.chats.orchestration;
    let req_gen = orch.bump_transcript_gen();
    orch.transcript_data.update(|t| {
        t.thread_id = thread_id.clone();
        t.selected_run_id = run_id.clone();
        if before_sequence.is_some() {
            t.loading_older = true;
        } else if t.items.is_empty() {
            t.loading = true;
        }
        t.error.clear();
    });
    ui.spawn(async move {
        let res = ui
            .call_pane_rpc(
                "agent.run.transcript",
                agent_run_transcript_params(
                    &thread_id,
                    &run_id,
                    before_sequence,
                    after_sequence,
                    Some(ORCHESTRATION_PAGE_LIMIT),
                ),
            )
            .await;
        let still_current = orch.transcript_gen.with(|g| *g) == req_gen
            && orch
                .target
                .with_untracked(|t| t.as_ref().is_some_and(|x| x.thread_id() == thread_id))
            && orch
                .transcript_data
                .with_untracked(|t| t.selected_run_id == run_id && t.thread_id == thread_id);
        if !still_current {
            return;
        }
        match res.and_then(|v| Ok(serde_json::from_value::<AgentRunTranscriptResponse>(v)?)) {
            Ok(resp) => {
                orch.transcript_data.update(|t| {
                    t.loading = false;
                    t.loading_older = false;
                    t.error.clear();
                    t.run = Some(resp.run);
                    merge_transcript_items(&mut t.items, resp.items);
                    if before_sequence.is_some() || after_sequence.is_none() {
                        t.has_more = resp.has_more;
                    }
                    t.source = resp.source;
                    t.target_thread_id = resp.target_thread_id;
                });
            }
            Err(err) => {
                orch.transcript_data.update(|t| {
                    t.loading = false;
                    t.loading_older = false;
                    t.error = err.to_string();
                });
            }
        }
    });
}

pub fn send_run_control(ui: Ui, thread_id: String, run_id: String, action: AgentRunControlAction) {
    if !ui.has_rpc_dispatcher() || thread_id.is_empty() || run_id.is_empty() {
        return;
    }
    let orch = ui.chats.orchestration;
    if orch.control_busy.with_untracked(|s| s.contains(&run_id)) {
        return;
    }
    let request_key = ui.chats.next_request_key("run-ctrl", ui.now_ms());
    let rid_busy = run_id.clone();
    orch.control_busy.update(|s| {
        s.insert(rid_busy);
    });
    orch.control_error.set(String::new());
    ui.spawn(async move {
        let res = ui
            .call_pane_rpc(
                "agent.run.control",
                agent_run_control_params(&thread_id, &run_id, &action, Some(&request_key)),
            )
            .await;
        orch.control_busy.update(|s| {
            s.remove(&run_id);
        });
        match res.and_then(|v| Ok(serde_json::from_value::<AgentRunControlResponse>(v)?)) {
            Ok(resp) => {
                let updated = resp.run;
                batch(move || {
                    orch.transcript_data.update(|t| {
                        if t.selected_run_id == updated.id {
                            t.run = Some(updated.clone());
                        }
                        if let Some(entry) = t.nested_runs.iter_mut().find(|r| r.id == updated.id) {
                            *entry = updated.clone();
                        }
                    });
                    orch.swarm_data.update(|s| {
                        if let Some(entry) = s.roster.iter_mut().find(|r| r.id == updated.id) {
                            *entry = updated.clone();
                        }
                    });
                    if matches!(action, AgentRunControlAction::Steer { .. }) {
                        orch.steer_draft.set(String::new());
                        orch.inline_steer_draft.set(String::new());
                        orch.inline_steer_open.set(None);
                    }
                });
            }
            Err(err) => {
                orch.control_error.set(err.to_string());
            }
        }
    });
}

fn merge_board_messages(
    existing: &mut Vec<SwarmBoardMessageRecord>,
    incoming: Vec<SwarmBoardMessageRecord>,
) {
    let mut by_seq: BTreeMap<u64, SwarmBoardMessageRecord> =
        existing.drain(..).map(|m| (m.seq, m)).collect();
    for msg in incoming {
        by_seq.insert(msg.seq, msg);
    }
    *existing = by_seq.into_values().collect();
}

fn merge_transcript_items(
    existing: &mut Vec<ChildTranscriptItem>,
    incoming: Vec<ChildTranscriptItem>,
) {
    let mut by_seq: BTreeMap<u64, ChildTranscriptItem> = existing
        .drain(..)
        .map(|item| (item.sequence, item))
        .collect();
    for item in incoming {
        by_seq.insert(item.sequence, item);
    }
    *existing = by_seq.into_values().collect();
}

// ---------------------------------------------------------------------------
// Desktop Native Rendering (flat 2px left rail + 1px hairlines, zero nested borders)
// ---------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
fn desktop_status_indicator(state: AgentRunVisualState) -> AnyElement {
    match state {
        AgentRunVisualState::Running => live_dot(ACCENT).into_element(),
        AgentRunVisualState::Waiting => status_dot(MUTED).into_element(),
        AgentRunVisualState::WaitingPermission => status_dot(ATTENTION).into_element(),
        _ => {
            let (glyph, color) = agent_run_glyph(state);
            text(glyph)
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color)
                .flex_shrink_0()
                .into_element()
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn desktop_elapsed_el(
    ui: Ui,
    started_at: Option<u64>,
    finished_at: Option<u64>,
    is_running: bool,
) -> Option<AnyElement> {
    match (started_at, finished_at) {
        (Some(start), Some(end)) if start > 0 => Some(
            muted(state::format_elapsed_streaming(start, end))
                .text_size(px(11.))
                .tabular_nums()
                .flex_shrink_0()
                .into_element(),
        ),
        (Some(start), None) if start > 0 && is_running => Some(
            text(move || {
                let now = ui.runtime_clock.get().max(ui.now_ms());
                state::format_elapsed_streaming(start, now)
            })
            .text_size(px(11.))
            .text_color(MUTED)
            .tabular_nums()
            .flex_shrink_0()
            .into_element(),
        ),
        (Some(start), None) if start > 0 => {
            let now = ui.runtime_clock.get_untracked().max(ui.now_ms());
            Some(
                muted(state::format_elapsed_streaming(start, now))
                    .text_size(px(11.))
                    .tabular_nums()
                    .flex_shrink_0()
                    .into_element(),
            )
        }
        _ => None,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn desktop_live_relative_time_el(ui: Ui, ts_ms: u64) -> Option<AnyElement> {
    if ts_ms == 0 {
        return None;
    }
    Some(
        text(move || {
            let now = ui.runtime_clock.get().max(ui.now_ms());
            state::format_message_timestamp(ts_ms, now)
        })
        .text_size(px(11.))
        .text_color(MUTED)
        .tabular_nums()
        .flex_shrink_0()
        .into_element(),
    )
}

#[cfg(not(target_arch = "wasm32"))]
fn hairline_sep() -> View {
    view().w_full().h(px(1.)).bg(BORDER).flex_shrink_0()
}

#[cfg(not(target_arch = "wasm32"))]
fn inset_chip(label_text: String, color: ThemeColor) -> View {
    view()
        .px_1p5()
        .py(px(1.))
        .rounded(px(4.))
        .bg(INSET)
        .flex_shrink_0()
        .child(
            text(label_text)
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color),
        )
}

#[cfg(not(target_arch = "wasm32"))]
fn attention_chip(label_text: &'static str) -> View {
    view()
        .px_1p5()
        .py(px(1.))
        .rounded(px(4.))
        .bg(ATTENTION_SURFACE)
        .flex_shrink_0()
        .child(
            text(label_text)
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(ATTENTION),
        )
}

#[cfg(not(target_arch = "wasm32"))]
fn render_inline_approval_block(
    ui: Ui,
    action_id: String,
    pending_action: Option<PendingAction>,
) -> View {
    let raw_title = pending_action
        .as_ref()
        .map(|a| a.title.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Approval required".to_owned());
    let title = super::view::clean_action_card_title(&raw_title);
    let effective_status = pending_action
        .as_ref()
        .map(|a| a.status.as_str())
        .unwrap_or("open");

    if effective_status != "open" {
        let (rail_color, glyph, status_label) =
            super::view::action_terminal_presentation(effective_status);
        return view()
            .w_full()
            .min_w(px(0.))
            .pt_1()
            .gap_1()
            .child(hairline_sep())
            .child(
                view()
                    .w_full()
                    .pl_2()
                    .border_l(px(2.))
                    .border_color(rail_color)
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .min_w(px(0.))
                    .child(
                        text(glyph)
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rail_color)
                            .flex_shrink_0(),
                    )
                    .child(
                        muted(title)
                            .text_size(px(11.5))
                            .truncate()
                            .min_w(px(0.))
                            .flex_1(),
                    )
                    .child(muted(status_label).text_size(px(11.)).flex_shrink_0()),
            );
    }

    let host_offline = pending_action.as_ref().is_some_and(|a| a.host_offline);
    let preview: Option<String> = pending_action
        .as_ref()
        .and_then(|a| super::view::extract_action_card_preview("", &a.payload));
    let options: Vec<canban_types::ActionCardOption> = pending_action
        .as_ref()
        .and_then(|a| a.payload.get("options"))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let aid_busy = action_id.clone();
    let busy = computed(move || ui.chats.resolving_actions.with(|s| s.contains(&aid_busy)));

    let mut header = view()
        .flex_row()
        .items_center()
        .gap_1p5()
        .min_w(px(0.))
        .child(
            label(title)
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(TEXT)
                .truncate()
                .min_w(px(0.))
                .flex_1()
                .select_text(),
        );
    if host_offline {
        header = header.child(status("Offline", Tone::Neutral));
    }

    let mut block = view()
        .w_full()
        .min_w(px(0.))
        .pt_1()
        .gap_1p5()
        .child(hairline_sep())
        .child(header);
    if let Some(p) = preview {
        block = block.child(
            muted(truncate_inline(&p, 180))
                .font_family(MONO_FONT)
                .text_size(px(11.5))
                .select_text(),
        );
    }

    let effective_options = if options.is_empty() {
        vec![
            canban_types::ActionCardOption {
                id: "approve".into(),
                label: "Approve".into(),
                style: Some("primary".into()),
            },
            canban_types::ActionCardOption {
                id: "reject".into(),
                label: "Reject".into(),
                style: Some("secondary".into()),
            },
        ]
    } else {
        options
    };

    let mut btn_row = view().flex_row().flex_wrap().items_center().gap_1p5();
    for opt in effective_options {
        let aid = action_id.clone();
        let opt_id = opt.id.clone();
        let opt_label = opt.label.clone();
        let variant = super::view::action_option_variant(&opt);
        btn_row = btn_row.child(
            compact_action(opt.label, variant, move |_| {
                state::resolve_action(ui, aid.clone(), opt_id.clone(), opt_label.clone());
            })
            .disabled(move || busy.get()),
        );
    }
    block.child(btn_row)
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_subagent_group(
    ui: Ui,
    thread_id: &str,
    msg_id: &str,
    start_idx: usize,
    parts: &[ChatContentPart],
    parent_msg_streaming: bool,
    pending_actions: &[PendingAction],
    expanded_keys: Signal<BTreeSet<String>>,
) -> AnyElement {
    if parts.len() == 1 {
        let key = format!("{msg_id}:subagent:{start_idx}");
        return render_single_subagent_row(
            ui,
            thread_id,
            msg_id,
            &key,
            &parts[0],
            pending_actions,
            expanded_keys,
        );
    }

    let group_key = format!("{msg_id}:subagent-group:{start_idx}");
    let group_key_check = group_key.clone();
    let group_key_toggle = group_key.clone();
    let parts_for_eval = parts.to_vec();
    let expanded = computed(move || {
        expanded_keys.with(|set| {
            is_subagent_group_expanded(&group_key_check, &parts_for_eval, parent_msg_streaming, set)
        })
    });
    let (header_label, group_state) = format_subagent_group_header(parts);
    let owned_parts: Vec<(usize, ChatContentPart)> = parts
        .iter()
        .enumerate()
        .map(|(offset, part)| (start_idx + offset, part.clone()))
        .collect();
    let msg_id_owned = msg_id.to_owned();
    let thread_id_owned = thread_id.to_owned();
    let pending_owned = pending_actions.to_vec();

    let header_btn = press_target()
        .self_start()
        .flex_row()
        .items_center()
        .gap_1p5()
        .py_0p5()
        .px_1p5()
        .rounded(px(5.))
        .hover(|s| s.bg(INSET))
        .on_press(move || {
            let cur = expanded.get_untracked();
            toggle_pinned_expansion(ui, &group_key_toggle, cur);
        })
        .child(desktop_status_indicator(group_state))
        .child(
            label(header_label)
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(
                    if matches!(
                        group_state,
                        AgentRunVisualState::Running | AgentRunVisualState::WaitingPermission
                    ) {
                        TEXT
                    } else {
                        MUTED
                    },
                ),
        )
        .child(muted(move || if expanded.get() { "▾" } else { "▸" }).text_size(px(11.)));

    view()
        .w_full()
        .min_w(px(0.))
        .gap_1p5()
        .child(header_btn)
        .child(when(
            move || expanded.get(),
            move || {
                let mut list = view().w_full().min_w(px(0.)).gap_1p5().pl_2();
                for (part_idx, part) in &owned_parts {
                    let key = format!("{msg_id_owned}:subagent:{part_idx}");
                    list = list.child(render_single_subagent_row(
                        ui,
                        &thread_id_owned,
                        &msg_id_owned,
                        &key,
                        part,
                        &pending_owned,
                        expanded_keys,
                    ));
                }
                list
            },
        ))
        .into_element()
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_single_subagent_row(
    ui: Ui,
    thread_id: &str,
    msg_id: &str,
    part_key: &str,
    part: &ChatContentPart,
    pending_actions: &[PendingAction],
    expanded_keys: Signal<BTreeSet<String>>,
) -> AnyElement {
    let ChatContentPart::Subagent {
        id,
        role,
        model,
        status,
        task,
        latest_activity,
        steps,
        summary,
        error,
        started_at,
        finished_at,
        target_thread_id,
        run_id,
        nested_run_count,
        child_session_id,
        step_count,
        has_transcript,
        pending_action_id,
        visibility_tier,
        ..
    } = part
    else {
        return view().into_element();
    };

    let row_key = if id.is_empty() {
        part_key.to_owned()
    } else {
        format!("{part_key}:{id}")
    };
    let status_owned = status.clone();
    let row_key_check = row_key.clone();
    let row_key_toggle = row_key.clone();
    let expanded = computed(move || {
        expanded_keys.with(|set| is_subagent_row_expanded(&row_key_check, &status_owned, set))
    });

    let steps_key = format!("{row_key}:steps");
    let toggle_steps_key = steps_key.clone();
    let steps_key_check = steps_key.clone();
    let steps_expanded = computed(move || expanded_keys.with(|s| s.contains(&steps_key_check)));

    let run_status = AgentRunStatus::from_str_lossy(status);
    let visual_state = classify_agent_run_enum(run_status);
    let accent = agent_run_rail_color(visual_state);
    let role_text = if role.trim().is_empty() {
        "Subagent".to_owned()
    } else {
        role.trim().to_owned()
    };
    let model_text = model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let elapsed_el = desktop_elapsed_el(
        ui,
        *started_at,
        *finished_at,
        visual_state == AgentRunVisualState::Running,
    );

    let (preview_text, preview_is_error) = if visual_state == AgentRunVisualState::Failed {
        if let Some(err) = error.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(err, 96)), true)
        } else if let Some(act) = latest_activity.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(act, 96)), false)
        } else {
            (None, false)
        }
    } else if visual_state == AgentRunVisualState::Completed {
        if let Some(sum) = summary.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(sum, 96)), false)
        } else if let Some(act) = latest_activity.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(act, 96)), false)
        } else if !task.trim().is_empty() {
            (Some(truncate_inline(task, 96)), false)
        } else {
            (None, false)
        }
    } else if let Some(act) = latest_activity.as_deref().filter(|s| !s.trim().is_empty()) {
        (Some(truncate_inline(act, 96)), false)
    } else if !task.trim().is_empty() {
        (Some(truncate_inline(task, 96)), false)
    } else {
        (None, false)
    };

    let row_hovered = signal(false);
    let mut header_press = press_target()
        .flex_1()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5()
        .py_0p5()
        .px_1()
        .rounded(px(4.))
        .hover(|s| s.bg(INSET))
        .on_press(move || {
            let cur = expanded.get_untracked();
            toggle_pinned_expansion(ui, &row_key_toggle, cur);
        })
        .child(desktop_status_indicator(visual_state))
        .child(
            label(role_text.clone())
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .flex_shrink_0(),
        );

    if *nested_run_count > 0 {
        header_press = header_press.child(inset_chip(format!("+{nested_run_count} nested"), MUTED));
    }
    if visual_state == AgentRunVisualState::WaitingPermission {
        header_press = header_press.child(attention_chip("Approval"));
    }

    if let Some(preview) = preview_text {
        let preview_label = label(preview)
            .text_size(px(11.5))
            .text_color(if preview_is_error { DANGER } else { MUTED })
            .truncate()
            .min_w(px(0.))
            .flex_1();
        header_press = header_press.child(preview_label);
    } else {
        header_press = header_press.child(view().flex_1().min_w(px(0.)));
    }

    if model_text.is_some() || elapsed_el.is_some() {
        let mut right_meta = view().flex_row().items_center().gap_1().flex_shrink_0();
        if let Some(m) = model_text {
            right_meta = right_meta.child(
                muted(m)
                    .font_family(MONO_FONT)
                    .text_size(px(11.))
                    .flex_shrink_0(),
            );
            if elapsed_el.is_some() {
                right_meta = right_meta.child(muted("·").text_size(px(11.)).flex_shrink_0());
            }
        }
        if let Some(elapsed) = elapsed_el {
            right_meta = right_meta.child(elapsed);
        }
        header_press = header_press.child(right_meta);
    }

    header_press = header_press.child(
        muted(move || if expanded.get() { "▾" } else { "▸" })
            .text_size(px(11.))
            .flex_shrink_0(),
    );

    let mut header_row = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5()
        .on_mouse_enter(move |_: &MouseEvent| row_hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| row_hovered.set(false))
        .child(header_press);

    let canonical_run_id = run_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| (!id.trim().is_empty()).then_some(id.trim()))
        .map(str::to_owned);

    if should_show_transcript_action(*visibility_tier, *has_transcript)
        && let Some(rid) = canonical_run_id.clone()
    {
        let open_tid = thread_id.to_owned();
        let open_role = role_text.clone();
        let open_mid = (!msg_id.is_empty()).then(|| msg_id.to_owned());
        header_row = header_row.child(
            view()
                .flex_shrink_0()
                .opacity(move || {
                    if row_hovered.get() || expanded.get() {
                        1.0_f32
                    } else {
                        0.0_f32
                    }
                })
                .pointer_events(move || {
                    if row_hovered.get() || expanded.get() {
                        PointerEvents::Auto
                    } else {
                        PointerEvents::None
                    }
                })
                .child(compact_action(
                    "Transcript ↗",
                    Variant::Quiet,
                    move |_| {
                        open_subagent_inspector(
                            ui,
                            open_tid.clone(),
                            rid.clone(),
                            open_role.clone(),
                            open_mid.clone(),
                        );
                    },
                )),
        );
    }

    if let Some(tid) = target_thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let open_tid = qualify_thread_id_for_parent(ui, thread_id, tid);
        header_row = header_row.child(compact_action("Open →", Variant::Quiet, move |_| {
            state::open_thread(ui, open_tid.clone());
        }));
    }

    let task_owned = task.trim().to_owned();
    let steps_owned = steps.clone();
    let show_steps = should_show_subagent_steps(*visibility_tier, *step_count, steps.len());
    let steps_label = format_subagent_steps_label(*step_count, steps.len());
    let summary_owned = summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let error_owned = error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let pending_action_id_owned = pending_action_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let _ = pending_actions;
    let inline_approval_state: Memo<Option<Option<PendingAction>>> = {
        let aid_check = pending_action_id_owned.clone();
        computed(move || {
            if visual_state != AgentRunVisualState::WaitingPermission {
                return None;
            }
            let aid = aid_check.as_deref()?;
            ui.snapshot
                .with(|s| lookup_inline_pending_action(&s.pending_actions, aid))
        })
    };

    let runtime_caps = runtime_orchestration_caps_for_thread(ui, thread_id);
    let ctrl_caps = control_caps_for_run(
        runtime_caps,
        run_status,
        child_session_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty()),
    );
    let ctrl_run_id = canonical_run_id;
    let ctrl_thread_id = thread_id.to_owned();

    let effective_thread_id = ui.snapshot.with_untracked(|s| {
        let parent_host = canban_types::split_qualified_host_id(thread_id)
            .map(|(h, _)| h)
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| s.host_of(thread_id));
        let Some(raw_tid) = target_thread_id
            .as_deref()
            .map(str::trim)
            .filter(|tid| !tid.is_empty())
        else {
            return thread_id.to_owned();
        };
        let candidate =
            if parent_host != "local" && canban_types::split_qualified_host_id(raw_tid).is_none() {
                canban_types::qualify_host_id(parent_host, raw_tid)
            } else {
                raw_tid.to_owned()
            };
        let candidate_host = canban_types::split_qualified_host_id(&candidate)
            .map(|(h, _)| h)
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| s.host_of(&candidate));
        if candidate_host == parent_host && s.chat_threads.iter().any(|t| t.id == candidate) {
            candidate
        } else {
            thread_id.to_owned()
        }
    });

    view()
        .w_full()
        .min_w(px(0.))
        .pl_2p5()
        .py_0p5()
        .border_l(px(2.))
        .border_color(accent)
        .gap_0p5()
        .child(header_row)
        .child(when(
            move || expanded.get(),
            move || {
                let mut detail = view()
                    .w_full()
                    .min_w(px(0.))
                    .pl_1()
                    .pt_1()
                    .pb_0p5()
                    .gap_1p5();
                if !task_owned.is_empty() {
                    detail =
                        detail.child(muted(task_owned.clone()).text_size(px(12.)).select_text());
                }
                if let Some(ref aid) = pending_action_id_owned {
                    let aid_render = aid.clone();
                    detail = detail.child(dynamic(move || match inline_approval_state.get() {
                        Some(pa) => {
                            render_inline_approval_block(ui, aid_render.clone(), pa).into_element()
                        }
                        None => view().into_element(),
                    }));
                }
                if show_steps {
                    let toggle_steps = toggle_steps_key.clone();
                    let steps_list_data = steps_owned.clone();
                    let label_copy = steps_label.clone();
                    detail = detail
                        .child(
                            press_target()
                                .self_start()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .py_0p5()
                                .px_1()
                                .rounded(px(4.))
                                .hover(|s| s.bg(INSET))
                                .on_press(move || {
                                    state::toggle_tool_expanded(ui, toggle_steps.clone());
                                })
                                .child(
                                    muted(label_copy)
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM),
                                )
                                .child(
                                    muted(move || if steps_expanded.get() { "▾" } else { "▸" })
                                        .text_size(px(10.5)),
                                ),
                        )
                        .child(when(
                            move || steps_expanded.get(),
                            move || {
                                let mut col = view().w_full().min_w(px(0.)).pl_2().gap_1();
                                for step in &steps_list_data {
                                    let (glyph, color) =
                                        match step.status.trim().to_ascii_lowercase().as_str() {
                                            "completed" | "done" | "ok" => ("✓", SUCCESS),
                                            "failed" | "error" => ("!", ATTENTION),
                                            "running" | "in_progress" | "pending" | "" => {
                                                ("●", ACCENT)
                                            }
                                            _ => ("○", MUTED),
                                        };
                                    let mut step_row = view()
                                        .w_full()
                                        .min_w(px(0.))
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            text(glyph)
                                                .text_size(px(11.))
                                                .text_color(color)
                                                .flex_shrink_0(),
                                        )
                                        .child(
                                            label(step.name.clone())
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .flex_shrink_0(),
                                        );
                                    if let Some(step_detail) = step
                                        .detail
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    {
                                        step_row = step_row.child(
                                            muted(truncate_inline(step_detail, 96))
                                                .text_size(px(11.5))
                                                .truncate()
                                                .min_w(px(0.))
                                                .flex_1(),
                                        );
                                    }
                                    col = col.child(step_row);
                                }
                                col
                            },
                        ));
                }
                if let Some(sum) = summary_owned.as_deref() {
                    detail = detail.child(super::view::chat_rich_reader_pub(
                        ui,
                        &effective_thread_id,
                        sum,
                    ));
                }
                if let Some(err) = error_owned.as_deref() {
                    detail = detail.child(
                        label(err.to_owned())
                            .text_size(px(12.))
                            .text_color(ATTENTION)
                            .select_text(),
                    );
                }
                if ctrl_caps.any()
                    && let Some(ref rid) = ctrl_run_id
                {
                    detail = detail.child(render_inline_control_bar(
                        ui,
                        ctrl_thread_id.clone(),
                        rid.clone(),
                        ctrl_caps,
                    ));
                }
                detail
            },
        ))
        .into_element()
}

#[cfg(not(target_arch = "wasm32"))]
fn render_inline_control_bar(
    ui: Ui,
    thread_id: String,
    run_id: String,
    caps: InteractiveControlCaps,
) -> View {
    let orch = ui.chats.orchestration;
    let rid_busy = run_id.clone();
    let busy = computed(move || orch.control_busy.with(|s| s.contains(&rid_busy)));
    let rid_steer_check = run_id.clone();
    let steer_open = computed(move || {
        orch.inline_steer_open
            .with(|open| open.as_deref() == Some(rid_steer_check.as_str()))
    });

    let mut actions = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .pt_0p5();

    let mut left = view()
        .flex_row()
        .items_center()
        .gap_1()
        .flex_1()
        .min_w(px(0.));
    if caps.steer {
        let rid_toggle = run_id.clone();
        left = left.child(
            compact_action("Steer…", Variant::Secondary, move |_| {
                orch.inline_steer_open.update(|cur| {
                    if cur.as_deref() == Some(rid_toggle.as_str()) {
                        *cur = None;
                    } else {
                        *cur = Some(rid_toggle.clone());
                    }
                });
            })
            .disabled(move || busy.get()),
        );
    }
    if caps.resume {
        let tid = thread_id.clone();
        let rid = run_id.clone();
        left = left.child(
            compact_action("Resume", Variant::Secondary, move |_| {
                send_run_control(
                    ui,
                    tid.clone(),
                    rid.clone(),
                    AgentRunControlAction::Resume { text: None },
                );
            })
            .disabled(move || busy.get()),
        );
    }
    actions = actions.child(left);

    let mut right = view().flex_row().items_center().gap_1().flex_shrink_0();
    if caps.interrupt {
        let tid = thread_id.clone();
        let rid = run_id.clone();
        right = right.child(
            compact_action("Interrupt", Variant::Quiet, move |_| {
                send_run_control(
                    ui,
                    tid.clone(),
                    rid.clone(),
                    AgentRunControlAction::Interrupt,
                );
            })
            .disabled(move || busy.get()),
        );
    }
    if caps.kill {
        let tid = thread_id.clone();
        let rid = run_id.clone();
        right = right.child(
            compact_action("Stop", Variant::Quiet, move |_| {
                send_run_control(ui, tid.clone(), rid.clone(), AgentRunControlAction::Cancel);
            })
            .disabled(move || busy.get()),
        );
    }
    actions = actions.child(right);

    let tid_send = thread_id;
    let rid_send = run_id;
    view()
        .w_full()
        .min_w(px(0.))
        .gap_1()
        .child(actions)
        .child(when(
            move || steer_open.get(),
            move || {
                let tid = tid_send.clone();
                let rid = rid_send.clone();
                view()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(
                        nsh_base::input()
                            .value(move || orch.inline_steer_draft.get())
                            .on_change(move |v: &str| orch.inline_steer_draft.set(v.to_owned()))
                            .placeholder("Steer worker…")
                            .flex_1()
                            .min_w(px(0.))
                            .h(px(28.))
                            .px_2()
                            .rounded(px(6.))
                            .bg(INSET)
                            .text_size(px(12.))
                            .text_color(TEXT),
                    )
                    .child(
                        compact_action("Send", Variant::Primary, move |_| {
                            let text = orch.inline_steer_draft.get_untracked();
                            if !text.trim().is_empty() {
                                send_run_control(
                                    ui,
                                    tid.clone(),
                                    rid.clone(),
                                    AgentRunControlAction::Steer { text },
                                );
                            }
                        })
                        .disabled(move || {
                            busy.get() || orch.inline_steer_draft.with(|s| s.trim().is_empty())
                        }),
                    )
            },
        ))
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_swarm_anchor(
    ui: Ui,
    thread_id: &str,
    part_key: &str,
    swarm_id: &str,
    title: &str,
    status: &str,
    started_at: Option<u64>,
    finished_at: Option<u64>,
    roster: &[SwarmWorkerSummary],
    board_message_count: u32,
    latest_board_preview: Option<&SwarmBoardPreview>,
    attention_count: u16,
    plan_progress: Option<SwarmPlanProgress>,
    expanded_keys: Signal<BTreeSet<String>>,
) -> AnyElement {
    let anchor_key = format!("{part_key}:swarm:{swarm_id}");
    let anchor_key_check = anchor_key.clone();
    let anchor_key_toggle = anchor_key.clone();
    let status_owned = status.to_owned();
    let expanded = computed(move || {
        expanded_keys.with(|set| {
            is_swarm_anchor_expanded(&anchor_key_check, &status_owned, attention_count, set)
        })
    });

    let swarm_status = SwarmStatus::from_str_lossy(status);
    let rail_color = swarm_rail_color(swarm_status, attention_count);
    let clean_title = if title.trim().is_empty() {
        "Swarm".to_owned()
    } else {
        title.trim().to_owned()
    };
    let indicator_state = if attention_count > 0 {
        AgentRunVisualState::WaitingPermission
    } else {
        match swarm_status {
            SwarmStatus::Active => AgentRunVisualState::Running,
            SwarmStatus::Waiting => AgentRunVisualState::Waiting,
            SwarmStatus::Completed => AgentRunVisualState::Completed,
            SwarmStatus::Failed => AgentRunVisualState::Failed,
            SwarmStatus::Cancelled => AgentRunVisualState::Cancelled,
        }
    };
    let elapsed_el = desktop_elapsed_el(
        ui,
        started_at,
        finished_at,
        swarm_status == SwarmStatus::Active,
    );
    let collapsed_meta = format_swarm_collapsed_summary(roster, board_message_count, plan_progress);

    let mut header_press = press_target()
        .flex_1()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5()
        .py_0p5()
        .px_1()
        .rounded(px(4.))
        .hover(|s| s.bg(INSET))
        .on_press(move || {
            let cur = expanded.get_untracked();
            toggle_pinned_expansion(ui, &anchor_key_toggle, cur);
        })
        .child(desktop_status_indicator(indicator_state))
        .child(
            label(format!("Swarm · {clean_title}"))
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .truncate()
                .min_w(px(0.))
                .flex_1(),
        );

    let collapsed_meta_sig = collapsed_meta.clone();
    header_press = header_press.child(dynamic(move || {
        if !expanded.get() && !collapsed_meta_sig.is_empty() {
            muted(collapsed_meta_sig.clone())
                .text_size(px(11.5))
                .flex_shrink_0()
                .into_element()
        } else if let Some(plan) = plan_progress
            && plan.total > 0
        {
            muted(format!("{}/{} plan", plan.done, plan.total))
                .text_size(px(11.5))
                .tabular_nums()
                .flex_shrink_0()
                .into_element()
        } else {
            view().into_element()
        }
    }));

    if let Some(elapsed) = elapsed_el {
        header_press = header_press.child(elapsed);
    }

    header_press = header_press.child(
        muted(move || if expanded.get() { "▾" } else { "▸" })
            .text_size(px(11.))
            .flex_shrink_0(),
    );

    let inspect_tid = thread_id.to_owned();
    let inspect_sid = swarm_id.to_owned();
    let inspect_title = clean_title.clone();
    let header_row = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(header_press)
        .child(compact_action("Inspect ↗", Variant::Quiet, move |_| {
            open_swarm_inspector(
                ui,
                inspect_tid.clone(),
                inspect_sid.clone(),
                inspect_title.clone(),
                InspectorTab::Board,
                None,
            );
        }));

    let roster_owned = roster.to_vec();
    let preview_owned = latest_board_preview.cloned();
    let tid_body = thread_id.to_owned();
    let sid_body = swarm_id.to_owned();
    let title_body = clean_title;

    view()
        .w_full()
        .min_w(px(0.))
        .pl_2p5()
        .py_1()
        .border_l(px(2.))
        .border_color(rail_color)
        .gap_1()
        .child(header_row)
        .child(when(
            move || expanded.get(),
            move || {
                let mut body = view().w_full().min_w(px(0.)).gap_1().pt_0p5();
                if !roster_owned.is_empty() {
                    body = body.child(hairline_sep());
                    let visible = roster_owned.len().min(MAX_INLINE_SWARM_VISIBLE_WORKERS);
                    for worker in &roster_owned[..visible] {
                        let w_state = classify_agent_run_status(&worker.status);
                        let w_tid = tid_body.clone();
                        let w_sid = sid_body.clone();
                        let w_title = title_body.clone();
                        let w_run_id = worker.run_id.clone();
                        let mut w_row = press_target()
                            .w_full()
                            .min_w(px(0.))
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .py_0p5()
                            .px_1()
                            .rounded(px(4.))
                            .hover(|s| s.bg(INSET))
                            .on_press(move || {
                                open_swarm_inspector(
                                    ui,
                                    w_tid.clone(),
                                    w_sid.clone(),
                                    w_title.clone(),
                                    InspectorTab::Transcript,
                                    Some(w_run_id.clone()),
                                );
                            })
                            .child(desktop_status_indicator(w_state))
                            .child(
                                label(format!("@{}", worker.name.trim_start_matches('@')))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(TEXT)
                                    .flex_shrink_0(),
                            );
                        if let Some(m) = worker
                            .model
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            w_row =
                                w_row.child(muted(m.to_owned()).text_size(px(11.)).flex_shrink_0());
                        }
                        if w_state == AgentRunVisualState::WaitingPermission
                            || worker.attention_count > 0
                        {
                            w_row = w_row.child(attention_chip("Approval"));
                        }
                        if let Some(act) = worker
                            .latest_activity
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            w_row = w_row.child(
                                muted(truncate_inline(act, 72))
                                    .text_size(px(11.5))
                                    .truncate()
                                    .min_w(px(0.))
                                    .flex_1(),
                            );
                        } else {
                            w_row = w_row.child(
                                muted(agent_run_status_label(w_state))
                                    .text_size(px(11.5))
                                    .flex_1()
                                    .min_w(px(0.)),
                            );
                        }
                        body = body.child(w_row);
                    }
                    if roster_owned.len() > MAX_INLINE_SWARM_VISIBLE_WORKERS {
                        let extra = roster_owned.len() - MAX_INLINE_SWARM_VISIBLE_WORKERS;
                        let m_tid = tid_body.clone();
                        let m_sid = sid_body.clone();
                        let m_title = title_body.clone();
                        body = body.child(
                            press_target()
                                .self_start()
                                .px_1()
                                .py_0p5()
                                .rounded(px(4.))
                                .hover(|s| s.bg(INSET))
                                .on_press(move || {
                                    open_swarm_inspector(
                                        ui,
                                        m_tid.clone(),
                                        m_sid.clone(),
                                        m_title.clone(),
                                        InspectorTab::Roster,
                                        None,
                                    );
                                })
                                .child(
                                    text(format!("+{extra} more"))
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(ACCENT),
                                ),
                        );
                    }
                }

                if board_message_count > 0 || preview_owned.is_some() || attention_count > 0 {
                    body = body.child(hairline_sep());
                }

                if board_message_count > 0 || preview_owned.is_some() {
                    let b_tid = tid_body.clone();
                    let b_sid = sid_body.clone();
                    let b_title = title_body.clone();
                    let mut board_row = press_target()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .py_0p5()
                        .px_1()
                        .rounded(px(4.))
                        .hover(|s| s.bg(INSET))
                        .on_press(move || {
                            open_swarm_inspector(
                                ui,
                                b_tid.clone(),
                                b_sid.clone(),
                                b_title.clone(),
                                InspectorTab::Board,
                                None,
                            );
                        })
                        .child(
                            label(format!("Board ({board_message_count})"))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(MUTED)
                                .flex_shrink_0(),
                        );
                    if let Some(ref prev) = preview_owned {
                        board_row = board_row.child(
                            muted(format!(
                                "#{} @{}: {}",
                                prev.seq,
                                prev.sender.trim_start_matches('@'),
                                truncate_inline(&prev.text, 96)
                            ))
                            .text_size(px(11.5))
                            .truncate()
                            .min_w(px(0.))
                            .flex_1(),
                        );
                    }
                    body = body.child(board_row);
                }

                if attention_count > 0 {
                    let r_tid = tid_body.clone();
                    let r_sid = sid_body.clone();
                    let r_title = title_body.clone();
                    let attn_label = if attention_count == 1 {
                        "1 approval pending".to_owned()
                    } else {
                        format!("{attention_count} approvals pending")
                    };
                    body = body.child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px_1()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(status_dot(ATTENTION))
                                    .child(
                                        text(attn_label)
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(ATTENTION),
                                    ),
                            )
                            .child(compact_action("Review →", Variant::Quiet, move |_| {
                                open_swarm_inspector(
                                    ui,
                                    r_tid.clone(),
                                    r_sid.clone(),
                                    r_title.clone(),
                                    InspectorTab::Roster,
                                    None,
                                );
                            })),
                    );
                }
                body
            },
        ))
        .into_element()
}

// ---------------------------------------------------------------------------
// Desktop Orchestration Inspector (Right Workbench `Swarm` Tab)
// ---------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SwarmSwitcherEntry {
    pub(crate) thread_id: String,
    pub(crate) thread_title: String,
    pub(crate) swarm_id: String,
    pub(crate) title: String,
    pub(crate) status: SwarmStatus,
    pub(crate) working: u16,
    pub(crate) total: u16,
    pub(crate) waiting_permission: u16,
    pub(crate) plan_progress: Option<SwarmPlanProgress>,
    pub(crate) started_at: u64,
    pub(crate) finished_at: Option<u64>,
    pub(crate) updated_at: u64,
    pub(crate) in_current_thread: bool,
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn collect_switcher_swarms_untracked(ui: Ui) -> Vec<SwarmSwitcherEntry> {
    let selected_tid = ui.chats.selected_thread.get_untracked();
    let rpc_swarms = ui
        .chats
        .orchestration
        .swarm_list
        .with_untracked(|l| l.swarms.clone());

    let mut thread_meta: BTreeMap<String, (String, Option<ThreadOrchestrationBadge>)> =
        BTreeMap::new();
    ui.snapshot.with_untracked(|s| {
        for t in &s.chat_threads {
            let label = if t.title.trim().is_empty() {
                "Thread".to_owned()
            } else {
                t.title.trim().to_owned()
            };
            thread_meta.insert(t.id.clone(), (label, t.active_orchestration.clone()));
        }
    });

    let mut by_key: BTreeMap<(String, String), SwarmSwitcherEntry> = BTreeMap::new();

    for sw in rpc_swarms {
        let tid = sw.thread_id.clone();
        let (thread_title, badge) = thread_meta
            .get(&tid)
            .cloned()
            .unwrap_or_else(|| ("Thread".to_owned(), None));
        let (working, total, waiting_permission) = badge
            .as_ref()
            .filter(|b| b.active_swarm_id.as_deref() == Some(sw.id.as_str()))
            .map(|b| (b.swarm_working, b.swarm_total, b.waiting_permission_count))
            .unwrap_or((0, 0, 0));
        let title = if sw.title.trim().is_empty() {
            thread_title.clone()
        } else {
            sw.title.trim().to_owned()
        };
        let in_current_thread = !selected_tid.is_empty() && tid == selected_tid;
        by_key.insert(
            (tid.clone(), sw.id.clone()),
            SwarmSwitcherEntry {
                thread_id: tid,
                thread_title,
                swarm_id: sw.id,
                title,
                status: sw.status,
                working,
                total,
                waiting_permission,
                plan_progress: compute_swarm_plan_progress(&sw.plan_steps),
                started_at: sw.started_at,
                finished_at: sw.finished_at,
                updated_at: sw.updated_at,
                in_current_thread,
            },
        );
    }

    // Also include any active swarms surfaced in `snapshot.chat_threads` (0ms fallback & multi-host).
    for (tid, (thread_title, badge)) in thread_meta {
        let Some(o) = badge else {
            continue;
        };
        let Some(sid) = o.active_swarm_id.clone() else {
            continue;
        };
        let key = (tid.clone(), sid.clone());
        if let Some(existing) = by_key.get_mut(&key) {
            existing.working = existing.working.max(o.swarm_working);
            existing.total = existing.total.max(o.swarm_total);
            existing.waiting_permission =
                existing.waiting_permission.max(o.waiting_permission_count);
            continue;
        }
        let in_current_thread = !selected_tid.is_empty() && tid == selected_tid;
        by_key.insert(
            key,
            SwarmSwitcherEntry {
                thread_id: tid,
                thread_title: thread_title.clone(),
                swarm_id: sid,
                title: thread_title,
                status: SwarmStatus::Active,
                working: o.swarm_working,
                total: o.swarm_total,
                waiting_permission: o.waiting_permission_count,
                plan_progress: None,
                started_at: 0,
                finished_at: None,
                updated_at: 0,
                in_current_thread,
            },
        );
    }

    let mut list: Vec<SwarmSwitcherEntry> = by_key.into_values().collect();
    list.sort_by(|a, b| {
        b.in_current_thread
            .cmp(&a.in_current_thread)
            .then_with(|| b.status.is_active().cmp(&a.status.is_active()))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.swarm_id.cmp(&b.swarm_id))
    });
    list
}

#[cfg(not(target_arch = "wasm32"))]
fn swarm_status_glyph(status: SwarmStatus, waiting_permission: u16) -> &'static str {
    if waiting_permission > 0 {
        "◉"
    } else {
        match status {
            SwarmStatus::Active => "●",
            SwarmStatus::Waiting => "◌",
            SwarmStatus::Completed => "✓",
            SwarmStatus::Failed => "!",
            SwarmStatus::Cancelled => "–",
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn open_swarm_owning_thread(ui: Ui, thread_id: String, swarm_id: String, title: String) {
    let orch = ui.chats.orchestration;
    let cur_tab = orch.tab.get_untracked();
    let cur_worker = orch
        .transcript_data
        .with_untracked(|t| (!t.selected_run_id.is_empty()).then(|| t.selected_run_id.clone()));
    state::open_thread(ui, thread_id.clone());
    open_swarm_inspector(ui, thread_id, swarm_id, title, cur_tab, cur_worker);
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn build_swarm_switcher_menu(
    ui: Ui,
    active_swarm_id: Option<&str>,
    active_thread_id: Option<&str>,
    active_title: Option<&str>,
) -> Vec<MenuItem> {
    let entries = collect_switcher_swarms_untracked(ui);
    let selected_tid = ui.chats.selected_thread.get_untracked();
    let mut items = Vec::new();

    let (current_entries, other_entries): (Vec<_>, Vec<_>) =
        entries.into_iter().partition(|e| e.in_current_thread);

    for entry in current_entries {
        let is_cur = active_swarm_id == Some(entry.swarm_id.as_str())
            && active_thread_id.is_none_or(|t| t == entry.thread_id);
        let glyph = swarm_status_glyph(entry.status, entry.waiting_permission);
        let mut lbl = format!("{glyph} {}", entry.title);
        if let Some(plan) = entry.plan_progress {
            lbl.push_str(&format!(" · {}/{}", plan.done, plan.total));
        } else if entry.total > 0 {
            lbl.push_str(&format!(" · {}/{}", entry.working, entry.total));
        }
        let tid = entry.thread_id;
        let sid = entry.swarm_id;
        let title = entry.title;
        items.push(MenuItem::new(lbl).checked(is_cur).on_select(move || {
            open_swarm_inspector(
                ui,
                tid.clone(),
                sid.clone(),
                title.clone(),
                InspectorTab::Board,
                None,
            );
        }));
    }

    if !items.is_empty() && !other_entries.is_empty() {
        items.push(MenuItem::separator());
    }

    for entry in other_entries {
        let is_cur = active_swarm_id == Some(entry.swarm_id.as_str())
            && active_thread_id.is_none_or(|t| t == entry.thread_id);
        let glyph = swarm_status_glyph(entry.status, entry.waiting_permission);
        let lbl = if entry.title == entry.thread_title {
            format!("{glyph} {}", entry.title)
        } else {
            format!("{glyph} {} · {}", entry.title, entry.thread_title)
        };
        let tid = entry.thread_id;
        let sid = entry.swarm_id;
        let title = entry.title;
        items.push(MenuItem::new(lbl).checked(is_cur).on_select(move || {
            open_swarm_inspector(
                ui,
                tid.clone(),
                sid.clone(),
                title.clone(),
                InspectorTab::Board,
                None,
            );
        }));
    }

    if let (Some(tid), Some(sid)) = (active_thread_id, active_swarm_id)
        && !tid.is_empty()
        && tid != selected_tid
    {
        if !items.is_empty() {
            items.push(MenuItem::separator());
        }
        let open_tid = tid.to_owned();
        let open_sid = sid.to_owned();
        let open_title = active_title.unwrap_or("Swarm").to_owned();
        items.push(MenuItem::new("Open Thread ↗").on_select(move || {
            open_swarm_owning_thread(ui, open_tid.clone(), open_sid.clone(), open_title.clone());
        }));
    }

    if items.is_empty() {
        items.push(MenuItem::new("No swarms").disabled(true));
    }
    items
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn render_pin_toggle(ui: Ui) -> impl IntoElement {
    let pinned = ui.files.swarm_pinned;
    press_target()
        .h(px(20.))
        .px_1p5()
        .rounded(px(4.))
        .flex_row()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .bg(move || if pinned.get() { SELECTED } else { CLEAR })
        .hover(|s| s.bg(INSET))
        .focus(|s| s.border_1().border_color(ACCENT))
        .accessibility_label("Pin Swarm tab")
        .tooltip(hint_tooltip(move || {
            if pinned.get() {
                "Unpin Swarm tab"
            } else {
                "Pin Swarm tab"
            }
        }))
        .on_press(move || {
            pinned.update(|p| *p = !*p);
        })
        .child(
            text(move || if pinned.get() { "Pinned" } else { "Pin" })
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(move || if pinned.get() { ACCENT } else { MUTED }),
        )
}

#[cfg(not(target_arch = "wasm32"))]
fn resolve_worker_worktree(
    ui: Ui,
    thread_id: &str,
    worker: &AgentRunRecord,
) -> Option<crate::files::WorkbenchWorkerWorktree> {
    let path = worker
        .workspace_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())?;
    let mode = worker
        .workspace_mode
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or("worktree")
        .to_owned();
    let (project_id, host_id, branch) = ui.snapshot.with_untracked(|s| {
        let project_id = state::thread_scope_project_id(s, thread_id)
            .or_else(|| ui.files.workbench_project.get_untracked())
            .unwrap_or_else(|| ui.project.get_untracked());
        let host_id = canban_types::split_qualified_host_id(thread_id)
            .map(|(h, _)| h.to_owned())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| s.host_of(thread_id).to_owned());
        let host_id = if host_id.is_empty() {
            "local".to_owned()
        } else {
            host_id
        };
        let branch = s
            .worktrees
            .iter()
            .find(|w| w.path.trim() == path)
            .map(|w| w.branch.clone())
            .unwrap_or_default();
        (project_id, host_id, branch)
    });
    Some(crate::files::WorkbenchWorkerWorktree {
        worker_name: run_display_label(worker),
        mode,
        project_id,
        host_id,
        worktree_path: path.to_owned(),
        branch,
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn render_worker_worktree_actions(ui: Ui, wt: crate::files::WorkbenchWorkerWorktree) -> View {
    let btn = |label_txt: &'static str,
               hint: &'static str,
               wt_target: crate::files::WorkbenchWorkerWorktree,
               tab: crate::files::sidebar::WorkbenchTab| {
        let mut txt = text(label_txt)
            .text_size(px(10.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(TEXT);
        if label_txt == ">_" {
            txt = txt.font_family(MONO_FONT);
        }
        press_target()
            .h(px(20.))
            .px_1p5()
            .rounded(px(4.))
            .bg(INSET)
            .hover(|s| s.bg(SELECTED))
            .focus(|s| s.border_1().border_color(ACCENT))
            .items_center()
            .justify_center()
            .tooltip(hint_tooltip(hint))
            .on_press(move || {
                crate::files::sidebar::open_worker_worktree_tab(ui, wt_target.clone(), tab);
            })
            .child(txt)
    };
    view()
        .flex_row()
        .items_center()
        .gap(px(3.))
        .flex_shrink_0()
        .child(btn(
            "Diff",
            "Open worker diff",
            wt.clone(),
            crate::files::sidebar::WorkbenchTab::Diff,
        ))
        .child(btn(
            "Files",
            "Browse worker files",
            wt.clone(),
            crate::files::sidebar::WorkbenchTab::Files,
        ))
        .child(btn(
            ">_",
            "Open worker shell",
            wt,
            crate::files::sidebar::WorkbenchTab::Shell,
        ))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn render_inspector_pane(ui: Ui) -> AnyElement {
    let orch = ui.chats.orchestration;

    view()
        .size_full()
        .min_w(px(0.))
        .min_h(px(0.))
        .flex_col()
        .bg(BACKGROUND)
        .child(dynamic(move || {
            let Some(target) = orch.target.get() else {
                return view().into_element();
            };
            match target {
                InspectorTarget::Swarm {
                    thread_id,
                    swarm_id,
                    title,
                } => render_swarm_inspector(ui, thread_id, swarm_id, title).into_element(),
                InspectorTarget::Subagent {
                    thread_id,
                    run_id,
                    role,
                    ..
                } => render_subagent_inspector(ui, thread_id, run_id, role).into_element(),
            }
        }))
        .into_element()
}

#[cfg(not(target_arch = "wasm32"))]
fn render_swarm_context_strip(ui: Ui, thread_id: String, swarm_id: String, title: String) -> View {
    let orch = ui.chats.orchestration;
    let switcher_ref = element_ref();

    let board_unread = computed(move || {
        let tab = orch.tab.get();
        let head = orch.swarm_data.with(|s| s.board_head_seq);
        let seen = orch.board_data.with(|b| b.last_seen_seq);
        board_unread_count(tab, head, seen)
    });

    let header_meta = computed(move || {
        orch.swarm_data.with(|d| {
            let (status, started_at, finished_at, sw_title) = match d.swarm.as_ref() {
                Some(sw) => (
                    sw.status,
                    (sw.started_at > 0).then_some(sw.started_at),
                    sw.finished_at,
                    (!sw.title.trim().is_empty()).then(|| sw.title.trim().to_owned()),
                ),
                None => (SwarmStatus::Active, None, None, None),
            };
            let attention = d
                .roster
                .iter()
                .filter(|w| w.status == AgentRunStatus::WaitingPermission)
                .count() as u16;
            let plan = compute_swarm_plan_progress(&d.plan_steps);
            (status, attention, started_at, finished_at, plan, sw_title)
        })
    });

    let tid_cross = thread_id.clone();
    let is_cross_thread = computed(move || {
        let cur = ui.chats.selected_thread.get();
        !tid_cross.is_empty() && !cur.is_empty() && cur != tid_cross
    });

    let tid_menu = thread_id.clone();
    let sid_menu = swarm_id.clone();
    let title_menu = title.clone();
    let title_fallback = title.clone();

    let switcher_btn = press_target()
        .element_ref(&switcher_ref)
        .h(px(22.))
        .px_1p5()
        .rounded(px(4.))
        .flex_row()
        .items_center()
        .gap_1()
        .min_w(px(0.))
        .hover(|s| s.bg(INSET))
        .focus(|s| s.border_1().border_color(ACCENT))
        .on_press(move || {
            let cur_title = header_meta
                .get_untracked()
                .5
                .unwrap_or_else(|| title_menu.clone());
            fetch_swarm_list(ui, Some(tid_menu.clone()), true);
            let items = build_swarm_switcher_menu(
                ui,
                Some(sid_menu.as_str()),
                Some(tid_menu.as_str()),
                Some(cur_title.as_str()),
            );
            ui.spawn(async move {
                if let Some(bounds) = switcher_ref.measure().await {
                    popup_menu_at(
                        items,
                        point(bounds.page.x, bounds.page.y + bounds.frame.size.height),
                    )
                    .await;
                }
            });
        })
        .child(dynamic(move || {
            let (status, attention, _, _, _, _) = header_meta.get();
            let indicator_state = if attention > 0 {
                AgentRunVisualState::WaitingPermission
            } else {
                match status {
                    SwarmStatus::Active => AgentRunVisualState::Running,
                    SwarmStatus::Waiting => AgentRunVisualState::Waiting,
                    SwarmStatus::Completed => AgentRunVisualState::Completed,
                    SwarmStatus::Failed => AgentRunVisualState::Failed,
                    SwarmStatus::Cancelled => AgentRunVisualState::Cancelled,
                }
            };
            desktop_status_indicator(indicator_state)
        }))
        .child(
            text(move || {
                header_meta
                    .get()
                    .5
                    .unwrap_or_else(|| title_fallback.clone())
            })
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(TEXT)
            .truncate()
            .min_w(px(0.)),
        )
        .child(muted("▾").text_size(px(10.)).flex_shrink_0());

    let tid_open_thread = thread_id;
    let sid_open_thread = swarm_id;
    let title_open_thread = title;

    let open_thread_btn = when(
        move || is_cross_thread.get(),
        move || {
            let tid = tid_open_thread.clone();
            let sid = sid_open_thread.clone();
            let ttl = title_open_thread.clone();
            press_target()
                .h(px(20.))
                .px_1p5()
                .rounded(px(4.))
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .tooltip(hint_tooltip("Open swarm thread"))
                .on_press(move || {
                    let cur_title = header_meta.get_untracked().5.unwrap_or_else(|| ttl.clone());
                    open_swarm_owning_thread(ui, tid.clone(), sid.clone(), cur_title);
                })
                .child(
                    text("Open Thread ↗")
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(ACCENT),
                )
        },
    );

    let middle_meta = dynamic(move || {
        let (status, _, started_at, finished_at, plan, _) = header_meta.get();
        let mut row = view().flex_row().items_center().gap_1p5().flex_shrink_0();
        if let Some(elapsed) =
            desktop_elapsed_el(ui, started_at, finished_at, status == SwarmStatus::Active)
        {
            row = row.child(elapsed);
        }
        if let Some(p) = plan
            && p.total > 0
        {
            row = row.child(
                muted(format!("{}/{}", p.done, p.total))
                    .font_family(MONO_FONT)
                    .text_size(px(10.5))
                    .tabular_nums()
                    .flex_shrink_0(),
            );
        }
        row.into_element()
    });

    let seg_btn = move |label_txt: &'static str, target_tab: InspectorTab| {
        press_target()
            .h(px(20.))
            .px_1p5()
            .rounded(px(3.5))
            .flex_row()
            .items_center()
            .gap_1()
            .flex_shrink_0()
            .bg(move || {
                if orch.tab.get() == target_tab {
                    SELECTED
                } else {
                    CLEAR
                }
            })
            .hover(|s| s.bg(INSET))
            .focus(|s| s.border_1().border_color(ACCENT))
            .on_press(move || select_inspector_tab(ui, target_tab))
            .child(
                text(label_txt)
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(move || {
                        if orch.tab.get() == target_tab {
                            TEXT
                        } else {
                            MUTED
                        }
                    }),
            )
            .child(when(
                move || {
                    (target_tab == InspectorTab::Board && board_unread.get() > 0)
                        || (target_tab == InspectorTab::Roster
                            && orch.tab.get() != InspectorTab::Roster
                            && header_meta.get().1 > 0)
                },
                move || {
                    let dot_color = if target_tab == InspectorTab::Roster {
                        ATTENTION
                    } else {
                        ACCENT
                    };
                    view()
                        .w(px(5.))
                        .h(px(5.))
                        .rounded(px(2.5))
                        .bg(dot_color)
                        .flex_shrink_0()
                },
            ))
    };

    let sub_view_seg = view()
        .flex_row()
        .items_center()
        .gap(px(2.))
        .p(px(2.))
        .rounded(px(5.))
        .bg(INSET)
        .flex_shrink_0()
        .child(seg_btn("Feed", InspectorTab::Board))
        .child(seg_btn("Roster", InspectorTab::Roster))
        .child(seg_btn("Trace", InspectorTab::Transcript));

    view()
        .w_full()
        .h(px(30.))
        .px_2()
        .bg(BACKGROUND)
        .border_b_1()
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .flex_shrink_0()
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .gap_1()
                .child(switcher_btn)
                .child(open_thread_btn),
        )
        .child(middle_meta)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .child(sub_view_seg)
                .child(render_pin_toggle(ui)),
        )
}

#[cfg(not(target_arch = "wasm32"))]
fn render_swarm_inspector(ui: Ui, thread_id: String, swarm_id: String, title: String) -> View {
    let orch = ui.chats.orchestration;
    let tid_body = thread_id.clone();

    view()
        .size_full()
        .min_w(px(0.))
        .min_h(px(0.))
        .flex_col()
        .bg(BACKGROUND)
        .child(render_swarm_context_strip(ui, thread_id, swarm_id, title))
        .child(
            view()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .flex_col()
                .bg(BACKGROUND)
                .child(dynamic(move || match orch.tab.get() {
                    InspectorTab::Roster => {
                        render_inspector_roster_tab(ui, &tid_body).into_element()
                    }
                    InspectorTab::Board => {
                        render_inspector_board_tab(ui, tid_body.clone()).into_element()
                    }
                    InspectorTab::Transcript => {
                        render_inspector_transcript_tab(ui, &tid_body, true).into_element()
                    }
                })),
        )
}

#[cfg(not(target_arch = "wasm32"))]
fn render_subagent_inspector(ui: Ui, thread_id: String, _run_id: String, role: String) -> View {
    let orch = ui.chats.orchestration;
    let run_meta = computed(move || {
        orch.transcript_data.with(|td| {
            td.run.as_ref().map(|r| {
                (
                    classify_agent_run_enum(r.status),
                    (r.started_at > 0).then_some(r.started_at),
                    r.finished_at,
                )
            })
        })
    });

    let strip = view()
        .w_full()
        .h(px(30.))
        .px_2()
        .bg(BACKGROUND)
        .border_b_1()
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .flex_shrink_0()
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(dynamic(move || {
                    let st = run_meta
                        .get()
                        .map(|(s, _, _)| s)
                        .unwrap_or(AgentRunVisualState::Running);
                    desktop_status_indicator(st)
                }))
                .child(
                    label(role)
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(TEXT)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                ),
        )
        .child(dynamic(move || {
            if let Some((st, start, finish)) = run_meta.get()
                && let Some(el) =
                    desktop_elapsed_el(ui, start, finish, st == AgentRunVisualState::Running)
            {
                el
            } else {
                view().into_element()
            }
        }))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .child(render_pin_toggle(ui))
                .child(
                    press_target()
                        .w(px(20.))
                        .h(px(20.))
                        .rounded(px(4.))
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .accessibility_label("Close Inspector")
                        .on_press(move || close_inspector(ui))
                        .child(icon_tinted(Icon::Close, MUTED).w(px(12.)).h(px(12.))),
                ),
        );

    view()
        .size_full()
        .min_w(px(0.))
        .min_h(px(0.))
        .flex_col()
        .bg(BACKGROUND)
        .child(strip)
        .child(
            view()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .flex_col()
                .bg(BACKGROUND)
                .child(render_inspector_transcript_tab(ui, &thread_id, false)),
        )
}

#[cfg(not(target_arch = "wasm32"))]
fn render_roster_approval_row(
    ui: Ui,
    worker_label: Option<String>,
    action_id: String,
    pending_action: Option<PendingAction>,
) -> View {
    let title = pending_action
        .as_ref()
        .map(|a| a.title.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Approval required".to_owned());
    let body: Option<String> = pending_action.as_ref().and_then(|a| {
        a.payload
            .get("body")
            .or_else(|| a.payload.get("command"))
            .or_else(|| a.payload.get("summary"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });
    let aid_approve = action_id.clone();
    let aid_reject = action_id.clone();
    let pa_approve = pending_action.clone();
    let pa_reject = pending_action;
    let aid_busy = action_id;
    let busy = computed(move || ui.chats.resolving_actions.with(|s| s.contains(&aid_busy)));

    let mut header = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5();
    if let Some(w_lbl) = worker_label {
        header = header.child(attention_chip_owned(w_lbl));
    }
    header = header.child(
        label(title)
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(TEXT)
            .truncate()
            .flex_1()
            .min_w(px(0.)),
    );

    let mut block = view().w_full().min_w(px(0.)).gap_1().child(header);
    if let Some(b) = body {
        block = block.child(
            muted(truncate_inline(&b, 180))
                .text_size(px(11.5))
                .select_text(),
        );
    }
    let options: Vec<canban_types::ActionCardOption> = pa_approve
        .as_ref()
        .and_then(|pa| pa.payload.get("options"))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let _ = &pa_reject;
    let mut btn_row = view().flex_row().flex_wrap().items_center().gap_1p5();
    if options.is_empty() {
        btn_row = btn_row
            .child(
                compact_action("Approve", Variant::Primary, move |_| {
                    state::resolve_action(
                        ui,
                        aid_approve.clone(),
                        "approve".to_owned(),
                        "Approve".to_owned(),
                    );
                })
                .disabled(move || busy.get()),
            )
            .child(
                compact_action("Reject", Variant::Secondary, move |_| {
                    state::resolve_action(
                        ui,
                        aid_reject.clone(),
                        "reject".to_owned(),
                        "Reject".to_owned(),
                    );
                })
                .disabled(move || busy.get()),
            );
    } else {
        for opt in options {
            let aid = aid_approve.clone();
            let opt_id = opt.id.clone();
            let opt_label = opt.label.clone();
            let variant = super::view::action_option_variant(&opt);
            btn_row = btn_row.child(
                compact_action(opt.label, variant, move |_| {
                    state::resolve_action(ui, aid.clone(), opt_id.clone(), opt_label.clone());
                })
                .disabled(move || busy.get()),
            );
        }
    }
    block.child(btn_row)
}

#[cfg(not(target_arch = "wasm32"))]
fn attention_chip_owned(label_text: String) -> View {
    view()
        .px_1p5()
        .py(px(1.))
        .rounded(px(4.))
        .bg(ATTENTION_SURFACE)
        .flex_shrink_0()
        .child(
            text(label_text)
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(ATTENTION),
        )
}

#[cfg(not(target_arch = "wasm32"))]
fn render_inspector_roster_tab(ui: Ui, thread_id: &str) -> impl IntoElement {
    let orch = ui.chats.orchestration;
    let tid = thread_id.to_owned();
    let tid_render = thread_id.to_owned();
    let thread_actions: Memo<Vec<PendingAction>> = computed(move || {
        ui.snapshot.with(|s| {
            s.pending_actions
                .iter()
                .filter(|a| pending_action_matches_thread(&a.thread_id, &tid))
                .cloned()
                .collect()
        })
    });
    scroll()
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .bg(BACKGROUND)
        .child(dynamic(move || {
            let data = orch.swarm_data.get();
            let pending_actions = thread_actions.get();
            let runtime_caps = runtime_orchestration_caps_for_thread(ui, &tid_render);
            let mut col = view().w_full().min_w(px(0.)).bg(BACKGROUND);

            if data.loading && data.swarm.is_none() {
                return col
                    .px_3()
                    .py_2p5()
                    .child(muted("Loading…").text_size(px(12.)))
                    .into_element();
            }
            if !data.error.is_empty() {
                col = col.child(
                    view()
                        .w_full()
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(BORDER)
                        .child(
                            label(data.error.clone())
                                .text_size(px(12.))
                                .text_color(DANGER),
                        ),
                );
            }

            // 1. Pinned Approvals Section (ONLY when attention_count > 0; 2px ATTENTION left rail).
            let mut approvals: Vec<(Option<String>, String, Option<PendingAction>)> = Vec::new();
            let mut seen_action_ids: BTreeSet<String> = BTreeSet::new();
            for worker in &data.roster {
                if classify_agent_run_enum(worker.status) == AgentRunVisualState::WaitingPermission
                    && let Some(ref aid) = worker.pending_action_id
                    && let Some(pa) = lookup_inline_pending_action(&pending_actions, aid)
                    && seen_action_ids.insert(aid.clone())
                {
                    approvals.push((Some(run_display_label(worker)), aid.clone(), pa));
                }
            }
            for pa in &pending_actions {
                if pa.status.is_open()
                    && seen_action_ids.insert(pa.id.clone())
                    && let Some(tag) = pending_action_source_tag(pa)
                {
                    approvals.push((Some(tag), pa.id.clone(), Some(pa.clone())));
                }
            }

            if !approvals.is_empty() {
                let mut approvals_body = view()
                    .flex_1()
                    .min_w(px(0.))
                    .pl_2p5()
                    .pr_3()
                    .py_2()
                    .gap_2()
                    .child(
                        text(format!("APPROVALS · {}", approvals.len()))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ATTENTION),
                    );
                for (idx, (worker_tag, aid, pa)) in approvals.into_iter().enumerate() {
                    if idx > 0 {
                        approvals_body = approvals_body.child(hairline_sep());
                    }
                    approvals_body =
                        approvals_body.child(render_roster_approval_row(ui, worker_tag, aid, pa));
                }
                col = col.child(
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .items_stretch()
                        .border_b_1()
                        .border_color(BORDER)
                        .child(
                            view()
                                .w(px(2.))
                                .flex_shrink_0()
                                .self_stretch()
                                .bg(ATTENTION),
                        )
                        .child(approvals_body),
                );
            }

            // 2. Flat High-Density Worker Rows (1px hairlines, 2px semantic left rails).
            col = col.child(
                view()
                    .w_full()
                    .px_3()
                    .py_1p5()
                    .border_b_1()
                    .border_color(BORDER)
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        muted(format!("WORKERS · {}", data.roster.len()))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .tabular_nums(),
                    ),
            );

            for worker in &data.roster {
                let st = classify_agent_run_enum(worker.status);
                let rail_color = agent_run_rail_color(st);
                let worker_label = run_display_label(worker);
                let wid_open = worker.id.clone();
                let wid_trace = worker.id.clone();
                let elapsed_el = desktop_elapsed_el(
                    ui,
                    (worker.started_at > 0).then_some(worker.started_at),
                    worker.finished_at,
                    st == AgentRunVisualState::Running,
                );
                let model_chip = worker
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let ws_mode_chip = worker
                    .workspace_mode
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("inherit"))
                    .map(str::to_owned);

                // Line 1: live dot + @name + model chip + workspace_mode chip + live elapsed + step_count
                let mut line1 = view()
                    .w_full()
                    .min_w(px(0.))
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(
                        press_target()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .min_w(px(0.))
                            .rounded(px(4.))
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .on_press(move || select_transcript_worker(ui, wid_open.clone()))
                            .child(desktop_status_indicator(st))
                            .child(
                                label(worker_label)
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(TEXT)
                                    .truncate()
                                    .min_w(px(0.)),
                            ),
                    );
                if let Some(m) = model_chip {
                    line1 = line1.child(inset_chip(m, MUTED));
                }
                if let Some(mode) = ws_mode_chip {
                    line1 = line1.child(inset_chip(mode, ACCENT));
                }
                if worker.depth > 1 {
                    line1 = line1.child(inset_chip(format!("d{}", worker.depth), MUTED));
                }
                line1 = line1.child(view().flex_1().min_w(px(0.)));
                if let Some(el) = elapsed_el {
                    line1 = line1.child(el);
                }
                if worker.step_count > 0 {
                    let steps_txt = if worker.step_count == 1 {
                        "1 tool".to_owned()
                    } else {
                        format!("{} tools", worker.step_count)
                    };
                    line1 = line1.child(
                        muted(steps_txt)
                            .font_family(MONO_FONT)
                            .text_size(px(10.5))
                            .tabular_nums()
                            .flex_shrink_0(),
                    );
                }

                // Line 2: error (DANGER when failed) OR latest_activity OR task summary
                let line2: Option<AnyElement> = if st == AgentRunVisualState::Failed
                    && let Some(err) = worker
                        .error
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    Some(
                        label(truncate_inline(err, 180))
                            .text_size(px(11.5))
                            .text_color(DANGER)
                            .select_text()
                            .into_element(),
                    )
                } else if let Some(act) = worker
                    .latest_activity
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(
                        muted(truncate_inline(act, 140))
                            .text_size(px(11.5))
                            .truncate()
                            .min_w(px(0.))
                            .into_element(),
                    )
                } else if !worker.task.trim().is_empty() {
                    Some(
                        muted(truncate_inline(&worker.task, 140))
                            .text_size(px(11.5))
                            .truncate()
                            .min_w(px(0.))
                            .into_element(),
                    )
                } else {
                    Some(
                        muted(agent_run_status_label(st))
                            .text_size(px(11.5))
                            .into_element(),
                    )
                };

                // Line 3: Trace › + capability-gated Steer/Stop/Resume + Cross-Workbench Worktree buttons
                let has_child_session = worker
                    .provider_session_id
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let ctrl_caps =
                    control_caps_for_run(runtime_caps, worker.status, has_child_session);
                let rid_busy = worker.id.clone();
                let busy = computed(move || orch.control_busy.with(|s| s.contains(&rid_busy)));

                let mut left_actions = view()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap_1()
                    .flex_1()
                    .min_w(px(0.))
                    .child(
                        press_target()
                            .h(px(20.))
                            .px_1p5()
                            .rounded(px(4.))
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .items_center()
                            .justify_center()
                            .on_press(move || select_transcript_worker(ui, wid_trace.clone()))
                            .child(
                                text("Trace ›")
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ACCENT),
                            ),
                    );

                if ctrl_caps.steer {
                    let rid_toggle = worker.id.clone();
                    left_actions = left_actions.child(
                        press_target()
                            .h(px(20.))
                            .px_1p5()
                            .rounded(px(4.))
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                if busy.get_untracked() {
                                    return;
                                }
                                orch.inline_steer_open.update(|cur| {
                                    if cur.as_deref() == Some(rid_toggle.as_str()) {
                                        *cur = None;
                                    } else {
                                        *cur = Some(rid_toggle.clone());
                                    }
                                });
                            })
                            .child(
                                text("Steer")
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(MUTED),
                            ),
                    );
                }
                if ctrl_caps.kill {
                    let tid_k = tid_render.clone();
                    let rid_k = worker.id.clone();
                    left_actions = left_actions.child(
                        press_target()
                            .h(px(20.))
                            .px_1p5()
                            .rounded(px(4.))
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                if !busy.get_untracked() {
                                    send_run_control(
                                        ui,
                                        tid_k.clone(),
                                        rid_k.clone(),
                                        AgentRunControlAction::Cancel,
                                    );
                                }
                            })
                            .child(
                                text("Stop")
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(MUTED),
                            ),
                    );
                }
                if ctrl_caps.resume {
                    let tid_r = tid_render.clone();
                    let rid_r = worker.id.clone();
                    left_actions = left_actions.child(
                        press_target()
                            .h(px(20.))
                            .px_1p5()
                            .rounded(px(4.))
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                if !busy.get_untracked() {
                                    send_run_control(
                                        ui,
                                        tid_r.clone(),
                                        rid_r.clone(),
                                        AgentRunControlAction::Resume { text: None },
                                    );
                                }
                            })
                            .child(
                                text("Resume")
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(MUTED),
                            ),
                    );
                }

                let mut actions_row = view()
                    .w_full()
                    .min_w(px(0.))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .child(left_actions);

                if let Some(wt) = resolve_worker_worktree(ui, &tid_render, worker) {
                    actions_row = actions_row.child(render_worker_worktree_actions(ui, wt));
                }

                let mut worker_body = view()
                    .flex_1()
                    .min_w(px(0.))
                    .pl_2p5()
                    .pr_3()
                    .py_2()
                    .gap_1()
                    .child(line1)
                    .children(line2)
                    .child(actions_row);

                if ctrl_caps.steer {
                    let rid_check = worker.id.clone();
                    let tid_send = tid_render.clone();
                    let rid_send = worker.id.clone();
                    let steer_open = computed(move || {
                        orch.inline_steer_open
                            .with(|open| open.as_deref() == Some(rid_check.as_str()))
                    });
                    worker_body = worker_body.child(when(
                        move || steer_open.get(),
                        move || {
                            let tid_submit = tid_send.clone();
                            let rid_submit = rid_send.clone();
                            let tid_btn = tid_send.clone();
                            let rid_btn = rid_send.clone();
                            view()
                                .w_full()
                                .pt_0p5()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    nsh_base::input()
                                        .value(move || orch.inline_steer_draft.get())
                                        .on_change(move |v: &str| {
                                            orch.inline_steer_draft.set(v.to_owned())
                                        })
                                        .on_submit(move |_: &str| {
                                            let txt = orch.inline_steer_draft.get_untracked();
                                            if !busy.get_untracked() && !txt.trim().is_empty() {
                                                send_run_control(
                                                    ui,
                                                    tid_submit.clone(),
                                                    rid_submit.clone(),
                                                    AgentRunControlAction::Steer { text: txt },
                                                );
                                            }
                                        })
                                        .placeholder("Steer worker…")
                                        .flex_1()
                                        .min_w(px(0.))
                                        .h(px(26.))
                                        .px_2()
                                        .rounded(px(5.))
                                        .bg(INSET)
                                        .text_size(px(11.5))
                                        .text_color(TEXT),
                                )
                                .child(
                                    compact_action("Send", Variant::Primary, move |_| {
                                        let txt = orch.inline_steer_draft.get_untracked();
                                        if !txt.trim().is_empty() {
                                            send_run_control(
                                                ui,
                                                tid_btn.clone(),
                                                rid_btn.clone(),
                                                AgentRunControlAction::Steer { text: txt },
                                            );
                                        }
                                    })
                                    .disabled(move || {
                                        busy.get()
                                            || orch.inline_steer_draft.with(|s| s.trim().is_empty())
                                    }),
                                )
                        },
                    ));
                }

                let worker_row = view()
                    .w_full()
                    .min_w(px(0.))
                    .flex_row()
                    .items_stretch()
                    .border_b_1()
                    .border_color(BORDER)
                    .child(
                        view()
                            .w(px(2.))
                            .flex_shrink_0()
                            .self_stretch()
                            .bg(rail_color),
                    )
                    .child(worker_body);

                col = col.child(worker_row);
            }

            // 3. Plan Checklist (1px top hairline, parity with backend compute_plan_progress).
            if let Some(plan) = compute_swarm_plan_progress(&data.plan_steps) {
                let mut owner_to_run_id: BTreeMap<String, String> = BTreeMap::new();
                for w in &data.roster {
                    if let Some(ref rn) = w.roster_name {
                        let key = normalize_handle(rn);
                        if !key.is_empty() {
                            owner_to_run_id.insert(key, w.id.clone());
                        }
                    }
                    let role_key = normalize_handle(&w.role);
                    if !role_key.is_empty() {
                        owner_to_run_id
                            .entry(role_key)
                            .or_insert_with(|| w.id.clone());
                    }
                }

                let mut plan_sec = view().w_full().min_w(px(0.)).px_3().py_2().gap_1p5().child(
                    muted(format!("PLAN · {}/{}", plan.done, plan.total))
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .tabular_nums(),
                );
                for step in &data.plan_steps {
                    let (glyph, color) = plan_step_glyph_and_color(&step.status);
                    let is_muted_step = matches!(
                        step.status.trim().to_ascii_lowercase().as_str(),
                        "done" | "completed" | "skipped"
                    );
                    let mut step_row = view()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(
                            text(glyph)
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(color)
                                .flex_shrink_0(),
                        )
                        .child(
                            label(step.label.clone())
                                .text_size(px(12.))
                                .text_color(if is_muted_step { MUTED } else { TEXT })
                                .flex_1()
                                .min_w(px(0.)),
                        );
                    if let Some(owner) = step
                        .owner
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let owner_display = format!("@{}", owner.trim_start_matches('@'));
                        if let Some(run_id) = owner_to_run_id.get(&normalize_handle(owner)).cloned()
                        {
                            step_row = step_row.child(
                                press_target()
                                    .px_1()
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .hover(|s| s.bg(INSET))
                                    .focus(|s| s.border_1().border_color(ACCENT))
                                    .flex_shrink_0()
                                    .on_press(move || select_transcript_worker(ui, run_id.clone()))
                                    .child(
                                        muted(owner_display)
                                            .font_family(MONO_FONT)
                                            .text_size(px(10.5)),
                                    ),
                            );
                        } else {
                            step_row = step_row.child(
                                muted(owner_display)
                                    .font_family(MONO_FONT)
                                    .text_size(px(10.5))
                                    .flex_shrink_0(),
                            );
                        }
                    }
                    plan_sec = plan_sec.child(step_row);
                }
                col = col.child(plan_sec);
            }

            col.into_element()
        }))
}

#[cfg(not(target_arch = "wasm32"))]
fn feed_pill_status_dot(state: AgentRunVisualState) -> AnyElement {
    match state {
        AgentRunVisualState::Running => live_dot(ACCENT).into_element(),
        AgentRunVisualState::WaitingPermission | AgentRunVisualState::Failed => {
            live_dot(ATTENTION).into_element()
        }
        AgentRunVisualState::Completed => status_dot(SUCCESS).into_element(),
        _ => status_dot(MUTED).into_element(),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn render_inspector_board_tab(ui: Ui, thread_id: String) -> View {
    let orch = ui.chats.orchestration;
    let scroll_ref = element_ref();
    let last_layout_height = stored(0.0_f32);
    let show_latest = signal(false);
    let scrolled_base_seq = signal(0u64);

    let swarm_is_live = computed(move || {
        orch.swarm_data
            .with(|d| d.swarm.as_ref().is_some_and(|s| s.status.is_active()))
    });

    let unread_below = computed(move || {
        if !show_latest.get() {
            return 0;
        }
        let base = scrolled_base_seq.get();
        let head = orch.board_data.with(|b| b.head_seq);
        if base > 0 {
            head.saturating_sub(base)
        } else {
            0
        }
    });

    // Pinned Compact Worker Pill Strip (1px bottom hairline).
    let worker_pill_strip = dynamic(move || {
        let roster = orch.swarm_data.with(|d| d.roster.clone());
        let active_filter = orch.board_worker_filter.get();
        if roster.is_empty() {
            return view().into_element();
        }
        let mut strip = view()
            .w_full()
            .min_w(px(0.))
            .px_2p5()
            .py_1()
            .bg(BACKGROUND)
            .border_b_1()
            .border_color(BORDER)
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_1()
            .flex_shrink_0();

        let all_active = active_filter.is_none();
        strip = strip.child(
            press_target()
                .h(px(20.))
                .px_1p5()
                .rounded(px(4.))
                .bg(if all_active { SELECTED } else { INSET })
                .hover(|s| s.bg(SELECTED))
                .focus(|s| s.border_1().border_color(ACCENT))
                .items_center()
                .justify_center()
                .on_press(move || orch.board_worker_filter.set(None))
                .child(
                    text("All")
                        .text_size(px(11.))
                        .font_weight(if all_active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if all_active { TEXT } else { MUTED }),
                ),
        );

        for w in &roster {
            let st = classify_agent_run_enum(w.status);
            let display = run_display_label(w);
            let handle = normalize_handle(&display);
            let is_selected = active_filter.as_deref() == Some(handle.as_str());
            let handle_toggle = handle.clone();
            let wid_trace = w.id.clone();
            let trace_hint = format!("Open {display} Trace");

            let pill_bg = if is_selected {
                SELECTED
            } else if matches!(
                st,
                AgentRunVisualState::WaitingPermission | AgentRunVisualState::Failed
            ) {
                ATTENTION_SURFACE
            } else {
                INSET
            };

            let pill = view()
                .h(px(20.))
                .rounded(px(4.))
                .bg(pill_bg)
                .flex_row()
                .items_center()
                .flex_shrink_0()
                .child(
                    press_target()
                        .h_full()
                        .pl_1p5()
                        .pr_1()
                        .rounded(px(4.))
                        .hover(|s| s.bg(SELECTED))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .on_press(move || {
                            orch.board_worker_filter.update(|cur| {
                                if cur.as_deref() == Some(handle_toggle.as_str()) {
                                    *cur = None;
                                } else {
                                    *cur = Some(handle_toggle.clone());
                                }
                            });
                        })
                        .child(feed_pill_status_dot(st))
                        .child(
                            text(display)
                                .text_size(px(11.))
                                .font_weight(if is_selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if is_selected {
                                    TEXT
                                } else if matches!(
                                    st,
                                    AgentRunVisualState::WaitingPermission
                                        | AgentRunVisualState::Failed
                                ) {
                                    ATTENTION
                                } else {
                                    MUTED
                                }),
                        ),
                )
                .child(
                    press_target()
                        .h_full()
                        .px_1()
                        .rounded(px(4.))
                        .hover(|s| s.bg(SELECTED))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .items_center()
                        .justify_center()
                        .tooltip(hint_tooltip(trace_hint))
                        .on_press(move || select_transcript_worker(ui, wid_trace.clone()))
                        .child(muted("›").text_size(px(11.))),
                );
            strip = strip.child(pill);
        }

        strip.into_element()
    });

    let tid_feed = thread_id.clone();
    let list = scroll()
        .element_ref(&scroll_ref)
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .bg(BACKGROUND)
        .on_scroll(move |ev: &ScrollEvent| {
            let dist = ev.content_size.height.0 - ev.offset.y.0 - ev.size.height.0;
            let cur_follow = orch.board_follow.with(|f| *f);
            let near_bottom = canban_types::next_chat_follow_state(cur_follow, dist, 48.0);
            if near_bottom != cur_follow {
                orch.board_follow.replace(near_bottom);
                if !near_bottom {
                    let cur_head = orch.board_data.with_untracked(|b| b.head_seq);
                    scrolled_base_seq.set(cur_head);
                } else {
                    scrolled_base_seq.set(0);
                }
            }
            let want_pill = !near_bottom && ev.content_size.height.0 > ev.size.height.0 + 48.0;
            if show_latest.get_untracked() != want_pill {
                if want_pill && scrolled_base_seq.get_untracked() == 0 {
                    let cur_head = orch.board_data.with_untracked(|b| b.head_seq);
                    scrolled_base_seq.set(cur_head);
                } else if !want_pill {
                    scrolled_base_seq.set(0);
                }
                show_latest.set(want_pill);
            }
        })
        .child(
            view()
                .w_full()
                .on_layout(move |bounds: &Bounds<Points>| {
                    let next_h = bounds.size.height.0;
                    let prev_h = last_layout_height.with(|h| *h);
                    if (next_h - prev_h).abs() > 0.5 {
                        last_layout_height.replace(next_h);
                        if orch.board_follow.with(|f| *f) {
                            scroll_ref.scroll_to_end(false);
                        }
                    }
                })
                .child(dynamic(move || {
                    let data = orch.board_data.get();
                    let worker_filter = orch.board_worker_filter.get();
                    let roster_map: BTreeMap<String, String> =
                        orch.swarm_data.with_untracked(|d| {
                            let mut map = BTreeMap::new();
                            for w in &d.roster {
                                if let Some(ref rn) = w.roster_name {
                                    let k = normalize_handle(rn);
                                    if !k.is_empty() {
                                        map.insert(k, w.id.clone());
                                    }
                                }
                                let rk = normalize_handle(&w.role);
                                if !rk.is_empty() {
                                    map.entry(rk).or_insert_with(|| w.id.clone());
                                }
                            }
                            map
                        });
                    let mut col = view().w_full().min_w(px(0.)).bg(BACKGROUND);

                    if data.loading && data.messages.is_empty() {
                        return col
                            .px_3()
                            .py_2p5()
                            .child(muted("Loading…").text_size(px(12.)))
                            .into_element();
                    }
                    if !data.error.is_empty() {
                        col = col.child(
                            view()
                                .w_full()
                                .px_3()
                                .py_2()
                                .border_b_1()
                                .border_color(BORDER)
                                .child(
                                    label(data.error.clone())
                                        .text_size(px(12.))
                                        .text_color(DANGER),
                                ),
                        );
                    }
                    if data.has_more {
                        let oldest = data.messages.first().map(|m| m.seq).unwrap_or(1);
                        let load_label = if data.loading_older {
                            "Loading…".to_owned()
                        } else if oldest > 1 {
                            format!("↑ Load older (#1–#{})", oldest - 1)
                        } else {
                            "↑ Load older".to_owned()
                        };
                        col = col.child(
                            view()
                                .w_full()
                                .px_3()
                                .py_1p5()
                                .border_b_1()
                                .border_color(BORDER)
                                .child(
                                    compact_action(load_label, Variant::Quiet, move |_| {
                                        load_older_board_messages(ui);
                                    })
                                    .disabled(data.loading_older),
                                ),
                        );
                    }

                    let filtered: Vec<&SwarmBoardMessageRecord> = data
                        .messages
                        .iter()
                        .filter(|m| {
                            board_message_matches_worker_filter(m, worker_filter.as_deref())
                        })
                        .collect();

                    if filtered.is_empty() {
                        return col
                            .px_3()
                            .py_4()
                            .child(muted("No messages").text_size(px(12.)))
                            .into_element();
                    }

                    for msg in filtered {
                        let rail_color = board_message_rail_color(msg);
                        let sender_clean = msg.sender.trim().trim_start_matches('@');
                        let sender_handle = normalize_handle(&msg.sender);
                        let sender_run_id = roster_map.get(&sender_handle).cloned();
                        let sender_is_coord = sender_handle == "coordinator";
                        let is_done = board_message_is_done(msg);
                        let is_attn = board_message_is_attention(msg);
                        let kind_clean = msg.kind.trim();
                        let show_kind_chip = !kind_clean.is_empty()
                            && !kind_clean.eq_ignore_ascii_case("message")
                            && !kind_clean.eq_ignore_ascii_case("post")
                            && !is_done;

                        let sender_btn = press_target()
                            .px_1()
                            .py(px(1.))
                            .rounded(px(4.))
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .min_w(px(0.))
                            .on_press(move || {
                                if let Some(ref rid) = sender_run_id {
                                    select_transcript_worker(ui, rid.clone());
                                } else {
                                    orch.board_worker_filter.update(|cur| {
                                        if cur.as_deref() == Some(sender_handle.as_str()) {
                                            *cur = None;
                                        } else {
                                            *cur = Some(sender_handle.clone());
                                        }
                                    });
                                }
                            })
                            .child(
                                label(format!("@{sender_clean}"))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if sender_is_coord { ACCENT } else { TEXT })
                                    .truncate()
                                    .min_w(px(0.)),
                            );

                        let mut left_hdr = view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .min_w(px(0.))
                            .flex_1()
                            .child(
                                muted(format!("#{}", msg.seq))
                                    .font_family(MONO_FONT)
                                    .text_size(px(10.5))
                                    .tabular_nums()
                                    .flex_shrink_0(),
                            )
                            .child(sender_btn);

                        if is_done {
                            left_hdr = left_hdr.child(
                                view()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(SUCCESS_SURFACE)
                                    .flex_shrink_0()
                                    .child(
                                        text("done")
                                            .text_size(px(10.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(SUCCESS),
                                    ),
                            );
                        } else if show_kind_chip {
                            left_hdr = left_hdr.child(inset_chip(
                                kind_clean.to_owned(),
                                if is_attn { ATTENTION } else { MUTED },
                            ));
                        }

                        let header_row = view()
                            .w_full()
                            .min_w(px(0.))
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(left_hdr)
                            .children(desktop_live_relative_time_el(ui, msg.created_at));

                        let mut msg_body = view()
                            .flex_1()
                            .min_w(px(0.))
                            .pl_2p5()
                            .pr_3()
                            .py_2()
                            .gap_1()
                            .child(header_row);

                        if !msg.mentions.is_empty() {
                            let mut mentions_row = view()
                                .w_full()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_1();
                            for m in &msg.mentions {
                                let m_clean = m.trim().trim_start_matches('@');
                                if m_clean.is_empty() {
                                    continue;
                                }
                                let m_handle = normalize_handle(m_clean);
                                let is_special = matches!(m_handle.as_str(), "coordinator" | "all");
                                let m_toggle = m_handle.clone();
                                mentions_row = mentions_row.child(
                                    press_target()
                                        .px_1()
                                        .py(px(1.))
                                        .rounded(px(3.5))
                                        .bg(if is_special { SELECTED } else { INSET })
                                        .hover(|s| s.bg(SELECTED))
                                        .focus(|s| s.border_1().border_color(ACCENT))
                                        .on_press(move || {
                                            if m_toggle == "all" {
                                                orch.board_worker_filter.set(None);
                                            } else {
                                                orch.board_worker_filter.update(|cur| {
                                                    if cur.as_deref() == Some(m_toggle.as_str()) {
                                                        *cur = None;
                                                    } else {
                                                        *cur = Some(m_toggle.clone());
                                                    }
                                                });
                                            }
                                        })
                                        .child(
                                            text(format!("@{m_clean}"))
                                                .font_family(MONO_FONT)
                                                .text_size(px(10.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if is_special {
                                                    ACCENT
                                                } else {
                                                    MUTED
                                                }),
                                        ),
                                );
                            }
                            msg_body = msg_body.child(mentions_row);
                        }

                        msg_body = msg_body
                            .child(super::view::chat_rich_reader_pub(ui, &tid_feed, &msg.text));
                        col = col.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .flex_row()
                                .items_stretch()
                                .border_b_1()
                                .border_color(BORDER)
                                .child(
                                    view()
                                        .w(px(2.))
                                        .flex_shrink_0()
                                        .self_stretch()
                                        .bg(rail_color),
                                )
                                .child(msg_body),
                        );
                    }
                    col.into_element()
                })),
        );

    // Compact Bottom Steer Bar (only when swarm is live; narrow Memo so updates never drop focus).
    let tid_steer = thread_id;
    let steer_bar = dynamic(move || {
        if !swarm_is_live.get() {
            return view().into_element();
        }
        let tid_submit = tid_steer.clone();
        let tid_send = tid_steer.clone();
        let dispatch_steer = move |target_tid: &str| {
            let txt = orch.swarm_steer_draft.get_untracked();
            let trimmed = txt.trim().to_owned();
            if trimmed.is_empty() || target_tid.is_empty() {
                return;
            }
            orch.swarm_steer_draft.set(String::new());
            state::send_payload(
                ui,
                target_tid.to_owned(),
                trimmed,
                Vec::new(),
                "chat.steer",
                false,
            );
        };
        let dispatch_enter = dispatch_steer;
        view()
            .w_full()
            .px_2p5()
            .py_1p5()
            .bg(BACKGROUND)
            .border_t_1()
            .border_color(BORDER)
            .flex_row()
            .items_center()
            .gap_1p5()
            .flex_shrink_0()
            .child(
                nsh_base::input()
                    .value(move || orch.swarm_steer_draft.get())
                    .on_change(move |v: &str| orch.swarm_steer_draft.set(v.to_owned()))
                    .on_submit(move |_: &str| dispatch_enter(&tid_submit))
                    .placeholder("Steer @coordinator or @worker…")
                    .flex_1()
                    .min_w(px(0.))
                    .h(px(26.))
                    .px_2()
                    .rounded(px(5.))
                    .bg(INSET)
                    .text_size(px(11.5))
                    .text_color(TEXT),
            )
            .child(
                compact_action("Send", Variant::Primary, move |_| {
                    dispatch_steer(&tid_send);
                })
                .disabled(move || {
                    orch.swarm_steer_draft.with(|s| s.trim().is_empty())
                        || ui.is_method_pending("chat.steer")
                }),
            )
            .into_element()
    });

    view()
        .relative()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .bg(BACKGROUND)
        .child(worker_pill_strip)
        .child(list)
        .child(when(
            move || show_latest.get(),
            move || {
                let bottom_offset = if swarm_is_live.get_untracked() {
                    px(50.)
                } else {
                    px(12.)
                };
                view()
                    .absolute()
                    .bottom(bottom_offset)
                    .right(px(12.))
                    .child(
                        press_target()
                            .h(px(24.))
                            .px_2p5()
                            .rounded(px(12.))
                            .bg(SELECTED)
                            .border_1()
                            .border_color(BORDER)
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                show_latest.set(false);
                                scrolled_base_seq.set(0);
                                orch.board_follow.replace(true);
                                scroll_ref.scroll_to_end(false);
                            })
                            .child(
                                text(move || {
                                    let n = unread_below.get();
                                    if n > 0 {
                                        format!("↓ {n} new")
                                    } else {
                                        "↓ Latest".to_owned()
                                    }
                                })
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(ACCENT)
                                .tabular_nums(),
                            ),
                    )
            },
        ))
        .child(steer_bar)
}

#[cfg(not(target_arch = "wasm32"))]
fn render_inspector_transcript_tab(ui: Ui, thread_id: &str, is_swarm: bool) -> View {
    let orch = ui.chats.orchestration;
    let tid = thread_id.to_owned();
    let tid_footer = thread_id.to_owned();
    let scroll_ref = element_ref();
    let last_layout_height = stored(0.0_f32);
    let show_latest = signal(false);

    let tid_sel = thread_id.to_owned();
    let selector_bar = view()
        .w_full()
        .px_2p5()
        .py_1p5()
        .bg(BACKGROUND)
        .border_b_1()
        .border_color(BORDER)
        .flex_shrink_0()
        .child(dynamic(move || {
            let td = orch.transcript_data.get();
            let sw = orch.swarm_data.get();
            let mut col = view().w_full().min_w(px(0.)).gap_1();

            // Worker selector pills for Swarm mode.
            if is_swarm && !sw.roster.is_empty() {
                let mut pills = view()
                    .w_full()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_1();
                for w in &sw.roster {
                    let selected = w.id == td.selected_run_id;
                    let wid = w.id.clone();
                    let w_state = classify_agent_run_enum(w.status);
                    pills = pills.child(
                        press_target()
                            .h(px(20.))
                            .px_1p5()
                            .rounded(px(4.))
                            .bg(if selected { SELECTED } else { INSET })
                            .hover(|s| s.bg(SELECTED))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .on_press(move || select_transcript_worker(ui, wid.clone()))
                            .child(feed_pill_status_dot(w_state))
                            .child(
                                text(run_display_label(w))
                                    .text_size(px(11.))
                                    .font_weight(if selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if selected { TEXT } else { MUTED }),
                            ),
                    );
                }
                col = col.child(pills);
            }

            // Nested depth >= 2 breadcrumb + switcher when nested runs exist (standalone AND Swarm).
            let trail = build_nested_run_trail(&td.nested_runs, &td.selected_run_id);
            let children: Vec<&AgentRunRecord> = td
                .nested_runs
                .iter()
                .filter(|r| r.parent_run_id.as_deref() == Some(td.selected_run_id.as_str()))
                .collect();
            let show_nested_bar =
                (!is_swarm && td.nested_runs.len() > 1) || trail.len() > 1 || !children.is_empty();
            if show_nested_bar {
                let mut crumb = view()
                    .w_full()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_1();
                for (i, r) in trail.iter().enumerate() {
                    if i > 0 {
                        crumb = crumb.child(muted("›").text_size(px(11.)));
                    }
                    let rid = r.id.clone();
                    let active = r.id == td.selected_run_id;
                    crumb = crumb.child(
                        press_target()
                            .px_1()
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(if active { SELECTED } else { CLEAR })
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .on_press(move || select_transcript_worker(ui, rid.clone()))
                            .child(
                                text(run_display_label(r))
                                    .text_size(px(11.5))
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if active { TEXT } else { MUTED }),
                            ),
                    );
                }
                col = col.child(crumb);

                if !children.is_empty() {
                    let mut child_bar = view()
                        .w_full()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_1();
                    for ch in children {
                        let cid = ch.id.clone();
                        let (glyph, color) = agent_run_glyph(classify_agent_run_enum(ch.status));
                        child_bar = child_bar.child(
                            press_target()
                                .px_1p5()
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(INSET)
                                .hover(|s| s.bg(SELECTED))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .on_press(move || select_transcript_worker(ui, cid.clone()))
                                .child(text(glyph).text_size(px(10.5)).text_color(color))
                                .child(
                                    text(format!("Nested · {}", run_display_label(ch)))
                                        .text_size(px(11.))
                                        .text_color(TEXT),
                                ),
                        );
                    }
                    col = col.child(child_bar);
                }
            }

            if let Some(ref run) = td.run {
                let st = classify_agent_run_enum(run.status);
                let mut left_meta = view()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap_1p5()
                    .flex_1()
                    .min_w(px(0.));
                if let Some(ref m) = run.model
                    && !m.trim().is_empty()
                {
                    left_meta = left_meta.child(inset_chip(m.trim().to_owned(), MUTED));
                }
                if let Some(ref mode) = run.workspace_mode
                    && !mode.trim().is_empty()
                    && !mode.eq_ignore_ascii_case("inherit")
                {
                    left_meta = left_meta.child(inset_chip(mode.trim().to_owned(), ACCENT));
                }
                left_meta = left_meta.child(
                    muted(agent_run_status_label(st))
                        .text_size(px(11.))
                        .flex_shrink_0(),
                );
                if let Some(el) = desktop_elapsed_el(
                    ui,
                    (run.started_at > 0).then_some(run.started_at),
                    run.finished_at,
                    st == AgentRunVisualState::Running,
                ) {
                    left_meta = left_meta.child(el);
                }
                if run.step_count > 0 {
                    let steps_txt = if run.step_count == 1 {
                        "1 tool".to_owned()
                    } else {
                        format!("{} tools", run.step_count)
                    };
                    left_meta = left_meta.child(
                        muted(steps_txt)
                            .font_family(MONO_FONT)
                            .text_size(px(10.5))
                            .tabular_nums()
                            .flex_shrink_0(),
                    );
                }

                let mut meta_row = view()
                    .w_full()
                    .min_w(px(0.))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .child(left_meta);

                if let Some(wt) = resolve_worker_worktree(ui, &tid_sel, run) {
                    meta_row = meta_row.child(render_worker_worktree_actions(ui, wt));
                }
                col = col.child(meta_row);
            }

            col.into_element()
        }));

    let items_scroll = scroll()
        .element_ref(&scroll_ref)
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .bg(BACKGROUND)
        .on_scroll(move |ev: &ScrollEvent| {
            let dist = ev.content_size.height.0 - ev.offset.y.0 - ev.size.height.0;
            let cur_follow = orch.transcript_follow.with(|f| *f);
            let near_bottom = canban_types::next_chat_follow_state(cur_follow, dist, 48.0);
            if near_bottom != cur_follow {
                orch.transcript_follow.replace(near_bottom);
            }
            let want_pill = !near_bottom && ev.content_size.height.0 > ev.size.height.0 + 48.0;
            if show_latest.get_untracked() != want_pill {
                show_latest.set(want_pill);
            }
        })
        .child(
            view()
                .w_full()
                .on_layout(move |bounds: &Bounds<Points>| {
                    let next_h = bounds.size.height.0;
                    let prev_h = last_layout_height.with(|h| *h);
                    if (next_h - prev_h).abs() > 0.5 {
                        last_layout_height.replace(next_h);
                        if orch.transcript_follow.with(|f| *f) {
                            scroll_ref.scroll_to_end(false);
                        }
                    }
                })
                .child(dynamic(move || {
                    let data = orch.transcript_data.get();
                    let mut col = view().w_full().min_w(px(0.)).px_3().py_2().gap_1p5();

                    if data.loading && data.items.is_empty() {
                        return col
                            .child(muted("Loading…").text_size(px(12.)))
                            .into_element();
                    }
                    if !data.error.is_empty() {
                        col = col.child(
                            label(data.error.clone())
                                .text_size(px(12.))
                                .text_color(ATTENTION),
                        );
                    }
                    if let Some(ref target_tid) = data.target_thread_id {
                        let open_tid = qualify_thread_id_for_parent(ui, &tid, target_tid);
                        col = col.child(compact_action(
                            "Open Bot Thread →",
                            Variant::Secondary,
                            move |_| {
                                state::open_thread(ui, open_tid.clone());
                            },
                        ));
                    }
                    if data.has_more {
                        let label_text = if data.loading_older {
                            "Loading…"
                        } else {
                            "↑ Load older"
                        };
                        col = col
                            .child(
                                compact_action(label_text, Variant::Quiet, move |_| {
                                    load_older_transcript_items(ui);
                                })
                                .disabled(data.loading_older),
                            )
                            .child(hairline_sep());
                    }

                    for item in &data.items {
                        col = col.child(render_transcript_item_row(
                            ui,
                            &tid,
                            &data.selected_run_id,
                            item,
                        ));
                    }

                    // Show nested child run links inline inside Swarm Transcript tab too.
                    if is_swarm {
                        let children: Vec<&AgentRunRecord> = data
                            .nested_runs
                            .iter()
                            .filter(|r| {
                                r.parent_run_id.as_deref() == Some(data.selected_run_id.as_str())
                            })
                            .collect();
                        for ch in children {
                            let cid = ch.id.clone();
                            let (glyph, color) =
                                agent_run_glyph(classify_agent_run_enum(ch.status));
                            col = col.child(
                                press_target()
                                    .self_start()
                                    .pl_3()
                                    .py_0p5()
                                    .px_1p5()
                                    .rounded(px(4.))
                                    .hover(|s| s.bg(INSET))
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .on_press(move || select_transcript_worker(ui, cid.clone()))
                                    .child(muted("└─").text_size(px(11.)))
                                    .child(text(glyph).text_size(px(11.)).text_color(color))
                                    .child(
                                        label(format!("Nested · {}", run_display_label(ch)))
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM),
                                    )
                                    .child(muted("▸").text_size(px(10.5))),
                            );
                        }
                    }

                    col.into_element()
                })),
        );

    // Capability-gated Steer / Interrupt / Stop footer gated on narrow Memo so scroll & delta
    // updates NEVER remount the Steer input or drop keyboard focus.
    let footer_key: Memo<Option<(String, AgentRunStatus, bool)>> = computed(move || {
        orch.transcript_data.with(|td| {
            td.run.as_ref().map(|run| {
                (
                    run.id.clone(),
                    run.status,
                    run.provider_session_id
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()),
                )
            })
        })
    });
    let control_footer = dynamic(move || {
        let Some((run_id, run_status, has_child_session)) = footer_key.get() else {
            return view().into_element();
        };
        let runtime_caps = runtime_orchestration_caps_for_thread(ui, &tid_footer);
        let caps = control_caps_for_run(runtime_caps, run_status, has_child_session);
        if !caps.any() {
            return view().into_element();
        }
        let rid_busy = run_id.clone();
        let busy = computed(move || orch.control_busy.with(|s| s.contains(&rid_busy)));

        let footer = view()
            .w_full()
            .px_2p5()
            .py_1p5()
            .bg(BACKGROUND)
            .border_t_1()
            .border_color(BORDER)
            .gap_1p5()
            .flex_shrink_0()
            .child(when(
                move || !orch.control_error.with(String::is_empty),
                move || {
                    label(move || orch.control_error.get())
                        .text_size(px(11.5))
                        .text_color(ATTENTION)
                },
            ));
        let mut row = view().w_full().flex_row().items_center().gap_1p5();
        if caps.steer {
            let tid_enter = tid_footer.clone();
            let rid_enter = run_id.clone();
            let tid_s = tid_footer.clone();
            let rid_s = run_id.clone();
            row = row
                .child(
                    nsh_base::input()
                        .value(move || orch.steer_draft.get())
                        .on_change(move |v: &str| orch.steer_draft.set(v.to_owned()))
                        .on_submit(move |_: &str| {
                            let text = orch.steer_draft.get_untracked();
                            if !busy.get_untracked() && !text.trim().is_empty() {
                                send_run_control(
                                    ui,
                                    tid_enter.clone(),
                                    rid_enter.clone(),
                                    AgentRunControlAction::Steer { text },
                                );
                            }
                        })
                        .placeholder("Steer worker…")
                        .flex_1()
                        .min_w(px(0.))
                        .h(px(26.))
                        .px_2()
                        .rounded(px(5.))
                        .bg(INSET)
                        .text_size(px(11.5))
                        .text_color(TEXT),
                )
                .child(
                    compact_action("Send", Variant::Primary, move |_| {
                        let text = orch.steer_draft.get_untracked();
                        if !text.trim().is_empty() {
                            send_run_control(
                                ui,
                                tid_s.clone(),
                                rid_s.clone(),
                                AgentRunControlAction::Steer { text },
                            );
                        }
                    })
                    .disabled(move || busy.get() || orch.steer_draft.with(|s| s.trim().is_empty())),
                );
        } else {
            row = row.child(view().flex_1().min_w(px(0.)));
        }
        if caps.interrupt {
            let tid_i = tid_footer.clone();
            let rid_i = run_id.clone();
            row = row.child(
                compact_action("Interrupt", Variant::Quiet, move |_| {
                    send_run_control(
                        ui,
                        tid_i.clone(),
                        rid_i.clone(),
                        AgentRunControlAction::Interrupt,
                    );
                })
                .disabled(move || busy.get()),
            );
        }
        if caps.kill {
            let tid_k = tid_footer.clone();
            let rid_k = run_id.clone();
            row = row.child(
                compact_action("Stop", Variant::Quiet, move |_| {
                    send_run_control(
                        ui,
                        tid_k.clone(),
                        rid_k.clone(),
                        AgentRunControlAction::Cancel,
                    );
                })
                .disabled(move || busy.get()),
            );
        }
        if caps.resume {
            let tid_r = tid_footer.clone();
            let rid_r = run_id.clone();
            row = row.child(
                compact_action("Resume", Variant::Secondary, move |_| {
                    send_run_control(
                        ui,
                        tid_r.clone(),
                        rid_r.clone(),
                        AgentRunControlAction::Resume { text: None },
                    );
                })
                .disabled(move || busy.get()),
            );
        }
        footer.child(row).into_element()
    });

    view()
        .relative()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .child(selector_bar)
        .child(items_scroll)
        .child(when(
            move || show_latest.get(),
            move || {
                view()
                    .absolute()
                    .bottom(px(52.))
                    .right(px(12.))
                    .child(compact_action(
                        "↓ Latest",
                        Variant::Secondary,
                        move |_| {
                            show_latest.set(false);
                            orch.transcript_follow.replace(true);
                            scroll_ref.scroll_to_end(false);
                        },
                    ))
            },
        ))
        .child(control_footer)
}

#[cfg(not(target_arch = "wasm32"))]
fn render_transcript_item_row(
    ui: Ui,
    thread_id: &str,
    run_id: &str,
    item: &ChildTranscriptItem,
) -> View {
    let orch = ui.chats.orchestration;
    let kind = item.kind.trim().to_ascii_lowercase();
    if kind == "tool_call" || kind == "step" || item.name.is_some() {
        let (glyph, color) = match item
            .status
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "completed" | "done" | "ok" => ("✓", SUCCESS),
            "failed" | "error" => ("!", DANGER),
            "running" | "in_progress" | "pending" | "" => ("●", ACCENT),
            _ => ("○", MUTED),
        };
        let tool_name = item
            .name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(item.kind.as_str())
            .to_owned();
        let detail_full = item
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let text_full = item
            .text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter(|t| detail_full.as_deref() != Some(*t))
            .map(str::to_owned);
        let payload_full = if !item.payload.is_null() {
            serde_json::to_string_pretty(&item.payload)
                .ok()
                .filter(|s| !s.trim().is_empty() && s.trim() != "{}" && s.trim() != "null")
        } else {
            None
        };

        let preview_source = detail_full
            .as_deref()
            .or(text_full.as_deref())
            .or(payload_full.as_deref());
        let preview_inline = preview_source.map(|s| truncate_inline(s, 120));
        let expandable = preview_source.is_some_and(|s| s.chars().count() > 80 || s.contains('\n'))
            || (detail_full.is_some() && text_full.is_some())
            || payload_full.is_some();

        let item_key = format!("{run_id}:{}", item.sequence);
        let key_check = item_key.clone();
        let key_toggle = item_key;
        let is_expanded = computed(move || {
            orch.expanded_trace_items
                .with(|set| set.contains(&key_check))
        });

        let mut header_row = view()
            .w_full()
            .min_w(px(0.))
            .flex_row()
            .items_center()
            .gap_1p5()
            .child(
                text(glyph)
                    .text_size(px(11.))
                    .text_color(color)
                    .flex_shrink_0(),
            )
            .child(
                label(tool_name)
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .flex_shrink_0(),
            );
        if let Some(preview) = preview_inline {
            header_row = header_row.child(
                muted(preview)
                    .text_size(px(11.5))
                    .truncate()
                    .min_w(px(0.))
                    .flex_1(),
            );
        } else {
            header_row = header_row.child(view().flex_1().min_w(px(0.)));
        }

        if !expandable {
            return header_row.px_1().py_0p5();
        }

        header_row = header_row.child(
            muted(move || if is_expanded.get() { "▾" } else { "▸" })
                .text_size(px(10.5))
                .flex_shrink_0(),
        );

        let toggle_row = press_target()
            .w_full()
            .min_w(px(0.))
            .px_1()
            .py_0p5()
            .rounded(px(4.))
            .hover(|s| s.bg(INSET))
            .focus(|s| s.border_1().border_color(ACCENT))
            .on_press(move || {
                orch.expanded_trace_items.update(|set| {
                    if !set.remove(&key_toggle) {
                        set.insert(key_toggle.clone());
                        while set.len() > 256 {
                            if let Some(first) = set.iter().next().cloned() {
                                set.remove(&first);
                            } else {
                                break;
                            }
                        }
                    }
                });
            })
            .child(header_row);

        return view()
            .w_full()
            .min_w(px(0.))
            .gap_1()
            .child(toggle_row)
            .child(when(
                move || is_expanded.get(),
                move || {
                    let mut body = view()
                        .w_full()
                        .min_w(px(0.))
                        .ml_1p5()
                        .pl_2p5()
                        .py_1()
                        .border_l(px(2.))
                        .border_color(BORDER)
                        .gap_1();
                    if let Some(ref d) = detail_full {
                        body = body.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .px_2()
                                .py_1p5()
                                .rounded(px(4.))
                                .bg(INSET)
                                .child(
                                    label(d.clone())
                                        .font_family(MONO_FONT)
                                        .text_size(px(11.))
                                        .text_color(TEXT)
                                        .select_text(),
                                ),
                        );
                    }
                    if let Some(ref t) = text_full {
                        body = body.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .px_2()
                                .py_1p5()
                                .rounded(px(4.))
                                .bg(INSET)
                                .child(
                                    label(t.clone())
                                        .font_family(MONO_FONT)
                                        .text_size(px(11.))
                                        .text_color(TEXT)
                                        .select_text(),
                                ),
                        );
                    }
                    if let Some(ref p) = payload_full {
                        body = body.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .px_2()
                                .py_1p5()
                                .rounded(px(4.))
                                .bg(INSET)
                                .child(
                                    label(p.clone())
                                        .font_family(MONO_FONT)
                                        .text_size(px(10.5))
                                        .text_color(MUTED)
                                        .select_text(),
                                ),
                        );
                    }
                    body
                },
            ));
    }

    let body = item
        .text
        .as_deref()
        .or(item.detail.as_deref())
        .map(str::trim)
        .unwrap_or("");
    if body.is_empty() {
        return view();
    }
    view()
        .w_full()
        .min_w(px(0.))
        .py_0p5()
        .child(super::view::chat_rich_reader_pub(ui, thread_id, body))
}
