//! Dedicated `$CANBAN_HOME/mcp.sock` server, in-memory `McpSessionRegistry`,
//! pluggable MCP toolset registry, and `PermissionEvaluator` / `source_trust` enforcement.

use super::*;
use canban_bots::{
    ActionCard, ActionCardOption, ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind,
    PendingAction, PendingActionStatus, PermissionMode, PermissionPolicy, ResourceRef,
    RoutingRules, SourceTrust, ThreadOwner, bot_thread_id,
};
use canban_mcp::{
    ERR_INVALID_PARAMS, ERR_METHOD_NOT_FOUND, ERR_PARSE_ERROR, ERR_UNAUTHORIZED, JsonRpcId,
    JsonRpcRequest, JsonRpcResponse, McpCapabilityDomain, McpDispatcher, McpImplementationInfo,
    McpPermissionMode, McpPermissionPolicy, McpSourceTrust, McpTokenClaims, McpTokenStore,
    McpToolCallResult, McpToolExecutor, McpToolSpec, TokenVerifyError, ToolsetRegistry,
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

fn convert_mode(mode: PermissionMode) -> McpPermissionMode {
    match mode {
        PermissionMode::AutoApprove => McpPermissionMode::AutoApprove,
        PermissionMode::RequireApproval => McpPermissionMode::RequireApproval,
    }
}

pub(crate) fn convert_policy(policy: &PermissionPolicy) -> McpPermissionPolicy {
    McpPermissionPolicy {
        read: convert_mode(policy.read),
        memory: convert_mode(policy.memory),
        dispatch: convert_mode(policy.dispatch),
        decision: convert_mode(policy.decision),
        config: convert_mode(policy.config),
    }
}

fn mcp_trust_to_bot(trust: McpSourceTrust) -> SourceTrust {
    match trust {
        McpSourceTrust::TrustedOwner => SourceTrust::TrustedOwner,
        McpSourceTrust::UntrustedExternal => SourceTrust::UntrustedExternal,
    }
}

/// Registers all built-in pluggable MCP toolsets for `AppServer`.
pub fn build_toolset_registry() -> ToolsetRegistry {
    let mut reg = ToolsetRegistry::new();
    let specs = vec![
        // --- core ---
        McpToolSpec {
            name: "canban_read_memory".into(),
            toolset: "core".into(),
            domain: McpCapabilityDomain::Read,
            description: "Read a Bot's persistent memory document.".into(),
            input_schema: json!({
                "type": "object",
                "properties": { "bot_id": { "type": "string" } }
            }),
            high_risk_write: false,
        },
        McpToolSpec {
            name: "canban_update_memory".into(),
            toolset: "core".into(),
            domain: McpCapabilityDomain::Memory,
            description: "Update a Bot's persistent memory document.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "bot_id": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["content"]
            }),
            high_risk_write: false,
        },
        McpToolSpec {
            name: "canban_post_message".into(),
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
        },
        McpToolSpec {
            name: "canban_ask_user".into(),
            toolset: "core".into(),
            domain: McpCapabilityDomain::Decision,
            description: "Ask the user an actionable question and create a PendingAction.".into(),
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
        },
        McpToolSpec {
            name: "canban_list_needs_you".into(),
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
        },
        // --- bot_routing ---
        McpToolSpec {
            name: "canban_route_to_bot".into(),
            toolset: "bot_routing".into(),
            domain: McpCapabilityDomain::Dispatch,
            description: "Route a message or task to another Bot while propagating source_trust.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "target": { "type": "string" },
                    "message": { "type": "string" }
                },
                "required": ["target", "message"]
            }),
            high_risk_write: true,
        },
        // --- schedule ---
        McpToolSpec {
            name: "canban_retry_schedule".into(),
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
        },
        McpToolSpec {
            name: "canban_bot_schedule_list".into(),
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
        },
        McpToolSpec {
            name: "canban_bot_schedule_create".into(),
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
        },
        McpToolSpec {
            name: "canban_bot_schedule_update".into(),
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
        },
        McpToolSpec {
            name: "canban_bot_schedule_delete".into(),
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
        },
        // --- workflow ---
        McpToolSpec {
            name: "canban_trigger_workflow".into(),
            toolset: "workflow".into(),
            domain: McpCapabilityDomain::Dispatch,
            description: "Trigger a workflow rule manually.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "workflow_id": { "type": "string" },
                    "card_id": { "type": "string" }
                }
            }),
            high_risk_write: false,
        },
        McpToolSpec {
            name: "canban_approve_gate".into(),
            toolset: "workflow".into(),
            domain: McpCapabilityDomain::Decision,
            description: "Approve a pending review or workflow gate on a Card.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "card_id": { "type": "string" },
                    "feedback": { "type": "string" }
                },
                "required": ["card_id"]
            }),
            high_risk_write: true,
        },
        McpToolSpec {
            name: "canban_rework_gate".into(),
            toolset: "workflow".into(),
            domain: McpCapabilityDomain::Decision,
            description: "Request rework on a Card review gate with feedback.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "card_id": { "type": "string" },
                    "feedback": { "type": "string" }
                },
                "required": ["card_id"]
            }),
            high_risk_write: false,
        },
        McpToolSpec {
            name: "canban_workflow_check".into(),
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
        },
        McpToolSpec {
            name: "canban_workflow_apply".into(),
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
        },
        McpToolSpec {
            name: "canban_report_outcome".into(),
            toolset: "workflow".into(),
            domain: McpCapabilityDomain::Dispatch,
            description: "Report an agent execution outcome for a Card or workflow step.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "card_id": { "type": "string" },
                    "outcome": { "type": "string" },
                    "summary": { "type": "string" }
                },
                "required": ["outcome"]
            }),
            high_risk_write: false,
        },
        // --- kanban ---
        McpToolSpec {
            name: "canban_list_projects".into(),
            toolset: "kanban".into(),
            domain: McpCapabilityDomain::Read,
            description: "List all active Canban projects.".into(),
            input_schema: json!({ "type": "object", "properties": {} }),
            high_risk_write: false,
        },
        McpToolSpec {
            name: "canban_list_cards".into(),
            toolset: "kanban".into(),
            domain: McpCapabilityDomain::Read,
            description: "List Cards in a project or stage.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "stage": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }),
            high_risk_write: false,
        },
        McpToolSpec {
            name: "canban_get_card".into(),
            toolset: "kanban".into(),
            domain: McpCapabilityDomain::Read,
            description: "Get full details for a single Card.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "card_id": { "type": "string" },
                    "project_id": { "type": "string" },
                    "card": { "type": "integer" }
                }
            }),
            high_risk_write: false,
        },
        McpToolSpec {
            name: "canban_propose_card".into(),
            toolset: "kanban".into(),
            domain: McpCapabilityDomain::Read,
            description: "Propose a new Card as an interactive approval ActionCard without mutating the board.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "title": { "type": "string" },
                    "body": { "type": "string" },
                    "stage": { "type": "string" },
                    "thread_id": { "type": "string" }
                },
                "required": ["title"]
            }),
            high_risk_write: false,
        },
        McpToolSpec {
            name: "canban_dispatch_card".into(),
            toolset: "kanban".into(),
            domain: McpCapabilityDomain::Dispatch,
            description: "Create and optionally start a Card on the Kanban board.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "title": { "type": "string" },
                    "body": { "type": "string" },
                    "stage": { "type": "string" }
                },
                "required": ["project_id", "title"]
            }),
            high_risk_write: true,
        },
        McpToolSpec {
            name: "canban_update_card".into(),
            toolset: "kanban".into(),
            domain: McpCapabilityDomain::Dispatch,
            description: "Update a Card's title, body, or stage.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "card_id": { "type": "string" },
                    "title": { "type": "string" },
                    "body": { "type": "string" },
                    "stage": { "type": "string" }
                },
                "required": ["card_id"]
            }),
            high_risk_write: false,
        },
        McpToolSpec {
            name: "canban_deliver_card".into(),
            toolset: "kanban".into(),
            domain: McpCapabilityDomain::Decision,
            description: "Trigger delivery/merge for an approved Card.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "card_id": { "type": "string" }
                },
                "required": ["card_id"]
            }),
            high_risk_write: true,
        },
        McpToolSpec {
            name: "canban_batch_report".into(),
            toolset: "kanban".into(),
            domain: McpCapabilityDomain::Dispatch,
            description: "Report merge-batch outcome for a Card merge queue run.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "batch_id": { "type": "string" },
                    "outcome": { "type": "string" },
                    "summary": { "type": "string" }
                },
                "required": ["outcome"]
            }),
            high_risk_write: false,
        },
        // --- git ---
        McpToolSpec {
            name: "canban_get_diff".into(),
            toolset: "git".into(),
            domain: McpCapabilityDomain::Read,
            description: "Inspect the Git diff summary for a Card worktree.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "card_id": { "type": "string" }
                },
                "required": ["card_id"]
            }),
            high_risk_write: false,
        },
        // --- permission ---
        McpToolSpec {
            name: "canban_resolve_permission".into(),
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
        },
        // --- cross_host ---
        McpToolSpec {
            name: "canban_list_hosts".into(),
            toolset: "cross_host".into(),
            domain: McpCapabilityDomain::Read,
            description: "List configured peer hosts and primary host designation.".into(),
            input_schema: json!({ "type": "object", "properties": {} }),
            high_risk_write: false,
        },
        McpToolSpec {
            name: "canban_remote_call".into(),
            toolset: "cross_host".into(),
            domain: McpCapabilityDomain::Dispatch,
            description: "Forward a scoped query or action to a paired remote Canban host.".into(),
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
            high_risk_write: true,
        },
    ];
    reg.register_many(specs)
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

struct AppMcpExecutor<'a> {
    server: &'a AppServer,
}

impl AppMcpExecutor<'_> {
    fn resolve_thread_for_claims(&self, arguments: &Value, claims: &McpTokenClaims) -> String {
        if let Some(tid) = arguments
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return tid.to_owned();
        }
        if let Some(bot_id) = claims.bot_id.as_deref() {
            return bot_thread_id(bot_id);
        }
        if let Some(ref r) = claims.resource_ref {
            return canban_bots::resource_thread_id(&r.kind, &r.id);
        }
        canban_bots::CHIEF_THREAD_ID.to_owned()
    }

    pub(crate) fn execute_tool_inner(
        &self,
        tool_name: &str,
        arguments: Value,
        claims: &McpTokenClaims,
        already_approved: bool,
    ) -> Result<McpToolCallResult> {
        let now_ms = self.server.now_ms();
        let caller_trust = mcp_trust_to_bot(claims.source_trust);

        match tool_name {
            "canban_read_memory" => {
                let bot_id = arguments
                    .get("bot_id")
                    .and_then(Value::as_str)
                    .or(claims.bot_id.as_deref())
                    .context("bot_id is required to read memory")?;
                let store = self.server.store.lock().unwrap();
                let mem = store.db().get_bot_memory(bot_id)?;
                Ok(McpToolCallResult::json(json!({
                    "bot_id": bot_id,
                    "memory": mem,
                })))
            }
            "canban_update_memory" => {
                let bot_id = arguments
                    .get("bot_id")
                    .and_then(Value::as_str)
                    .or(claims.bot_id.as_deref())
                    .context("bot_id is required to update memory")?;
                if claims.actor_kind != canban_mcp::McpActorKind::System
                    && let Some(caller) = claims.bot_id.as_deref()
                    && caller != canban_bots::CHIEF_BOT_ID
                    && bot_id != caller
                {
                    bail!(
                        "Bot '{caller}' is not permitted to update memory for another bot ('{bot_id}')"
                    );
                }
                let content = arguments
                    .get("content")
                    .and_then(Value::as_str)
                    .context("content is required to update memory")?;
                let updated = self
                    .server
                    .store
                    .lock()
                    .unwrap()
                    .write_topic("chat", |db| db.upsert_bot_memory(bot_id, content, now_ms))?;
                self.server.emit("chat", None);
                Ok(McpToolCallResult::json(serde_json::to_value(updated)?))
            }
            "canban_post_message" => {
                let thread_id = self.resolve_thread_for_claims(&arguments, claims);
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
                let sender_id = claims.bot_id.clone().unwrap_or_else(|| "system".to_owned());
                let msg = ChatMessage {
                    id: format!("msg-{}", self.server.next_id()),
                    thread_id: thread_id.clone(),
                    sequence: 0,
                    client_request_key: arguments
                        .get("client_request_key")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    sender_kind: if claims.bot_id.is_some() {
                        ChatSenderKind::Bot
                    } else {
                        ChatSenderKind::Agent
                    },
                    sender_id,
                    profile_id: None,
                    parts,
                    status: ChatMessageStatus::Completed,
                    created_at: now_ms,
                    updated_at: now_ms,
                };
                let (saved, _) = self
                    .server
                    .store
                    .lock()
                    .unwrap()
                    .write_topic("chat", |db| db.append_chat_message(&msg))?;
                self.server.emit_chat_delta(&thread_id, &saved);
                self.server.emit("chat", None);
                Ok(McpToolCallResult::json(serde_json::to_value(saved)?))
            }
            "canban_ask_user" => {
                let thread_id = self.resolve_thread_for_claims(&arguments, claims);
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
                    .map(|secs| now_ms.saturating_add(secs.saturating_mul(1000)));
                let action_id = format!("act-{}", self.server.next_id());
                let resource_ref = claims.resource_ref.as_ref().map(|r| ResourceRef {
                    kind: r.kind.clone(),
                    id: r.id.clone(),
                    scope_id: r.scope_id.clone(),
                });
                let action = PendingAction {
                    id: action_id.clone(),
                    host_id: "local".into(),
                    kind: "bot_ask".into(),
                    status: PendingActionStatus::Open,
                    thread_id: thread_id.clone(),
                    message_id: None,
                    bot_id: claims.bot_id.clone(),
                    scope_id: claims.scope_id.clone(),
                    resource_ref: resource_ref.clone(),
                    acp_session_id: None,
                    source_trust: caller_trust,
                    title: title.clone(),
                    payload: json!({
                        "body": body,
                        "options": options,
                    }),
                    expires_at,
                    created_at: now_ms,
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
                                sender_id: claims
                                    .bot_id
                                    .clone()
                                    .unwrap_or_else(|| "system".to_owned()),
                                profile_id: None,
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
                                created_at: now_ms,
                                updated_at: now_ms,
                            };
                            let (inserted, _) = db.append_chat_message(&msg)?;
                            let mut act = action;
                            act.message_id = Some(inserted.id.clone());
                            db.save_pending_action(&act)?;
                            Ok((inserted, act))
                        })?;
                self.server.emit_chat_delta(&thread_id, &saved_msg);
                self.server.emit("chat", None);
                Ok(McpToolCallResult::json(json!({
                    "action": saved_action,
                    "message_id": saved_msg.id,
                })))
            }
            "canban_list_needs_you" => {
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
            "canban_route_to_bot" => {
                let target = arguments
                    .get("target")
                    .and_then(Value::as_str)
                    .context("target bot slug or id is required")?;
                let message_text = arguments
                    .get("message")
                    .and_then(Value::as_str)
                    .context("message is required")?;
                let bots = self.server.store.lock().unwrap().db().list_bots()?;
                let decision = RoutingRules::strict()
                    .evaluate_route(&bots, target, caller_trust)
                    .with_context(|| format!("Target bot not found or disabled: {target}"))?;

                let sender_id = claims.bot_id.as_deref().unwrap_or("system");
                self.server
                    .validate_delegation_chain(sender_id, &decision.target_bot_id)?;

                // Untrusted callers routing to another bot require explicit human approval
                // to prevent prompt-injection laundering into privileged bots like `* Chief`.
                // When re-executing after `mcp_approval` CAS succeeds (`already_approved`),
                // deliver directly while preserving `decision.propagated_trust`.
                if decision.require_approval && !already_approved {
                    let thread_id = self.resolve_thread_for_claims(&arguments, claims);
                    let action_id = format!("act-{}", self.server.next_id());
                    let pending = PendingAction {
                        id: action_id.clone(),
                        host_id: "local".into(),
                        kind: "bot_route".into(),
                        status: PendingActionStatus::Open,
                        thread_id: thread_id.clone(),
                        message_id: None,
                        bot_id: claims.bot_id.clone(),
                        scope_id: claims.scope_id.clone(),
                        resource_ref: None,
                        acp_session_id: None,
                        source_trust: decision.propagated_trust,
                        title: format!("Approve routing to @{}", decision.target_slug),
                        payload: json!({
                            "target_bot_id": decision.target_bot_id,
                            "target_slug": decision.target_slug,
                            "message": message_text,
                            "propagated_trust": decision.propagated_trust,
                        }),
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
                        .write_topic("chat", |db| db.save_pending_action(&pending))?;
                    self.server.emit("chat", None);
                    return Ok(McpToolCallResult::json(json!({
                        "status": "pending_approval",
                        "action_id": action_id,
                        "propagated_trust": decision.propagated_trust,
                    })));
                }

                let delivered = self.server.deliver_routed_bot_message(
                    &decision.target_bot_id,
                    claims.bot_id.as_deref().unwrap_or("system"),
                    message_text,
                    decision.propagated_trust,
                )?;
                Ok(McpToolCallResult::json(delivered))
            }
            "canban_retry_schedule" => {
                let res = self.server.call("schedule.run", arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_bot_schedule_list" => {
                let mut params = if arguments.is_object() {
                    arguments
                } else {
                    json!({})
                };
                if claims.actor_kind != canban_mcp::McpActorKind::System {
                    let caller = claims
                        .bot_id
                        .as_deref()
                        .context("Only Bots or System actors may list Bot schedules")?;
                    let caller_id = crate::bots::canonical_bot_id(caller);
                    if caller_id != canban_bots::MAIN_BOT_ID {
                        if let Some(requested) = params
                            .get("bot_id")
                            .and_then(Value::as_str)
                            .map(crate::bots::canonical_bot_id)
                            .filter(|s| !s.is_empty())
                            && requested != caller_id
                        {
                            bail!(
                                "Bot '{caller_id}' is not permitted to list schedules for another bot ('{requested}')"
                            );
                        }
                        if let Some(obj) = params.as_object_mut() {
                            obj.insert("bot_id".into(), json!(caller_id));
                        }
                    }
                }
                let res = self.server.bot_schedule_list_rpc(params)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_bot_schedule_create" => {
                let mut params = if arguments.is_object() {
                    arguments
                } else {
                    json!({})
                };
                let target_bot_id = params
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
                    .context("bot_id is required to create a bot schedule")?;
                if claims.actor_kind != canban_mcp::McpActorKind::System {
                    let caller = claims
                        .bot_id
                        .as_deref()
                        .context("Only Bots or System actors may create Bot schedules")?;
                    let caller_id = crate::bots::canonical_bot_id(caller);
                    if caller_id != canban_bots::MAIN_BOT_ID && target_bot_id != caller_id {
                        bail!(
                            "Bot '{caller_id}' is not permitted to create schedules for another bot ('{target_bot_id}')"
                        );
                    }
                }
                if let Some(obj) = params.as_object_mut() {
                    obj.insert("bot_id".into(), json!(target_bot_id));
                }
                let res = self.server.bot_schedule_create_rpc(params)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_bot_schedule_update" => {
                let sched_id = arguments
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("id is required to update a bot schedule")?;
                if claims.actor_kind != canban_mcp::McpActorKind::System {
                    let caller = claims
                        .bot_id
                        .as_deref()
                        .context("Only Bots or System actors may update Bot schedules")?;
                    let caller_id = crate::bots::canonical_bot_id(caller);
                    if caller_id != canban_bots::MAIN_BOT_ID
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
                            "Bot '{caller_id}' is not permitted to update schedule '{sched_id}' owned by '{}'",
                            existing.bot_id
                        );
                    }
                }
                let res = self.server.bot_schedule_update_rpc(arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_bot_schedule_delete" => {
                let sched_id = arguments
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("id is required to delete a bot schedule")?;
                if claims.actor_kind != canban_mcp::McpActorKind::System {
                    let caller = claims
                        .bot_id
                        .as_deref()
                        .context("Only Bots or System actors may delete Bot schedules")?;
                    let caller_id = crate::bots::canonical_bot_id(caller);
                    if caller_id != canban_bots::MAIN_BOT_ID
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
                            "Bot '{caller_id}' is not permitted to delete schedule '{sched_id}' owned by '{}'",
                            existing.bot_id
                        );
                    }
                }
                let res = self.server.bot_schedule_delete_rpc(arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_trigger_workflow" => {
                let res = self.server.call("workflow.trigger", arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_approve_gate" => {
                let res = self.server.call("review.approve", arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_rework_gate" => {
                let res = self.server.call("review.rework", arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_workflow_check" => {
                let res = self.server.call("workflow.check", arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_workflow_apply" => {
                let res = self.server.call("workflow.apply", arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_report_outcome" => {
                let res = self.server.call("execution.report", arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_list_projects" => {
                let projects = self.server.store.lock().unwrap().db().list::<Project>()?;
                Ok(McpToolCallResult::json(json!({ "projects": projects })))
            }
            "canban_list_cards" => {
                let res = self.server.call("card.list", arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_get_card" => {
                let mut params = arguments;
                if let Some(obj) = params.as_object_mut() {
                    obj.entry("view".to_owned())
                        .or_insert_with(|| json!("full"));
                }
                let res = self.server.call("card.get", params)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_propose_card" => {
                let thread_id = self.resolve_thread_for_claims(&arguments, claims);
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
                let project_id = arguments
                    .get("project_id")
                    .and_then(Value::as_str)
                    .or(claims.scope_id.as_deref())
                    .map(str::to_owned);
                let stage = arguments
                    .get("stage")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let action_id = format!("act-{}", self.server.next_id());
                let payload = json!({
                    "project_id": project_id,
                    "title": title,
                    "body": body,
                    "stage": stage,
                });
                let options = vec![
                    ActionCardOption {
                        id: "dispatch".into(),
                        label: "Dispatch".into(),
                        style: Some("primary".into()),
                    },
                    ActionCardOption {
                        id: "dismiss".into(),
                        label: "Dismiss".into(),
                        style: Some("secondary".into()),
                    },
                ];
                let action = PendingAction {
                    id: action_id.clone(),
                    host_id: "local".into(),
                    kind: "card_proposal".into(),
                    status: PendingActionStatus::Open,
                    thread_id: thread_id.clone(),
                    message_id: None,
                    bot_id: claims.bot_id.clone(),
                    scope_id: project_id.clone(),
                    resource_ref: None,
                    acp_session_id: None,
                    source_trust: caller_trust,
                    title: format!("Proposal: {title}"),
                    payload: payload.clone(),
                    expires_at: None,
                    created_at: now_ms,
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
                                sender_id: claims
                                    .bot_id
                                    .clone()
                                    .unwrap_or_else(|| "system".to_owned()),
                                profile_id: None,
                                parts: vec![ChatContentPart::ActionCard(ActionCard {
                                    action_id: action_id.clone(),
                                    kind: "card_proposal".into(),
                                    title: format!("Proposal: {title}"),
                                    body,
                                    status: "open".into(),
                                    options,
                                    resource_ref: None,
                                    payload,
                                })],
                                status: ChatMessageStatus::Completed,
                                created_at: now_ms,
                                updated_at: now_ms,
                            };
                            let (inserted, _) = db.append_chat_message(&msg)?;
                            let mut act = action;
                            act.message_id = Some(inserted.id.clone());
                            db.save_pending_action(&act)?;
                            Ok((inserted, act))
                        })?;
                self.server.emit_chat_delta(&thread_id, &saved_msg);
                self.server.emit("chat", None);
                Ok(McpToolCallResult::json(json!({
                    "action": saved_action,
                    "message_id": saved_msg.id,
                })))
            }
            "canban_dispatch_card" => {
                let res = self.server.call("card.create", arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_update_card" => {
                let res = self.server.call("card.update", arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_deliver_card" => {
                let res = self.server.call("review.deliver", arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_batch_report" => {
                let res = self.server.call("batch.report", arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_get_diff" => {
                let res = self.server.call("git.diff", arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_resolve_permission" => {
                let res = self.server.resolve_action_rpc(arguments)?;
                Ok(McpToolCallResult::json(res))
            }
            "canban_list_hosts" => {
                let cfg = self.server.config();
                Ok(McpToolCallResult::json(json!({
                    "server_id": self.server.identity,
                    "primary_host_id": cfg.primary_host_id,
                    "is_primary": cfg.primary_host_id.is_none(),
                })))
            }
            "canban_remote_call" => {
                const REMOTE_CALL_ALLOWLIST: &[&str] = &[
                    "app.state",
                    "project.list",
                    "project.get",
                    "card.list",
                    "card.get",
                    "card.create",
                    "card.update",
                    "card.move",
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
                    "chat.send",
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
                let _params = arguments
                    .get("params")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if host_id.trim().is_empty()
                    || host_id == "local"
                    || host_id == self.server.identity
                {
                    bail!(
                        "canban_remote_call cannot target the local host; use the domain-governed local MCP tools instead"
                    );
                }
                if !REMOTE_CALL_ALLOWLIST.contains(&method) {
                    bail!("Method '{method}' is not permitted via canban_remote_call");
                }
                bail!(
                    "Remote peer forwarding to host '{host_id}' requires an active paired peer connection"
                )
            }
            other => bail!("Unsupported MCP tool: {other}"),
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
        self.execute_tool_inner(&tool.name, arguments, claims, false)
    }

    fn on_approval_required(
        &mut self,
        tool: &McpToolSpec,
        arguments: Value,
        claims: &McpTokenClaims,
        reason: &str,
    ) -> Result<Option<McpToolCallResult>> {
        let now_ms = self.server.now_ms();
        let thread_id = self.resolve_thread_for_claims(&arguments, claims);
        let action_id = format!("act-{}", self.server.next_id());
        let source_trust = mcp_trust_to_bot(claims.source_trust);
        let resource_ref = claims.resource_ref.as_ref().map(|r| ResourceRef {
            kind: r.kind.clone(),
            id: r.id.clone(),
            scope_id: r.scope_id.clone(),
        });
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
            title: format!("Approve tool '{}'", tool.name),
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
                        parts: vec![ChatContentPart::ActionCard(ActionCard {
                            action_id: action_id.clone(),
                            kind: "mcp_approval".into(),
                            title: format!("Approve tool '{}'", tool.name),
                            body: reason.to_owned(),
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
        self.server.emit("chat", None);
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
            .map(|bot| convert_policy(&bot.permission_policy))
            .unwrap_or_else(McpPermissionPolicy::conservative_default);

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
        let res = executor.execute_tool_inner(tool_name, arguments, &claims, true)?;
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
    pub(crate) fn deliver_routed_bot_message(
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
                            pinned: bot.is_chief(),
                            last_message_at: now_ms,
                            last_sequence: 0,
                            archived: false,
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
                    caller_msg.parts.push(ChatContentPart::Subagent {
                        id: format!("delegate-{}", inserted.id),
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
        self.emit("chat", None);

        // Automatically wake the target Bot's ACP turn while preserving `propagated_trust` taint.
        let mut assistant_message_id: Option<String> = None;
        let mut wakeup_error: Option<String> = None;
        if let Some(server_arc) = self.self_weak.get().and_then(std::sync::Weak::upgrade) {
            let turn_req = crate::acp_runtime::AcpTurnRequest {
                thread_id: thread_id.clone(),
                prompt_text: text.to_owned(),
                prompt_blocks: Vec::new(),
                bot_id: Some(resolved_target_id.clone()),
                profile_id: None,
                cwd: None,
                source_trust: propagated_trust,
                force_new_context: false,
                extra_system_prompt: None,
            };
            match server_arc.spawn_acp_turn_with_delegation(
                turn_req,
                delegation_hook.clone(),
                next_delegation_chain,
            ) {
                Ok(Some(aid)) => {
                    assistant_message_id = Some(aid);
                }
                Ok(None) => {
                    let msg = "ACP runtime unavailable".to_owned();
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
            let msg = "ACP server handle unavailable".to_owned();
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
