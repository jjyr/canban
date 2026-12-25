//! Scoped MCP (Model Context Protocol) JSON-RPC 2.0 protocol types, toolset registry,
//! token claims/verification, and permission evaluation for Canban.
//!
//! This is a pure leaf crate with zero dependency on `canban-types`, `canban-kanban`,
//! or `canban-workspaces`.

pub mod display;
pub mod policy;
pub mod protocol;
pub mod registry;
pub mod token;

pub use display::humanize_mcp_tool_name;
pub use policy::{
    McpCapabilityDomain, McpPermissionMode, McpPermissionPolicy, McpResourceRef, McpSourceTrust,
    PermissionDecision, PermissionEvaluator, propagate_source_trust,
};
pub use protocol::{
    ERR_APPROVAL_REQUIRED, ERR_FORBIDDEN, ERR_INTERNAL_ERROR, ERR_INVALID_PARAMS,
    ERR_INVALID_REQUEST, ERR_METHOD_NOT_FOUND, ERR_PARSE_ERROR, ERR_TOOL_NOT_FOUND,
    ERR_UNAUTHORIZED, JSONRPC_VERSION, JsonRpcError, JsonRpcId, JsonRpcRequest, JsonRpcResponse,
    MCP_PROTOCOL_VERSION, McpContentItem, McpDispatcher, McpImplementationInfo,
    McpInitializeParams, McpInitializeResult, McpServerCapabilities, McpToolCallParams,
    McpToolCallResult, McpToolDescriptor, McpToolExecutor, McpToolsCapability, McpToolsListResult,
    ToolAnnotations, parse_request, serialize_response,
};
pub use registry::{McpToolSpec, ToolsetRegistry};
pub use token::{
    McpActorKind, McpTokenClaims, McpTokenStore, TokenVerifyError, constant_time_eq, hash_token,
    verify_token_hash,
};
