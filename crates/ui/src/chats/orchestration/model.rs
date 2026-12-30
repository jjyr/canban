use crate::chats::state::{self, AcpRuntimesState};
use crate::presenter::Ui;
use canban_runtimes::{
    InteractiveControlCaps, RuntimeOrchestrationCaps, SubagentSupport, SwarmSupport,
};
use canban_types::{
    AgentRunRecord, AgentRunStatus, ChatContentPart, ChatMessage, ChatMessageStatus,
    ChatSenderKind, ChildTranscriptItem, PendingAction, PlanStep, SubagentVisibilityTier,
    SwarmBoardMessageRecord, SwarmBoardPreview, SwarmGroupRecord, SwarmPlanProgress, SwarmPlanStep,
    SwarmStatus, SwarmWorkerSummary, ThreadOrchestrationBadge,
};
use canban_ui_kit::tokens::*;
use nsh_core::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Maximum inline roster rows shown inside `SwarmAnchor` before `+N more`.
pub const MAX_INLINE_SWARM_VISIBLE_WORKERS: usize = 6;

/// Default page size for paginated `swarm.board.list` and `agent.run.transcript` RPCs.
pub const ORCHESTRATION_PAGE_LIMIT: usize = 50;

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
    pub latest_board_preview: Option<SwarmBoardPreview>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardInspectorData {
    pub swarm_id: String,
    pub loading: bool,
    pub loading_older: bool,
    pub loaded_once: bool,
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
    pub loaded_once: bool,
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
    pub thread_id: String,
    pub loading: bool,
    pub loaded_once: bool,
    pub swarms: Vec<SwarmGroupRecord>,
    /// Standalone (non-swarm) subagent runs belonging to `thread_id` (e.g. Codex multi-subagent).
    pub subagent_runs: Vec<AgentRunRecord>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct SwarmListRpcResponse {
    #[serde(default)]
    pub(super) swarms: Vec<SwarmGroupRecord>,
}

#[derive(Clone, Copy)]
pub struct OrchestrationInspectorState {
    pub target: Signal<Option<InspectorTarget>>,
    pub tab: Signal<InspectorTab>,
    pub swarm_list: Signal<SwarmListData>,
    pub swarm_data: Signal<SwarmInspectorData>,
    pub board_data: Signal<BoardInspectorData>,
    pub transcript_data: Signal<TranscriptInspectorData>,
    pub board_worker_filter: Signal<Option<String>>,
    pub plan_expanded: Signal<bool>,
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
    pub(super) swarm_list_gen: Stored<u64>,
    pub(super) swarm_list_in_flight: Stored<Option<String>>,
    pub(super) swarm_gen: Stored<u64>,
    pub(super) board_gen: Stored<u64>,
    pub(super) nested_gen: Stored<u64>,
    pub(super) transcript_gen: Stored<u64>,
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
            tab: signal(InspectorTab::Roster),
            swarm_list: signal(SwarmListData::default()),
            swarm_data: signal(SwarmInspectorData::default()),
            board_data: signal(BoardInspectorData::default()),
            transcript_data: signal(TranscriptInspectorData::default()),
            board_worker_filter: signal(None),
            plan_expanded: signal(false),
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
            swarm_list_in_flight: stored(None),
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

    pub fn is_swarm_list_loading_for(self, tid: &str) -> bool {
        self.swarm_list_in_flight.with(|slot| {
            slot.as_deref()
                .is_some_and(|in_flight| same_session_thread(in_flight, tid))
        }) || self
            .swarm_list
            .with_untracked(|l| same_session_thread(&l.thread_id, tid) && l.loading)
    }

    pub fn close(self) {
        self.bump_all_gens();
        batch(move || {
            let _ = self.target.try_set(None);
            let _ = self.control_error.try_set(String::new());
            let _ = self.inline_steer_open.try_set(None);
            let _ = self.board_worker_filter.try_set(None);
            let _ = self.plan_expanded.try_set(false);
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

    pub(super) fn bump_gen(slot: Stored<u64>) -> u64 {
        let next = slot.with(|g| g.wrapping_add(1));
        slot.replace(next);
        next
    }

    pub(super) fn bump_all_gens(self) {
        let _ = Self::bump_gen(self.swarm_gen);
        let _ = Self::bump_gen(self.board_gen);
        let _ = Self::bump_gen(self.nested_gen);
        let _ = Self::bump_gen(self.transcript_gen);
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

/// Format compact 1-line summary for Level 0 inline `SwarmAnchor`.
pub fn format_swarm_anchor_summary(
    roster: &[SwarmWorkerSummary],
    plan_progress: Option<SwarmPlanProgress>,
    status: SwarmStatus,
) -> String {
    let mut active = 0usize;
    let mut done = 0usize;
    let mut failed = 0usize;
    for w in roster {
        match classify_agent_run_status(&w.status) {
            AgentRunVisualState::Running | AgentRunVisualState::WaitingPermission => active += 1,
            AgentRunVisualState::Completed => done += 1,
            AgentRunVisualState::Failed => failed += 1,
            _ => {}
        }
    }
    let total = roster.len();
    let mut parts = Vec::new();
    if let Some(plan) = plan_progress
        && plan.total > 0
    {
        parts.push(format!("{}/{} steps", plan.done, plan.total));
        if active > 0 {
            parts.push(format!("{active} active"));
        }
    } else if total > 0 {
        if active > 0 {
            parts.push(format!("{active}/{total} active"));
        } else if failed > 0 && done == 0 {
            parts.push(format!("{failed}/{total} failed"));
        } else if done > 0 {
            parts.push(format!("{done}/{total} done"));
        } else {
            parts.push(format!("{total} workers"));
        }
    } else {
        let lbl = match status {
            SwarmStatus::Active => "Active",
            SwarmStatus::Waiting => "Waiting",
            SwarmStatus::Completed => "Completed",
            SwarmStatus::Failed => "Failed",
            SwarmStatus::Cancelled => "Cancelled",
        };
        parts.push(lbl.to_owned());
    }
    parts.join(" · ")
}

/// Format 1-line abstract summary and optional measurable `(done, total)` ratio
/// for the Level 1 Swarm Overview Progress Strip.
pub fn format_swarm_overview_summary(
    plan: Option<SwarmPlanProgress>,
    roster: &[AgentRunRecord],
    status: SwarmStatus,
) -> (String, Option<(usize, usize)>) {
    let mut active = 0usize;
    let mut waiting = 0usize;
    let mut approval = 0usize;
    let mut done = 0usize;
    let mut failed = 0usize;
    for w in roster {
        match classify_agent_run_enum(w.status) {
            AgentRunVisualState::Running => active += 1,
            AgentRunVisualState::Waiting => waiting += 1,
            AgentRunVisualState::WaitingPermission => approval += 1,
            AgentRunVisualState::Completed => done += 1,
            AgentRunVisualState::Failed => failed += 1,
            _ => {}
        }
    }
    let total = roster.len();
    let mut segments = Vec::new();
    let progress = if let Some(p) = plan
        && p.total > 0
    {
        segments.push(format!("{}/{} steps", p.done, p.total));
        Some((p.done as usize, p.total as usize))
    } else if total > 0 {
        Some((done, total))
    } else {
        None
    };

    if active > 0 {
        segments.push(format!("{active} active"));
    }
    if waiting > 0 {
        segments.push(format!("{waiting} waiting"));
    }
    if approval > 0 {
        segments.push(format!("{approval} approval"));
    }
    if failed > 0 {
        segments.push(format!("{failed} failed"));
    }
    if plan.is_none_or(|p| p.total == 0) && done > 0 {
        if active == 0 && waiting == 0 && approval == 0 && failed == 0 {
            segments.push(format!("{done}/{total} done"));
        } else {
            segments.push(format!("{done} done"));
        }
    }
    if segments.is_empty() {
        if total > 0 {
            segments.push(format!("{total} workers"));
        } else {
            let lbl = match status {
                SwarmStatus::Active => "Active",
                SwarmStatus::Waiting => "Waiting",
                SwarmStatus::Completed => "Completed",
                SwarmStatus::Failed => "Failed",
                SwarmStatus::Cancelled => "Cancelled",
            };
            segments.push(lbl.to_owned());
        }
    }
    (segments.join(" · "), progress)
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
// Strictly Session-Scoped Workbench Orchestration Projection (AGY + Codex + ...)
// ---------------------------------------------------------------------------

fn canonicalize_session_thread_parts(raw: &str) -> Option<(&str, &str)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (host, bare) = match canban_types::split_qualified_host_id(trimmed) {
        Some((h, b)) => {
            let h = h.trim();
            let norm_host = if h.is_empty() || h == "local" {
                "local"
            } else {
                h
            };
            (norm_host, b.trim())
        }
        None => ("local", trimmed),
    };
    if bare.is_empty() {
        return None;
    }
    let canonical_bare = match bare {
        "thread:main" | "thread:bot:chief" => "thread:bot:main",
        other => other,
    };
    Some((host, canonical_bare))
}

/// Host-aware exact session thread equality. Normalizes `host::local::` ↔ bare local IDs
/// and main-thread aliases (`thread:main` / `thread:bot:chief` ↔ `thread:bot:main`),
/// while never matching across distinct remote hosts or empty IDs.
pub fn same_session_thread(a: &str, b: &str) -> bool {
    match (
        canonicalize_session_thread_parts(a),
        canonicalize_session_thread_parts(b),
    ) {
        (Some((ha, ba)), Some((hb, bb))) => ha == hb && ba == bb,
        _ => false,
    }
}

/// Resolve the single active session thread ID across Task / Conversation / Bot:
/// - Focused pane `page == "chats"` with non-empty `selected_thread` -> that thread ID
///   (covers Bot primary threads, Conversations, and Task chat threads).
/// - Focused pane `page` in `"board" | "card" | "review"` or `drilled_card_id.is_some()` ->
///   maps the active card ID (`drilled_card_id` or `pane_card_id`) to its card chat thread
///   (`thread:card:{card_id}` or matching thread in `snapshot.chat_threads`).
/// - Otherwise -> `None`.
pub fn resolve_active_session_thread_id(
    snapshot: &canban_types::Snapshot,
    page: &str,
    selected_thread: &str,
    pane_card_id: &str,
    drilled_card_id: Option<&str>,
) -> Option<String> {
    if page == "chats" {
        let tid = selected_thread.trim();
        if !tid.is_empty() {
            return Some(tid.to_owned());
        }
    }
    let active_card_id = drilled_card_id
        .map(str::trim)
        .filter(|cid| !cid.is_empty())
        .or_else(|| {
            matches!(page, "board" | "card" | "review")
                .then(|| pane_card_id.trim())
                .filter(|cid| !cid.is_empty())
        });
    active_card_id.and_then(|cid| {
        let card_removed = snapshot
            .cards
            .iter()
            .find(|c| c.id == cid)
            .is_some_and(|c| c.removed_at.is_some());
        if card_removed {
            return None;
        }
        Some(state::resolve_card_thread_id(snapshot, cid))
    })
}

/// Strictly session-scoped right-hand Workbench Swarm tab badge & visibility.
/// Unifies native Swarms (e.g. AGY) and standalone multi-subagent runs (e.g. Codex).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionSwarmTabBadge {
    pub visible: bool,
    pub working: u16,
    pub total: u16,
    pub subagents: u16,
    pub waiting_permission: u16,
}

/// Pure session-scoped badge & visibility resolver for the right-hand Workbench Swarm tab.
/// Inspects ONLY `active_thread_id` (NEVER scans or aggregates unrelated `snapshot.chat_threads`,
/// and NEVER keeps `visible = true` when the current session has neither swarms nor subagent runs).
pub fn compute_session_swarm_tab_badge(
    snapshot: &canban_types::Snapshot,
    active_thread_id: Option<&str>,
    swarm_list: &SwarmListData,
    current_target: Option<&InspectorTarget>,
) -> SessionSwarmTabBadge {
    let Some(tid) = active_thread_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return SessionSwarmTabBadge::default();
    };

    let thread_badge = snapshot
        .chat_threads
        .iter()
        .find(|t| same_session_thread(&t.id, tid))
        .and_then(|t| t.active_orchestration.as_ref());

    let badge_has_swarm = thread_badge.is_some_and(|o| {
        o.active_swarm_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || o.swarm_total > 0
            || o.swarm_working > 0
    });
    let badge_has_subagents = thread_badge.is_some_and(|o| o.active_subagents > 0);
    let badge_has_permission = thread_badge.is_some_and(|o| o.waiting_permission_count > 0);

    let list_matches_session = same_session_thread(&swarm_list.thread_id, tid);
    let session_swarms_count = if list_matches_session {
        swarm_list
            .swarms
            .iter()
            .filter(|s| same_session_thread(&s.thread_id, tid))
            .count()
    } else {
        0
    };
    let session_subagents: Vec<&AgentRunRecord> = if list_matches_session {
        swarm_list
            .subagent_runs
            .iter()
            .filter(|r| {
                same_session_thread(&r.thread_id, tid)
                    && r.swarm_id.as_deref().is_none_or(|s| s.trim().is_empty())
            })
            .collect()
    } else {
        Vec::new()
    };

    let target_matches_session =
        current_target.is_some_and(|t| same_session_thread(t.thread_id(), tid));

    let visible = badge_has_swarm
        || badge_has_subagents
        || badge_has_permission
        || session_swarms_count > 0
        || !session_subagents.is_empty()
        || target_matches_session;

    if !visible {
        return SessionSwarmTabBadge::default();
    }

    let mut working = thread_badge.map_or(0, |o| o.swarm_working);
    let total = thread_badge.map_or(0, |o| o.swarm_total);
    let mut subagents = thread_badge.map_or(0, |o| o.active_subagents);
    let mut waiting_permission = thread_badge.map_or(0, |o| o.waiting_permission_count);

    if !session_subagents.is_empty() {
        let active_runs = session_subagents
            .iter()
            .filter(|r| r.status.is_active())
            .count()
            .min(u16::MAX as usize) as u16;
        let wait_runs = session_subagents
            .iter()
            .filter(|r| r.status == AgentRunStatus::WaitingPermission)
            .count()
            .min(u16::MAX as usize) as u16;
        subagents = subagents.max(active_runs);
        waiting_permission = waiting_permission.max(wait_runs);
    }

    if total > 0 && working > total {
        working = total;
    }

    SessionSwarmTabBadge {
        visible,
        working,
        total,
        subagents,
        waiting_permission,
    }
}

/// Backend-agnostic orchestration kind inside a single active session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionOrchestrationKind {
    Swarm {
        swarm_id: String,
        status: SwarmStatus,
        working: u16,
        total: u16,
        waiting_permission: u16,
        plan_progress: Option<SwarmPlanProgress>,
    },
    Subagent {
        run_id: String,
        role: String,
        message_id: Option<String>,
        status: AgentRunStatus,
        step_count: u32,
        task_preview: String,
    },
}

/// A single current-session orchestration entry (either a native Swarm or a standalone Subagent run).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionOrchestrationEntry {
    pub thread_id: String,
    pub title: String,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub updated_at: u64,
    pub kind: SessionOrchestrationKind,
}

impl SessionOrchestrationEntry {
    pub fn is_active(&self) -> bool {
        match &self.kind {
            SessionOrchestrationKind::Swarm { status, .. } => status.is_active(),
            SessionOrchestrationKind::Subagent { status, .. } => status.is_active(),
        }
    }

    pub fn is_swarm(&self) -> bool {
        matches!(self.kind, SessionOrchestrationKind::Swarm { .. })
    }

    pub fn stable_id(&self) -> &str {
        match &self.kind {
            SessionOrchestrationKind::Swarm { swarm_id, .. } => swarm_id,
            SessionOrchestrationKind::Subagent { run_id, .. } => run_id,
        }
    }

    pub fn to_inspector_target(&self) -> InspectorTarget {
        match &self.kind {
            SessionOrchestrationKind::Swarm { swarm_id, .. } => InspectorTarget::Swarm {
                thread_id: self.thread_id.clone(),
                swarm_id: swarm_id.clone(),
                title: self.title.clone(),
            },
            SessionOrchestrationKind::Subagent {
                run_id,
                role,
                message_id,
                ..
            } => InspectorTarget::Subagent {
                thread_id: self.thread_id.clone(),
                run_id: run_id.clone(),
                role: role.clone(),
                message_id: message_id.clone(),
            },
        }
    }
}

/// Collect ONLY swarms and standalone subagent runs belonging to `active_thread_id`.
/// Never returns entries from unrelated threads.
pub fn collect_session_orchestration_entries(
    snapshot: &canban_types::Snapshot,
    active_thread_id: Option<&str>,
    swarm_list: &SwarmListData,
) -> Vec<SessionOrchestrationEntry> {
    let Some(tid) = active_thread_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };

    let (thread_title, thread_badge) = snapshot
        .chat_threads
        .iter()
        .find(|t| same_session_thread(&t.id, tid))
        .map(|t| {
            let lbl = if t.title.trim().is_empty() {
                "Swarm".to_owned()
            } else {
                t.title.trim().to_owned()
            };
            (lbl, t.active_orchestration.clone())
        })
        .unwrap_or_else(|| ("Swarm".to_owned(), None));

    let list_matches_session = same_session_thread(&swarm_list.thread_id, tid);
    let mut swarms_by_id: BTreeMap<String, SessionOrchestrationEntry> = BTreeMap::new();

    if list_matches_session {
        for sw in &swarm_list.swarms {
            if !same_session_thread(&sw.thread_id, tid) {
                continue;
            }
            let (working, total, waiting_permission) = thread_badge
                .as_ref()
                .filter(|b| b.active_swarm_id.as_deref() == Some(sw.id.as_str()))
                .map(|b| (b.swarm_working, b.swarm_total, b.waiting_permission_count))
                .unwrap_or((0, 0, 0));
            let title = if sw.title.trim().is_empty() {
                thread_title.clone()
            } else {
                sw.title.trim().to_owned()
            };
            swarms_by_id.insert(
                sw.id.clone(),
                SessionOrchestrationEntry {
                    thread_id: tid.to_owned(),
                    title,
                    started_at: sw.started_at,
                    finished_at: sw.finished_at,
                    updated_at: sw.updated_at,
                    kind: SessionOrchestrationKind::Swarm {
                        swarm_id: sw.id.clone(),
                        status: sw.status,
                        working,
                        total,
                        waiting_permission,
                        plan_progress: compute_swarm_plan_progress(&sw.plan_steps),
                    },
                },
            );
        }
    }

    // 0ms fallback for an active swarm surfaced in `snapshot.chat_threads` for `active_thread_id` ONLY.
    if let Some(ref o) = thread_badge
        && let Some(ref sid) = o.active_swarm_id
        && !sid.trim().is_empty()
    {
        if let Some(existing) = swarms_by_id.get_mut(sid) {
            if let SessionOrchestrationKind::Swarm {
                working,
                total,
                waiting_permission,
                ..
            } = &mut existing.kind
            {
                *working = (*working).max(o.swarm_working);
                *total = (*total).max(o.swarm_total);
                *waiting_permission = (*waiting_permission).max(o.waiting_permission_count);
            }
        } else {
            swarms_by_id.insert(
                sid.clone(),
                SessionOrchestrationEntry {
                    thread_id: tid.to_owned(),
                    title: thread_title.clone(),
                    started_at: 0,
                    finished_at: None,
                    updated_at: 0,
                    kind: SessionOrchestrationKind::Swarm {
                        swarm_id: sid.clone(),
                        status: if o.swarm_working > 0 {
                            SwarmStatus::Active
                        } else {
                            SwarmStatus::Waiting
                        },
                        working: o.swarm_working,
                        total: o.swarm_total,
                        waiting_permission: o.waiting_permission_count,
                        plan_progress: None,
                    },
                },
            );
        }
    }

    let mut entries: Vec<SessionOrchestrationEntry> = swarms_by_id.into_values().collect();

    // Standalone (non-swarm) subagent runs belonging strictly to `active_thread_id`.
    if list_matches_session {
        let standalone: Vec<&AgentRunRecord> = swarm_list
            .subagent_runs
            .iter()
            .filter(|r| {
                same_session_thread(&r.thread_id, tid)
                    && r.swarm_id.as_deref().is_none_or(|s| s.trim().is_empty())
            })
            .collect();
        let top_level: Vec<&AgentRunRecord> = standalone
            .iter()
            .copied()
            .filter(|r| {
                r.parent_run_id
                    .as_deref()
                    .is_none_or(|p| p.trim().is_empty())
            })
            .collect();
        let chosen = if top_level.is_empty() {
            standalone
        } else {
            top_level
        };
        let mut seen_runs = BTreeSet::new();
        for run in chosen {
            if !seen_runs.insert(run.id.clone()) {
                continue;
            }
            let title = run_display_label(run);
            let message_id = (!run.message_id.trim().is_empty()).then(|| run.message_id.clone());
            let task_preview = run
                .latest_activity
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let t = run.task.trim();
                    (!t.is_empty()).then_some(t)
                })
                .map(|s| truncate_inline(s, 100))
                .unwrap_or_default();
            entries.push(SessionOrchestrationEntry {
                thread_id: tid.to_owned(),
                title: title.clone(),
                started_at: run.started_at,
                finished_at: run.finished_at,
                updated_at: run.updated_at,
                kind: SessionOrchestrationKind::Subagent {
                    run_id: run.id.clone(),
                    role: title,
                    message_id,
                    status: run.status,
                    step_count: run.step_count,
                    task_preview,
                },
            });
        }
    }

    entries.sort_by(|a, b| {
        b.is_swarm()
            .cmp(&a.is_swarm())
            .then_with(|| b.is_active().cmp(&a.is_active()))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| b.started_at.cmp(&a.started_at))
            .then_with(|| a.stable_id().cmp(b.stable_id()))
    });
    entries
}

/// Select the default inspector target for `active_thread_id`:
/// - Active or most recent Swarm in `active_thread_id` if present.
/// - Otherwise active or most recent standalone Subagent run in `active_thread_id` (e.g. Codex).
/// - Otherwise `None` (NEVER falls back to another thread!).
pub fn select_default_session_target(
    snapshot: &canban_types::Snapshot,
    active_thread_id: Option<&str>,
    swarm_list: &SwarmListData,
) -> Option<InspectorTarget> {
    collect_session_orchestration_entries(snapshot, active_thread_id, swarm_list)
        .into_iter()
        .next()
        .map(|entry| entry.to_inspector_target())
}

/// Returns `true` when `current_target` belongs to a different session than `active_thread_id`
/// and must be cleared immediately.
pub fn should_clear_target_for_session(
    current_target: Option<&InspectorTarget>,
    active_thread_id: Option<&str>,
) -> bool {
    let Some(target) = current_target else {
        return false;
    };
    active_thread_id.is_none_or(|tid| !same_session_thread(target.thread_id(), tid))
}

// ---------------------------------------------------------------------------
// Visible Equality Helpers (Ignore Volatile `updated_at` For Zero-Flicker)
// ---------------------------------------------------------------------------

pub fn swarm_group_visible_eq(a: &SwarmGroupRecord, b: &SwarmGroupRecord) -> bool {
    a.id == b.id
        && a.thread_id == b.thread_id
        && a.message_id == b.message_id
        && a.provider_swarm_ref == b.provider_swarm_ref
        && a.title == b.title
        && a.status == b.status
        && a.plan_steps == b.plan_steps
        && a.board_head_seq == b.board_head_seq
        && a.started_at == b.started_at
        && a.finished_at == b.finished_at
}

pub fn agent_run_visible_eq(a: &AgentRunRecord, b: &AgentRunRecord) -> bool {
    a.id == b.id
        && a.thread_id == b.thread_id
        && a.message_id == b.message_id
        && a.acp_session_id == b.acp_session_id
        && a.parent_run_id == b.parent_run_id
        && a.swarm_id == b.swarm_id
        && a.provider_run_key == b.provider_run_key
        && a.provider_session_id == b.provider_session_id
        && a.origin == b.origin
        && a.role == b.role
        && a.roster_name == b.roster_name
        && a.model == b.model
        && a.status == b.status
        && a.task == b.task
        && a.latest_activity == b.latest_activity
        && a.summary == b.summary
        && a.error == b.error
        && a.target_thread_id == b.target_thread_id
        && a.workspace_path == b.workspace_path
        && a.workspace_mode == b.workspace_mode
        && a.depth == b.depth
        && a.generation == b.generation
        && a.provisional == b.provisional
        && a.step_count == b.step_count
        && a.has_transcript == b.has_transcript
        && a.pending_action_id == b.pending_action_id
        && a.visibility_tier == b.visibility_tier
        && a.started_at == b.started_at
        && a.finished_at == b.finished_at
}

pub fn opt_swarm_visible_eq(a: Option<&SwarmGroupRecord>, b: Option<&SwarmGroupRecord>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => swarm_group_visible_eq(x, y),
        (None, None) => true,
        _ => false,
    }
}

pub fn opt_run_visible_eq(a: Option<&AgentRunRecord>, b: Option<&AgentRunRecord>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => agent_run_visible_eq(x, y),
        (None, None) => true,
        _ => false,
    }
}

pub fn swarms_visible_eq(a: &[SwarmGroupRecord], b: &[SwarmGroupRecord]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| swarm_group_visible_eq(x, y))
}

pub fn runs_visible_eq(a: &[AgentRunRecord], b: &[AgentRunRecord]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| agent_run_visible_eq(x, y))
}

// ---------------------------------------------------------------------------
// Chat-Parity Worker Transcript Projection (AGY + Codex + Local DB)
// ---------------------------------------------------------------------------

fn is_line_start_anchored(s: &str, byte_idx: usize) -> bool {
    let prefix = &s[..byte_idx];
    let line_prefix = match prefix.rfind('\n') {
        Some(nl) => &prefix[nl + 1..],
        None => prefix,
    };
    line_prefix
        .bytes()
        .all(|b| matches!(b, b' ' | b'\t' | b'\r'))
}

fn strip_anchored_xml_blocks(input: &str, open_tag: &str, close_tag: &str) -> String {
    let mut out = input.to_owned();
    let open_lower = open_tag.to_ascii_lowercase();
    let close_lower = close_tag.to_ascii_lowercase();
    let mut cursor = 0usize;
    while cursor < out.len() {
        let lower = out.to_ascii_lowercase();
        let Some(rel_start) = lower[cursor..].find(&open_lower) else {
            break;
        };
        let start = cursor + rel_start;
        let after_open = start + open_tag.len();
        if !is_line_start_anchored(&out, start) {
            cursor = after_open;
            continue;
        }
        let Some(rel_close) = lower[after_open..].find(&close_lower) else {
            // Never truncate to EOF on an unclosed tag.
            cursor = after_open;
            continue;
        };
        let end = after_open + rel_close + close_tag.len();
        out.replace_range(start..end, "");
        cursor = start;
    }
    out
}

fn unwrap_paired_xml_tag(input: &str, open_tag: &str, close_tag: &str) -> String {
    let trimmed = input.trim();
    let lower = trimmed.to_ascii_lowercase();
    let open_lower = open_tag.to_ascii_lowercase();
    let close_lower = close_tag.to_ascii_lowercase();
    if lower.starts_with(&open_lower) && lower.ends_with(&close_lower) {
        let inner_start = open_tag.len();
        let inner_end = trimmed.len().saturating_sub(close_tag.len());
        if inner_start <= inner_end {
            return trimmed[inner_start..inner_end].trim().to_owned();
        }
    }
    trimmed.to_owned()
}

pub fn strip_agy_user_input_wrappers(raw: &str) -> String {
    let s = strip_anchored_xml_blocks(raw, "<ADDITIONAL_METADATA>", "</ADDITIONAL_METADATA>");
    let s = strip_anchored_xml_blocks(&s, "<USER_SETTINGS_CHANGE>", "</USER_SETTINGS_CHANGE>");
    unwrap_paired_xml_tag(&s, "<USER_REQUEST>", "</USER_REQUEST>")
}

fn strip_system_message_wrappers(raw: &str) -> String {
    unwrap_paired_xml_tag(raw, "<SYSTEM_MESSAGE>", "</SYSTEM_MESSAGE>")
}

fn normalize_transcript_tool_status(raw: Option<&str>, allow_running: bool) -> String {
    match raw.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "failed" | "error" => "failed".to_owned(),
        "cancelled" | "canceled" => "cancelled".to_owned(),
        "interrupted" | "stopped" => "interrupted".to_owned(),
        "running" | "in_progress" | "pending" | "started" if allow_running => "running".to_owned(),
        "running" | "in_progress" | "pending" | "started" => "completed".to_owned(),
        "" if allow_running => "running".to_owned(),
        _ => "completed".to_owned(),
    }
}

fn is_pairable_generic_step(item: &ChildTranscriptItem) -> bool {
    if !item.kind.trim().eq_ignore_ascii_case("generic") {
        return false;
    }
    item.role.as_deref().map(str::trim).is_none_or(|r| {
        r.is_empty() || r.eq_ignore_ascii_case("model") || r.eq_ignore_ascii_case("tool")
    })
}

fn extract_planner_tool_calls(item: &ChildTranscriptItem) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    if let Some(arr) = item
        .payload
        .get("tool_call_details")
        .and_then(Value::as_array)
    {
        for entry in arr {
            let Some(name) = entry
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let args = entry
                .get("args")
                .or_else(|| entry.get("arguments"))
                .cloned()
                .unwrap_or(Value::Null);
            out.push((name.to_owned(), args));
        }
        if !out.is_empty() {
            return out;
        }
    }
    if let Some(arr) = item.payload.get("tool_calls").and_then(Value::as_array) {
        for entry in arr {
            if let Some(name) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                out.push((name.to_owned(), Value::Null));
            } else if let Some(name) = entry
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let args = entry
                    .get("args")
                    .or_else(|| entry.get("arguments"))
                    .cloned()
                    .unwrap_or(Value::Null);
                out.push((name.to_owned(), args));
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    if let Some(name) = item
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push((name.to_owned(), Value::Null));
    }
    out
}

fn extract_generic_outcome(item: &ChildTranscriptItem) -> (String, Option<Value>, Option<String>) {
    let exit_code = item
        .payload
        .get("exit_code")
        .or_else(|| item.payload.get("exitCode"))
        .and_then(Value::as_i64);
    let raw_out = item
        .text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            item.detail
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    let status_failed = item
        .status
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| s.eq_ignore_ascii_case("failed") || s.eq_ignore_ascii_case("error"));
    let failed = status_failed || exit_code.is_some_and(|c| c != 0);
    if failed {
        if let Some(code) = exit_code.filter(|&c| c != 0) {
            (
                "failed".to_owned(),
                raw_out.map(|s| Value::String(s.to_owned())),
                Some(format!("Exit code {code}")),
            )
        } else {
            (
                "failed".to_owned(),
                None,
                Some(
                    raw_out
                        .map(str::to_owned)
                        .unwrap_or_else(|| "Tool call failed".to_owned()),
                ),
            )
        }
    } else {
        (
            normalize_transcript_tool_status(item.status.as_deref(), false),
            raw_out.map(|s| Value::String(s.to_owned())),
            None,
        )
    }
}

fn extract_plan_steps_from_payload(payload: &Value) -> Vec<PlanStep> {
    let Some(arr) = payload
        .get("steps")
        .or_else(|| payload.get("plan"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut steps = Vec::new();
    for entry in arr {
        let Some(label) = entry
            .get("label")
            .or_else(|| entry.get("step"))
            .or_else(|| entry.get("text"))
            .or_else(|| entry.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let status = entry
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("pending")
            .to_owned();
        steps.push(PlanStep {
            label: label.to_owned(),
            status,
        });
    }
    steps
}

fn push_assistant_part(
    messages: &mut Vec<ChatMessage>,
    run_id: &str,
    thread_id: &str,
    seq: u64,
    created_at: u64,
    part: ChatContentPart,
) {
    if let Some(last) = messages.last_mut()
        && last.sender_kind == ChatSenderKind::Bot
    {
        last.parts.push(part);
        last.updated_at = last.updated_at.max(created_at);
        return;
    }
    messages.push(ChatMessage {
        id: format!("worker:{run_id}:msg:{seq}"),
        thread_id: thread_id.to_owned(),
        sequence: seq,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: format!("worker:{run_id}"),
        profile_id: None,
        external_sender: None,
        parts: vec![part],
        status: ChatMessageStatus::Completed,
        created_at,
        updated_at: created_at,
    });
}

/// Pure, deterministic projection from heterogeneous provider `ChildTranscriptItem` rows
/// (AGY JSONL, Codex app-server, local DB) into chat-parity `ChatMessage` rows so Worker
/// Transcript renders with the exact same visual quality as normal chats.
pub fn project_transcript_to_messages(
    run_id: &str,
    thread_id: &str,
    items: &[ChildTranscriptItem],
    run_is_active: bool,
) -> Vec<ChatMessage> {
    let mut messages: Vec<ChatMessage> = Vec::new();
    let mut idx = 0usize;

    while idx < items.len() {
        let item = &items[idx];
        let kind = item.kind.trim().to_ascii_lowercase();
        let role = item
            .role
            .as_deref()
            .map(|r| r.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let is_tail_item = idx + 1 == items.len();

        // 1. User turns (AGY `user_input` / Codex `user_message` / role user)
        if kind == "user_input"
            || kind == "user_message"
            || (matches!(role.as_str(), "user" | "user_explicit")
                && !matches!(
                    kind.as_str(),
                    "planner_response"
                        | "generic"
                        | "tool_call"
                        | "step"
                        | "command_execution"
                        | "file_change"
                        | "mcp_tool_call"
                        | "collab_agent_tool_call"
                        | "subagent_activity"
                ))
        {
            let raw = item
                .text
                .as_deref()
                .or(item.detail.as_deref())
                .unwrap_or("");
            let cleaned = strip_agy_user_input_wrappers(raw);
            if !cleaned.is_empty() {
                messages.push(ChatMessage {
                    id: format!("worker:{run_id}:msg:{}", item.sequence),
                    thread_id: thread_id.to_owned(),
                    sequence: item.sequence,
                    client_request_key: None,
                    sender_kind: ChatSenderKind::User,
                    sender_id: "user".to_owned(),
                    profile_id: None,
                    external_sender: None,
                    parts: vec![ChatContentPart::Text { text: cleaned }],
                    status: ChatMessageStatus::Completed,
                    created_at: item.created_at,
                    updated_at: item.created_at,
                });
            }
            idx += 1;
            continue;
        }

        // 2. System messages (AGY `system_message` / role system)
        if kind == "system_message" || role == "system" {
            let raw = item
                .text
                .as_deref()
                .or(item.detail.as_deref())
                .unwrap_or("");
            let cleaned = strip_system_message_wrappers(raw);
            if !cleaned.is_empty() {
                let is_long = cleaned.contains('\n') || cleaned.chars().count() > 60;
                messages.push(ChatMessage {
                    id: format!("worker:{run_id}:msg:{}", item.sequence),
                    thread_id: thread_id.to_owned(),
                    sequence: item.sequence,
                    client_request_key: is_long.then(|| "wf:worker:brief".to_owned()),
                    sender_kind: ChatSenderKind::System,
                    sender_id: "system".to_owned(),
                    profile_id: None,
                    external_sender: None,
                    parts: vec![ChatContentPart::Text { text: cleaned }],
                    status: ChatMessageStatus::Completed,
                    created_at: item.created_at,
                    updated_at: item.created_at,
                });
            }
            idx += 1;
            continue;
        }

        // 3. AGY `planner_response` + 1-to-1 paired following `generic` outputs
        if kind == "planner_response" {
            if let Some(thinking) = item
                .payload
                .get("thinking")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                push_assistant_part(
                    &mut messages,
                    run_id,
                    thread_id,
                    item.sequence,
                    item.created_at,
                    ChatContentPart::Thinking {
                        text: thinking.to_owned(),
                    },
                );
            }

            let calls = extract_planner_tool_calls(item);
            let mut paired_count = 0usize;
            while paired_count < calls.len()
                && idx + 1 + paired_count < items.len()
                && is_pairable_generic_step(&items[idx + 1 + paired_count])
            {
                paired_count += 1;
            }
            let has_subsequent_items = idx + 1 + paired_count < items.len();

            for (tc_idx, (tc_name, tc_args)) in calls.into_iter().enumerate() {
                let tc_id = format!("{run_id}:{}:tc:{tc_idx}", item.sequence);
                let (status, output, error) = if tc_idx < paired_count {
                    extract_generic_outcome(&items[idx + 1 + tc_idx])
                } else if run_is_active && !has_subsequent_items {
                    ("running".to_owned(), None, None)
                } else {
                    (
                        normalize_transcript_tool_status(item.status.as_deref(), false),
                        None,
                        None,
                    )
                };
                let part_ts = if tc_idx < paired_count {
                    items[idx + 1 + tc_idx].created_at.max(item.created_at)
                } else {
                    item.created_at
                };
                push_assistant_part(
                    &mut messages,
                    run_id,
                    thread_id,
                    item.sequence,
                    part_ts,
                    ChatContentPart::ToolCall {
                        id: tc_id,
                        name: tc_name,
                        arguments: tc_args,
                        status,
                        output,
                        error,
                    },
                );
            }

            if let Some(prose) = item
                .text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                push_assistant_part(
                    &mut messages,
                    run_id,
                    thread_id,
                    item.sequence,
                    item.created_at,
                    ChatContentPart::Text {
                        text: prose.to_owned(),
                    },
                );
            }

            idx += 1 + paired_count;
            continue;
        }

        // 4. Orphan/unpaired AGY `generic` step: never dump raw stdout as prose
        if kind == "generic" {
            let (status, output, error) = extract_generic_outcome(item);
            let tool_name = item
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("output")
                .to_owned();
            push_assistant_part(
                &mut messages,
                run_id,
                thread_id,
                item.sequence,
                item.created_at,
                ChatContentPart::ToolCall {
                    id: format!("{run_id}:{}:generic", item.sequence),
                    name: tool_name,
                    arguments: Value::Null,
                    status,
                    output,
                    error,
                },
            );
            idx += 1;
            continue;
        }

        // 5. Codex reasoning
        if kind == "reasoning" {
            if let Some(thought) = item
                .text
                .as_deref()
                .or(item.detail.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                push_assistant_part(
                    &mut messages,
                    run_id,
                    thread_id,
                    item.sequence,
                    item.created_at,
                    ChatContentPart::Thinking {
                        text: thought.to_owned(),
                    },
                );
            }
            idx += 1;
            continue;
        }

        // 6. Codex plan
        if kind == "plan" {
            let steps = extract_plan_steps_from_payload(&item.payload);
            if !steps.is_empty() {
                push_assistant_part(
                    &mut messages,
                    run_id,
                    thread_id,
                    item.sequence,
                    item.created_at,
                    ChatContentPart::Plan { steps },
                );
            } else if let Some(body) = item
                .text
                .as_deref()
                .or(item.detail.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                push_assistant_part(
                    &mut messages,
                    run_id,
                    thread_id,
                    item.sequence,
                    item.created_at,
                    ChatContentPart::Text {
                        text: body.to_owned(),
                    },
                );
            }
            idx += 1;
            continue;
        }

        // 7. Codex command_execution
        if kind == "command_execution" {
            let cmd = item
                .payload
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    item.detail
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| {
                    item.name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                });
            let mut args_map = serde_json::Map::new();
            if let Some(c) = cmd {
                args_map.insert("command".to_owned(), json!(c));
            }
            if let Some(cwd) = item
                .payload
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                args_map.insert("cwd".to_owned(), json!(cwd));
            }
            let arguments = if args_map.is_empty() {
                Value::Null
            } else {
                Value::Object(args_map)
            };
            let output_str = item
                .text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    item.payload
                        .get("aggregatedOutput")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                });
            let exit_code = item
                .payload
                .get("exitCode")
                .or_else(|| item.payload.get("exit_code"))
                .and_then(Value::as_i64);
            let status = if exit_code.is_some_and(|c| c != 0) {
                "failed".to_owned()
            } else {
                normalize_transcript_tool_status(
                    item.status.as_deref(),
                    run_is_active && is_tail_item,
                )
            };
            let error = exit_code
                .filter(|&c| c != 0)
                .map(|c| format!("Exit code {c}"));
            push_assistant_part(
                &mut messages,
                run_id,
                thread_id,
                item.sequence,
                item.created_at,
                ChatContentPart::ToolCall {
                    id: format!("{run_id}:{}:tc:0", item.sequence),
                    name: "command_execution".to_owned(),
                    arguments,
                    status,
                    output: output_str.map(|s| Value::String(s.to_owned())),
                    error,
                },
            );
            idx += 1;
            continue;
        }

        // 8. Codex file_change / mcp_tool_call / collab_agent_tool_call / subagent_activity
        if matches!(
            kind.as_str(),
            "file_change" | "mcp_tool_call" | "collab_agent_tool_call" | "subagent_activity"
        ) {
            let tool_name = if kind == "file_change" {
                "file_change".to_owned()
            } else {
                item.name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(kind.as_str())
                    .to_owned()
            };
            let arguments = if let Some(explicit) = item
                .payload
                .get("arguments")
                .or_else(|| item.payload.get("args"))
                .or_else(|| item.payload.get("input"))
                .filter(|v| !v.is_null() && **v != json!({}))
            {
                explicit.clone()
            } else if let Some(d) = item
                .detail
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let key = match kind.as_str() {
                    "file_change" | "subagent_activity" => "path",
                    "collab_agent_tool_call" => "prompt",
                    _ => "detail",
                };
                json!({ key: d })
            } else {
                Value::Null
            };
            let output = item
                .text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Value::String(s.to_owned()));
            let status = normalize_transcript_tool_status(
                item.status.as_deref(),
                run_is_active && is_tail_item,
            );
            push_assistant_part(
                &mut messages,
                run_id,
                thread_id,
                item.sequence,
                item.created_at,
                ChatContentPart::ToolCall {
                    id: format!("{run_id}:{}:tc:0", item.sequence),
                    name: tool_name,
                    arguments,
                    status,
                    output,
                    error: None,
                },
            );
            idx += 1;
            continue;
        }

        // 9. Codex agent_message
        if kind == "agent_message" {
            if let Some(body) = item
                .text
                .as_deref()
                .or(item.detail.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                push_assistant_part(
                    &mut messages,
                    run_id,
                    thread_id,
                    item.sequence,
                    item.created_at,
                    ChatContentPart::Text {
                        text: body.to_owned(),
                    },
                );
            }
            idx += 1;
            continue;
        }

        // 10. Local DB tool_call / step / named tool item
        if kind == "tool_call" || kind == "step" || item.name.is_some() {
            let tool_name = item
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(item.kind.as_str())
                .to_owned();
            let detail_trimmed = item
                .detail
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let arguments = if !item.payload.is_null() && item.payload != json!({}) {
                item.payload.clone()
            } else if let Some(d) = detail_trimmed {
                json!({ "detail": d })
            } else {
                Value::Null
            };
            let output = item
                .text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .filter(|t| detail_trimmed != Some(*t))
                .map(|s| Value::String(s.to_owned()));
            let status = normalize_transcript_tool_status(
                item.status.as_deref(),
                run_is_active && is_tail_item,
            );
            push_assistant_part(
                &mut messages,
                run_id,
                thread_id,
                item.sequence,
                item.created_at,
                ChatContentPart::ToolCall {
                    id: format!("{run_id}:{}:tc:0", item.sequence),
                    name: tool_name,
                    arguments,
                    status,
                    output,
                    error: None,
                },
            );
            idx += 1;
            continue;
        }

        // 11. Generic assistant text fallback (`text`, `message`, etc.)
        if let Some(body) = item
            .text
            .as_deref()
            .or(item.detail.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            push_assistant_part(
                &mut messages,
                run_id,
                thread_id,
                item.sequence,
                item.created_at,
                ChatContentPart::Text {
                    text: body.to_owned(),
                },
            );
        }
        idx += 1;
    }

    if run_is_active
        && let Some(last) = messages.last_mut()
        && last.sender_kind == ChatSenderKind::Bot
    {
        last.status = ChatMessageStatus::Streaming;
    }

    messages
}
