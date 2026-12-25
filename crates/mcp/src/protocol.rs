use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    policy::{McpPermissionPolicy, PermissionDecision, PermissionEvaluator},
    registry::{McpToolSpec, ToolsetRegistry},
    token::McpTokenClaims,
};

pub const JSONRPC_VERSION: &str = "2.0";
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

// Standard JSON-RPC 2.0 error codes.
pub const ERR_PARSE_ERROR: i64 = -32700;
pub const ERR_INVALID_REQUEST: i64 = -32600;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_INTERNAL_ERROR: i64 = -32603;

// Application-specific MCP error codes (-32000..-32099).
pub const ERR_UNAUTHORIZED: i64 = -32001;
pub const ERR_FORBIDDEN: i64 = -32003;
pub const ERR_APPROVAL_REQUIRED: i64 = -32004;
pub const ERR_TOOL_NOT_FOUND: i64 = -32005;

/// JSON-RPC 2.0 request/response identifier.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcId {
    Number(i64),
    String(String),
}

/// Incoming JSON-RPC 2.0 request or notification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<JsonRpcId>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// JSON-RPC 2.0 error object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Outgoing JSON-RPC 2.0 response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<JsonRpcId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    pub fn ok(id: JsonRpcId, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: Some(id),
            result: Some(result),
            error: None,
        }
    }

    pub fn err(
        id: Option<JsonRpcId>,
        code: i64,
        message: impl Into<String>,
        data: Option<Value>,
    ) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

/// Client or server implementation metadata exchanged during `initialize`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpImplementationInfo {
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpInitializeParams {
    #[serde(default)]
    pub protocol_version: String,
    #[serde(default)]
    pub capabilities: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_info: Option<McpImplementationInfo>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolsCapability {
    #[serde(default)]
    pub list_changed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<McpToolsCapability>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpInitializeResult {
    pub protocol_version: String,
    pub capabilities: McpServerCapabilities,
    pub server_info: McpImplementationInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// Optional MCP tool behavior hints returned in `tools/list`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
}

/// Wire-format descriptor returned by `tools/list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolDescriptor {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolsListResult {
    pub tools: Vec<McpToolDescriptor>,
}

/// Parameters for `tools/call`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolCallParams {
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

/// Content item inside [`McpToolCallResult`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpContentItem {
    Text { text: String },
}

/// Wire-format result returned by `tools/call`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolCallResult {
    #[serde(default)]
    pub content: Vec<McpContentItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    #[serde(default)]
    pub is_error: bool,
}

impl McpToolCallResult {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![McpContentItem::Text { text: text.into() }],
            structured_content: None,
            is_error: false,
        }
    }

    pub fn json(value: Value) -> Self {
        let text = serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_owned());
        Self {
            content: vec![McpContentItem::Text { text }],
            structured_content: Some(value),
            is_error: false,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![McpContentItem::Text {
                text: message.into(),
            }],
            structured_content: None,
            is_error: true,
        }
    }
}

/// Callback interface implemented by the host orchestrator (`canban-app-server` or `SimMcp`)
/// to execute an authorized MCP tool call or record an approval request.
pub trait McpToolExecutor {
    fn execute(
        &mut self,
        tool: &McpToolSpec,
        arguments: Value,
        claims: &McpTokenClaims,
    ) -> Result<McpToolCallResult>;

    /// Optional hook invoked when [`PermissionEvaluator`] returns [`PermissionDecision::RequireApproval`].
    /// Returning `Some(result)` lets the host return a structured pending-approval payload;
    /// returning `None` emits a JSON-RPC `ERR_APPROVAL_REQUIRED` error.
    fn on_approval_required(
        &mut self,
        _tool: &McpToolSpec,
        _arguments: Value,
        _claims: &McpTokenClaims,
        _reason: &str,
    ) -> Result<Option<McpToolCallResult>> {
        Ok(None)
    }
}

/// Parses a single JSON-RPC 2.0 request line, returning a ready-to-send error response on failure.
pub fn parse_request(line: &str) -> std::result::Result<JsonRpcRequest, Box<JsonRpcResponse>> {
    let req: JsonRpcRequest = serde_json::from_str(line).map_err(|err| {
        Box::new(JsonRpcResponse::err(
            None,
            ERR_PARSE_ERROR,
            format!("parse error: {err}"),
            None,
        ))
    })?;
    if req.jsonrpc != JSONRPC_VERSION {
        return Err(Box::new(JsonRpcResponse::err(
            req.id,
            ERR_INVALID_REQUEST,
            format!("unsupported jsonrpc version '{}'", req.jsonrpc),
            None,
        )));
    }
    if req.method.trim().is_empty() {
        return Err(Box::new(JsonRpcResponse::err(
            req.id,
            ERR_INVALID_REQUEST,
            "missing JSON-RPC method",
            None,
        )));
    }
    Ok(req)
}

/// Serializes a JSON-RPC 2.0 response as a single compact JSON line (without trailing newline).
pub fn serialize_response(response: &JsonRpcResponse) -> Result<String> {
    Ok(serde_json::to_string(response)?)
}

/// Deterministic MCP JSON-RPC 2.0 dispatcher enforcing toolset scoping and [`PermissionEvaluator`].
#[derive(Clone, Debug)]
pub struct McpDispatcher {
    server_info: McpImplementationInfo,
    instructions: Option<String>,
    registry: ToolsetRegistry,
}

impl McpDispatcher {
    pub fn new(server_info: McpImplementationInfo, registry: ToolsetRegistry) -> Self {
        Self {
            server_info,
            instructions: None,
            registry,
        }
    }

    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
        self
    }

    pub fn registry(&self) -> &ToolsetRegistry {
        &self.registry
    }

    pub fn registry_mut(&mut self) -> &mut ToolsetRegistry {
        &mut self.registry
    }

    /// Dispatches a single MCP JSON-RPC 2.0 request or notification.
    ///
    /// Returns `None` for notifications (requests with `id == None`).
    pub fn dispatch(
        &self,
        request: &JsonRpcRequest,
        claims: &McpTokenClaims,
        policy: &McpPermissionPolicy,
        now_ms: i64,
        executor: &mut dyn McpToolExecutor,
    ) -> Option<JsonRpcResponse> {
        let id = match &request.id {
            Some(id) => id.clone(),
            None => {
                // Notifications (such as `notifications/initialized`) never receive a response.
                return None;
            }
        };

        if request.jsonrpc != JSONRPC_VERSION {
            return Some(JsonRpcResponse::err(
                Some(id),
                ERR_INVALID_REQUEST,
                format!("unsupported jsonrpc version '{}'", request.jsonrpc),
                None,
            ));
        }

        if claims.is_expired(now_ms) {
            return Some(JsonRpcResponse::err(
                Some(id),
                ERR_UNAUTHORIZED,
                "MCP token has expired",
                None,
            ));
        }

        match request.method.as_str() {
            "initialize" => {
                let _params: McpInitializeParams = if request.params.is_null() {
                    McpInitializeParams::default()
                } else {
                    match serde_json::from_value(request.params.clone()) {
                        Ok(p) => p,
                        Err(err) => {
                            return Some(JsonRpcResponse::err(
                                Some(id),
                                ERR_INVALID_PARAMS,
                                format!("invalid initialize params: {err}"),
                                None,
                            ));
                        }
                    }
                };
                let result = McpInitializeResult {
                    protocol_version: MCP_PROTOCOL_VERSION.to_owned(),
                    capabilities: McpServerCapabilities {
                        tools: Some(McpToolsCapability {
                            list_changed: false,
                        }),
                    },
                    server_info: self.server_info.clone(),
                    instructions: self.instructions.clone(),
                };
                match serde_json::to_value(result) {
                    Ok(value) => Some(JsonRpcResponse::ok(id, value)),
                    Err(err) => Some(JsonRpcResponse::err(
                        Some(id),
                        ERR_INTERNAL_ERROR,
                        format!("failed to serialize initialize result: {err}"),
                        None,
                    )),
                }
            }
            "ping" => Some(JsonRpcResponse::ok(id, json!({}))),
            "tools/list" => {
                let result = McpToolsListResult {
                    tools: self
                        .registry
                        .descriptors_for_toolsets(&claims.enabled_toolsets),
                };
                match serde_json::to_value(result) {
                    Ok(value) => Some(JsonRpcResponse::ok(id, value)),
                    Err(err) => Some(JsonRpcResponse::err(
                        Some(id),
                        ERR_INTERNAL_ERROR,
                        format!("failed to serialize tools/list result: {err}"),
                        None,
                    )),
                }
            }
            "tools/call" => {
                let params: McpToolCallParams = match serde_json::from_value(request.params.clone())
                {
                    Ok(p) => p,
                    Err(err) => {
                        return Some(JsonRpcResponse::err(
                            Some(id),
                            ERR_INVALID_PARAMS,
                            format!("invalid tools/call params: {err}"),
                            None,
                        ));
                    }
                };

                let Some(tool) = self.registry.get(&params.name) else {
                    return Some(JsonRpcResponse::err(
                        Some(id),
                        ERR_TOOL_NOT_FOUND,
                        format!("unknown MCP tool '{}'", params.name),
                        None,
                    ));
                };

                let arguments = if params.arguments.is_null() {
                    json!({})
                } else {
                    params.arguments
                };

                match PermissionEvaluator::evaluate(claims, policy, tool, now_ms) {
                    PermissionDecision::Allow => match executor.execute(tool, arguments, claims) {
                        Ok(result) => match serde_json::to_value(result) {
                            Ok(value) => Some(JsonRpcResponse::ok(id, value)),
                            Err(err) => Some(JsonRpcResponse::err(
                                Some(id),
                                ERR_INTERNAL_ERROR,
                                format!("failed to serialize tool result: {err}"),
                                None,
                            )),
                        },
                        Err(err) => Some(JsonRpcResponse::err(
                            Some(id),
                            ERR_INTERNAL_ERROR,
                            format!("tool '{}' execution failed: {err}", tool.name),
                            None,
                        )),
                    },
                    PermissionDecision::RequireApproval { reason } => {
                        match executor.on_approval_required(tool, arguments, claims, &reason) {
                            Ok(Some(result)) => match serde_json::to_value(result) {
                                Ok(value) => Some(JsonRpcResponse::ok(id, value)),
                                Err(err) => Some(JsonRpcResponse::err(
                                    Some(id),
                                    ERR_INTERNAL_ERROR,
                                    format!("failed to serialize approval result: {err}"),
                                    None,
                                )),
                            },
                            Ok(None) => Some(JsonRpcResponse::err(
                                Some(id),
                                ERR_APPROVAL_REQUIRED,
                                reason,
                                Some(json!({
                                    "tool": tool.name,
                                    "toolset": tool.toolset,
                                    "domain": tool.domain,
                                    "source_trust": claims.source_trust,
                                })),
                            )),
                            Err(err) => Some(JsonRpcResponse::err(
                                Some(id),
                                ERR_INTERNAL_ERROR,
                                format!("approval handling failed for '{}': {err}", tool.name),
                                None,
                            )),
                        }
                    }
                    PermissionDecision::Deny { reason } => Some(JsonRpcResponse::err(
                        Some(id),
                        ERR_FORBIDDEN,
                        reason,
                        Some(json!({
                            "tool": tool.name,
                            "toolset": tool.toolset,
                        })),
                    )),
                }
            }
            other => Some(JsonRpcResponse::err(
                Some(id),
                ERR_METHOD_NOT_FOUND,
                format!("unknown MCP method '{other}'"),
                None,
            )),
        }
    }
}
