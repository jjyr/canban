//! Agent Client Protocol (ACP) JSON-RPC 2.0 stdio client, transport traits, and backend launchers.
//!
//! [`AcpStdioClient`] is generic over `AsyncRead` and `AsyncWrite` so production subprocesses
//! and deterministic simulation (`tokio::io::duplex`) execute the exact same wire framing,
//! partial-line buffering, request/response correlation, and interleaved event routing.

pub mod codex_app_server;
mod jsonl_transport;
pub mod launch;
pub mod normalize;
pub mod normalize_acp_v1;
pub mod normalize_agy;
pub mod pi_rpc;
pub mod protocol;
pub mod skills;
pub mod stdio;
pub mod token_usage;
pub mod transport;

pub use codex_app_server::CodexAppServerSession;
pub use pi_rpc::PiRpcSession;

pub use launch::{
    AcpBackendKind, AcpLaunchConfig, AcpProcessTransport, McpBridgeConfig, STRIPPED_ACP_ENV_KEYS,
    SpawnedAcpSession,
};
pub use normalize::{
    AcpNormalizedEvent, AgentRunControlAction, AgentRunOrigin, AgentRunStatus, ChildTranscriptItem,
    ChildTranscriptPage, NormalizeContext, SubagentVisibilityTier, SwarmPlanStep, SwarmStatus,
    UnsupportedCapabilityError, extract_parent_correlation, extract_permission_parent_correlation,
    is_subagent_tool_name, is_unsupported_capability, normalize_session_update,
};
pub use normalize_agy::{canonical_agy_swarm_tool_name, is_agy_swarm_tool_name};
pub use protocol::{
    ACP_PROTOCOL_VERSION, AcpAgentCapabilities, AcpAvailableCommand, AcpClientCapabilities,
    AcpContentBlock, AcpEvent, AcpExecutionMode, AcpImplementationInfo, AcpInitializeParams,
    AcpInitializeResult, AcpJsonRpcError, AcpJsonRpcId, AcpMcpServerConfig, AcpMcpServerEnv,
    AcpModeOption, AcpModelOption, AcpPermissionOption, AcpPermissionOutcome, AcpPermissionRequest,
    AcpPermissionRequestParams, AcpPermissionResponse, AcpPromptBlock, AcpSessionCancelParams,
    AcpSessionLoadParams, AcpSessionLoadResult, AcpSessionNewParams, AcpSessionNewResult,
    AcpSessionPromptParams, AcpSessionPromptResult, AcpSessionSetModeParams,
    AcpSessionSetModelParams, AcpSessionSteerParams, AcpSessionSteerResult, AcpSessionUpdateParams,
    AcpStopReason, AgySessionMode, CodexApprovalPolicy, JSONRPC_VERSION, ModeResolution,
    PermissionResponder, is_acp_cancel_error, is_acp_invalid_params, is_acp_method_not_found,
    normalize_capabilities_for_backend, normalize_reasoning_effort,
    parse_available_commands_update, resolve_backend_mode, resolve_backend_mode_id,
    resolve_backend_model_id, split_model_effort_suffix, supported_efforts_for_model,
};
pub use skills::{AcpSkillDiscovery, MAX_PROJECT_SKILLS, discover_project_skills};
pub use stdio::AcpStdioClient;
pub use token_usage::{
    encode_canonical_token_usage, is_additive_usage_key, parse_usage_update_turn_usage,
    parse_wire_context_usage, parse_wire_token_usage,
};
pub use transport::{AgentTransport, BoxFuture, StructuredSession};
