//! Deterministic MCP bridge fake driving real [`canban_mcp::McpDispatcher`],
//! [`canban_mcp::PermissionEvaluator`], [`canban_mcp::McpTokenStore`], and
//! [`canban_mcp::McpTokenClaims`] for DST scenarios.
use std::{collections::BTreeMap, sync::Arc};

use anyhow::Result;
use canban_mcp::{
    ERR_UNAUTHORIZED, JsonRpcId, JsonRpcRequest, JsonRpcResponse, McpCapabilityDomain,
    McpDispatcher, McpImplementationInfo, McpPermissionPolicy, McpSourceTrust, McpTokenClaims,
    McpTokenStore, McpToolCallResult, McpToolExecutor, McpToolSpec, ToolsetRegistry, parse_request,
    propagate_source_trust,
};
use canban_types::{Clock, Failpoints, IdGen};
use serde_json::{Value, json};

/// Failpoint: force an internal tool execution failure inside [`SimMcpBridge`].
pub const FP_MCP_TOOL_EXEC_ERROR: &str = "mcp.tool_exec_error";

/// Recorded authorized MCP tool call observed by [`SimMcpBridge`].
#[derive(Clone, Debug, PartialEq)]
pub struct SimMcpRecordedCall {
    pub tool_name: String,
    pub toolset: String,
    pub domain: McpCapabilityDomain,
    pub arguments: Value,
    pub claims: McpTokenClaims,
    pub timestamp_ms: u64,
}

/// Recorded approval-required MCP tool call intercepted by [`PermissionEvaluator`].
#[derive(Clone, Debug, PartialEq)]
pub struct SimMcpApprovalRecord {
    pub action_id: String,
    pub tool_name: String,
    pub toolset: String,
    pub domain: McpCapabilityDomain,
    pub arguments: Value,
    pub claims: McpTokenClaims,
    pub reason: String,
    pub timestamp_ms: u64,
}

type ToolHandler =
    Box<dyn FnMut(&McpToolSpec, Value, &McpTokenClaims) -> Result<McpToolCallResult> + Send>;

struct SimMcpExecutor {
    clock: Arc<dyn Clock>,
    id_gen: Arc<dyn IdGen>,
    failpoints: Arc<Failpoints>,
    handlers: BTreeMap<String, ToolHandler>,
    recorded_calls: Vec<SimMcpRecordedCall>,
    pending_approvals: Vec<SimMcpApprovalRecord>,
    structured_approval_receipts: bool,
}

impl SimMcpExecutor {
    fn new(clock: Arc<dyn Clock>, id_gen: Arc<dyn IdGen>, failpoints: Arc<Failpoints>) -> Self {
        Self {
            clock,
            id_gen,
            failpoints,
            handlers: BTreeMap::new(),
            recorded_calls: Vec::new(),
            pending_approvals: Vec::new(),
            structured_approval_receipts: false,
        }
    }
}

impl McpToolExecutor for SimMcpExecutor {
    fn execute(
        &mut self,
        tool: &McpToolSpec,
        arguments: Value,
        claims: &McpTokenClaims,
    ) -> Result<McpToolCallResult> {
        if let Err(msg) = self.failpoints.check(FP_MCP_TOOL_EXEC_ERROR) {
            anyhow::bail!("failpoint[{FP_MCP_TOOL_EXEC_ERROR}]: {msg}");
        }
        let timestamp_ms = self.clock.now_ms();
        self.recorded_calls.push(SimMcpRecordedCall {
            tool_name: tool.name.clone(),
            toolset: tool.toolset.clone(),
            domain: tool.domain,
            arguments: arguments.clone(),
            claims: claims.clone(),
            timestamp_ms,
        });
        if let Some(handler) = self.handlers.get_mut(&tool.name) {
            return handler(tool, arguments, claims);
        }
        Ok(McpToolCallResult::json(json!({
            "ok": true,
            "tool": tool.name,
            "toolset": tool.toolset,
            "bot_id": claims.bot_id,
            "source_trust": claims.source_trust,
            "arguments": arguments,
            "timestamp_ms": timestamp_ms,
        })))
    }

    fn on_approval_required(
        &mut self,
        tool: &McpToolSpec,
        arguments: Value,
        claims: &McpTokenClaims,
        reason: &str,
    ) -> Result<Option<McpToolCallResult>> {
        let action_id = format!("sim-mcp-act-{}", self.id_gen.next_id());
        let timestamp_ms = self.clock.now_ms();
        self.pending_approvals.push(SimMcpApprovalRecord {
            action_id: action_id.clone(),
            tool_name: tool.name.clone(),
            toolset: tool.toolset.clone(),
            domain: tool.domain,
            arguments: arguments.clone(),
            claims: claims.clone(),
            reason: reason.to_owned(),
            timestamp_ms,
        });
        if self.structured_approval_receipts {
            Ok(Some(McpToolCallResult::json(json!({
                "status": "pending_approval",
                "action_id": action_id,
                "tool": tool.name,
                "reason": reason,
                "source_trust": claims.source_trust,
            }))))
        } else {
            Ok(None)
        }
    }
}

/// Builds the default Canban MCP [`ToolsetRegistry`] matching the Option C toolset matrix.
pub fn default_canban_toolset_registry() -> ToolsetRegistry {
    let mut registry = ToolsetRegistry::new();
    let specs = [
        McpToolSpec {
            name: "read_memory".to_owned(),
            toolset: "core".to_owned(),
            domain: McpCapabilityDomain::Read,
            description: "Read the current Bot's persistent memory.".to_owned(),
            input_schema: json!({ "type": "object", "properties": {} }),
            high_risk_write: false,
            annotations: None,
        },
        McpToolSpec {
            name: "update_memory".to_owned(),
            toolset: "core".to_owned(),
            domain: McpCapabilityDomain::Memory,
            description: "Update the current Bot's persistent memory.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": { "content": { "type": "string" } },
                "required": ["content"]
            }),
            high_risk_write: false,
            annotations: None,
        },
        McpToolSpec {
            name: "post_message".to_owned(),
            toolset: "core".to_owned(),
            domain: McpCapabilityDomain::Dispatch,
            description: "Post a message into a Bot chat thread.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": { "thread_id": { "type": "string" }, "body": { "type": "string" } },
                "required": ["thread_id", "body"]
            }),
            high_risk_write: false,
            annotations: None,
        },
        McpToolSpec {
            name: "ask_user".to_owned(),
            toolset: "core".to_owned(),
            domain: McpCapabilityDomain::Decision,
            description: "Create a PendingAction asking the user for a decision.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": { "title": { "type": "string" }, "message": { "type": "string" } },
                "required": ["title", "message"]
            }),
            high_risk_write: false,
            annotations: None,
        },
        McpToolSpec {
            name: "list_needs_you".to_owned(),
            toolset: "core".to_owned(),
            domain: McpCapabilityDomain::Read,
            description: "List open PendingActions awaiting user attention.".to_owned(),
            input_schema: json!({ "type": "object", "properties": {} }),
            high_risk_write: false,
            annotations: None,
        },
        McpToolSpec {
            name: "route_to_bot".to_owned(),
            toolset: "bot_routing".to_owned(),
            domain: McpCapabilityDomain::Dispatch,
            description: "Route a message or task to another Bot (propagating source_trust)."
                .to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": { "bot_slug": { "type": "string" }, "message": { "type": "string" } },
                "required": ["bot_slug", "message"]
            }),
            high_risk_write: true,
            annotations: None,
        },
        McpToolSpec {
            name: "list_projects".to_owned(),
            toolset: "kanban".to_owned(),
            domain: McpCapabilityDomain::Read,
            description: "List projects visible to this Bot.".to_owned(),
            input_schema: json!({ "type": "object", "properties": {} }),
            high_risk_write: false,
            annotations: None,
        },
        McpToolSpec {
            name: "list_cards".to_owned(),
            toolset: "kanban".to_owned(),
            domain: McpCapabilityDomain::Read,
            description: "List cards in a project.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": { "project_id": { "type": "string" } }
            }),
            high_risk_write: false,
            annotations: None,
        },
        McpToolSpec {
            name: "propose_card".to_owned(),
            toolset: "kanban".to_owned(),
            domain: McpCapabilityDomain::Dispatch,
            description: "Propose a new Card for user approval or dispatch.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "title": { "type": "string" }
                },
                "required": ["project_id", "title"]
            }),
            high_risk_write: false,
            annotations: None,
        },
        McpToolSpec {
            name: "dispatch_card".to_owned(),
            toolset: "kanban".to_owned(),
            domain: McpCapabilityDomain::Dispatch,
            description: "Create and dispatch a Card into the Kanban workflow.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "title": { "type": "string" }
                },
                "required": ["project_id", "title"]
            }),
            high_risk_write: true,
            annotations: None,
        },
        McpToolSpec {
            name: "approve_gate".to_owned(),
            toolset: "workflow".to_owned(),
            domain: McpCapabilityDomain::Decision,
            description: "Approve a workflow review gate.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": { "card_id": { "type": "string" } },
                "required": ["card_id"]
            }),
            high_risk_write: true,
            annotations: None,
        },
        McpToolSpec {
            name: "workflow_apply".to_owned(),
            toolset: "workflow".to_owned(),
            domain: McpCapabilityDomain::Config,
            description: "Apply a compiled workflow YAML update.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": { "yaml": { "type": "string" } },
                "required": ["yaml"]
            }),
            high_risk_write: true,
            annotations: None,
        },
        McpToolSpec {
            name: "cross_host_call".to_owned(),
            toolset: "cross_host".to_owned(),
            domain: McpCapabilityDomain::Dispatch,
            description: "Forward a scoped RPC to an explicitly paired remote canband peer."
                .to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "host_id": { "type": "string" },
                    "method": { "type": "string" },
                    "request_key": { "type": "string" }
                },
                "required": ["host_id", "method", "request_key"]
            }),
            high_risk_write: true,
            annotations: None,
        },
    ];
    let _ = registry.register_many(specs);
    registry
}

/// Deterministic in-process MCP bridge driving real [`McpDispatcher`], [`McpTokenStore`],
/// and [`canban_mcp::PermissionEvaluator`] with injected [`Clock`], [`IdGen`], and [`Failpoints`].
pub struct SimMcpBridge {
    clock: Arc<dyn Clock>,
    id_gen: Arc<dyn IdGen>,
    token_store: McpTokenStore,
    dispatcher: McpDispatcher,
    policies: BTreeMap<String, McpPermissionPolicy>,
    default_policy: McpPermissionPolicy,
    executor: SimMcpExecutor,
    next_rpc_id: i64,
}

impl SimMcpBridge {
    pub fn new(clock: Arc<dyn Clock>, id_gen: Arc<dyn IdGen>, failpoints: Arc<Failpoints>) -> Self {
        Self::with_registry(clock, id_gen, failpoints, default_canban_toolset_registry())
    }

    pub fn with_registry(
        clock: Arc<dyn Clock>,
        id_gen: Arc<dyn IdGen>,
        failpoints: Arc<Failpoints>,
        registry: ToolsetRegistry,
    ) -> Self {
        let dispatcher = McpDispatcher::new(
            McpImplementationInfo {
                name: "canban-sim-mcp".to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
            },
            registry,
        );
        let executor = SimMcpExecutor::new(Arc::clone(&clock), Arc::clone(&id_gen), failpoints);
        Self {
            clock,
            id_gen,
            token_store: McpTokenStore::new(),
            dispatcher,
            policies: BTreeMap::new(),
            default_policy: McpPermissionPolicy::conservative_default(),
            executor,
            next_rpc_id: 1,
        }
    }

    pub fn set_default_policy(&mut self, policy: McpPermissionPolicy) {
        self.default_policy = policy;
    }

    pub fn set_bot_policy(&mut self, bot_id: impl Into<String>, policy: McpPermissionPolicy) {
        self.policies.insert(bot_id.into(), policy);
    }

    pub fn set_structured_approval_receipts(&mut self, enabled: bool) {
        self.executor.structured_approval_receipts = enabled;
    }

    /// Registers a custom deterministic handler for `tool_name`.
    pub fn register_handler<F>(&mut self, tool_name: impl Into<String>, handler: F)
    where
        F: FnMut(&McpToolSpec, Value, &McpTokenClaims) -> Result<McpToolCallResult>
            + Send
            + 'static,
    {
        self.executor
            .handlers
            .insert(tool_name.into(), Box::new(handler));
    }

    /// Issues a deterministic scoped MCP token, storing only its SHA-256 digest in [`McpTokenStore`].
    pub fn issue_token(
        &mut self,
        session_id: impl Into<String>,
        claims: McpTokenClaims,
    ) -> Result<String> {
        let raw_token = format!("sim-mcp-tok-{}", self.id_gen.next_id());
        self.token_store
            .register_token(&raw_token, session_id, claims)?;
        Ok(raw_token)
    }

    /// Revokes all tokens associated with `session_id`.
    pub fn revoke_session(&mut self, session_id: &str) -> usize {
        self.token_store.revoke_by_session(session_id)
    }

    /// Dispatches a raw JSON-RPC 2.0 wire line authenticated by `raw_token`.
    pub fn dispatch_line(&mut self, raw_token: &str, json_line: &str) -> Option<JsonRpcResponse> {
        let request = match parse_request(json_line) {
            Ok(req) => req,
            Err(err_resp) => return Some(*err_resp),
        };
        self.dispatch_request(raw_token, &request)
    }

    /// Dispatches a parsed [`JsonRpcRequest`] authenticated by `raw_token` at `clock.now_ms()`.
    pub fn dispatch_request(
        &mut self,
        raw_token: &str,
        request: &JsonRpcRequest,
    ) -> Option<JsonRpcResponse> {
        let now_ms = self.clock.now_ms() as i64;
        let claims = match self.token_store.verify(raw_token, now_ms) {
            Ok(claims) => claims.clone(),
            Err(err) => {
                return request.id.clone().map(|id| {
                    JsonRpcResponse::err(Some(id), ERR_UNAUTHORIZED, err.to_string(), None)
                });
            }
        };
        let policy = claims
            .bot_id
            .as_deref()
            .and_then(|bid| self.policies.get(bid))
            .cloned()
            .unwrap_or_else(|| self.default_policy.clone());
        self.dispatcher
            .dispatch(request, &claims, &policy, now_ms, &mut self.executor)
    }

    /// Convenience helper for issuing a `tools/call` JSON-RPC request.
    pub fn call_tool(
        &mut self,
        raw_token: &str,
        tool_name: &str,
        arguments: Value,
    ) -> JsonRpcResponse {
        let id = JsonRpcId::Number(self.next_rpc_id);
        self.next_rpc_id += 1;
        let req = JsonRpcRequest {
            jsonrpc: canban_mcp::JSONRPC_VERSION.to_owned(),
            id: Some(id),
            method: "tools/call".to_owned(),
            params: json!({
                "name": tool_name,
                "arguments": arguments,
            }),
        };
        self.dispatch_request(raw_token, &req)
            .expect("tools/call request with id must produce a JsonRpcResponse")
    }

    /// Propagates `source_trust` taint from a parent MCP session to a downstream routed Bot turn.
    pub fn propagate_route_trust(
        &self,
        parent_claims: &McpTokenClaims,
        child_trust: McpSourceTrust,
    ) -> McpSourceTrust {
        propagate_source_trust(parent_claims.source_trust, child_trust)
    }

    pub fn recorded_calls(&self) -> &[SimMcpRecordedCall] {
        &self.executor.recorded_calls
    }

    pub fn pending_approvals(&self) -> &[SimMcpApprovalRecord] {
        &self.executor.pending_approvals
    }

    pub fn token_store(&self) -> &McpTokenStore {
        &self.token_store
    }

    pub fn dispatcher(&self) -> &McpDispatcher {
        &self.dispatcher
    }
}
