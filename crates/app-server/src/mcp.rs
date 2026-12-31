//! Dedicated `$CANBAN_HOME/mcp.sock` server, in-memory `McpSessionRegistry`,
//! pluggable MCP toolset registry, and `PermissionEvaluator` / `source_trust` enforcement.

use super::*;
use canban_bots::{
    ActionCard, ActionCardOption, ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind,
    PendingAction, PendingActionStatus, ResourceRef, RichEmbed, SourceTrust, ThreadOwner,
    bot_thread_id,
};
use canban_mcp::{
    ERR_INVALID_PARAMS, ERR_METHOD_NOT_FOUND, ERR_PARSE_ERROR, ERR_UNAUTHORIZED, JsonRpcId,
    JsonRpcRequest, JsonRpcResponse, McpCapabilityDomain, McpDispatcher, McpImplementationInfo,
    McpPermissionPolicy, McpTokenClaims, McpTokenStore, McpToolCallResult, McpToolExecutor,
    McpToolSpec, TokenVerifyError, ToolAnnotations, ToolsetRegistry, humanize_mcp_tool_name,
};
use canban_transport::{MAX_FRAME_BYTES, read_bounded_line, write_json_line_async};

/// Instance-scoped in-memory MCP bearer token registry.
///
/// Only SHA-256 digests are retained in [`McpTokenStore`]; raw tokens are never logged
/// or persisted to SQLite.
pub struct McpSessionRegistry {
    store: Mutex<McpTokenStore>,
    clock: Arc<dyn canban_types::Clock>,
    id_gen: Arc<dyn canban_types::IdGen>,
}

impl McpSessionRegistry {
    pub fn new(clock: Arc<dyn canban_types::Clock>, id_gen: Arc<dyn canban_types::IdGen>) -> Self {
        Self {
            store: Mutex::new(McpTokenStore::new()),
            clock,
            id_gen,
        }
    }

    /// Generates a fresh bearer token bound to `session_id` and `claims`, storing only its SHA-256 hash.
    pub fn issue_token(&self, session_id: &str, claims: McpTokenClaims) -> Result<String> {
        let raw = format!(
            "cmcp_{}_{}",
            self.id_gen.next_token(),
            self.id_gen.next_id()
        );
        let mut guard = self.store.lock().unwrap();
        guard.register_token(&raw, session_id, claims)?;
        Ok(raw)
    }

    /// Registers a caller-supplied raw token (primarily for deterministic DST harnesses).
    pub fn register_raw_token(
        &self,
        raw_token: &str,
        session_id: &str,
        claims: McpTokenClaims,
    ) -> Result<String> {
        let mut guard = self.store.lock().unwrap();
        guard.register_token(raw_token, session_id, claims)
    }

    /// Verifies `raw_token` against the current `Clock` timestamp.
    pub fn verify(&self, raw_token: &str) -> std::result::Result<McpTokenClaims, TokenVerifyError> {
        let now_ms = self.clock.now_ms() as i64;
        let guard = self.store.lock().unwrap();
        guard.verify(raw_token, now_ms).cloned()
    }

    /// Revokes all tokens bound to `session_id`.
    pub fn revoke_session(&self, session_id: &str) -> usize {
        self.store.lock().unwrap().revoke_by_session(session_id)
    }

    /// Removes all expired tokens at the current `Clock` timestamp.
    pub fn prune_expired(&self) -> usize {
        let now_ms = self.clock.now_ms() as i64;
        self.store.lock().unwrap().prune_expired(now_ms)
    }

    pub fn active_token_count(&self) -> usize {
        self.store.lock().unwrap().len()
    }
}

/// Normalizes public MCP `task_id` / `task` arguments to internal `card_id` / `card`
/// RPC parameters while keeping backward compatibility if a caller passes `card_id` / `card`.
fn normalize_task_id_params(mut params: Value, map_task_number: bool) -> Value {
    if let Some(obj) = params.as_object_mut() {
        let has_card_id = obj
            .get("card_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !has_card_id && let Some(task_id) = obj.remove("task_id") {
            obj.insert("card_id".to_owned(), task_id);
        }
        if map_task_number {
            let has_card_num = obj.get("card").is_some_and(|v| !v.is_null());
            if !has_card_num && let Some(task_num) = obj.remove("task") {
                obj.insert("card".to_owned(), task_num);
            }
        }
    }
    params
}

macro_rules! define_mcp_tools {
    ($( $variant:ident => $name:literal ),+ $(,)?) => {
        /// Closed enumeration of all built-in MCP tools exposed by `AppServer`.
        ///
        /// Serving as the single source of truth for [`build_toolset_registry`], declarative
        /// [`McpScopePolicy`] enforcement, and exhaustive handler dispatch, this eliminates
        /// split-brain drift between tool registration, security checks, and execution.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum McpToolId {
            $( $variant, )+
        }

        impl McpToolId {
            const ALL: &'static [Self] = &[ $( Self::$variant, )+ ];

            const fn name(self) -> &'static str {
                match self {
                    $( Self::$variant => $name, )+
                }
            }

            fn from_name(name: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|id| id.name() == name)
            }
        }
    };
}

define_mcp_tools! {
    // core
    PostMessage => "canban_post_message",
    AskUser => "canban_ask_user",
    ListNeedsYou => "canban_list_needs_you",
    ListUserPrompts => "canban_list_user_prompts",
    ListSnippets => "canban_list_snippets",
    CreateSnippet => "canban_create_snippet",
    UpdateSnippet => "canban_update_snippet",
    // schedule
    RetrySchedule => "canban_retry_schedule",
    BotScheduleList => "canban_bot_schedule_list",
    BotScheduleCreate => "canban_bot_schedule_create",
    BotScheduleUpdate => "canban_bot_schedule_update",
    BotScheduleDelete => "canban_bot_schedule_delete",
    // workflow
    AutopilotStatus => "canban_autopilot_status",
    AutopilotCheckpoint => "canban_autopilot_checkpoint",
    AutopilotControl => "canban_autopilot_control",
    TriggerWorkflow => "canban_trigger_workflow",
    ApproveGate => "canban_approve_gate",
    ReworkGate => "canban_rework_gate",
    WorkflowCheck => "canban_workflow_check",
    WorkflowApply => "canban_workflow_apply",
    ReportOutcome => "canban_report_outcome",
    // kanban
    ListProjects => "canban_list_projects",
    ListTasks => "canban_list_tasks",
    GetTask => "canban_get_task",
    CreateTask => "canban_create_task",
    UpdateTask => "canban_update_task",
    ResolveTask => "canban_resolve_task",
    ReopenTask => "canban_reopen_task",
    ArchiveTask => "canban_archive_task",
    BatchReport => "canban_batch_report",
    // git
    GetDiff => "canban_get_diff",
    WorktreeList => "canban_worktree_list",
    WorktreeCreate => "canban_worktree_create",
    WorktreeStatus => "canban_worktree_status",
    WorktreeRemove => "canban_worktree_remove",
    PrCreate => "canban_pr_create",
    // permission
    ResolvePermission => "canban_resolve_permission",
    // cross_host
    ListHosts => "canban_list_hosts",
    RemoteCall => "canban_remote_call",
    // review_readonly
    ReviewGetTask => "canban_review_get_task",
    ReviewGetDiff => "canban_review_get_diff",
    SubmitReviewFindings => "canban_submit_review_findings",
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BotScheduleOp {
    List,
    Create,
    Update,
    Delete,
}

impl BotScheduleOp {
    fn verb(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Create => "create",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProjectScopedTool {
    WorktreeList,
    WorktreeCreate,
    WorktreeStatus,
    WorktreeRemove,
    PrCreate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReviewCardTool {
    GetTask,
    GetDiff,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StandardTool {
    PostMessage,
    AskUser,
    ListNeedsYou,
    ListUserPrompts,
    ListSnippets,
    CreateSnippet,
    UpdateSnippet,
    RetrySchedule,
    AutopilotStatus,
    AutopilotCheckpoint,
    AutopilotControl,
    TriggerWorkflow,
    ApproveGate,
    ReworkGate,
    WorkflowCheck,
    WorkflowApply,
    ReportOutcome,
    ListProjects,
    ListTasks,
    GetTask,
    CreateTask,
    UpdateTask,
    ResolveTask,
    ReopenTask,
    ArchiveTask,
    BatchReport,
    GetDiff,
    ResolvePermission,
    ListHosts,
    RemoteCall,
}

/// Declarative security and scope policy enforced structurally by
/// [`AppMcpExecutor::prepare_invocation`] before any tool handler executes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum McpScopePolicy {
    /// Standard token + permission policy enforcement with resolved caller thread.
    Standard(StandardTool),
    /// Requires an explicit or claims-scoped [`Project`] and enforces bot project scope.
    ProjectRequired(ProjectScopedTool),
    /// Resolves [`Project`] from explicit `project_id`, `claims.scope_id`, `worktree_id`,
    /// or `path`, enforcing bot project scope before handler dispatch.
    ProjectOrWorktreeInferred(ProjectScopedTool),
    /// Enforces Bot schedule actor and ownership isolation before handler dispatch.
    BotScheduleActor(BotScheduleOp),
    /// Requires a review card scope (`claims.resource_ref` or explicit `task_id`/`card_id`).
    ReviewCard(ReviewCardTool),
    /// Requires both a review run scope (`claims.scope_id`) and a card resource scope.
    ReviewRun,
}

/// Statically typed, gateway-verified MCP invocation carrying the exact scope proof
/// required by its target handler (eliminating runtime scope unwrapping).
enum PreparedMcpCall {
    Standard(StandardTool),
    Project {
        tool: ProjectScopedTool,
        project: Box<Project>,
    },
    BotSchedule(BotScheduleOp),
    ReviewCard {
        tool: ReviewCardTool,
        card_id: String,
    },
    ReviewRun {
        run_id: String,
        card_id: String,
    },
}

impl McpToolId {
    /// Normalizes legacy pre-upgrade tool names persisted in in-flight `PendingAction`s.
    fn normalize_legacy_name(tool_name: &str) -> &str {
        match tool_name {
            "canban_dispatch_card" => "canban_create_task",
            "canban_update_card" => "canban_update_task",
            "canban_resolve_card" => "canban_resolve_task",
            "canban_reopen_card" => "canban_reopen_task",
            "canban_archive_card" => "canban_archive_task",
            "canban_get_card" => "canban_get_task",
            "canban_list_cards" => "canban_list_tasks",
            other => other,
        }
    }

    fn scope_policy(self) -> McpScopePolicy {
        match self {
            Self::WorktreeList => McpScopePolicy::ProjectRequired(ProjectScopedTool::WorktreeList),
            Self::WorktreeCreate => {
                McpScopePolicy::ProjectRequired(ProjectScopedTool::WorktreeCreate)
            }
            Self::WorktreeStatus => {
                McpScopePolicy::ProjectOrWorktreeInferred(ProjectScopedTool::WorktreeStatus)
            }
            Self::WorktreeRemove => {
                McpScopePolicy::ProjectOrWorktreeInferred(ProjectScopedTool::WorktreeRemove)
            }
            Self::PrCreate => {
                McpScopePolicy::ProjectOrWorktreeInferred(ProjectScopedTool::PrCreate)
            }
            Self::BotScheduleList => McpScopePolicy::BotScheduleActor(BotScheduleOp::List),
            Self::BotScheduleCreate => McpScopePolicy::BotScheduleActor(BotScheduleOp::Create),
            Self::BotScheduleUpdate => McpScopePolicy::BotScheduleActor(BotScheduleOp::Update),
            Self::BotScheduleDelete => McpScopePolicy::BotScheduleActor(BotScheduleOp::Delete),
            Self::ReviewGetTask => McpScopePolicy::ReviewCard(ReviewCardTool::GetTask),
            Self::ReviewGetDiff => McpScopePolicy::ReviewCard(ReviewCardTool::GetDiff),
            Self::SubmitReviewFindings => McpScopePolicy::ReviewRun,
            Self::PostMessage => McpScopePolicy::Standard(StandardTool::PostMessage),
            Self::AskUser => McpScopePolicy::Standard(StandardTool::AskUser),
            Self::ListNeedsYou => McpScopePolicy::Standard(StandardTool::ListNeedsYou),
            Self::ListUserPrompts => McpScopePolicy::Standard(StandardTool::ListUserPrompts),
            Self::ListSnippets => McpScopePolicy::Standard(StandardTool::ListSnippets),
            Self::CreateSnippet => McpScopePolicy::Standard(StandardTool::CreateSnippet),
            Self::UpdateSnippet => McpScopePolicy::Standard(StandardTool::UpdateSnippet),
            Self::RetrySchedule => McpScopePolicy::Standard(StandardTool::RetrySchedule),
            Self::AutopilotStatus => McpScopePolicy::Standard(StandardTool::AutopilotStatus),
            Self::AutopilotCheckpoint => {
                McpScopePolicy::Standard(StandardTool::AutopilotCheckpoint)
            }
            Self::AutopilotControl => McpScopePolicy::Standard(StandardTool::AutopilotControl),
            Self::TriggerWorkflow => McpScopePolicy::Standard(StandardTool::TriggerWorkflow),
            Self::ApproveGate => McpScopePolicy::Standard(StandardTool::ApproveGate),
            Self::ReworkGate => McpScopePolicy::Standard(StandardTool::ReworkGate),
            Self::WorkflowCheck => McpScopePolicy::Standard(StandardTool::WorkflowCheck),
            Self::WorkflowApply => McpScopePolicy::Standard(StandardTool::WorkflowApply),
            Self::ReportOutcome => McpScopePolicy::Standard(StandardTool::ReportOutcome),
            Self::ListProjects => McpScopePolicy::Standard(StandardTool::ListProjects),
            Self::ListTasks => McpScopePolicy::Standard(StandardTool::ListTasks),
            Self::GetTask => McpScopePolicy::Standard(StandardTool::GetTask),
            Self::CreateTask => McpScopePolicy::Standard(StandardTool::CreateTask),
            Self::UpdateTask => McpScopePolicy::Standard(StandardTool::UpdateTask),
            Self::ResolveTask => McpScopePolicy::Standard(StandardTool::ResolveTask),
            Self::ReopenTask => McpScopePolicy::Standard(StandardTool::ReopenTask),
            Self::ArchiveTask => McpScopePolicy::Standard(StandardTool::ArchiveTask),
            Self::BatchReport => McpScopePolicy::Standard(StandardTool::BatchReport),
            Self::GetDiff => McpScopePolicy::Standard(StandardTool::GetDiff),
            Self::ResolvePermission => McpScopePolicy::Standard(StandardTool::ResolvePermission),
            Self::ListHosts => McpScopePolicy::Standard(StandardTool::ListHosts),
            Self::RemoteCall => McpScopePolicy::Standard(StandardTool::RemoteCall),
        }
    }

    fn spec(self) -> McpToolSpec {
        let non_readonly_safe = || {
            Some(ToolAnnotations {
                read_only_hint: Some(false),
                destructive_hint: Some(false),
            })
        };
        match self {
            // --- core ---
            Self::PostMessage => McpToolSpec {
                name: self.name().into(),
                toolset: "core".into(),
                domain: McpCapabilityDomain::Dispatch,
                description: "Post a structured message to a ChatThread.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "thread_id": { "type": "string" },
                        "text": { "type": "string" },
                        "embed": { "type": "object" }
                    },
                    "required": ["thread_id", "text"]
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::AskUser => McpToolSpec {
                name: self.name().into(),
                toolset: "core".into(),
                domain: McpCapabilityDomain::Read,
                description: "Ask the user an actionable question and create a PendingAction."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "thread_id": { "type": "string" },
                        "title": { "type": "string" },
                        "body": { "type": "string" },
                        "options": { "type": "array" },
                        "timeout_seconds": { "type": "integer" }
                    },
                    "required": ["title"]
                }),
                high_risk_write: false,
                annotations: non_readonly_safe(),
            },
            Self::ListNeedsYou => McpToolSpec {
                name: self.name().into(),
                toolset: "core".into(),
                domain: McpCapabilityDomain::Read,
                description: "List open PendingActions awaiting user decision.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "scope_id": { "type": "string" },
                        "limit": { "type": "integer" }
                    }
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::ListUserPrompts => McpToolSpec {
                name: self.name().into(),
                toolset: "core".into(),
                domain: McpCapabilityDomain::Read,
                description: "List recent human-authored plain-text user prompts across chat threads (bounded, read-only).".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "project_id": {
                            "type": "string",
                            "description": "Optional project_id to filter prompts to a single project; omit to scan across all projects."
                        },
                        "limit": {
                            "type": "integer",
                            "description": "Maximum number of prompts to return (default 100, max 200)."
                        },
                        "max_chars_per_prompt": {
                            "type": "integer",
                            "description": "Maximum characters kept per prompt (default 600, max 2000)."
                        },
                        "max_bytes": {
                            "type": "integer",
                            "description": "Maximum aggregate UTF-8 bytes returned (default and max 65536)."
                        }
                    }
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::ListSnippets => McpToolSpec {
                name: self.name().into(),
                toolset: "core".into(),
                domain: McpCapabilityDomain::Read,
                description: "List saved prompt snippets (filterable by project_id and scope). Always call before creating snippets to avoid duplicates.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "project_id": { "type": "string" },
                        "scope": { "type": "string", "enum": ["global", "project"] }
                    }
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::CreateSnippet => McpToolSpec {
                name: self.name().into(),
                toolset: "core".into(),
                domain: McpCapabilityDomain::Dispatch,
                description: "Create a new plain-text prompt snippet (global or project scope). Defaults pinned to false.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "scope": { "type": "string", "enum": ["global", "project"] },
                        "project_id": { "type": "string" },
                        "title": { "type": "string" },
                        "body": { "type": "string" },
                        "pinned": { "type": "boolean" },
                        "sort_order": { "type": "integer" },
                        "request_key": { "type": "string" }
                    },
                    "required": ["title", "body"]
                }),
                high_risk_write: false,
                annotations: non_readonly_safe(),
            },
            Self::UpdateSnippet => McpToolSpec {
                name: self.name().into(),
                toolset: "core".into(),
                domain: McpCapabilityDomain::Dispatch,
                description: "Update an existing prompt snippet by id with optional expected_revision check.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "scope": { "type": "string", "enum": ["global", "project"] },
                        "project_id": { "type": "string" },
                        "title": { "type": "string" },
                        "body": { "type": "string" },
                        "pinned": { "type": "boolean" },
                        "sort_order": { "type": "integer" },
                        "expected_revision": { "type": "integer" }
                    },
                    "required": ["id"]
                }),
                high_risk_write: false,
                annotations: non_readonly_safe(),
            },
            // --- schedule ---
            Self::RetrySchedule => McpToolSpec {
                name: self.name().into(),
                toolset: "schedule".into(),
                domain: McpCapabilityDomain::Dispatch,
                description: "Trigger or retry a scheduled workflow run.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "project_id": { "type": "string" },
                        "schedule_id": { "type": "string" }
                    },
                    "required": ["schedule_id"]
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::BotScheduleList => McpToolSpec {
                name: self.name().into(),
                toolset: "schedule".into(),
                domain: McpCapabilityDomain::Read,
                description: "List recurring Bot schedules (optionally filtered by bot_id).".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "bot_id": { "type": "string" }
                    }
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::BotScheduleCreate => McpToolSpec {
                name: self.name().into(),
                toolset: "schedule".into(),
                domain: McpCapabilityDomain::Config,
                description: "Create a recurring cron schedule owned by a Bot.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "bot_id": { "type": "string" },
                        "name": { "type": "string" },
                        "cron": { "type": "string" },
                        "timezone": { "type": "string" },
                        "prompt": { "type": "string" },
                        "enabled": { "type": "boolean" }
                    },
                    "required": ["name", "cron", "prompt"]
                }),
                high_risk_write: true,
                annotations: None,
            },
            Self::BotScheduleUpdate => McpToolSpec {
                name: self.name().into(),
                toolset: "schedule".into(),
                domain: McpCapabilityDomain::Config,
                description: "Update an existing recurring Bot schedule.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "name": { "type": "string" },
                        "cron": { "type": "string" },
                        "timezone": { "type": ["string", "null"] },
                        "prompt": { "type": "string" },
                        "enabled": { "type": "boolean" }
                    },
                    "required": ["id"]
                }),
                high_risk_write: true,
                annotations: None,
            },
            Self::BotScheduleDelete => McpToolSpec {
                name: self.name().into(),
                toolset: "schedule".into(),
                domain: McpCapabilityDomain::Config,
                description: "Delete a recurring Bot schedule by id.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" }
                    },
                    "required": ["id"]
                }),
                high_risk_write: true,
                annotations: None,
            },
            // --- workflow ---
            Self::AutopilotStatus => McpToolSpec {
                name: self.name().into(),
                toolset: "workflow".into(),
                domain: McpCapabilityDomain::Read,
                description: "Inspect Bot Autopilot status for a project or across all projects."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "project_id": { "type": "string" }
                    }
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::AutopilotCheckpoint => McpToolSpec {
                name: self.name().into(),
                toolset: "workflow".into(),
                domain: McpCapabilityDomain::Dispatch,
                description: "Report an Autopilot cycle checkpoint ('wait' while tasks are running, or 'pause' when complete/blocked).".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "project_id": { "type": "string" },
                        "action": { "type": "string", "enum": ["wait", "pause"] },
                        "reason": { "type": "string", "enum": ["goal_complete", "waiting_for_human", "queue_empty", "agent_requested"] },
                        "summary": { "type": "string" }
                    },
                    "required": ["project_id", "action"]
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::AutopilotControl => McpToolSpec {
                name: self.name().into(),
                toolset: "workflow".into(),
                domain: McpCapabilityDomain::Dispatch,
                description: "Start, pause, drain, resume, or stop Bot Autopilot for a project."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "project_id": { "type": "string" },
                        "action": { "type": "string", "enum": ["start", "pause", "drain", "resume", "stop"] },
                        "goal": { "type": "string" },
                        "bot_id": { "type": "string" },
                        "card_cap": { "type": "integer", "minimum": 0 },
                        "summary": { "type": "string" }
                    },
                    "required": ["project_id", "action"]
                }),
                high_risk_write: true,
                annotations: None,
            },
            Self::TriggerWorkflow => McpToolSpec {
                name: self.name().into(),
                toolset: "workflow".into(),
                domain: McpCapabilityDomain::Dispatch,
                description: "Trigger a manual workflow rule on a task or conversation thread."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "workflow_id": { "type": "string", "description": "Workflow ID to trigger." },
                        "entry": { "type": "string", "description": "Manual rule entry name in the workflow. Optional when the workflow has a single enabled manual rule." },
                        "task_id": { "type": "string", "description": "Task (card) ID to run the workflow on; mapped to thread:card:<task_id> when thread_id is omitted." },
                        "thread_id": { "type": "string", "description": "Target thread ID (e.g. thread:card:<task_id> or a project-bound conversation thread)." },
                        "project_id": { "type": "string" }
                    },
                    "required": ["workflow_id"]
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::ApproveGate => McpToolSpec {
                name: self.name().into(),
                toolset: "workflow".into(),
                domain: McpCapabilityDomain::Decision,
                description: "Approve a pending review or workflow gate on a task.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" },
                        "feedback": { "type": "string" }
                    },
                    "required": ["task_id"]
                }),
                high_risk_write: true,
                annotations: None,
            },
            Self::ReworkGate => McpToolSpec {
                name: self.name().into(),
                toolset: "workflow".into(),
                domain: McpCapabilityDomain::Decision,
                description: "Request rework on a task review gate with feedback.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" },
                        "feedback": { "type": "string" }
                    },
                    "required": ["task_id"]
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::WorkflowCheck => McpToolSpec {
                name: self.name().into(),
                toolset: "workflow".into(),
                domain: McpCapabilityDomain::Read,
                description: "Validate a Workflow YAML document without applying it.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "project_id": { "type": "string" },
                        "filename": { "type": "string" },
                        "source": { "type": "string" }
                    },
                    "required": ["source"]
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::WorkflowApply => McpToolSpec {
                name: self.name().into(),
                toolset: "workflow".into(),
                domain: McpCapabilityDomain::Config,
                description: "Apply a validated Workflow YAML revision.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "project_id": { "type": "string" },
                        "filename": { "type": "string" },
                        "source": { "type": "string" }
                    },
                    "required": ["source"]
                }),
                high_risk_write: true,
                annotations: None,
            },
            Self::ReportOutcome => McpToolSpec {
                name: self.name().into(),
                toolset: "workflow".into(),
                domain: McpCapabilityDomain::Read,
                description: "Report an agent execution outcome for a task or workflow step."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string", "description": "Task (card) ID or sequence number. Optional when called from a task-scoped session." },
                        "outcome": { "type": "string", "enum": ["working", "completed", "backlog", "blocked", "failed"] },
                        "summary": { "type": "string" }
                    },
                    "required": ["outcome"]
                }),
                high_risk_write: true,
                annotations: non_readonly_safe(),
            },
            // --- kanban ---
            Self::ListProjects => McpToolSpec {
                name: self.name().into(),
                toolset: "kanban".into(),
                domain: McpCapabilityDomain::Read,
                description: "List all active Canban projects.".into(),
                input_schema: json!({ "type": "object", "properties": {} }),
                high_risk_write: false,
                annotations: None,
            },
            Self::ListTasks => McpToolSpec {
                name: self.name().into(),
                toolset: "kanban".into(),
                domain: McpCapabilityDomain::Read,
                description: "List tasks in a project or stage.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "project_id": { "type": "string" },
                        "stage": { "type": "string" },
                        "limit": { "type": "integer" }
                    }
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::GetTask => McpToolSpec {
                name: self.name().into(),
                toolset: "kanban".into(),
                domain: McpCapabilityDomain::Read,
                description: "Get full details for a single task.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" },
                        "project_id": { "type": "string" },
                        "task": { "type": "integer" }
                    }
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::CreateTask => McpToolSpec {
                name: self.name().into(),
                toolset: "kanban".into(),
                domain: McpCapabilityDomain::Dispatch,
                description: "Create and optionally start a task on the board. Omit project_id for a general (repo-less) task.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "project_id": { "type": "string" },
                        "title": { "type": "string" },
                        "body": { "type": "string" },
                        "stage": { "type": "string" }
                    },
                    "required": ["title"]
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::UpdateTask => McpToolSpec {
                name: self.name().into(),
                toolset: "kanban".into(),
                domain: McpCapabilityDomain::Dispatch,
                description: "Update a task's title, body, or stage.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" },
                        "title": { "type": "string" },
                        "body": { "type": "string" },
                        "stage": { "type": "string" }
                    },
                    "required": ["task_id"]
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::ResolveTask => McpToolSpec {
                name: self.name().into(),
                toolset: "kanban".into(),
                domain: McpCapabilityDomain::Dispatch,
                description: "Mark an active task as resolved, stopping active workflows and clearing attention.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" },
                        "reason": { "type": "string" },
                        "message": { "type": "string" },
                        "revision": { "type": "integer" }
                    },
                    "required": ["task_id"]
                }),
                high_risk_write: true,
                annotations: None,
            },
            Self::ReopenTask => McpToolSpec {
                name: self.name().into(),
                toolset: "kanban".into(),
                domain: McpCapabilityDomain::Dispatch,
                description: "Reopen a previously resolved task on the board.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" },
                        "revision": { "type": "integer" }
                    },
                    "required": ["task_id"]
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::ArchiveTask => McpToolSpec {
                name: self.name().into(),
                toolset: "kanban".into(),
                domain: McpCapabilityDomain::Dispatch,
                description: "Archive a task, stopping active workflows/agents and removing it from the active board.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" },
                        "revision": { "type": "integer" }
                    },
                    "required": ["task_id"]
                }),
                high_risk_write: true,
                annotations: None,
            },
            Self::BatchReport => McpToolSpec {
                name: self.name().into(),
                toolset: "kanban".into(),
                domain: McpCapabilityDomain::Read,
                description: "Report merge-batch outcome for a task merge queue run.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "batch_id": { "type": "string" },
                        "outcome": { "type": "string", "enum": ["working", "completed", "blocked", "failed"] },
                        "summary": { "type": "string" }
                    },
                    "required": ["outcome"]
                }),
                high_risk_write: true,
                annotations: non_readonly_safe(),
            },
            // --- git ---
            Self::GetDiff => McpToolSpec {
                name: self.name().into(),
                toolset: "git".into(),
                domain: McpCapabilityDomain::Read,
                description: "Inspect the Git diff summary for a task worktree.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" }
                    },
                    "required": ["task_id"]
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::WorktreeList => McpToolSpec {
                name: self.name().into(),
                toolset: "git".into(),
                domain: McpCapabilityDomain::Read,
                description: "List managed and Git worktrees and branches for a Project.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "project_id": { "type": "string" }
                    }
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::WorktreeCreate => McpToolSpec {
                name: self.name().into(),
                toolset: "git".into(),
                domain: McpCapabilityDomain::Dispatch,
                description: "Create a standalone managed Git worktree and branch for a Project."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "project_id": { "type": "string" },
                        "branch": { "type": "string" },
                        "base_branch": { "type": "string" },
                        "sync_base": { "type": "boolean" }
                    },
                    "required": ["branch"]
                }),
                high_risk_write: true,
                annotations: None,
            },
            Self::WorktreeStatus => McpToolSpec {
                name: self.name().into(),
                toolset: "git".into(),
                domain: McpCapabilityDomain::Read,
                description: "Inspect live Git status, diff shortstat, and open PR info for a Project worktree or branch.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "project_id": { "type": "string" },
                        "worktree_id": { "type": "string" },
                        "path": { "type": "string" },
                        "branch": { "type": "string" }
                    }
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::WorktreeRemove => McpToolSpec {
                name: self.name().into(),
                toolset: "git".into(),
                domain: McpCapabilityDomain::Dispatch,
                description: "Safely remove a managed Git worktree (never the main repository directory).".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "project_id": { "type": "string" },
                        "worktree_id": { "type": "string" },
                        "path": { "type": "string" },
                        "branch": { "type": "string" },
                        "force": { "type": "boolean" }
                    }
                }),
                high_risk_write: true,
                annotations: None,
            },
            Self::PrCreate => McpToolSpec {
                name: self.name().into(),
                toolset: "git".into(),
                domain: McpCapabilityDomain::Dispatch,
                description: "Push a Project worktree branch and create a GitHub Pull Request."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "project_id": { "type": "string" },
                        "worktree_id": { "type": "string" },
                        "path": { "type": "string" },
                        "branch": { "type": "string" },
                        "base_branch": { "type": "string" },
                        "title": { "type": "string" },
                        "body": { "type": "string" }
                    },
                    "required": ["title"]
                }),
                high_risk_write: true,
                annotations: None,
            },
            // --- permission ---
            Self::ResolvePermission => McpToolSpec {
                name: self.name().into(),
                toolset: "permission".into(),
                domain: McpCapabilityDomain::Decision,
                description: "Resolve a pending permission or approval action.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "action_id": { "type": "string" },
                        "decision": { "type": "string" },
                        "option_id": { "type": "string" },
                        "request_key": { "type": "string" }
                    },
                    "required": ["action_id"]
                }),
                high_risk_write: true,
                annotations: None,
            },
            // --- cross_host ---
            Self::ListHosts => McpToolSpec {
                name: self.name().into(),
                toolset: "cross_host".into(),
                domain: McpCapabilityDomain::Read,
                description: "List configured peer hosts and primary host designation.".into(),
                input_schema: json!({ "type": "object", "properties": {} }),
                high_risk_write: false,
                annotations: None,
            },
            Self::RemoteCall => McpToolSpec {
                name: self.name().into(),
                toolset: "cross_host".into(),
                domain: McpCapabilityDomain::Read,
                description: "Forward a scoped query or action to a paired remote Canban host."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "host_id": { "type": "string" },
                        "method": { "type": "string" },
                        "params": { "type": "object" },
                        "request_key": { "type": "string" }
                    },
                    "required": ["host_id", "method"]
                }),
                high_risk_write: false,
                annotations: non_readonly_safe(),
            },
            // --- review_readonly (scoped read-only review runner for #214 & #213) ---
            Self::ReviewGetTask => McpToolSpec {
                name: self.name().into(),
                toolset: "review_readonly".into(),
                domain: McpCapabilityDomain::Read,
                description: "Read task title, description, stage, and branch metadata for the reviewed task.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" }
                    }
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::ReviewGetDiff => McpToolSpec {
                name: self.name().into(),
                toolset: "review_readonly".into(),
                domain: McpCapabilityDomain::Read,
                description: "Read the git diff for the reviewed task worktree.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" }
                    }
                }),
                high_risk_write: false,
                annotations: None,
            },
            Self::SubmitReviewFindings => McpToolSpec {
                name: self.name().into(),
                toolset: "review_readonly".into(),
                domain: McpCapabilityDomain::Read,
                description: "Stage structured line-anchored review findings (verdict, summary, findings) for this read-only review run.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "verdict": { "type": "string", "enum": ["approve", "request_changes", "comment"] },
                        "summary": { "type": "string" },
                        "findings": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "path": { "type": "string" },
                                    "start_line": { "type": "integer", "minimum": 0 },
                                    "end_line": { "type": "integer", "minimum": 1 },
                                    "side": { "type": "string", "enum": ["RIGHT", "LEFT"] },
                                    "severity": { "type": "string", "enum": ["blocker", "nit"] },
                                    "body": { "type": "string" },
                                    "snippet": { "type": "string" }
                                },
                                "required": ["path", "start_line", "severity", "body"]
                            }
                        }
                    },
                    "required": ["verdict", "findings"]
                }),
                high_risk_write: false,
                annotations: None,
            },
        }
    }
}

/// Registers all built-in pluggable MCP toolsets for `AppServer`.
pub fn build_toolset_registry() -> ToolsetRegistry {
    let mut reg = ToolsetRegistry::new();
    reg.register_many(McpToolId::ALL.iter().copied().map(McpToolId::spec))
        .expect("built-in MCP tool specs must be unique and valid");
    reg
}

pub fn build_mcp_dispatcher() -> McpDispatcher {
    McpDispatcher::new(
        McpImplementationInfo {
            name: "canban-mcp".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        },
        build_toolset_registry(),
    )
    .with_instructions("Canban built-in scoped MCP server.")
}

/// Pre-validated caller context produced by the MCP security gateway
/// ([`AppMcpExecutor::prepare_invocation`]) alongside a statically typed [`PreparedMcpCall`].
struct McpInvocationContext<'a> {
    claims: &'a McpTokenClaims,
    now_ms: u64,
    thread_id: String,
}

struct AppMcpExecutor<'a> {
    server: &'a AppServer,
}

impl AppMcpExecutor<'_> {
    fn resolve_thread_for_claims(arguments: &Value, claims: &McpTokenClaims) -> String {
        if let Some(tid) = arguments
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return tid.to_owned();
        }
        if let Some(ref r) = claims.resource_ref
            && r.kind == "conversation"
        {
            return if r.id.starts_with("thread:") {
                r.id.clone()
            } else if r.id.starts_with("conv-") {
                format!("thread:{}", r.id)
            } else {
                format!("thread:conv-{}", r.id)
            };
        }
        if let Some(bot_id) = claims.bot_id.as_deref() {
            return bot_thread_id(bot_id);
        }
        if let Some(ref r) = claims.resource_ref {
            return canban_bots::resource_thread_id(&r.kind, &r.id);
        }
        canban_bots::CHIEF_THREAD_ID.to_owned()
    }

    fn enforce_bot_project_scope(project_id: &str, claims: &McpTokenClaims) -> Result<()> {
        if claims.actor_kind == canban_mcp::McpActorKind::System {
            return Ok(());
        }
        if let Some(scoped) = claims
            .scope_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != canban_types::GLOBAL_PROJECT_ID)
        {
            ensure!(
                project_id == scoped,
                "Bot is scoped to project '{scoped}' and cannot access project '{project_id}'"
            );
        }
        Ok(())
    }

    /// Resolves a [`Project`] for an MCP invocation (optionally inferring from `worktree_id`
    /// or `path`) and structurally enforces [`Self::enforce_bot_project_scope`] in one place.
    fn resolve_scoped_project(
        &self,
        arguments: &Value,
        claims: &McpTokenClaims,
        allow_worktree_inference: bool,
    ) -> Result<Project> {
        let explicit_or_scoped = arguments
            .get("project_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(claims
                .scope_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()));

        let project = if let Some(raw) = explicit_or_scoped {
            let store = self.server.store.lock().unwrap();
            let db = store.db();
            let pid = super::resolve_project_id(db, raw)?;
            db.get::<Project>(&pid)?
        } else if !allow_worktree_inference {
            bail!("project_id is required");
        } else if let Some(wt_id) = arguments
            .get("worktree_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let store = self.server.store.lock().unwrap();
            let db = store.db();
            let wt: ManagedWorktree = db.get(wt_id)?;
            db.get::<Project>(&wt.project_id)?
        } else if let Some(raw_path) = arguments
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            ensure!(
                !Path::new(raw_path)
                    .components()
                    .any(|comp| matches!(comp, std::path::Component::ParentDir)),
                "Worktree path cannot contain '..'"
            );
            let (projects, cards, managed) = {
                let store = self.server.store.lock().unwrap();
                let db = store.db();
                (
                    db.list::<Project>()?,
                    db.list::<Card>()?
                        .into_iter()
                        .filter(|c| c.removed_at.is_none())
                        .collect::<Vec<_>>(),
                    db.list::<ManagedWorktree>()?,
                )
            };
            let ops = self.server.ops();
            let _permit = self.server.check();
            if let Some(proj) = projects.iter().find(|proj| {
                ops.resolve_project_checkout(proj, &cards, &managed, raw_path)
                    .ok()
                    .flatten()
                    .is_some()
            }) {
                proj.clone()
            } else {
                bail!("Path '{raw_path}' does not belong to any registered Project worktree");
            }
        } else {
            bail!("project_id is required");
        };

        Self::enforce_bot_project_scope(&project.id, claims)?;
        Ok(project)
    }

    /// Structurally enforces Bot schedule actor and ownership isolation before dispatch.
    fn enforce_bot_schedule_scope(
        &self,
        op: BotScheduleOp,
        arguments: &mut Value,
        claims: &McpTokenClaims,
    ) -> Result<()> {
        let verb = op.verb();
        let scoped_bot: Option<&str> = if claims.actor_kind == canban_mcp::McpActorKind::System {
            None
        } else {
            let caller = claims
                .bot_id
                .as_deref()
                .with_context(|| format!("Only Bots or System actors may {verb} Bot schedules"))?;
            let caller_id = crate::bots::canonical_bot_id(caller);
            (caller_id != canban_bots::MAIN_BOT_ID).then_some(caller_id)
        };

        match op {
            BotScheduleOp::List => {
                if !arguments.is_object() {
                    *arguments = json!({});
                }
                if let Some(caller_id) = scoped_bot {
                    if let Some(requested) = arguments
                        .get("bot_id")
                        .and_then(Value::as_str)
                        .map(crate::bots::canonical_bot_id)
                        .filter(|s| !s.is_empty())
                        && requested != caller_id
                    {
                        bail!(
                            "Bot '{caller_id}' is not permitted to {verb} schedules for another bot ('{requested}')"
                        );
                    }
                    if let Some(obj) = arguments.as_object_mut() {
                        obj.insert("bot_id".into(), json!(caller_id));
                    }
                }
            }
            BotScheduleOp::Create => {
                if !arguments.is_object() {
                    *arguments = json!({});
                }
                let target_bot_id = arguments
                    .get("bot_id")
                    .and_then(Value::as_str)
                    .map(crate::bots::canonical_bot_id)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        claims
                            .bot_id
                            .as_deref()
                            .map(crate::bots::canonical_bot_id)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| canban_bots::MAIN_BOT_ID.to_owned());
                if let Some(caller_id) = scoped_bot
                    && target_bot_id != caller_id
                {
                    bail!(
                        "Bot '{caller_id}' is not permitted to {verb} schedules for another bot ('{target_bot_id}')"
                    );
                }
                if let Some(obj) = arguments.as_object_mut() {
                    obj.insert("bot_id".into(), json!(target_bot_id));
                }
            }
            BotScheduleOp::Update | BotScheduleOp::Delete => {
                let sched_id = arguments
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .with_context(|| format!("id is required to {verb} a bot schedule"))?;
                if let Some(caller_id) = scoped_bot
                    && let Some(existing) = self
                        .server
                        .store
                        .lock()
                        .unwrap()
                        .db()
                        .get_bot_schedule(sched_id)?
                    && existing.bot_id != caller_id
                {
                    bail!(
                        "Bot '{caller_id}' is not permitted to {verb} schedule '{sched_id}' owned by '{}'",
                        existing.bot_id
                    );
                }
            }
        }
        Ok(())
    }

    /// Security gateway invoked for every MCP tool call before handler dispatch.
    ///
    /// Resolves caller thread context and enforces the tool's declarative [`McpScopePolicy`],
    /// returning a statically typed [`PreparedMcpCall`] that carries the exact scope proof
    /// required by its target handler.
    fn prepare_invocation<'a>(
        &self,
        tool_id: McpToolId,
        mut arguments: Value,
        claims: &'a McpTokenClaims,
    ) -> Result<(McpInvocationContext<'a>, PreparedMcpCall, Value)> {
        let now_ms = self.server.now_ms();
        let thread_id = Self::resolve_thread_for_claims(&arguments, claims);
        let call = match tool_id.scope_policy() {
            McpScopePolicy::Standard(tool) => PreparedMcpCall::Standard(tool),
            McpScopePolicy::ProjectRequired(tool) => {
                let project = self.resolve_scoped_project(&arguments, claims, false)?;
                PreparedMcpCall::Project {
                    tool,
                    project: Box::new(project),
                }
            }
            McpScopePolicy::ProjectOrWorktreeInferred(tool) => {
                let project = self.resolve_scoped_project(&arguments, claims, true)?;
                PreparedMcpCall::Project {
                    tool,
                    project: Box::new(project),
                }
            }
            McpScopePolicy::BotScheduleActor(op) => {
                self.enforce_bot_schedule_scope(op, &mut arguments, claims)?;
                PreparedMcpCall::BotSchedule(op)
            }
            McpScopePolicy::ReviewCard(tool) => {
                let card_id = claims
                    .resource_ref
                    .as_ref()
                    .map(|r| r.id.clone())
                    .or_else(|| {
                        arguments
                            .get("task_id")
                            .or_else(|| arguments.get("card_id"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .with_context(|| format!("Missing card_id scope for {}", tool_id.name()))?;
                PreparedMcpCall::ReviewCard { tool, card_id }
            }
            McpScopePolicy::ReviewRun => {
                let run_id = claims
                    .scope_id
                    .as_deref()
                    .context("canban_submit_review_findings requires a review run scope")?
                    .to_owned();
                let card_id = claims
                    .resource_ref
                    .as_ref()
                    .map(|r| r.id.clone())
                    .context("canban_submit_review_findings requires a card resource scope")?;
                PreparedMcpCall::ReviewRun { run_id, card_id }
            }
        };
        Ok((
            McpInvocationContext {
                claims,
                now_ms,
                thread_id,
            },
            call,
            arguments,
        ))
    }

    fn list_project_managed_worktrees(&self, project_id: &str) -> Result<Vec<ManagedWorktree>> {
        let store = self.server.store.lock().unwrap();
        let all = store.db().list::<ManagedWorktree>()?;
        Ok(all
            .into_iter()
            .filter(|w| w.project_id == project_id)
            .collect())
    }

    fn execute_worktree_list(&self, project: &Project) -> Result<McpToolCallResult> {
        let managed = self.list_project_managed_worktrees(&project.id)?;
        let ops = self.server.ops();
        let _permit = self.server.check();
        let git_worktrees = ops.list_git_worktrees(Path::new(&project.directory));
        let refs = ops.git_refs(project).ok();
        let branches = refs
            .as_ref()
            .and_then(|v| v.get("branches").cloned())
            .unwrap_or_else(|| json!([]));
        let git_wt_json: Vec<Value> = git_worktrees
            .into_iter()
            .map(|gw| {
                let is_main = ops.paths_match(&gw.path, &project.directory);
                let managed_id = ops
                    .find_matching_path(&gw.path, &managed, |m| &m.path)
                    .map(|m| m.id.clone());
                json!({
                    "path": gw.path,
                    "branch": gw.branch,
                    "is_main": is_main,
                    "worktree_id": managed_id,
                })
            })
            .collect();
        Ok(McpToolCallResult::json(json!({
            "project_id": project.id,
            "project_name": project.name,
            "main_directory": project.directory,
            "managed_worktrees": managed,
            "git_worktrees": git_wt_json,
            "branches": branches,
        })))
    }

    fn execute_worktree_create(
        &self,
        ctx: &McpInvocationContext<'_>,
        project: &Project,
        arguments: &Value,
    ) -> Result<McpToolCallResult> {
        let branch = arguments
            .get("branch")
            .and_then(Value::as_str)
            .context("branch is required")?;
        let ops = self.server.ops();
        let branch = ops.parse_branch_name(branch)?;
        let base_branch = match arguments
            .get("base_branch")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(b) => Some(ops.parse_branch_name(b)?.to_owned()),
            None => project
                .target_branch
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| self.server.cached_github_default_branch(project))
                .or_else(|| ops.current_branch(&project.directory)),
        };
        let sync_base = arguments
            .get("sync_base")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let creator_thread_id = crate::bots::canonical_thread_id(&ctx.thread_id).to_owned();
        let mut create_params = json!({
            "project_id": project.id,
            "branch": branch,
            "sync_base": sync_base,
            "launch": "none",
            "created_by_thread_id": creator_thread_id,
        });
        if let Some(base) = base_branch.as_deref() {
            create_params["base_branch"] = json!(base);
        }
        let created = self
            .server
            .worktree_call("worktree.create", create_params)?;
        let wt: ManagedWorktree = serde_json::from_value(created["worktree"].clone())
            .context("worktree.create response missing worktree")?;

        // Automatically bind the creating non-Task thread's selected worktree so its Context
        // Branch Pill and Right Workbench track the newly created worktree immediately.
        if !creator_thread_id.starts_with("thread:card:") {
            let updated_thread = self
                .server
                .store
                .lock()
                .unwrap()
                .write_topic("chat", |db| {
                    if let Some(mut th) = db.get_chat_thread(&creator_thread_id)?
                        && !matches!(&th.owner, ThreadOwner::Resource(r) if r.kind == "card")
                    {
                        th.selected_worktree_path = Some(wt.path.clone());
                        db.save_chat_thread(&th)?;
                        return Ok(true);
                    }
                    Ok(false)
                })
                .unwrap_or(false);
            if updated_thread {
                self.server.emit("chat", None);
            }
        }

        let wt_path = Path::new(&wt.path);
        let (state, dirty, live_branch) = ops
            .worktree_status(wt_path)
            .unwrap_or_else(|_| ("available".into(), false, Some(wt.branch.clone())));
        let resolved_branch = live_branch.unwrap_or_else(|| wt.branch.clone());
        let base_ref = (!wt.base_branch.is_empty()).then_some(wt.base_branch.as_str());
        let (files_changed, insertions, deletions) =
            ops.collect_worktree_diff_stats(wt_path, base_ref);
        let open_pr = find_open_pr_for_branch(self.server, project, &resolved_branch);

        let embed = WorktreeEmbedInput {
            worktree_id: Some(&wt.id),
            worktree_path: &wt.path,
            branch: &resolved_branch,
            base_branch: base_ref,
            state: &state,
            dirty,
            files_changed,
            insertions,
            deletions,
            open_pr: open_pr.as_ref(),
        }
        .into_rich_embed(project);
        self.server
            .attach_rich_embed_to_caller_message(ctx.claims, embed);

        Ok(McpToolCallResult::json(json!({
            "project_id": project.id,
            "project_name": project.name,
            "worktree": wt,
            "path": wt.path,
            "branch": resolved_branch,
            "base_branch": wt.base_branch,
            "state": state,
            "dirty": dirty,
            "files_changed": files_changed,
            "insertions": insertions,
            "deletions": deletions,
            "open_pr": open_pr,
        })))
    }

    fn execute_worktree_status(
        &self,
        ctx: &McpInvocationContext<'_>,
        project: &Project,
        arguments: &Value,
    ) -> Result<McpToolCallResult> {
        let managed = self.list_project_managed_worktrees(&project.id)?;
        let ops = self.server.ops();
        let target =
            resolve_worktree_target(self.server, &ops, project, &managed, arguments, false)?;
        let wt_path = Path::new(&target.path);
        let _permit = self.server.check();
        let (state, dirty, live_branch) = ops.worktree_status(wt_path)?;
        let resolved_branch = live_branch
            .or(target.branch)
            .unwrap_or_else(|| "HEAD".to_owned());
        let base_ref = target
            .base_branch
            .as_deref()
            .or(project.target_branch.as_deref());
        let (files_changed, insertions, deletions) =
            ops.collect_worktree_diff_stats(wt_path, base_ref);
        let open_pr = find_open_pr_for_branch(self.server, project, &resolved_branch);

        let embed = WorktreeEmbedInput {
            worktree_id: target.worktree_id.as_deref(),
            worktree_path: &target.path,
            branch: &resolved_branch,
            base_branch: base_ref,
            state: &state,
            dirty,
            files_changed,
            insertions,
            deletions,
            open_pr: open_pr.as_ref(),
        }
        .into_rich_embed(project);
        self.server
            .attach_rich_embed_to_caller_message(ctx.claims, embed);

        Ok(McpToolCallResult::json(json!({
            "project_id": project.id,
            "project_name": project.name,
            "worktree_id": target.worktree_id,
            "path": target.path,
            "branch": resolved_branch,
            "base_branch": base_ref,
            "state": state,
            "dirty": dirty,
            "files_changed": files_changed,
            "insertions": insertions,
            "deletions": deletions,
            "open_pr": open_pr,
        })))
    }

    fn execute_worktree_remove(
        &self,
        project: &Project,
        arguments: &Value,
    ) -> Result<McpToolCallResult> {
        let force = arguments
            .get("force")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let managed = self.list_project_managed_worktrees(&project.id)?;
        let ops = self.server.ops();
        let target =
            resolve_worktree_target(self.server, &ops, project, &managed, arguments, true)?;
        let worktree_id = target
            .worktree_id
            .context("Only registered managed worktrees may be removed")?;
        ensure!(
            !ops.paths_match(&target.path, &project.directory),
            "Refusing to remove the main repository directory"
        );
        let worktrees_root = self.server.home.join("worktrees");
        let canon_root = ops
            .host
            .canonical(&worktrees_root)
            .unwrap_or_else(|_| worktrees_root.clone());
        let canon_target = ops
            .host
            .canonical(Path::new(&target.path))
            .unwrap_or_else(|_| PathBuf::from(&target.path));
        ensure!(
            canon_target.starts_with(&canon_root),
            "Refusing to remove path outside managed worktrees: {}",
            target.path
        );
        let res = self.server.worktree_call(
            "worktree.remove",
            json!({
                "worktree_id": worktree_id,
                "force": force,
            }),
        )?;
        Ok(McpToolCallResult::json(res))
    }

    fn execute_pr_create(
        &self,
        ctx: &McpInvocationContext<'_>,
        project: &Project,
        arguments: &Value,
    ) -> Result<McpToolCallResult> {
        let title = arguments
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("title is required")?;
        let body = arguments.get("body").and_then(Value::as_str).unwrap_or("");
        let managed = self.list_project_managed_worktrees(&project.id)?;
        let ops = self.server.ops();
        let target =
            resolve_worktree_target(self.server, &ops, project, &managed, arguments, false)?;
        let wt_path = Path::new(&target.path);
        let _permit = self.server.check();
        let (_, _, live_branch) = ops.worktree_status(wt_path)?;
        let explicit_branch = arguments
            .get("branch")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|b| ops.parse_branch_name(b))
            .transpose()?
            .map(str::to_owned);
        let branch = explicit_branch
            .or(live_branch)
            .or(target.branch)
            .context("Could not determine current branch for Pull Request")?;
        let branch = ops.parse_branch_name(&branch)?.to_owned();

        let base_branch = if let Some(raw_base) = arguments
            .get("base_branch")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            ops.parse_branch_name(raw_base)?.to_owned()
        } else if let Some(wt_base) = target.base_branch.as_deref().filter(|s| !s.is_empty()) {
            ops.strip_remote_branch_prefix(Path::new(&project.directory), wt_base)
        } else if let Some(proj_target) = project.target_branch.as_deref().filter(|s| !s.is_empty())
        {
            proj_target.to_owned()
        } else if let Some(gh_default) = self.server.cached_github_default_branch(project) {
            gh_default
        } else {
            "main".to_owned()
        };
        ensure!(
            branch != base_branch,
            "Cannot create a Pull Request from base branch '{base_branch}' onto itself"
        );

        let gh_source = project
            .github
            .as_ref()
            .context("Connect this Project to GitHub before creating a Pull Request")?;
        let repository = gh_source.repository.clone();
        let client = self.server.github_client()?.refreshing();
        let remote_name = self.server.resolve_sync_remote(&ops, project);

        // Push the exact target branch ref using `exec_runner` (never `Command::new`).
        let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
        let push_out = run_git_with_runner(
            self.server,
            wt_path,
            &["push", "-u", &remote_name, &refspec],
        )?;
        ensure!(
            push_out.success(),
            "git push failed: {}",
            String::from_utf8_lossy(&push_out.stderr).trim()
        );

        // Resolve head owner prefix if push remote points to a GitHub repo.
        let remote_url_out =
            run_git_with_runner(self.server, wt_path, &["remote", "get-url", &remote_name]).ok();
        let push_owner = remote_url_out
            .filter(|o| o.success())
            .and_then(|o| {
                let url = String::from_utf8_lossy(&o.stdout).trim().to_owned();
                canban_github::remote_repository(&url).ok()
            })
            .and_then(|repo| repo.split('/').next().map(str::to_owned));
        let head_spec = match push_owner {
            Some(owner) if !owner.is_empty() => format!("{owner}:{branch}"),
            _ => branch.clone(),
        };

        let existing: Vec<Value> = client.get(&format!(
            "/repos/{repository}/pulls?state=open&head={}&base={}",
            canban_github::segment(&head_spec),
            canban_github::segment(&base_branch)
        ))?;
        let pr_val = if let Some(found) = existing.first() {
            found.clone()
        } else {
            client.create_pr(&repository, &head_spec, &base_branch, title, body)?
        };
        let number = pr_val["number"].as_u64().unwrap_or(0);
        let pr_title = pr_val["title"].as_str().unwrap_or(title).to_owned();
        let pr_status = if pr_val["merged"].as_bool().unwrap_or(false) {
            "merged".to_owned()
        } else {
            pr_val["state"].as_str().unwrap_or("open").to_owned()
        };
        let pr_url = pr_val["html_url"].as_str().unwrap_or("").to_owned();

        let embed = build_pr_rich_embed(
            project,
            &repository,
            &pr_val,
            title,
            &target.path,
            &branch,
            &base_branch,
        );
        self.server
            .attach_rich_embed_to_caller_message(ctx.claims, embed);

        Ok(McpToolCallResult::json(json!({
            "project_id": project.id,
            "project_name": project.name,
            "repository": repository,
            "number": number,
            "title": pr_title,
            "status": pr_status,
            "url": pr_url,
            "worktree_path": target.path,
            "branch": branch,
            "base_branch": base_branch,
        })))
    }

    fn normalize_report_outcome_params(
        &self,
        arguments: Value,
        ctx: &McpInvocationContext<'_>,
    ) -> Value {
        let mut params = normalize_task_id_params(arguments, true);
        if !params.is_object() {
            params = json!({});
        }
        let claims = ctx.claims;
        if let Some(obj) = params.as_object_mut() {
            let has_state = obj
                .get("state")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_state && let Some(outcome) = obj.remove("outcome") {
                obj.insert("state".to_owned(), outcome);
            }
            let has_message = obj
                .get("message")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_message && let Some(summary) = obj.remove("summary") {
                obj.insert("message".to_owned(), summary);
            }
            let has_request_key = obj
                .get("request_key")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_request_key {
                obj.insert(
                    "request_key".to_owned(),
                    json!(format!("mcp-report-{}", self.server.next_id())),
                );
            }
            if let Some(raw_cid) = obj.get("card_id").and_then(Value::as_str).map(str::trim)
                && let Some(stripped) = raw_cid.strip_prefix("thread:card:")
                && !stripped.is_empty()
            {
                obj.insert("card_id".to_owned(), json!(stripped));
            }
            let has_project_id = obj
                .get("project_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_project_id {
                let inferred_project = claims
                    .scope_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        claims
                            .resource_ref
                            .as_ref()
                            .and_then(|r| r.scope_id.as_deref())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    });
                if let Some(pid) = inferred_project {
                    obj.insert("project_id".to_owned(), json!(pid));
                }
            }
            let has_card_target = obj.get("card_id").is_some_and(|v| {
                v.as_str().is_some_and(|s| !s.trim().is_empty()) || v.as_u64().is_some()
            }) || obj.get("card").is_some_and(|v| !v.is_null());
            let is_non_card_report = obj
                .get("batch_id")
                .or_else(|| obj.get("batch"))
                .or_else(|| obj.get("schedule_run_id"))
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_card_target && !is_non_card_report {
                let inferred_card_id = claims
                    .resource_ref
                    .as_ref()
                    .and_then(|r| {
                        let trimmed = r.id.trim();
                        if trimmed.is_empty() {
                            return None;
                        }
                        if r.kind == "card" {
                            Some(
                                trimmed
                                    .strip_prefix("thread:card:")
                                    .unwrap_or(trimmed)
                                    .to_owned(),
                            )
                        } else {
                            trimmed
                                .strip_prefix("thread:card:")
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        }
                    })
                    .or_else(|| {
                        ctx.thread_id
                            .strip_prefix("thread:card:")
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    });
                if let Some(cid) = inferred_card_id {
                    obj.insert("card_id".to_owned(), json!(cid));
                }
            }
        }
        params
    }

    fn normalize_batch_report_params(&self, arguments: Value) -> Value {
        let mut params = if arguments.is_object() {
            arguments
        } else {
            json!({})
        };
        if let Some(obj) = params.as_object_mut() {
            let has_state = obj
                .get("state")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_state && let Some(outcome) = obj.remove("outcome") {
                obj.insert("state".to_owned(), outcome);
            }
            let has_message = obj
                .get("message")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_message && let Some(summary) = obj.remove("summary") {
                obj.insert("message".to_owned(), summary);
            }
            let has_request_key = obj
                .get("request_key")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_request_key {
                obj.insert(
                    "request_key".to_owned(),
                    json!(format!("mcp-batch-report-{}", self.server.next_id())),
                );
            }
        }
        params
    }

    fn execute_workflow_gate_decision(
        &self,
        arguments: Value,
        decision: &str,
    ) -> Result<McpToolCallResult> {
        let mut params = normalize_task_id_params(arguments, true);
        if !params.is_object() {
            params = json!({});
        }
        if let Some(obj) = params.as_object_mut() {
            obj.remove("execution");
            obj.insert("decision".to_owned(), json!(decision));
            let needs_run_id = obj
                .get("run_id")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty());
            let needs_visit = obj.get("visit").is_none_or(Value::is_null);
            let needs_revision = obj.get("revision").is_none_or(Value::is_null);
            if needs_run_id || needs_visit || needs_revision {
                let (run_id, visit, revision) = {
                    let store = self.server.store.lock().unwrap();
                    let db = store.db();
                    let card = super::resolve_card(db, &Value::Object(obj.clone()))?;
                    let run = db
                        .list::<WorkflowRun>()?
                        .into_iter()
                        .find(|r| r.card_id.as_deref() == Some(card.id.as_str()) && r.active())
                        .context("No active workflow run waiting for gate decision on this task")?;
                    (run.id, run.visit, card.revision)
                };
                if needs_run_id {
                    obj.insert("run_id".to_owned(), json!(run_id));
                }
                if needs_visit {
                    obj.insert("visit".to_owned(), json!(visit));
                }
                if needs_revision {
                    obj.insert("revision".to_owned(), json!(revision));
                }
            }
        }
        let res = self.server.call("workflow.decide", params)?;
        Ok(McpToolCallResult::json(res))
    }

    fn normalize_workflow_authoring_params(
        &self,
        arguments: Value,
        claims: &McpTokenClaims,
    ) -> Result<Value> {
        if arguments.get("sources").is_some_and(Value::is_array) {
            return Ok(arguments);
        }
        let Some(source) = arguments.get("source").and_then(Value::as_str) else {
            return Ok(arguments);
        };
        let project_id = arguments
            .get("project_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                claims
                    .scope_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(GLOBAL_PROJECT_ID);
        let current = self
            .server
            .call("workflow.sources", json!({ "project_id": project_id }))?;
        let filename = arguments
            .get("filename")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("development.yaml");
        let mut merged_sources = Vec::new();
        let mut replaced = false;
        if let Some(existing) = current.get("sources").and_then(Value::as_array) {
            for item in existing {
                let item_name = item
                    .get("filename")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if item_name == filename {
                    merged_sources.push(json!({ "filename": filename, "source": source }));
                    replaced = true;
                } else if let Some(item_src) = item.get("source").and_then(Value::as_str) {
                    merged_sources.push(json!({ "filename": item_name, "source": item_src }));
                }
            }
        }
        if !replaced {
            merged_sources.push(json!({ "filename": filename, "source": source }));
        }
        let mut out = json!({
            "project_id": current["project_id"],
            "revision": current["revision"],
            "sources": merged_sources,
        });
        if let Some(req_key) = arguments
            .get("request_key")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            out["request_key"] = json!(req_key);
        }
        Ok(out)
    }

    fn execute_post_message(
        &self,
        ctx: &McpInvocationContext<'_>,
        arguments: &Value,
    ) -> Result<McpToolCallResult> {
        let thread_id = &ctx.thread_id;
        let text = arguments
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut parts = Vec::new();
        if !text.is_empty() {
            parts.push(ChatContentPart::Text { text });
        }
        if let Some(embed_val) = arguments.get("embed").filter(|v| !v.is_null())
            && let Ok(embed) = serde_json::from_value(embed_val.clone())
        {
            parts.push(ChatContentPart::RichEmbed(embed));
        }
        let sender_id = ctx
            .claims
            .bot_id
            .clone()
            .unwrap_or_else(|| "system".to_owned());
        let msg = ChatMessage {
            id: format!("msg-{}", self.server.next_id()),
            thread_id: thread_id.clone(),
            sequence: 0,
            client_request_key: arguments
                .get("client_request_key")
                .and_then(Value::as_str)
                .map(str::to_owned),
            sender_kind: if ctx.claims.bot_id.is_some() {
                ChatSenderKind::Bot
            } else {
                ChatSenderKind::Agent
            },
            sender_id,
            profile_id: None,
            external_sender: None,
            parts,
            status: ChatMessageStatus::Completed,
            created_at: ctx.now_ms,
            updated_at: ctx.now_ms,
        };
        let (saved, _) = self
            .server
            .store
            .lock()
            .unwrap()
            .write_topic("chat", |db| db.append_chat_message(&msg))?;
        self.server.emit_chat_delta(thread_id, &saved);
        Ok(McpToolCallResult::json(serde_json::to_value(saved)?))
    }

    fn execute_ask_user(
        &self,
        ctx: &McpInvocationContext<'_>,
        arguments: &Value,
    ) -> Result<McpToolCallResult> {
        let thread_id = &ctx.thread_id;
        let title = arguments
            .get("title")
            .and_then(Value::as_str)
            .context("title is required")?
            .to_owned();
        let body = arguments
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let options: Vec<ActionCardOption> = arguments
            .get("options")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_else(|| {
                vec![
                    ActionCardOption {
                        id: "approve".into(),
                        label: "Approve".into(),
                        style: Some("primary".into()),
                    },
                    ActionCardOption {
                        id: "reject".into(),
                        label: "Decline".into(),
                        style: Some("danger".into()),
                    },
                ]
            });
        let expires_at = arguments
            .get("timeout_seconds")
            .and_then(Value::as_u64)
            .map(|secs| ctx.now_ms.saturating_add(secs.saturating_mul(1000)));
        let action_id = format!("act-{}", self.server.next_id());
        let resource_ref = ctx.claims.resource_ref.clone();
        let action = PendingAction {
            id: action_id.clone(),
            host_id: "local".into(),
            kind: "bot_ask".into(),
            status: PendingActionStatus::Open,
            thread_id: thread_id.clone(),
            message_id: None,
            bot_id: ctx.claims.bot_id.clone(),
            scope_id: ctx.claims.scope_id.clone(),
            resource_ref: resource_ref.clone(),
            acp_session_id: None,
            source_trust: ctx.claims.source_trust,
            title: title.clone(),
            payload: json!({
                "body": body,
                "options": options,
            }),
            expires_at,
            created_at: ctx.now_ms,
            resolved_at: None,
            resolved_by: None,
            resolution_request_key: None,
            resolution: None,
            host_offline: false,
        };
        let (saved_msg, saved_action) =
            self.server
                .store
                .lock()
                .unwrap()
                .write_topic("chat", |db| {
                    let msg = ChatMessage {
                        id: format!("msg-{}", self.server.next_id()),
                        thread_id: thread_id.clone(),
                        sequence: 0,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::Bot,
                        sender_id: ctx
                            .claims
                            .bot_id
                            .clone()
                            .unwrap_or_else(|| "system".to_owned()),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::ActionCard(ActionCard {
                            action_id: action_id.clone(),
                            kind: "bot_ask".into(),
                            title,
                            body,
                            status: "open".into(),
                            options,
                            resource_ref,
                            payload: action.payload.clone(),
                        })],
                        status: ChatMessageStatus::Completed,
                        created_at: ctx.now_ms,
                        updated_at: ctx.now_ms,
                    };
                    let (inserted, _) = db.append_chat_message(&msg)?;
                    let mut act = action;
                    act.message_id = Some(inserted.id.clone());
                    db.save_pending_action(&act)?;
                    Ok((inserted, act))
                })?;
        self.server.emit_chat_delta(thread_id, &saved_msg);
        self.server.dispatch_web_push(WebPushMessage {
            title: "Needs your input".to_owned(),
            body: saved_action.title.clone(),
            url: crate::web_push::build_deep_link(&[
                ("thread", thread_id),
                ("action", &saved_action.id),
            ]),
            tag: Some(format!("action:{}", saved_action.id)),
        });
        Ok(McpToolCallResult::json(json!({
            "action": saved_action,
            "message_id": saved_msg.id,
        })))
    }

    fn execute_autopilot_control(
        &self,
        ctx: &McpInvocationContext<'_>,
        arguments: Value,
    ) -> Result<McpToolCallResult> {
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .context("action is required")?;
        let rpc_method = match action {
            "start" => "autopilot.start",
            "pause" => "autopilot.pause",
            "drain" => "autopilot.drain",
            "resume" => "autopilot.resume",
            "stop" => "autopilot.stop",
            other => bail!("Unsupported autopilot action '{other}'"),
        };
        let res = self.server.call(rpc_method, arguments)?;
        if let Some(ap_val) = res.get("autopilot")
            && let Ok(ap) = serde_json::from_value::<ProjectAutopilot>(ap_val.clone())
        {
            let project_name = self
                .server
                .store
                .lock()
                .unwrap()
                .db()
                .get::<Project>(&ap.project_id)
                .map(|p| p.name)
                .unwrap_or_else(|_| ap.project_id.clone());
            let embed = crate::autopilot::build_autopilot_rich_embed(&project_name, &ap);
            let _ = self
                .server
                .attach_rich_embed_to_caller_message(ctx.claims, embed);
        }
        Ok(McpToolCallResult::json(res))
    }

    fn execute_trigger_workflow(&self, arguments: Value) -> Result<McpToolCallResult> {
        let mut params = normalize_task_id_params(arguments, false);
        if let Some(obj) = params.as_object_mut() {
            let has_thread_id = obj
                .get("thread_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_thread_id
                && let Some(cid) = obj
                    .get("card_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            {
                obj.insert("thread_id".to_owned(), json!(format!("thread:card:{cid}")));
            }
            let has_entry = obj
                .get("entry")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_entry
                && let Some(wf_id) = obj
                    .get("workflow_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            {
                let inferred_entry = {
                    let target_thread_id = obj
                        .get("thread_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let store = self.server.store.lock().unwrap();
                    let db = store.db();
                    target_thread_id
                        .and_then(|tid| {
                            crate::workflow_trigger::resolve_thread_project_id(db, tid)
                                .ok()
                                .flatten()
                        })
                        .and_then(|project_id| {
                            crate::workflow_trigger::select_scoped_workflow_source(
                                db,
                                &project_id,
                                &wf_id,
                            )
                            .ok()
                            .flatten()
                        })
                        .filter(|source| source.enabled)
                        .and_then(|source| {
                            let manual_entries: Vec<String> = source
                                .rules
                                .into_iter()
                                .filter(|(_, r)| r.enabled && r.event == "manual" && !r.cardless)
                                .map(|(k, _)| k)
                                .collect();
                            (manual_entries.len() == 1)
                                .then(|| manual_entries.into_iter().next())
                                .flatten()
                        })
                };
                if let Some(entry) = inferred_entry {
                    obj.insert("entry".to_owned(), json!(entry));
                }
            }
        }
        let res = self.server.call("workflow.trigger", params)?;
        Ok(McpToolCallResult::json(res))
    }

    fn execute_create_task(
        &self,
        ctx: &McpInvocationContext<'_>,
        mut params: Value,
    ) -> Result<McpToolCallResult> {
        let resolved_project_id = params
            .get("project_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                self.server
                    .store
                    .lock()
                    .unwrap()
                    .db()
                    .get_chat_thread(&ctx.thread_id)
                    .ok()
                    .flatten()
                    .and_then(|th| th.scope_id)
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                ctx.claims
                    .scope_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| {
                ctx.claims
                    .resource_ref
                    .as_ref()
                    .and_then(|r| r.scope_id.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| GLOBAL_PROJECT_ID.to_owned());
        if let Some(obj) = params.as_object_mut() {
            obj.insert("project_id".to_owned(), json!(resolved_project_id));
        }
        let res = self.server.call("card.create", params)?;
        if let Some(card_id) = res.get("id").and_then(Value::as_str) {
            let embed_info = {
                let store = self.server.store.lock().unwrap();
                let db = store.db();
                db.get::<Card>(card_id).ok().map(|card| {
                    let project_name = if is_global_project_id(&card.project_id) {
                        "General".to_owned()
                    } else {
                        db.get::<Project>(&card.project_id)
                            .map(|p| p.name)
                            .unwrap_or_else(|_| card.project_id.clone())
                    };
                    (card, project_name)
                })
            };
            if let Some((card, project_name)) = embed_info {
                let embed = RichEmbed {
                    kind: "card".to_owned(),
                    title: card.title.clone(),
                    subtitle: Some(format!("{project_name} · #{}", card.number)),
                    status: Some(card.stage.clone()),
                    resource_ref: Some(ResourceRef::new(
                        "card",
                        card.id.clone(),
                        Some(card.project_id.clone()),
                    )),
                    fields: vec![
                        EmbedField {
                            label: "Project".to_owned(),
                            value: project_name.clone(),
                        },
                        EmbedField {
                            label: "Card".to_owned(),
                            value: format!("#{}", card.number),
                        },
                        EmbedField {
                            label: "Stage".to_owned(),
                            value: card.stage.clone(),
                        },
                    ],
                    payload: json!({
                        "card_id": card.id,
                        "number": card.number,
                        "card_number": card.number,
                        "project_id": card.project_id,
                        "project_name": project_name,
                        "stage": card.stage,
                        "title": card.title,
                    }),
                };
                self.server
                    .attach_rich_embed_to_caller_message(ctx.claims, embed);
            }
        }
        Ok(McpToolCallResult::json(res))
    }

    fn execute_update_task(&self, arguments: Value) -> Result<McpToolCallResult> {
        let mut params = normalize_task_id_params(arguments, false);
        let stage = params
            .as_object_mut()
            .and_then(|obj| obj.remove("stage"))
            .and_then(|v| v.as_str().map(str::trim).map(str::to_owned))
            .filter(|s| !s.is_empty());
        let has_content_update = params.as_object().is_some_and(|obj| {
            obj.contains_key("title")
                || obj.contains_key("body")
                || obj.contains_key("delivery_mode")
        });
        let res = if let Some(target_stage) = stage {
            let mut move_params = if has_content_update {
                let updated = self.server.call("card.update", params)?;
                let cid = updated["id"]
                    .as_str()
                    .context("updated card missing id")?
                    .to_owned();
                let rev = updated["revision"]
                    .as_u64()
                    .context("updated card missing revision")?;
                json!({
                    "card_id": cid,
                    "stage": target_stage,
                    "revision": rev,
                })
            } else {
                let mut mp = params;
                if let Some(obj) = mp.as_object_mut() {
                    obj.insert("stage".to_owned(), json!(target_stage));
                    let has_rev = obj.get("revision").is_some_and(|v| !v.is_null());
                    if !has_rev
                        && let Some(cid) = obj
                            .get("card_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    {
                        let rev = self
                            .server
                            .store
                            .lock()
                            .unwrap()
                            .db()
                            .get::<Card>(&cid)?
                            .revision;
                        obj.insert("revision".to_owned(), json!(rev));
                    }
                }
                mp
            };
            if let Some(obj) = move_params.as_object_mut() {
                obj.remove("execution");
            }
            self.server.call("card.move", move_params)?
        } else {
            self.server.call("card.update", params)?
        };
        Ok(McpToolCallResult::json(res))
    }

    fn execute_list_hosts(&self) -> Result<McpToolCallResult> {
        let hosts_file = crate::hosts::load_hosts_file(&self.server.home);
        let peers: Vec<Value> = hosts_file
            .hosts
            .into_iter()
            .map(|h| {
                let transport = match &h.transport {
                    canban_types::HostTransport::Local => "local",
                    canban_types::HostTransport::Tcp { .. } => "tcp",
                    canban_types::HostTransport::Ssh { .. } => "ssh",
                };
                json!({
                    "id": h.id,
                    "name": h.name,
                    "enabled": h.enabled,
                    "transport": transport,
                })
            })
            .collect();
        Ok(McpToolCallResult::json(json!({
            "server_id": self.server.transport.identity,
            "primary_host_id": Value::Null,
            "is_primary": true,
            "hosts": peers,
        })))
    }

    fn execute_remote_call(&self, arguments: Value) -> Result<McpToolCallResult> {
        const REMOTE_CALL_ALLOWLIST: &[&str] = &[
            "app.state",
            "project.list",
            "project.get",
            "card.list",
            "card.get",
            "card.create",
            "card.update",
            "card.move",
            "card.resolve",
            "card.reopen",
            "card.archive",
            "card.comment",
            "comment.add",
            "timeline.list",
            "schedule.list",
            "schedule.run",
            "schedule.trigger",
            "workflow.sources",
            "workflow.get",
            "workflow.start",
            "workflow.trigger",
            "bot.list",
            "bot.get",
            "bot.memory.get",
            "chat.threads.list",
            "chat.messages.list",
            "chat.user_prompts.list",
            "chat.send",
            "snippet.list",
            "action.list",
            "git.status",
            "git.diff",
            "git.log",
        ];
        let host_id = arguments
            .get("host_id")
            .and_then(Value::as_str)
            .context("host_id is required")?;
        let method = arguments
            .get("method")
            .and_then(Value::as_str)
            .context("method is required")?;
        let params = arguments
            .get("params")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let request_key = arguments
            .get("request_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("mcp-remote-{}", self.server.next_id()));
        if host_id.trim().is_empty()
            || host_id == "local"
            || host_id == self.server.transport.identity
        {
            bail!(
                "canban_remote_call cannot target the local host; use the domain-governed local MCP tools instead"
            );
        }
        if !REMOTE_CALL_ALLOWLIST.contains(&method) {
            bail!("Method '{method}' is not permitted via canban_remote_call");
        }
        let peer = crate::hosts::resolve_paired_peer(&self.server.home, host_id)?;
        let response = if let Some(forwarder) = self.server.peer_forwarder() {
            let prepared =
                crate::hosts::prepare_peer_forward_params(&peer.id, method, params, &request_key)?;
            forwarder(&peer, method, prepared, &request_key)?
        } else {
            let local_home = self.server.home.clone();
            let req = crate::hosts::PeerForwardRequest {
                host_id: peer.id.clone(),
                method: method.to_owned(),
                params,
                request_key,
            };
            std::thread::spawn(move || -> Result<Value> {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .context("build tokio runtime for remote peer call")?;
                rt.block_on(crate::hosts::forward_to_paired_peer(&local_home, req))
            })
            .join()
            .map_err(|_| anyhow::anyhow!("remote peer forwarding thread panicked"))??
        };
        Ok(McpToolCallResult::json(response))
    }

    pub(crate) fn execute_tool_inner(
        &self,
        tool_name: &str,
        arguments: Value,
        claims: &McpTokenClaims,
    ) -> Result<McpToolCallResult> {
        let Some(tool_id) = McpToolId::from_name(tool_name) else {
            bail!("Unsupported MCP tool: {tool_name}");
        };
        let (ctx, call, arguments) = self.prepare_invocation(tool_id, arguments, claims)?;
        self.dispatch_tool(call, &ctx, arguments)
    }

    fn dispatch_tool(
        &self,
        call: PreparedMcpCall,
        ctx: &McpInvocationContext<'_>,
        arguments: Value,
    ) -> Result<McpToolCallResult> {
        match call {
            PreparedMcpCall::Project { tool, project } => match tool {
                ProjectScopedTool::WorktreeList => self.execute_worktree_list(&project),
                ProjectScopedTool::WorktreeCreate => {
                    self.execute_worktree_create(ctx, &project, &arguments)
                }
                ProjectScopedTool::WorktreeStatus => {
                    self.execute_worktree_status(ctx, &project, &arguments)
                }
                ProjectScopedTool::WorktreeRemove => {
                    self.execute_worktree_remove(&project, &arguments)
                }
                ProjectScopedTool::PrCreate => self.execute_pr_create(ctx, &project, &arguments),
            },
            PreparedMcpCall::BotSchedule(op) => {
                let res = match op {
                    BotScheduleOp::List => self.server.bot_schedule_list_rpc(arguments)?,
                    BotScheduleOp::Create => self.server.bot_schedule_create_rpc(arguments)?,
                    BotScheduleOp::Update => self.server.bot_schedule_update_rpc(arguments)?,
                    BotScheduleOp::Delete => self.server.bot_schedule_delete_rpc(arguments)?,
                };
                Ok(McpToolCallResult::json(res))
            }
            PreparedMcpCall::ReviewCard { tool, card_id } => {
                let method = match tool {
                    ReviewCardTool::GetTask => "card.get",
                    ReviewCardTool::GetDiff => "review.preview",
                };
                Ok(McpToolCallResult::json(
                    self.server.call(method, json!({ "card_id": card_id }))?,
                ))
            }
            PreparedMcpCall::ReviewRun { run_id, card_id } => Ok(McpToolCallResult::json(
                self.server
                    .stage_review_findings(&run_id, &card_id, &arguments)?,
            )),
            PreparedMcpCall::Standard(tool) => match tool {
                // --- core ---
                StandardTool::PostMessage => self.execute_post_message(ctx, &arguments),
                StandardTool::AskUser => self.execute_ask_user(ctx, &arguments),
                StandardTool::ListNeedsYou => {
                    let limit = arguments
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(100) as usize;
                    let scope_filter = arguments.get("scope_id").and_then(Value::as_str);
                    let store = self.server.store.lock().unwrap();
                    let mut actions = store
                        .db()
                        .list_pending_actions(Some(PendingActionStatus::Open), limit)?;
                    if let Some(scope) = scope_filter {
                        actions.retain(|a| a.scope_id.as_deref() == Some(scope));
                    }
                    Ok(McpToolCallResult::json(json!({ "actions": actions })))
                }
                StandardTool::ListUserPrompts => Ok(McpToolCallResult::json(
                    self.server.call("chat.user_prompts.list", arguments)?,
                )),
                StandardTool::ListSnippets => Ok(McpToolCallResult::json(
                    self.server.call("snippet.list", arguments)?,
                )),
                StandardTool::CreateSnippet => {
                    let mut params = if arguments.is_object() {
                        arguments
                    } else {
                        json!({})
                    };
                    if let Some(obj) = params.as_object_mut() {
                        obj.entry("scope".to_owned())
                            .or_insert_with(|| json!("global"));
                        obj.entry("pinned".to_owned())
                            .or_insert_with(|| json!(false));
                        if obj.get("scope").and_then(Value::as_str) == Some("project")
                            && obj
                                .get("project_id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .is_none_or(str::is_empty)
                            && let Some(scope_id) = ctx
                                .claims
                                .scope_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty() && *s != "__global")
                        {
                            obj.insert("project_id".to_owned(), json!(scope_id));
                        }
                        if obj
                            .get("request_key")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .is_none_or(str::is_empty)
                        {
                            obj.insert(
                                "request_key".to_owned(),
                                json!(format!("mcp-snip-{}", self.server.next_id())),
                            );
                        }
                    }
                    Ok(McpToolCallResult::json(
                        self.server.call("snippet.create", params)?,
                    ))
                }
                StandardTool::UpdateSnippet => Ok(McpToolCallResult::json(
                    self.server.call("snippet.update", arguments)?,
                )),
                // --- schedule ---
                StandardTool::RetrySchedule => {
                    let mut params = if arguments.is_object() {
                        arguments
                    } else {
                        json!({})
                    };
                    if let Some(obj) = params.as_object_mut() {
                        obj.remove("execution");
                    }
                    Ok(McpToolCallResult::json(
                        self.server.call("schedule.trigger", params)?,
                    ))
                }
                // --- workflow ---
                StandardTool::AutopilotStatus => Ok(McpToolCallResult::json(
                    self.server.call("autopilot.status", arguments)?,
                )),
                StandardTool::AutopilotCheckpoint => Ok(McpToolCallResult::json(
                    self.server.autopilot_checkpoint_rpc(arguments)?,
                )),
                StandardTool::AutopilotControl => self.execute_autopilot_control(ctx, arguments),
                StandardTool::TriggerWorkflow => self.execute_trigger_workflow(arguments),
                StandardTool::ApproveGate => {
                    self.execute_workflow_gate_decision(arguments, "approve")
                }
                StandardTool::ReworkGate => {
                    self.execute_workflow_gate_decision(arguments, "rework")
                }
                StandardTool::WorkflowCheck => {
                    let params = self.normalize_workflow_authoring_params(arguments, ctx.claims)?;
                    Ok(McpToolCallResult::json(
                        self.server.call("workflow.check", params)?,
                    ))
                }
                StandardTool::WorkflowApply => {
                    let params = self.normalize_workflow_authoring_params(arguments, ctx.claims)?;
                    Ok(McpToolCallResult::json(
                        self.server.call("workflow.apply", params)?,
                    ))
                }
                StandardTool::ReportOutcome => {
                    let params = self.normalize_report_outcome_params(arguments, ctx);
                    Ok(McpToolCallResult::json(
                        self.server.call("execution.report", params)?,
                    ))
                }
                // --- kanban ---
                StandardTool::ListProjects => {
                    let projects = self.server.store.lock().unwrap().db().list::<Project>()?;
                    Ok(McpToolCallResult::json(json!({ "projects": projects })))
                }
                StandardTool::ListTasks => Ok(McpToolCallResult::json(
                    self.server.call("card.list", arguments)?,
                )),
                StandardTool::GetTask => {
                    let mut params = normalize_task_id_params(arguments, true);
                    if let Some(obj) = params.as_object_mut() {
                        obj.entry("view".to_owned())
                            .or_insert_with(|| json!("full"));
                    }
                    Ok(McpToolCallResult::json(
                        self.server.call("card.get", params)?,
                    ))
                }
                StandardTool::CreateTask => self.execute_create_task(ctx, arguments),
                StandardTool::UpdateTask => self.execute_update_task(arguments),
                StandardTool::ResolveTask => {
                    let mut params = normalize_task_id_params(arguments, false);
                    if let Some(obj) = params.as_object_mut() {
                        obj.remove("execution");
                        obj.insert("agent".to_owned(), json!(true));
                    }
                    Ok(McpToolCallResult::json(
                        self.server.call("card.resolve", params)?,
                    ))
                }
                StandardTool::ReopenTask => {
                    let mut params = normalize_task_id_params(arguments, false);
                    if let Some(obj) = params.as_object_mut() {
                        obj.remove("execution");
                    }
                    Ok(McpToolCallResult::json(
                        self.server.call("card.reopen", params)?,
                    ))
                }
                StandardTool::ArchiveTask => {
                    let mut params = normalize_task_id_params(arguments, false);
                    if let Some(obj) = params.as_object_mut() {
                        obj.remove("execution");
                        let has_rev = obj.get("revision").is_some_and(|v| !v.is_null());
                        if !has_rev
                            && let Some(cid) = obj
                                .get("card_id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        {
                            let rev = self
                                .server
                                .store
                                .lock()
                                .unwrap()
                                .db()
                                .get::<Card>(&cid)?
                                .revision;
                            obj.insert("revision".to_owned(), json!(rev));
                        }
                    }
                    Ok(McpToolCallResult::json(
                        self.server.call("card.archive", params)?,
                    ))
                }
                StandardTool::BatchReport => {
                    let params = self.normalize_batch_report_params(arguments);
                    Ok(McpToolCallResult::json(
                        self.server.call("batch.report", params)?,
                    ))
                }
                // --- git ---
                StandardTool::GetDiff => {
                    let params = normalize_task_id_params(arguments, true);
                    Ok(McpToolCallResult::json(
                        self.server.call("review.preview", params)?,
                    ))
                }
                // --- permission ---
                StandardTool::ResolvePermission => Ok(McpToolCallResult::json(
                    self.server.resolve_action_rpc(arguments)?,
                )),
                // --- cross_host ---
                StandardTool::ListHosts => self.execute_list_hosts(),
                StandardTool::RemoteCall => self.execute_remote_call(arguments),
            },
        }
    }
}

impl McpToolExecutor for AppMcpExecutor<'_> {
    fn execute(
        &mut self,
        tool: &McpToolSpec,
        arguments: Value,
        claims: &McpTokenClaims,
    ) -> Result<McpToolCallResult> {
        self.execute_tool_inner(&tool.name, arguments, claims)
    }

    fn on_approval_required(
        &mut self,
        tool: &McpToolSpec,
        arguments: Value,
        claims: &McpTokenClaims,
        reason: &str,
    ) -> Result<Option<McpToolCallResult>> {
        let now_ms = self.server.now_ms();
        let thread_id = Self::resolve_thread_for_claims(&arguments, claims);
        let action_id = format!("act-{}", self.server.next_id());
        let source_trust = claims.source_trust;
        let resource_ref = claims.resource_ref.clone();
        let human_title = humanize_mcp_tool_name(&tool.name);
        let payload = json!({
            "tool": tool.name,
            "toolset": tool.toolset,
            "domain": tool.domain.as_str(),
            "arguments": arguments,
            "claims": claims,
            "reason": reason,
        });
        let pending = PendingAction {
            id: action_id.clone(),
            host_id: "local".into(),
            kind: "mcp_approval".into(),
            status: PendingActionStatus::Open,
            thread_id: thread_id.clone(),
            message_id: None,
            bot_id: claims.bot_id.clone(),
            scope_id: claims.scope_id.clone(),
            resource_ref: resource_ref.clone(),
            acp_session_id: None,
            source_trust,
            title: human_title.clone(),
            payload: payload.clone(),
            expires_at: None,
            created_at: now_ms,
            resolved_at: None,
            resolved_by: None,
            resolution_request_key: None,
            resolution: None,
            host_offline: false,
        };
        self.server
            .store
            .lock()
            .unwrap()
            .write_topic("chat", |db| {
                if db.get_chat_thread(&thread_id)?.is_some() {
                    let msg = ChatMessage {
                        id: format!("msg-{}", self.server.next_id()),
                        thread_id: thread_id.clone(),
                        sequence: 0,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::System,
                        sender_id: "mcp".into(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::ActionCard(ActionCard {
                            action_id: action_id.clone(),
                            kind: "mcp_approval".into(),
                            title: human_title.clone(),
                            body: String::new(),
                            status: "open".into(),
                            options: vec![
                                ActionCardOption {
                                    id: "approve".into(),
                                    label: "Approve".into(),
                                    style: Some("primary".into()),
                                },
                                ActionCardOption {
                                    id: "deny".into(),
                                    label: "Deny".into(),
                                    style: Some("danger".into()),
                                },
                            ],
                            resource_ref,
                            payload,
                        })],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms,
                        updated_at: now_ms,
                    };
                    let (inserted, _) = db.append_chat_message(&msg)?;
                    let mut act = pending;
                    act.message_id = Some(inserted.id);
                    db.save_pending_action(&act)?;
                } else {
                    db.save_pending_action(&pending)?;
                }
                Ok(())
            })?;
        self.server.dispatch_web_push(WebPushMessage {
            title: "Approval required".to_owned(),
            body: human_title,
            url: crate::web_push::build_deep_link(&[
                ("thread", &thread_id),
                ("action", &action_id),
            ]),
            tag: Some(format!("action:{action_id}")),
        });
        Ok(Some(McpToolCallResult::json(json!({
            "status": "pending_approval",
            "action_id": action_id,
            "reason": reason,
        }))))
    }
}

impl AppServer {
    /// Path to the dedicated MCP-only Unix socket (`$CANBAN_HOME/mcp.sock`).
    pub fn mcp_endpoint(&self) -> PathBuf {
        self.home.join("mcp.sock")
    }

    /// Accessor for the per-server [`McpSessionRegistry`] (used by DST and ACP runtime).
    pub fn mcp_registry(&self) -> &Arc<McpSessionRegistry> {
        &self.mcp_registry
    }

    /// Accessor for the registered [`McpDispatcher`].
    pub fn mcp_dispatcher(&self) -> &Arc<McpDispatcher> {
        &self.mcp_dispatcher
    }

    /// Executes an authenticated MCP JSON-RPC 2.0 request in-process (used by `mcp.sock`
    /// and deterministic DST harnesses without bypassing token or permission checks).
    pub fn mcp_call_in_process(
        &self,
        raw_token: &str,
        request: JsonRpcRequest,
    ) -> Option<JsonRpcResponse> {
        let req_id = request.id.clone();
        let claims = match self.mcp_registry.verify(raw_token) {
            Ok(c) => c,
            Err(err) => {
                return req_id.map(|id| {
                    JsonRpcResponse::err(Some(id), ERR_UNAUTHORIZED, err.to_string(), None)
                });
            }
        };

        let bot_opt = claims
            .bot_id
            .as_deref()
            .map(crate::bots::canonical_bot_id)
            .and_then(|bid| self.store.lock().unwrap().db().get_bot(bid).ok().flatten());
        if let Some(ref bot) = bot_opt
            && !bot.enabled
        {
            return req_id.map(|id| {
                JsonRpcResponse::err(
                    Some(id),
                    ERR_UNAUTHORIZED,
                    format!("Bot '{}' is disabled", bot.name),
                    None,
                )
            });
        }
        let policy = bot_opt
            .as_ref()
            .map(|bot| bot.permission_policy.clone())
            .unwrap_or_else(|| match claims.source_trust {
                SourceTrust::UntrustedExternal => McpPermissionPolicy::strict(),
                SourceTrust::TrustedOwner => McpPermissionPolicy::balanced(),
            });

        let now_ms = self.now_ms() as i64;
        let mut executor = AppMcpExecutor { server: self };
        self.mcp_dispatcher
            .dispatch(&request, &claims, &policy, now_ms, &mut executor)
    }

    /// Executes a previously-approved MCP tool call after `action.resolve` CAS wins.
    pub(crate) fn execute_approved_mcp_action(
        &self,
        action: &PendingAction,
    ) -> Result<Option<Value>> {
        let tool_name = action
            .payload
            .get("tool")
            .and_then(Value::as_str)
            .context("mcp_approval action missing tool name")?;
        let normalized_tool_name = McpToolId::normalize_legacy_name(tool_name);
        let arguments = action
            .payload
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let claims: McpTokenClaims = serde_json::from_value(
            action
                .payload
                .get("claims")
                .cloned()
                .context("mcp_approval action missing claims")?,
        )?;
        let executor = AppMcpExecutor { server: self };
        let res = executor.execute_tool_inner(normalized_tool_name, arguments, &claims)?;
        Ok(Some(serde_json::to_value(res)?))
    }

    /// Validates that delegating from `sender_id` to `target_bot_id` does not form a self-loop,
    /// ancestor cycle, or exceed [`crate::acp_runtime::MAX_DELEGATION_DEPTH`], returning the next
    /// delegation chain to attach to the target Bot's ACP turn.
    pub(crate) fn validate_delegation_chain(
        &self,
        sender_id: &str,
        target_bot_id: &str,
    ) -> Result<Vec<String>> {
        let canonical_target = crate::bots::canonical_bot_id(target_bot_id);
        if sender_id == "system" {
            return Ok(vec![canonical_target.to_owned()]);
        }
        let canonical_sender = crate::bots::canonical_bot_id(sender_id);
        if canonical_sender == canonical_target {
            bail!("Bot '{canonical_sender}' cannot delegate to itself");
        }
        let mut chain = self
            .acp_runtime
            .active_delegation_chain_for_bot(canonical_sender);
        if chain.is_empty() {
            chain.push(canonical_sender.to_owned());
        }
        if chain.iter().any(|b| b == canonical_target) {
            bail!(
                "Cross-bot delegation cycle detected: {} -> {canonical_target}",
                chain.join(" -> ")
            );
        }
        if chain.len() >= crate::acp_runtime::MAX_DELEGATION_DEPTH {
            bail!(
                "Cross-bot delegation depth limit ({}) exceeded: {} -> {canonical_target}",
                crate::acp_runtime::MAX_DELEGATION_DEPTH,
                chain.join(" -> ")
            );
        }
        chain.push(canonical_target.to_owned());
        Ok(chain)
    }

    /// Delivers a routed message to a target Bot's thread, propagating `source_trust`,
    /// emitting a `bot.message` event for workflow subscriptions, and automatically waking
    /// the target Bot's ACP turn with a `Subagent` completion writeback hook.
    pub fn deliver_routed_bot_message(
        &self,
        target_bot_id: &str,
        sender_id: &str,
        text: &str,
        propagated_trust: SourceTrust,
    ) -> Result<Value> {
        let now_ms = self.now_ms();
        let canonical_target_id = crate::bots::canonical_bot_id(target_bot_id);
        let next_delegation_chain =
            self.validate_delegation_chain(sender_id, canonical_target_id)?;
        let caller_active = if sender_id != "system" {
            self.acp_runtime
                .active_message_for_bot(crate::bots::canonical_bot_id(sender_id))
        } else {
            None
        };
        let (thread_id, saved_msg, resolved_target_id, target_slug, caller_updated) =
            self.store.lock().unwrap().write_topic("chat", |db| {
                let bot = db
                    .get_bot(canonical_target_id)?
                    .with_context(|| format!("Target bot not found: {canonical_target_id}"))?;
                if !bot.enabled {
                    anyhow::bail!("Target bot '{}' ({}) is disabled", bot.slug, bot.id);
                }
                let owner = ThreadOwner::Bot {
                    bot_id: bot.id.clone(),
                };
                let thread = match db.get_chat_thread_by_owner(&owner)? {
                    Some(th) => th,
                    None => {
                        let th = canban_bots::ChatThread {
                            id: bot_thread_id(&bot.id),
                            owner,
                            scope_id: bot.scope_id.clone(),
                            bot_id: Some(bot.id.clone()),
                            title: bot.name.clone(),
                            acp_agent: None,
                            acp_model: None,
                            reasoning_effort: None,
                            orchestrator: None,
                            pinned: bot.is_chief(),
                            last_message_at: now_ms,
                            last_sequence: 0,
                            archived: false,
                            external_channel: None,
                            selected_worktree_path: None,
                            created_at: now_ms,
                        };
                        db.save_chat_thread(&th)?;
                        th
                    }
                };
                let msg = ChatMessage {
                    id: format!("msg-{}", self.next_id()),
                    thread_id: thread.id.clone(),
                    sequence: 0,
                    client_request_key: None,
                    sender_kind: ChatSenderKind::Bot,
                    sender_id: sender_id.to_owned(),
                    profile_id: None,
                    external_sender: None,
                    parts: vec![ChatContentPart::Text {
                        text: text.to_owned(),
                    }],
                    status: ChatMessageStatus::Completed,
                    created_at: now_ms,
                    updated_at: now_ms,
                };
                let (inserted, _) = db.append_chat_message(&msg)?;

                let mut caller_updated: Option<(String, ChatMessage)> = None;
                if let Some((ref caller_thread_id, ref caller_msg_id)) = caller_active
                    && let Some(mut caller_msg) = db.get_chat_message(caller_msg_id)?
                    && caller_msg.status == ChatMessageStatus::Streaming
                {
                    let single_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    let message_preview = if single_line.chars().count() <= 160 {
                        single_line
                    } else {
                        let truncated: String = single_line.chars().take(159).collect();
                        format!("{truncated}…")
                    };
                    let subagent_id = format!("delegate-{}", inserted.id);
                    let run_id = format!("run-{}", self.next_id());
                    let caller_acp_session_id = db
                        .latest_acp_session_for_thread(caller_thread_id)?
                        .map(|s| s.id);
                    let delegate_run = canban_bots::AgentRunRecord {
                        id: run_id.clone(),
                        thread_id: caller_thread_id.clone(),
                        message_id: caller_msg.id.clone(),
                        acp_session_id: caller_acp_session_id,
                        parent_run_id: None,
                        swarm_id: None,
                        provider_run_key: subagent_id.clone(),
                        provider_session_id: None,
                        origin: canban_bots::AgentRunOrigin::BotDelegation,
                        role: bot.name.clone(),
                        roster_name: None,
                        model: bot.model.clone(),
                        status: canban_bots::AgentRunStatus::Delegated,
                        task: message_preview.clone(),
                        latest_activity: None,
                        summary: None,
                        error: None,
                        target_thread_id: Some(thread.id.clone()),
                        workspace_path: None,
                        workspace_mode: None,
                        depth: 1,
                        generation: 1,
                        provisional: false,
                        step_count: 0,
                        has_transcript: false,
                        pending_action_id: None,
                        visibility_tier: canban_bots::SubagentVisibilityTier::Coarse,
                        started_at: now_ms,
                        finished_at: None,
                        updated_at: now_ms,
                    };
                    db.save_agent_run(&delegate_run)?;
                    caller_msg.parts.push(ChatContentPart::Subagent {
                        id: subagent_id,
                        role: bot.name.clone(),
                        model: bot.model.clone(),
                        status: "delegated".to_owned(),
                        task: message_preview,
                        latest_activity: None,
                        steps: Vec::new(),
                        summary: None,
                        error: None,
                        started_at: Some(now_ms),
                        finished_at: None,
                        target_thread_id: Some(thread.id.clone()),
                        run_id: Some(run_id),
                        parent_run_id: None,
                        depth: 1,
                        nested_run_count: 0,
                        swarm_id: None,
                        child_session_id: None,
                        step_count: 0,
                        has_transcript: false,
                        pending_action_id: None,
                        visibility_tier: canban_bots::SubagentVisibilityTier::Coarse,
                    });
                    caller_msg.updated_at = now_ms;
                    db.update_chat_message(&caller_msg)?;
                    caller_updated = Some((caller_thread_id.clone(), caller_msg));
                }

                // Append a cardless `bot.message` event carrying `source_trust` metadata for workflow rules.
                let mut ev = canban_timeline::event_at(
                    bot.scope_id.as_deref().unwrap_or(GLOBAL_PROJECT_ID),
                    "",
                    "bot.message",
                    sender_id,
                    text,
                    json!({
                        "bot": bot.slug,
                        "bot_id": bot.id,
                        "thread_id": thread.id,
                        "message_id": inserted.id,
                        "source_trust": propagated_trust.as_str(),
                    }),
                    now_ms,
                );
                ev.id = self.next_id();
                let _ = db.append(ev);
                crate::events::pump_at_with_prune_state(
                    db,
                    &self.config(),
                    now_ms,
                    Some(&self.last_cardless_prune_at),
                )?;

                Ok((thread.id, inserted, bot.id, bot.slug, caller_updated))
            })?;

        let _ = self.pump_workflow_bot_outputs();
        let delegation_hook = caller_updated.as_ref().map(|(caller_tid, caller_msg)| {
            crate::acp_runtime::DelegationWriteback {
                caller_thread_id: caller_tid.clone(),
                caller_message_id: caller_msg.id.clone(),
                subagent_id: format!("delegate-{}", saved_msg.id),
            }
        });
        if let Some((caller_thread_id, caller_msg)) = caller_updated {
            self.emit_chat_delta(&caller_thread_id, &caller_msg);
        }
        self.emit_chat_delta(&thread_id, &saved_msg);

        // Automatically wake the target Bot's ACP turn while preserving `propagated_trust` taint.
        let mut assistant_message_id: Option<String> = None;
        let mut wakeup_error: Option<String> = None;
        if let Some(server_arc) = self.self_weak.get().and_then(std::sync::Weak::upgrade) {
            let turn_req = crate::acp_runtime::SessionTurnRequest {
                thread_id: thread_id.clone(),
                prompt_text: text.to_owned(),
                prompt_blocks: Vec::new(),
                bot_id: Some(resolved_target_id.clone()),
                profile_id: None,
                cwd: None,
                source_trust: propagated_trust,
                force_new_context: false,
                extra_system_prompt: None,
                workflow_run_id: None,
                workflow_step_key: None,
                workflow_visit: None,
                card_id: None,
                merge_batch_id: None,
                trigger_message_id: Some(saved_msg.id.clone()),
                client_request_key: saved_msg.client_request_key.clone(),
            };
            match server_arc.spawn_session_turn_with_delegation(
                turn_req,
                delegation_hook.clone(),
                next_delegation_chain,
            ) {
                Ok(Some(aid)) => {
                    assistant_message_id = Some(aid);
                }
                Ok(None) => {
                    let msg = "Agent runtime unavailable".to_owned();
                    wakeup_error = Some(msg.clone());
                    if let Some(hook) = delegation_hook {
                        self.apply_delegation_writeback(&hook, "failed", None, Some(msg));
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    wakeup_error = Some(msg.clone());
                    if let Some(hook) = delegation_hook {
                        self.apply_delegation_writeback(&hook, "failed", None, Some(msg));
                    }
                }
            }
        } else {
            let msg = "Agent runtime server handle unavailable".to_owned();
            wakeup_error = Some(msg.clone());
            if let Some(hook) = delegation_hook {
                self.apply_delegation_writeback(&hook, "failed", None, Some(msg));
            }
        }

        let mut response = json!({
            "routed": true,
            "target_bot_id": resolved_target_id,
            "target_slug": target_slug,
            "thread_id": thread_id,
            "message_id": saved_msg.id,
            "assistant_message_id": assistant_message_id,
            "propagated_trust": propagated_trust,
        });
        if let Some(err_str) = wakeup_error
            && let Some(obj) = response.as_object_mut()
        {
            obj.insert("wakeup_error".into(), json!(err_str));
        }
        Ok(response)
    }

    /// Binds `$CANBAN_HOME/mcp.sock` (mode `0600`) and spawns its isolated accept loop on `handle`.
    ///
    /// This socket accepts ONLY `mcp.call` with a valid non-expired `CANBAN_MCP_TOKEN` and rejects
    /// all other RPCs.
    pub(crate) fn spawn_mcp_socket_listener(
        self: &Arc<Self>,
        handle: &tokio::runtime::Handle,
    ) -> Result<PathBuf> {
        let mcp_socket = self.mcp_endpoint();
        if mcp_socket.exists() {
            let _ = std::fs::remove_file(&mcp_socket);
        }
        let std_unix = std::os::unix::net::UnixListener::bind(&mcp_socket)
            .context("Could not bind Canban MCP socket")?;
        std_unix.set_nonblocking(true)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&mcp_socket, std::fs::Permissions::from_mode(0o600))?;

        let _guard = handle.enter();
        let unix_listener = tokio::net::UnixListener::from_std(std_unix)?;
        let weak = Arc::downgrade(self);
        let mut stop_rx = self.stop_receiver();
        handle.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = stop_rx.changed() => break,
                    res = unix_listener.accept() => {
                        let Ok((stream, _)) = res else {
                            break;
                        };
                        let weak_conn = weak.clone();
                        let conn_stop = stop_rx.clone();
                        tokio::spawn(async move {
                            if let Some(server) = weak_conn.upgrade()
                                && !server.stopped()
                            {
                                let _ = serve_mcp_stream(server, stream, conn_stop).await;
                            }
                        });
                    }
                }
            }
        });
        Ok(mcp_socket)
    }

    /// Serves a single framed MCP-only stream over any `AsyncRead + AsyncWrite` (used by both
    /// `$CANBAN_HOME/mcp.sock` and DST duplex streams).
    pub async fn serve_mcp_stream_io<S>(
        self: Arc<Self>,
        stream: S,
        stop_rx: tokio::sync::watch::Receiver<bool>,
    ) -> Result<()>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        serve_mcp_stream(self, stream, stop_rx).await
    }

    /// Attaches or updates a [`RichEmbed`] part on a specific chat message and emits a live delta.
    pub(crate) fn attach_rich_embed_to_message(
        &self,
        thread_id: &str,
        msg_id: &str,
        embed: RichEmbed,
    ) -> Option<(String, String)> {
        let now_ms = self.now_ms();
        let updated_msg = self
            .store
            .lock()
            .unwrap()
            .write_topic("chat", |db| {
                let Some(mut msg) = db.get_chat_message(msg_id)? else {
                    return Ok(None);
                };
                let mut replaced = false;
                for part in &mut msg.parts {
                    if let ChatContentPart::RichEmbed(existing) = part
                        && rich_embeds_same_key(existing, &embed)
                    {
                        if *existing == embed {
                            return Ok(None);
                        }
                        *existing = embed.clone();
                        replaced = true;
                        break;
                    }
                }
                if !replaced {
                    msg.parts.push(ChatContentPart::RichEmbed(embed));
                }
                msg.updated_at = now_ms;
                db.update_chat_message(&msg)?;
                Ok(Some(msg))
            })
            .ok()??;

        self.emit_chat_delta(thread_id, &updated_msg);
        Some((thread_id.to_owned(), msg_id.to_owned()))
    }

    /// Attaches or updates a [`RichEmbed`] part on the calling Bot or Conversation's active
    /// streaming message (preferring exact thread lookup for Conversations under concurrent turns)
    /// and emits a live chat delta.
    pub(crate) fn attach_rich_embed_to_caller_message(
        &self,
        claims: &McpTokenClaims,
        embed: RichEmbed,
    ) -> Option<(String, String)> {
        let resolved = claims
            .resource_ref
            .as_ref()
            .filter(|r| r.kind == "conversation" && !r.id.trim().is_empty())
            .and_then(|r| {
                let raw_id = r.id.trim();
                let tid = if raw_id.starts_with("thread:") {
                    raw_id.to_owned()
                } else {
                    format!("thread:{raw_id}")
                };
                self.acp_runtime
                    .active_message_for_thread(&tid)
                    .or_else(|| self.acp_runtime.active_message_for_thread(raw_id))
            })
            .or_else(|| {
                let caller_bot_id = claims.bot_id.as_deref()?;
                let canonical_bot = crate::bots::canonical_bot_id(caller_bot_id);
                self.acp_runtime.active_message_for_bot(canonical_bot)
            });
        let (caller_thread_id, caller_msg_id) = resolved?;
        self.attach_rich_embed_to_message(&caller_thread_id, &caller_msg_id, embed)
    }

    /// Captures a lightweight, deterministic pre-turn Git snapshot (worktrees, branches, HEAD SHAs,
    /// and dirty fingerprints) for a Project Bot's scoped project. Global bots (no `scope_project_id`)
    /// skip automatic Git observation entirely to avoid scanning unrelated repositories.
    pub(crate) fn capture_turn_git_snapshot(
        &self,
        scope_project_id: Option<&str>,
    ) -> Vec<ProjectGitTurnSnapshot> {
        let Some(pid) = scope_project_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return Vec::new();
        };
        let project = {
            let store = self.store.lock().unwrap();
            store.db().get::<Project>(pid).ok()
        };
        let Some(project) = project else {
            return Vec::new();
        };
        let dir = project.directory.trim();
        if dir.is_empty() || !Path::new(dir).exists() {
            return Vec::new();
        }
        let ops = self.ops();
        let git_wts = ops.list_git_worktrees(Path::new(dir));
        if git_wts.is_empty() {
            return Vec::new();
        }
        let mut entries = Vec::with_capacity(git_wts.len());
        for gw in git_wts {
            let wt_path = Path::new(&gw.path);
            let dirty_fp = run_git_with_runner(self, wt_path, &["status", "--porcelain"])
                .ok()
                .filter(|o| o.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .unwrap_or_default();
            entries.push(WorktreeGitFingerprint {
                path: gw.path,
                branch: gw.branch,
                head: gw.head.unwrap_or_default(),
                dirty_fingerprint: dirty_fp,
            });
        }
        vec![ProjectGitTurnSnapshot { project, entries }]
    }

    /// Returns the `(project_id, worktree_path, branch)` of the most recent `worktree` `RichEmbed`
    /// already present in `thread_id` (excluding `exclude_msg_id`), if any.
    fn latest_thread_worktree_embed_key(
        &self,
        thread_id: &str,
        exclude_msg_id: &str,
    ) -> Option<(String, String, String)> {
        let messages = {
            let store = self.store.lock().unwrap();
            store
                .db()
                .list_chat_messages_page(thread_id, None, None, 40)
                .unwrap_or_default()
        };
        for msg in messages.iter().rev() {
            if msg.id == exclude_msg_id {
                continue;
            }
            for part in msg.parts.iter().rev() {
                if let ChatContentPart::RichEmbed(embed) = part
                    && embed.kind == "worktree"
                {
                    let pid = embed
                        .payload
                        .get("project_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let wpath = embed
                        .payload
                        .get("worktree_path")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let br = embed
                        .payload
                        .get("branch")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    return Some((pid, wpath, br));
                }
            }
        }
        None
    }

    /// Compares post-turn Git state against `obs.before` for a scoped thread and attaches
    /// `RichEmbed(kind: "worktree")` on `obs.msg_id` strictly for worktrees owned or known by this
    /// thread (never cross-attributing worktrees owned by other Cards or threads, and guarding
    /// newly created unowned worktrees whenever concurrent competing turns ran on the project).
    pub(crate) fn attach_observed_git_changes_to_message(&self, obs: PostTurnGitObservation<'_>) {
        let PostTurnGitObservation {
            thread_id,
            msg_id,
            acp_session_id,
            turn_cwd,
            saw_concurrent_at_settle,
            start_project_turn_epoch,
            cancel,
            before,
        } = obs;
        if before.is_empty()
            || cancel.is_cancelled()
            || !self.can_attach_post_turn_git_changes(thread_id, msg_id, acp_session_id)
        {
            return;
        }
        let canonical_tid = crate::bots::canonical_thread_id(thread_id);
        let ops = self.ops();
        let latest_embed_key = self.latest_thread_worktree_embed_key(thread_id, msg_id);
        for snap in before {
            let project = &snap.project;
            let dir = project.directory.trim();
            if dir.is_empty() || !Path::new(dir).exists() {
                continue;
            }
            let after_wts = ops.list_git_worktrees(Path::new(dir));
            if after_wts.is_empty() {
                continue;
            }
            let (current_thread, project_cards, managed, project_threads) = {
                let store = self.store.lock().unwrap();
                let db = store.db();
                let current_thread = db.get_chat_thread(canonical_tid).ok().flatten();
                let cards: Vec<Card> = db
                    .list::<Card>()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|c| c.project_id == project.id && c.removed_at.is_none())
                    .collect();
                let managed: Vec<ManagedWorktree> = db
                    .list::<ManagedWorktree>()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|w| w.project_id == project.id)
                    .collect();
                let threads: Vec<canban_bots::ChatThread> = db
                    .list_chat_threads(false)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|t| {
                        t.scope_id
                            .as_deref()
                            .or_else(|| t.owner.scope_id())
                            .is_some_and(|pid| pid == project.id)
                    })
                    .collect();
                (current_thread, cards, managed, threads)
            };

            let this_card_id: Option<String> = canonical_tid
                .strip_prefix("thread:card:")
                .map(str::to_owned)
                .or_else(|| {
                    current_thread.as_ref().and_then(|t| match &t.owner {
                        ThreadOwner::Resource(r) if r.kind == "card" => Some(r.id.clone()),
                        _ => None,
                    })
                });
            let is_task_thread = this_card_id.is_some();

            // Ownership exclusion set: worktrees owned by other Cards, created via MCP by other
            // threads, or selected by other threads are NEVER attributed to this thread.
            let mut excluded_paths: Vec<String> = Vec::new();
            for card in &project_cards {
                if this_card_id.as_deref() == Some(card.id.as_str()) {
                    continue;
                }
                if let Some(p) = card
                    .workspace
                    .as_ref()
                    .map(|w| w.path.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .or(card.worktree.as_deref().filter(|s| !s.trim().is_empty()))
                    && !ops.paths_match(p, dir)
                {
                    excluded_paths.push(p.to_owned());
                }
            }
            for wt in &managed {
                if let Some(owner_tid) = wt.created_by_thread_id.as_deref()
                    && crate::bots::canonical_thread_id(owner_tid) != canonical_tid
                    && !ops.paths_match(&wt.path, dir)
                {
                    excluded_paths.push(wt.path.clone());
                }
            }
            for other in &project_threads {
                if crate::bots::canonical_thread_id(&other.id) == canonical_tid {
                    continue;
                }
                if let Some(sel) = other
                    .selected_worktree_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && !ops.paths_match(sel, dir)
                {
                    excluded_paths.push(sel.to_owned());
                }
            }
            let is_excluded =
                |path: &str| excluded_paths.iter().any(|ex| ops.paths_match(path, ex));

            // Defensively validate `thread.selected_worktree_path`: if the directory no longer
            // appears in `after_wts` (e.g. externally pruned), fall back cleanly to default.
            let effective_selected_path: Option<String> = current_thread
                .as_ref()
                .and_then(|t| t.selected_worktree_path.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .filter(|sel| {
                    after_wts.iter().any(|gw| ops.paths_match(&gw.path, sel)) && !is_excluded(sel)
                })
                .map(str::to_owned);

            // Known checkouts owned/targeted by THIS thread.
            let mut allowed_known_paths: Vec<String> = Vec::new();
            if let Some(ref cid) = this_card_id {
                let card_path = project_cards
                    .iter()
                    .find(|c| c.id == *cid)
                    .and_then(|c| {
                        c.workspace
                            .as_ref()
                            .map(|w| w.path.as_str())
                            .filter(|s| !s.trim().is_empty())
                            .or(c.worktree.as_deref().filter(|s| !s.trim().is_empty()))
                    })
                    .unwrap_or(dir);
                allowed_known_paths.push(card_path.to_owned());
            } else {
                if let Some(ref sel) = effective_selected_path {
                    allowed_known_paths.push(sel.clone());
                }
                for wt in &managed {
                    if wt
                        .created_by_thread_id
                        .as_deref()
                        .is_some_and(|tid| crate::bots::canonical_thread_id(tid) == canonical_tid)
                    {
                        allowed_known_paths.push(wt.path.clone());
                    }
                }
                let trimmed_cwd = turn_cwd.trim();
                let explicit_non_main = effective_selected_path
                    .as_deref()
                    .is_some_and(|sel| !ops.paths_match(sel, dir));
                if !trimmed_cwd.is_empty()
                    && !is_excluded(trimmed_cwd)
                    && (!explicit_non_main || !ops.paths_match(trimmed_cwd, dir))
                    && after_wts
                        .iter()
                        .any(|gw| ops.paths_match(&gw.path, trimmed_cwd))
                {
                    allowed_known_paths.push(trimmed_cwd.to_owned());
                }
                if !explicit_non_main {
                    allowed_known_paths.push(dir.to_owned());
                }
            }
            let is_known_for_thread =
                |path: &str| allowed_known_paths.iter().any(|p| ops.paths_match(path, p));

            let had_concurrent_competing_turn = saw_concurrent_at_settle
                || self
                    .acp_runtime
                    .turns
                    .has_other_active_turn_for_project(&project.id, canonical_tid)
                || (start_project_turn_epoch != 0
                    && self.acp_runtime.turns.project_turn_epoch(&project.id)
                        != start_project_turn_epoch);

            let mut refreshed_workspace = false;
            for gw in after_wts {
                if is_excluded(&gw.path) {
                    continue;
                }
                let wt_path = Path::new(&gw.path);
                let head = gw.head.unwrap_or_default();
                let dirty_fp = run_git_with_runner(self, wt_path, &["status", "--porcelain"])
                    .ok()
                    .filter(|o| o.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                    .unwrap_or_default();

                let prev = ops.find_matching_path(&gw.path, &snap.entries, |e| &e.path);
                let (is_milestone, dirty_changed) = match prev {
                    None => (true, false),
                    Some(p) => (
                        p.branch != gw.branch || p.head != head,
                        p.dirty_fingerprint != dirty_fp,
                    ),
                };
                if !is_milestone && !dirty_changed {
                    continue;
                }

                let known_target = is_known_for_thread(&gw.path);
                if !known_target {
                    if prev.is_none() && !is_task_thread {
                        if had_concurrent_competing_turn {
                            // Do NOT falsely attach an unowned newly created worktree when
                            // concurrent turns ran on this project; refresh workspaces instead.
                            refreshed_workspace = true;
                            continue;
                        }
                    } else {
                        continue;
                    }
                }

                let managed_rec = ops.find_matching_path(&gw.path, &managed, |m| &m.path);
                let resolved_branch = gw
                    .branch
                    .clone()
                    .or_else(|| managed_rec.map(|m| m.branch.clone()))
                    .unwrap_or_else(|| "HEAD".to_owned());

                let same_as_latest = latest_embed_key.as_ref().is_some_and(|(pid, wpath, br)| {
                    pid == &project.id && br == &resolved_branch && ops.paths_match(wpath, &gw.path)
                });
                if !is_milestone && same_as_latest {
                    refreshed_workspace = true;
                    continue;
                }

                let base_ref = managed_rec
                    .map(|m| m.base_branch.as_str())
                    .filter(|s| !s.is_empty())
                    .or(project.target_branch.as_deref());
                let dirty = !dirty_fp.is_empty();
                let (mut files_changed, mut insertions, mut deletions) =
                    ops.collect_worktree_diff_stats(wt_path, base_ref);
                if files_changed == 0
                    && let Some(p) = prev
                    && !p.head.is_empty()
                    && !head.is_empty()
                    && p.head != head
                {
                    let range = format!("{}..{}", p.head, head);
                    if let Ok(out) =
                        run_git_with_runner(self, wt_path, &["diff", "--shortstat", &range])
                        && out.success()
                    {
                        let (f, ins, del) = canban_workspaces::parse_git_shortstat(
                            &String::from_utf8_lossy(&out.stdout),
                        );
                        files_changed = f;
                        insertions = ins;
                        deletions = del;
                    }
                }
                let open_pr = find_open_pr_for_branch(self, project, &resolved_branch);
                let embed = WorktreeEmbedInput {
                    worktree_id: managed_rec.map(|m| m.id.as_str()),
                    worktree_path: &gw.path,
                    branch: &resolved_branch,
                    base_branch: base_ref,
                    state: "available",
                    dirty,
                    files_changed,
                    insertions,
                    deletions,
                    open_pr: open_pr.as_ref(),
                }
                .into_rich_embed(project);
                if cancel.is_cancelled()
                    || !self.can_attach_post_turn_git_changes(thread_id, msg_id, acp_session_id)
                {
                    return;
                }
                self.attach_rich_embed_to_message(thread_id, msg_id, embed);
            }
            if refreshed_workspace
                && !cancel.is_cancelled()
                && !self.sim.sim_abrupt_crash.load(Ordering::SeqCst)
            {
                self.emit("workspaces", Some(project.id.clone()));
            }
        }
    }
}

/// Cohesive parameter bundle for post-turn Git change observation and worktree embed attachment.
pub(crate) struct PostTurnGitObservation<'a> {
    pub(crate) thread_id: &'a str,
    pub(crate) msg_id: &'a str,
    pub(crate) acp_session_id: &'a str,
    pub(crate) turn_cwd: &'a str,
    pub(crate) saw_concurrent_at_settle: bool,
    pub(crate) start_project_turn_epoch: u64,
    pub(crate) cancel: &'a crate::acp_runtime::TurnCancelToken,
    pub(crate) before: &'a [ProjectGitTurnSnapshot],
}

pub(crate) struct WorktreeGitFingerprint {
    path: String,
    branch: Option<String>,
    head: String,
    dirty_fingerprint: String,
}

pub(crate) struct ProjectGitTurnSnapshot {
    project: Project,
    entries: Vec<WorktreeGitFingerprint>,
}

struct ResolvedWorktreeTarget {
    worktree_id: Option<String>,
    path: String,
    branch: Option<String>,
    base_branch: Option<String>,
}

impl ResolvedWorktreeTarget {
    fn from_managed(wt: &ManagedWorktree) -> Self {
        Self {
            worktree_id: Some(wt.id.clone()),
            path: wt.path.clone(),
            branch: Some(wt.branch.clone()),
            base_branch: (!wt.base_branch.is_empty()).then(|| wt.base_branch.clone()),
        }
    }
}

fn run_git_with_runner(
    server: &AppServer,
    dir: &Path,
    args: &[&str],
) -> Result<canban_exec::ExecOutput> {
    let spec = canban_exec::CommandSpec::new("git")
        .args(args.iter().copied())
        .cwd(dir);
    server.platform.exec_runner.run(&spec)
}

fn resolve_worktree_target(
    server: &AppServer,
    ops: &canban_workspaces::Ops,
    project: &Project,
    managed: &[ManagedWorktree],
    arguments: &Value,
    require_managed: bool,
) -> Result<ResolvedWorktreeTarget> {
    let arg_str = |key: &str| {
        arguments
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let req_wt_id = arg_str("worktree_id");
    let req_path = arg_str("path");
    let req_branch = arg_str("branch");

    if let Some(wt_id) = req_wt_id {
        let wt = managed.iter().find(|w| w.id == wt_id).with_context(|| {
            format!(
                "Managed worktree '{wt_id}' not found in Project '{}'",
                project.name
            )
        })?;
        return Ok(ResolvedWorktreeTarget::from_managed(wt));
    }

    if let Some(raw_path) = req_path {
        let cards: Vec<Card> = {
            let store = server.store.lock().unwrap();
            store
                .db()
                .list::<Card>()?
                .into_iter()
                .filter(|c| c.project_id == project.id && c.removed_at.is_none())
                .collect()
        };
        let resolved = {
            let _permit = server.check();
            ops.resolve_project_checkout(project, &cards, managed, raw_path)?
        };
        if require_managed {
            ensure!(
                !ops.paths_match(raw_path, &project.directory),
                "Refusing to remove the main repository directory"
            );
            let wt = resolved
                .as_ref()
                .and_then(|co| co.managed_worktree_id.as_deref())
                .and_then(|id| managed.iter().find(|w| w.id == id))
                .with_context(|| {
                    format!(
                        "Path '{raw_path}' is not a managed worktree of Project '{}'",
                        project.name
                    )
                })?;
            return Ok(ResolvedWorktreeTarget::from_managed(wt));
        }
        let Some(co) = resolved else {
            bail!(
                "Path '{raw_path}' does not belong to any Git worktree of Project '{}'",
                project.name
            );
        };
        if let Some(wt_id) = co.managed_worktree_id.as_deref()
            && let Some(wt) = managed.iter().find(|w| w.id == wt_id)
        {
            return Ok(ResolvedWorktreeTarget::from_managed(wt));
        }
        let branch = if co.kind == canban_types::ProjectCheckoutKind::Project {
            req_branch
                .map(|b| ops.parse_branch_name(b))
                .transpose()?
                .map(str::to_owned)
                .or(co.branch)
        } else {
            co.branch
        };
        return Ok(ResolvedWorktreeTarget {
            worktree_id: None,
            path: co.path,
            branch,
            base_branch: project.target_branch.clone(),
        });
    }

    if let Some(raw_branch) = req_branch {
        let branch = ops.parse_branch_name(raw_branch)?;
        if let Some(wt) = managed.iter().find(|w| w.branch == branch) {
            return Ok(ResolvedWorktreeTarget::from_managed(wt));
        }
        if require_managed {
            bail!(
                "No managed worktree for branch '{branch}' in Project '{}'",
                project.name
            );
        }
        let (git_wt_match, branch_exists) = {
            let _permit = server.check();
            let git_wts = ops.list_git_worktrees(Path::new(&project.directory));
            if let Some(gw) = git_wts.iter().find(|w| w.branch.as_deref() == Some(branch)) {
                (Some((gw.path.clone(), gw.branch.clone())), true)
            } else {
                let branch_ref = format!("refs/heads/{branch}");
                let verify = run_git_with_runner(
                    server,
                    Path::new(&project.directory),
                    &["rev-parse", "--verify", &branch_ref],
                )?;
                (None, verify.success())
            }
        };
        if let Some((path, gw_branch)) = git_wt_match {
            return Ok(ResolvedWorktreeTarget {
                worktree_id: None,
                path,
                branch: gw_branch,
                base_branch: project.target_branch.clone(),
            });
        }
        ensure!(
            branch_exists,
            "Branch '{branch}' does not exist in Project '{}'",
            project.name
        );
        return Ok(ResolvedWorktreeTarget {
            worktree_id: None,
            path: project.directory.clone(),
            branch: Some(branch.to_owned()),
            base_branch: project.target_branch.clone(),
        });
    }

    if require_managed {
        bail!("worktree_id, path, or branch is required to remove a managed worktree");
    }

    Ok(ResolvedWorktreeTarget {
        worktree_id: None,
        path: project.directory.clone(),
        branch: None,
        base_branch: project.target_branch.clone(),
    })
}

fn find_open_pr_for_branch(server: &AppServer, project: &Project, branch: &str) -> Option<Value> {
    let store = server.store.lock().unwrap();
    let cards = store.db().list::<Card>().ok()?;
    for card in cards {
        if card.project_id != project.id || card.removed_at.is_some() {
            continue;
        }
        if let Some(pr) = card.pull_request.as_ref()
            && pr.state == "open"
            && (pr.head_branch == branch
                || pr.head_branch.ends_with(&format!(":{branch}"))
                || card.branch.as_deref() == Some(branch))
        {
            return Some(json!({
                "number": pr.number,
                "title": card.title,
                "status": pr.state,
                "url": pr.url,
                "repository": pr.repository,
                "head_branch": pr.head_branch,
                "base_branch": pr.base_branch,
            }));
        }
    }
    None
}

struct WorktreeEmbedInput<'a> {
    worktree_id: Option<&'a str>,
    worktree_path: &'a str,
    branch: &'a str,
    base_branch: Option<&'a str>,
    state: &'a str,
    dirty: bool,
    files_changed: u32,
    insertions: u32,
    deletions: u32,
    open_pr: Option<&'a Value>,
}

impl WorktreeEmbedInput<'_> {
    fn status_label(&self) -> String {
        if self.state != "available" {
            self.state.to_owned()
        } else if self.dirty {
            "dirty".to_owned()
        } else {
            "clean".to_owned()
        }
    }

    fn into_rich_embed(self, project: &Project) -> RichEmbed {
        RichEmbed {
            kind: "worktree".to_owned(),
            title: self.branch.to_owned(),
            subtitle: Some(project.name.clone()),
            status: Some(self.status_label()),
            resource_ref: Some(ResourceRef {
                kind: "project".to_owned(),
                id: project.id.clone(),
                scope_id: Some(project.id.clone()),
            }),
            fields: Vec::new(),
            payload: json!({
                "project_id": project.id,
                "project_name": project.name,
                "worktree_id": self.worktree_id,
                "worktree_path": self.worktree_path,
                "branch": self.branch,
                "base_branch": self.base_branch,
                "state": self.state,
                "dirty": self.dirty,
                "files_changed": self.files_changed,
                "insertions": self.insertions,
                "deletions": self.deletions,
                "open_pr": self.open_pr,
            }),
        }
    }
}

fn build_pr_rich_embed(
    project: &Project,
    repository: &str,
    pr_val: &Value,
    fallback_title: &str,
    worktree_path: &str,
    branch: &str,
    base_branch: &str,
) -> RichEmbed {
    let number = pr_val["number"].as_u64().unwrap_or(0);
    let title = pr_val["title"].as_str().unwrap_or(fallback_title);
    let status = if pr_val["merged"].as_bool().unwrap_or(false) {
        "merged"
    } else {
        pr_val["state"].as_str().unwrap_or("open")
    };
    let url = pr_val["html_url"].as_str().unwrap_or("");
    RichEmbed {
        kind: "pr".to_owned(),
        title: title.to_owned(),
        subtitle: Some(format!("{branch} → {base_branch}")),
        status: Some(status.to_owned()),
        resource_ref: Some(ResourceRef {
            kind: "project".to_owned(),
            id: project.id.clone(),
            scope_id: Some(project.id.clone()),
        }),
        fields: Vec::new(),
        payload: json!({
            "project_id": project.id,
            "project_name": project.name,
            "repository": repository,
            "number": number,
            "title": title,
            "status": status,
            "url": url,
            "worktree_path": worktree_path,
            "branch": branch,
            "base_branch": base_branch,
        }),
    }
}

fn rich_embeds_same_key(existing: &RichEmbed, next: &RichEmbed) -> bool {
    if existing.kind != next.kind {
        return false;
    }
    match existing.kind.as_str() {
        "worktree" => {
            let p1 = existing.payload["worktree_path"].as_str();
            let p2 = next.payload["worktree_path"].as_str();
            if let (Some(a), Some(b)) = (p1, p2)
                && !a.is_empty()
                && a == b
            {
                return true;
            }
            existing.payload["project_id"].as_str() == next.payload["project_id"].as_str()
                && existing.payload["branch"].as_str() == next.payload["branch"].as_str()
        }
        "pr" => {
            existing.payload["repository"].as_str() == next.payload["repository"].as_str()
                && existing.payload["number"].as_u64() == next.payload["number"].as_u64()
        }
        "card" => {
            let c1 = existing.payload["card_id"].as_str();
            let c2 = next.payload["card_id"].as_str();
            matches!((c1, c2), (Some(a), Some(b)) if !a.is_empty() && a == b)
        }
        _ => false,
    }
}

async fn serve_mcp_stream<S>(
    server: Arc<AppServer>,
    stream: S,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (read_half, mut writer) = tokio::io::split(stream);
    let mut reader = tokio::io::BufReader::new(read_half);

    loop {
        if *stop_rx.borrow() || server.stopped() {
            return Ok(());
        }
        let line_opt = tokio::select! {
            biased;
            _ = stop_rx.changed() => return Ok(()),
            res = read_bounded_line(&mut reader, MAX_FRAME_BYTES) => {
                match res {
                    Ok(opt) => opt,
                    Err(e) => return Err(e.into()),
                }
            }
        };
        let Some(line) = line_opt else {
            return Ok(());
        };
        if line.trim().is_empty() {
            continue;
        }

        let input: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(err) => {
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": ERR_PARSE_ERROR, "message": format!("parse error: {err}") }
                });
                write_json_line_async(&mut writer, &reply).await?;
                continue;
            }
        };
        let outer_id = input.get("id").cloned().unwrap_or(Value::Null);
        let method = input.get("method").and_then(Value::as_str).unwrap_or("");

        // Hard security boundary: mcp.sock accepts ONLY `mcp.call`.
        if method != "mcp.call" {
            let reply = json!({
                "jsonrpc": "2.0",
                "id": outer_id,
                "error": {
                    "code": ERR_METHOD_NOT_FOUND,
                    "message": format!("Method '{method}' is not allowed on mcp.sock; only 'mcp.call' is permitted")
                }
            });
            write_json_line_async(&mut writer, &reply).await?;
            continue;
        }

        let params = input.get("params").cloned().unwrap_or(Value::Null);
        let token = params.get("token").and_then(Value::as_str).unwrap_or("");
        if token.trim().is_empty() {
            let reply = json!({
                "jsonrpc": "2.0",
                "id": outer_id,
                "error": { "code": ERR_UNAUTHORIZED, "message": "Missing CANBAN_MCP_TOKEN" }
            });
            write_json_line_async(&mut writer, &reply).await?;
            continue;
        }

        let inner_req: JsonRpcRequest = match params
            .get("request")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("missing params.request"))
            .and_then(|v| serde_json::from_value(v).map_err(Into::into))
        {
            Ok(req) => req,
            Err(err) => {
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": outer_id,
                    "error": { "code": ERR_INVALID_PARAMS, "message": format!("invalid mcp.call request: {err}") }
                });
                write_json_line_async(&mut writer, &reply).await?;
                continue;
            }
        };

        let srv = Arc::clone(&server);
        let token_owned = token.to_owned();
        let inner_resp = server
            .run_work(move || srv.mcp_call_in_process(&token_owned, inner_req))
            .await?;

        let result_val = match inner_resp {
            Some(resp) => serde_json::to_value(resp)?,
            None => Value::Null,
        };
        let outer_id_typed: Option<JsonRpcId> = serde_json::from_value(outer_id.clone()).ok();
        let reply = json!({
            "jsonrpc": "2.0",
            "id": outer_id_typed.map(|i| serde_json::to_value(i).unwrap_or(Value::Null)).unwrap_or(outer_id),
            "result": result_val,
        });
        write_json_line_async(&mut writer, &reply).await?;
    }
}
