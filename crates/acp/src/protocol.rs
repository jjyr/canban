use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::launch::AcpBackendKind;

pub const JSONRPC_VERSION: &str = "2.0";
pub const ACP_PROTOCOL_VERSION: u32 = 1;

/// JSON-RPC 2.0 identifier used on the ACP wire.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AcpJsonRpcId {
    Number(i64),
    String(String),
}

/// JSON-RPC 2.0 error object on the ACP wire.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpJsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl std::fmt::Display for AcpJsonRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ACP JSON-RPC error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for AcpJsonRpcError {}

/// Returns `true` when `err` represents a standard JSON-RPC cancellation error returned by an
/// ACP backend in response to `session/cancel` (e.g., `-32800` Request Cancelled or `-32000..-32098`
/// with a cancellation/abort/interruption message), rather than a stream-close (`-32099`) or
/// transport/IO failure.
pub fn is_acp_cancel_error(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(rpc_err) = cause.downcast_ref::<AcpJsonRpcError>() {
            if rpc_err.code == -32800 {
                return true;
            }
            if (-32098..=-32000).contains(&rpc_err.code) {
                let lower = rpc_err.message.to_ascii_lowercase();
                if lower.contains("cancel")
                    || lower.contains("abort")
                    || lower.contains("interrupt")
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Returns `true` when `err` indicates a JSON-RPC method/feature is unsupported (`-32601`).
pub fn is_acp_method_not_found(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(rpc_err) = cause.downcast_ref::<AcpJsonRpcError>()
            && rpc_err.code == -32601
        {
            return true;
        }
    }
    false
}

/// Returns `true` when `err` indicates a JSON-RPC invalid-params rejection (`-32602`),
/// such as an unrecognized `modeId` after an upstream backend mode rename.
pub fn is_acp_invalid_params(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(rpc_err) = cause.downcast_ref::<AcpJsonRpcError>()
            && rpc_err.code == -32602
        {
            return true;
        }
    }
    false
}

/// Single environment variable entry passed to an ACP-hosted MCP server child process.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpMcpServerEnv {
    pub name: String,
    pub value: String,
}

impl std::fmt::Debug for AcpMcpServerEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let upper = self.name.to_ascii_uppercase();
        let redacted =
            upper == "CANBAN_MCP_TOKEN" || upper.contains("TOKEN") || upper.contains("SECRET");
        f.debug_struct("AcpMcpServerEnv")
            .field("name", &self.name)
            .field("value", if redacted { &"[REDACTED]" } else { &self.value })
            .finish()
    }
}

/// Stdio MCP server entry passed in ACP `session/new` / `session/load` `mcpServers`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpMcpServerConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<AcpMcpServerEnv>,
}

/// Client or agent implementation metadata exchanged during `initialize`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpImplementationInfo {
    pub name: String,
    pub version: String,
}

/// Capabilities advertised by the ACP client during `initialize`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpClientCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fs: Option<Value>,
    #[serde(default)]
    pub terminal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents: Option<Value>,
}

/// Parameters for ACP `initialize`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpInitializeParams {
    pub protocol_version: u32,
    #[serde(default)]
    pub client_capabilities: AcpClientCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_info: Option<AcpImplementationInfo>,
}

impl Default for AcpInitializeParams {
    fn default() -> Self {
        Self {
            protocol_version: ACP_PROTOCOL_VERSION,
            client_capabilities: AcpClientCapabilities::default(),
            client_info: Some(AcpImplementationInfo {
                name: "canban".to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
            }),
        }
    }
}

/// Result returned by ACP `initialize`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpInitializeResult {
    #[serde(default)]
    pub protocol_version: u32,
    #[serde(default)]
    pub agent_capabilities: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_info: Option<AcpImplementationInfo>,
    #[serde(default)]
    pub auth_methods: Vec<Value>,
}

/// Parameters for ACP `session/new`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionNewParams {
    pub cwd: String,
    #[serde(default)]
    pub mcp_servers: Vec<AcpMcpServerConfig>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

/// Result returned by ACP `session/new`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionNewResult {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modes: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Value>,
}

/// Parameters for ACP `session/load`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionLoadParams {
    pub session_id: String,
    pub cwd: String,
    #[serde(default)]
    pub mcp_servers: Vec<AcpMcpServerConfig>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

/// Result returned by ACP `session/load`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionLoadResult {
    #[serde(default)]
    pub session_id: String,
}

/// Prompt content block sent in ACP `session/prompt`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AcpContentBlock {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    Resource {
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
}

/// Alias for [`AcpContentBlock`] representing structured prompt content blocks sent in `session/prompt`.
pub type AcpPromptBlock = AcpContentBlock;

impl AcpContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn image(mime_type: impl Into<String>, data: impl Into<String>) -> Self {
        Self::Image {
            data: data.into(),
            mime_type: mime_type.into(),
        }
    }
}

/// Parameters for ACP `session/prompt`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionPromptParams {
    pub session_id: String,
    pub prompt: Vec<AcpContentBlock>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

/// Parameters for native in-turn steering (e.g., Codex `turn/steer`) on a live session.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionSteerParams {
    pub session_id: String,
    pub prompt: Vec<AcpContentBlock>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

/// Result of a native in-turn steer request.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionSteerResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

/// Normalized stop reason for an ACP prompt turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpStopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
    Other(String),
}

impl AcpStopReason {
    pub fn from_wire(raw: &str) -> Self {
        match raw {
            "end_turn" => Self::EndTurn,
            "max_tokens" => Self::MaxTokens,
            "max_turn_requests" => Self::MaxTurnRequests,
            "refusal" => Self::Refusal,
            "cancelled" => Self::Cancelled,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// Result returned by ACP `session/prompt`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionPromptResult {
    #[serde(default)]
    pub stop_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

impl AcpSessionPromptResult {
    pub fn parsed_stop_reason(&self) -> AcpStopReason {
        AcpStopReason::from_wire(&self.stop_reason)
    }

    /// Parses the wire `usage` payload into a canonical [`canban_chat::TokenUsage`].
    pub fn token_usage(&self, backend: AcpBackendKind) -> Option<canban_chat::TokenUsage> {
        self.usage
            .as_ref()
            .and_then(|raw| crate::token_usage::parse_wire_token_usage(raw, backend))
    }
}

/// Parameters for ACP `session/cancel` notification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionCancelParams {
    pub session_id: String,
}

/// Parameters for ACP `session/set_model`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionSetModelParams {
    pub session_id: String,
    pub model_id: String,
}

/// Parameters for ACP `session/set_mode`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionSetModeParams {
    pub session_id: String,
    pub mode_id: String,
}

/// Model option advertised by an ACP agent in `session/new`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpModelOption {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        alias = "supported_efforts"
    )]
    pub supported_efforts: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "default_effort"
    )]
    pub default_effort: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        alias = "effort_labels"
    )]
    pub effort_labels: BTreeMap<String, String>,
}

/// Session mode option advertised by an ACP agent in `session/new`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpModeOption {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Abstract cross-backend execution mode for ACP agent sessions.
///
/// Decoupled from reasoning effort (`low | medium | high | xhigh`), this controls how
/// aggressively an ACP backend executes tools and requests user approval.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AcpExecutionMode {
    Strict,
    Balanced,
    #[default]
    Auto,
}

impl AcpExecutionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Balanced => "balanced",
            Self::Auto => "auto",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "strict" | "ask" | "plan" | "review" | "read-only" | "readonly" | "on-request" => {
                Self::Strict
            }
            "balanced" | "default" | "accept-edits" | "edit" | "on-failure" => Self::Balanced,
            "auto" | "yolo" | "bypass" | "full-auto" | "never" => Self::Auto,
            _ => Self::default(),
        }
    }
}

impl std::fmt::Display for AcpExecutionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Normalizes a reasoning effort string to one of Codex/ACP's canonical levels:
/// `"low"`, `"medium"`, `"high"`, or `"xhigh"`.
pub fn normalize_reasoning_effort(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "max" => Some("xhigh"),
        _ => None,
    }
}

fn normalize_mode_token(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c == '_' || c == ' ' { '-' } else { c })
        .collect()
}

/// Exact wire `approvalPolicy` values accepted by Codex (`codex app-server`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CodexApprovalPolicy {
    OnRequest,
    OnFailure,
    Never,
}

impl CodexApprovalPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnRequest => "on-request",
            Self::OnFailure => "on-failure",
            Self::Never => "never",
        }
    }

    pub const fn from_execution_mode(mode: AcpExecutionMode) -> Self {
        match mode {
            AcpExecutionMode::Strict => Self::OnRequest,
            AcpExecutionMode::Balanced => Self::OnFailure,
            AcpExecutionMode::Auto => Self::Never,
        }
    }
}

/// Exact permission mode identifiers accepted by Antigravity (`agy acp`).
///
/// Intentionally excludes `"plan"`, which is a planning-workflow slash-command mode rather
/// than a permission/approval tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AgySessionMode {
    Default,
    AcceptEdits,
    Auto,
}

impl AgySessionMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "accept-edits",
            Self::Auto => "auto",
        }
    }

    pub const fn from_execution_mode(mode: AcpExecutionMode) -> Self {
        match mode {
            AcpExecutionMode::Strict => Self::Default,
            AcpExecutionMode::Balanced => Self::AcceptEdits,
            AcpExecutionMode::Auto => Self::Auto,
        }
    }
}

/// Structured result of resolving an abstract [`AcpExecutionMode`] to a concrete backend mode ID.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModeResolution {
    /// Wire `modeId` to pass to `session/set_mode` (or `None` to skip calling `session/set_mode`).
    pub mode_id: Option<String>,
    /// Diagnostic warning emitted when advertised backend modes drift from the typed mode enum
    /// or fail to match the requested execution mode.
    pub warning: Option<String>,
}

fn format_advertised_modes(available_modes: &[AcpModeOption]) -> String {
    available_modes
        .iter()
        .map(|opt| opt.id.trim())
        .filter(|id| !id.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

fn find_exact_mode_id(available_modes: &[AcpModeOption], expected_id: &str) -> Option<String> {
    let norm_expected = normalize_mode_token(expected_id);
    available_modes.iter().find_map(|opt| {
        let trimmed = opt.id.trim();
        (!trimmed.is_empty() && normalize_mode_token(trimmed) == norm_expected)
            .then(|| trimmed.to_owned())
    })
}

fn match_mode_keywords(available_modes: &[AcpModeOption], keywords: &[&str]) -> Option<String> {
    let candidates: Vec<(&str, String, String)> = available_modes
        .iter()
        .filter_map(|opt| {
            let trimmed_id = opt.id.trim();
            if trimmed_id.is_empty() {
                return None;
            }
            Some((
                trimmed_id,
                normalize_mode_token(trimmed_id),
                normalize_mode_token(&opt.name),
            ))
        })
        .collect();

    for &kw in keywords {
        if let Some((id, _, _)) = candidates
            .iter()
            .find(|(_, norm_id, norm_name)| norm_id == kw || norm_name == kw)
        {
            return Some((*id).to_owned());
        }
        if let Some((id, _, _)) = candidates
            .iter()
            .find(|(_, norm_id, norm_name)| norm_id.contains(kw) || norm_name.contains(kw))
        {
            return Some((*id).to_owned());
        }
    }
    None
}

/// Maps an abstract [`AcpExecutionMode`] to a concrete backend mode identifier with explicit
/// drift diagnostics when a backend's advertised modes do not match the expected typed enum.
///
/// - For [`AcpBackendKind::Codex`], maps exhaustively to [`CodexApprovalPolicy`].
/// - For [`AcpBackendKind::Agy`], maps exhaustively to [`AgySessionMode`] (`"default"`,
///   `"accept-edits"`, `"auto"`). When `available_modes` is non-empty and lacks the expected ID,
///   emits a warning and safely falls back to `"default"` (if advertised) or `None` — never
///   fuzzy-matching workflow modes such as `"plan"`.
/// - For [`AcpBackendKind::Pi`], matches advertised modes against permission keywords (excluding
///   `"plan"`), returning a warning if `available_modes` is non-empty and unmatched.
pub fn resolve_backend_mode(
    backend: AcpBackendKind,
    mode: AcpExecutionMode,
    available_modes: &[AcpModeOption],
) -> ModeResolution {
    match backend {
        AcpBackendKind::Codex => ModeResolution {
            mode_id: Some(
                CodexApprovalPolicy::from_execution_mode(mode)
                    .as_str()
                    .to_owned(),
            ),
            warning: None,
        },
        AcpBackendKind::Agy => {
            let expected = AgySessionMode::from_execution_mode(mode).as_str();
            if available_modes.is_empty() {
                return ModeResolution {
                    mode_id: Some(expected.to_owned()),
                    warning: None,
                };
            }
            if let Some(exact) = find_exact_mode_id(available_modes, expected) {
                return ModeResolution {
                    mode_id: Some(exact),
                    warning: None,
                };
            }
            let advertised = format_advertised_modes(available_modes);
            if let Some(safe_default) =
                find_exact_mode_id(available_modes, AgySessionMode::Default.as_str())
            {
                return ModeResolution {
                    mode_id: Some(safe_default.clone()),
                    warning: Some(format!(
                        "Agy advertised modes [{advertised}] do not contain expected mode '{expected}' for '{mode}'; falling back to '{safe_default}'"
                    )),
                };
            }
            ModeResolution {
                mode_id: None,
                warning: Some(format!(
                    "Agy advertised modes [{advertised}] do not contain expected mode '{expected}' or fallback 'default' for '{mode}'; skipping session/set_mode"
                )),
            }
        }
        AcpBackendKind::Pi => {
            if available_modes.is_empty() {
                return ModeResolution {
                    mode_id: None,
                    warning: None,
                };
            }
            let keywords: &[&str] = match mode {
                AcpExecutionMode::Auto => &["auto", "yolo", "bypass", "full-auto", "code"],
                AcpExecutionMode::Strict => &["ask", "review", "strict", "read-only"],
                AcpExecutionMode::Balanced => &["default", "balanced", "code", "edit"],
            };
            if let Some(matched) = match_mode_keywords(available_modes, keywords) {
                return ModeResolution {
                    mode_id: Some(matched),
                    warning: None,
                };
            }
            let advertised = format_advertised_modes(available_modes);
            ModeResolution {
                mode_id: None,
                warning: Some(format!(
                    "Pi advertised modes [{advertised}] do not match execution mode '{mode}'; skipping session/set_mode"
                )),
            }
        }
    }
}

/// Convenience wrapper around [`resolve_backend_mode`] returning only the resolved wire `modeId`.
pub fn resolve_backend_mode_id(
    backend: AcpBackendKind,
    mode: AcpExecutionMode,
    available_modes: &[AcpModeOption],
) -> Option<String> {
    resolve_backend_mode(backend, mode, available_modes).mode_id
}

/// Splits an effort-suffixed model ID (`-low`, `-medium`, `-high`, `-xhigh`, `-max`, or `/...`)
/// into `(base_family, canonical_effort)`.
pub fn split_model_effort_suffix(model_id: &str) -> Option<(&str, &'static str)> {
    let trimmed = model_id.trim();
    for (suffix, eff) in [
        ("-xhigh", "xhigh"),
        ("/xhigh", "xhigh"),
        ("-medium", "medium"),
        ("/medium", "medium"),
        ("-high", "high"),
        ("/high", "high"),
        ("-low", "low"),
        ("/low", "low"),
        ("-max", "xhigh"),
        ("/max", "xhigh"),
    ] {
        if let Some(base) = trimmed.strip_suffix(suffix)
            && !base.is_empty()
        {
            return Some((base, eff));
        }
    }
    None
}

/// Resolves a UI-level `(base_model, reasoning_effort)` pair to the concrete wire model ID
/// expected by an ACP backend.
///
/// Backends like `agy` expose per-effort model variants (`gemini-4-neon-low`,
/// `gemini-4-neon-high`, etc.), whereas backends like `codex` accept a base model ID plus a
/// separate `effort` field on `turn/start`. This helper recombines `(base_model, effort)` when
/// effort-suffixed siblings are advertised in `available_models`, and strips redundant effort
/// suffixes when the backend expects a clean base model ID.
pub fn resolve_backend_model_id(
    _backend: AcpBackendKind,
    desired_model: Option<&str>,
    desired_effort: Option<&str>,
    available_models: &[AcpModelOption],
) -> Option<String> {
    let raw = desired_model.map(str::trim).filter(|s| !s.is_empty())?;
    let (base, raw_eff) = split_model_effort_suffix(raw)
        .map(|(b, e)| (b, Some(e)))
        .unwrap_or((raw, None));
    let target_eff = desired_effort
        .and_then(normalize_reasoning_effort)
        .or(raw_eff);

    let siblings: Vec<(&str, &'static str)> = available_models
        .iter()
        .filter_map(|m| {
            let id = m.id.trim();
            let (b, e) = split_model_effort_suffix(id)?;
            (b == base).then_some((id, e))
        })
        .collect();

    if !siblings.is_empty() {
        if let Some(eff) = target_eff
            && let Some((concrete_id, _)) = siblings.iter().find(|(_, e)| *e == eff)
        {
            return Some((*concrete_id).to_owned());
        }
        if available_models.iter().any(|m| m.id.trim() == raw) {
            return Some(raw.to_owned());
        }
        if let Some((concrete_id, _)) = siblings.iter().find(|(_, e)| *e == "medium") {
            return Some((*concrete_id).to_owned());
        }
        return Some(siblings[0].0.to_owned());
    }

    if available_models.iter().any(|m| m.id.trim() == base) {
        return Some(base.to_owned());
    }
    Some(raw.to_owned())
}

const EFFORT_TIER_ORDER: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const CODEX_DEFAULT_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh"];

fn normalize_effort_tier(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        _ => None,
    }
}

fn sort_and_dedup_efforts(efforts: Vec<String>) -> Vec<String> {
    let mut normalized: Vec<String> = Vec::with_capacity(efforts.len());
    for raw in efforts {
        let Some(canon) = normalize_effort_tier(&raw) else {
            continue;
        };
        if !normalized.iter().any(|e| e == canon) {
            normalized.push(canon.to_owned());
        }
    }
    normalized.sort_by_key(|eff| {
        EFFORT_TIER_ORDER
            .iter()
            .position(|candidate| candidate == eff)
            .unwrap_or(usize::MAX)
    });
    normalized
}

fn split_raw_effort_suffix(model_id: &str) -> Option<(&str, &'static str)> {
    let trimmed = model_id.trim();
    for (suffix, eff) in [
        ("-xhigh", "xhigh"),
        ("/xhigh", "xhigh"),
        ("-medium", "medium"),
        ("/medium", "medium"),
        ("-high", "high"),
        ("/high", "high"),
        ("-low", "low"),
        ("/low", "low"),
        ("-max", "max"),
        ("/max", "max"),
    ] {
        if let Some(base) = trimmed.strip_suffix(suffix)
            && !base.is_empty()
        {
            return Some((base, eff));
        }
    }
    None
}

fn strip_effort_name_suffix(name: &str, eff: &str) -> String {
    let trimmed = name.trim();
    if let Some(prefix) = trimmed.strip_suffix(')')
        && let Some((base, inner)) = prefix.rsplit_once(" (")
        && inner.trim().eq_ignore_ascii_case(eff)
        && !base.trim().is_empty()
    {
        return base.trim().to_owned();
    }
    if let Some((base, tail)) = trimmed.rsplit_once(' ')
        && tail.trim().eq_ignore_ascii_case(eff)
        && !base.trim().is_empty()
    {
        return base.trim().to_owned();
    }
    trimmed.to_owned()
}

fn is_acp_orchestrator_model_id(model_id: &str) -> bool {
    let lower = model_id.trim().to_ascii_lowercase();
    lower == "orchestrator" || lower.contains("orchestrator")
}

fn is_codex_fake_effort_mode(mode: &AcpModeOption) -> bool {
    normalize_effort_tier(&mode.id).is_some()
        || mode.name.trim().to_ascii_lowercase().starts_with("effort:")
}

/// Normalizes raw ACP agent capabilities for a specific backend:
/// - Collapses multi-variant effort-suffixed model families (`-low`/`-medium`/`-high`/`-xhigh`/`-max`,
///   `/...`) into one base [`AcpModelOption`] with sorted `supported_efforts` and preserved exact
///   `effort_labels`.
/// - For [`AcpBackendKind::Agy`], collapses all `orchestrator` / `gemini-pro-orchestrator*` entries
///   into one unified `orchestrator` option with empty `supported_efforts`, while keeping single
///   fixed-tier models (e.g. `gpt-oss-120b-medium`) standalone with empty `supported_efforts`.
/// - For [`AcpBackendKind::Codex`], preserves per-model `supported_efforts` (defaulting to
///   `["low", "medium", "high", "xhigh"]` when omitted on the wire) and strips fake effort entries
///   from `modes`.
/// - For [`AcpBackendKind::Pi`], only populates `supported_efforts` when advertised on the wire or
///   derived from effort-suffixed siblings.
pub fn normalize_capabilities_for_backend(
    backend: AcpBackendKind,
    caps: &AcpAgentCapabilities,
) -> AcpAgentCapabilities {
    let mut family_efforts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut family_effort_labels: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut family_default_efforts: BTreeMap<String, String> = BTreeMap::new();
    let mut unsuffixed_labels: BTreeMap<String, String> = BTreeMap::new();

    for opt in &caps.models {
        let id = opt.id.trim();
        if id.is_empty() {
            continue;
        }
        if backend == AcpBackendKind::Agy && is_acp_orchestrator_model_id(id) {
            continue;
        }
        let norm_def_eff = opt
            .default_effort
            .as_deref()
            .and_then(normalize_effort_tier)
            .map(str::to_owned);
        if let Some((base, eff)) = split_raw_effort_suffix(id) {
            let entry = family_efforts.entry(base.to_owned()).or_default();
            if !entry.iter().any(|e| e == eff) {
                entry.push(eff.to_owned());
            }
            if !opt.name.trim().is_empty() {
                family_effort_labels
                    .entry(base.to_owned())
                    .or_default()
                    .insert(eff.to_owned(), opt.name.trim().to_owned());
            }
            if let Some(def_eff) = norm_def_eff {
                family_default_efforts
                    .entry(base.to_owned())
                    .or_insert(def_eff);
            }
        } else {
            if !opt.name.trim().is_empty() {
                unsuffixed_labels
                    .entry(id.to_owned())
                    .or_insert_with(|| opt.name.trim().to_owned());
            }
            if let Some(def_eff) = norm_def_eff {
                family_default_efforts.insert(id.to_owned(), def_eff);
            }
            if !opt.effort_labels.is_empty() {
                let map = family_effort_labels.entry(id.to_owned()).or_default();
                for (eff, label) in &opt.effort_labels {
                    if let Some(canon) = normalize_effort_tier(eff) {
                        map.entry(canon.to_owned())
                            .or_insert_with(|| label.trim().to_owned());
                    }
                }
            }
        }
    }

    for list in family_efforts.values_mut() {
        *list = sort_and_dedup_efforts(std::mem::take(list));
    }

    let validate_default_effort =
        |candidate: Option<String>, supported: &[String]| -> Option<String> {
            let cand = candidate.as_deref().and_then(normalize_effort_tier)?;
            if supported.is_empty() {
                return None;
            }
            if supported.iter().any(|s| s == cand) {
                return Some(cand.to_owned());
            }
            if cand == "max" && supported.iter().any(|s| s == "xhigh") {
                return Some("xhigh".to_owned());
            }
            None
        };

    let mut normalized_models = Vec::with_capacity(caps.models.len());
    let mut seen_families = BTreeSet::new();
    let mut seen_orchestrator = false;

    for opt in &caps.models {
        let id = opt.id.trim();
        if id.is_empty() {
            continue;
        }
        if backend == AcpBackendKind::Agy && is_acp_orchestrator_model_id(id) {
            if !seen_orchestrator {
                seen_orchestrator = true;
                normalized_models.push(AcpModelOption {
                    id: "orchestrator".to_owned(),
                    name: "Orchestrator".to_owned(),
                    description: None,
                    supported_efforts: Vec::new(),
                    default_effort: None,
                    effort_labels: BTreeMap::new(),
                });
            }
            continue;
        }

        if let Some((base, eff)) = split_raw_effort_suffix(id) {
            let siblings = family_efforts.get(base).map(Vec::as_slice).unwrap_or(&[]);
            if siblings.len() > 1 {
                if seen_families.insert(base.to_owned()) {
                    let name = unsuffixed_labels
                        .get(base)
                        .cloned()
                        .unwrap_or_else(|| strip_effort_name_suffix(&opt.name, eff));
                    let default_effort =
                        validate_default_effort(family_default_efforts.remove(base), siblings);
                    normalized_models.push(AcpModelOption {
                        id: base.to_owned(),
                        name,
                        description: opt.description.clone(),
                        supported_efforts: siblings.to_vec(),
                        default_effort,
                        effort_labels: family_effort_labels.remove(base).unwrap_or_default(),
                    });
                }
            } else if seen_families.insert(id.to_owned()) {
                normalized_models.push(AcpModelOption {
                    id: id.to_owned(),
                    name: opt.name.trim().to_owned(),
                    description: opt.description.clone(),
                    supported_efforts: Vec::new(),
                    default_effort: None,
                    effort_labels: BTreeMap::new(),
                });
            }
        } else if let Some(siblings) = family_efforts.get(id)
            && siblings.len() > 1
        {
            if seen_families.insert(id.to_owned()) {
                let mut combined = siblings.clone();
                combined.extend(opt.supported_efforts.iter().cloned());
                let supported_efforts = sort_and_dedup_efforts(combined);
                let default_effort = validate_default_effort(
                    opt.default_effort
                        .clone()
                        .or_else(|| family_default_efforts.remove(id)),
                    &supported_efforts,
                );
                normalized_models.push(AcpModelOption {
                    id: id.to_owned(),
                    name: opt.name.trim().to_owned(),
                    description: opt.description.clone(),
                    supported_efforts,
                    default_effort,
                    effort_labels: family_effort_labels
                        .remove(id)
                        .unwrap_or_else(|| opt.effort_labels.clone()),
                });
            }
        } else if seen_families.insert(id.to_owned()) {
            let mut supported_efforts = sort_and_dedup_efforts(opt.supported_efforts.clone());
            if backend == AcpBackendKind::Codex && supported_efforts.is_empty() {
                supported_efforts = CODEX_DEFAULT_EFFORTS
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect();
            }
            let default_effort = validate_default_effort(
                opt.default_effort
                    .clone()
                    .or_else(|| family_default_efforts.remove(id)),
                &supported_efforts,
            );
            let effort_labels = family_effort_labels
                .remove(id)
                .unwrap_or_else(|| opt.effort_labels.clone());
            normalized_models.push(AcpModelOption {
                id: id.to_owned(),
                name: opt.name.trim().to_owned(),
                description: opt.description.clone(),
                supported_efforts,
                default_effort,
                effort_labels,
            });
        }
    }

    let mut current_effort = caps
        .current_effort
        .as_deref()
        .and_then(normalize_effort_tier)
        .map(str::to_owned);
    let mut extracted_model_effort: Option<String> = None;

    let current_model_id = caps.current_model_id.as_deref().and_then(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if backend == AcpBackendKind::Agy && is_acp_orchestrator_model_id(trimmed) {
            return Some("orchestrator".to_owned());
        }
        if let Some((base, eff)) = split_raw_effort_suffix(trimmed)
            && normalized_models.iter().any(|m| m.id == base)
        {
            extracted_model_effort = Some(eff.to_owned());
            return Some(base.to_owned());
        }
        Some(trimmed.to_owned())
    });

    if current_effort.is_none() {
        current_effort = extracted_model_effort;
    }

    let (modes, current_mode_id) = if backend == AcpBackendKind::Codex {
        let legacy_mode_effort = caps
            .current_mode_id
            .as_deref()
            .and_then(normalize_effort_tier)
            .map(str::to_owned);
        if current_effort.is_none() {
            current_effort = legacy_mode_effort;
        }
        let filtered: Vec<AcpModeOption> = caps
            .modes
            .iter()
            .filter(|m| !is_codex_fake_effort_mode(m))
            .cloned()
            .collect();
        let current_mode = caps
            .current_mode_id
            .clone()
            .filter(|id| normalize_effort_tier(id).is_none());
        (filtered, current_mode)
    } else {
        (caps.modes.clone(), caps.current_mode_id.clone())
    };

    if backend == AcpBackendKind::Agy
        && current_model_id
            .as_deref()
            .is_some_and(is_acp_orchestrator_model_id)
    {
        current_effort = None;
    } else if let Some(cur_id) = current_model_id.as_deref()
        && let Some(matched) = normalized_models
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(cur_id))
    {
        if matched.supported_efforts.is_empty() {
            current_effort = None;
        } else {
            current_effort = validate_default_effort(current_effort, &matched.supported_efforts)
                .or_else(|| matched.default_effort.clone());
        }
    }

    AcpAgentCapabilities {
        models: normalized_models,
        current_model_id,
        current_effort,
        modes,
        current_mode_id,
        supports_image: caps.supports_image,
        supports_load: caps.supports_load,
    }
}

/// Returns the sorted reasoning effort tiers supported by `model_id` on `backend`, working on
/// either raw or already-normalized `available_models`.
///
/// Returns an empty `Vec` for `orchestrator`, fixed-tier models (e.g. `gpt-oss-120b-medium`),
/// or models/backends that do not advertise reasoning effort support.
pub fn supported_efforts_for_model(
    backend: AcpBackendKind,
    model_id: Option<&str>,
    available_models: &[AcpModelOption],
) -> Vec<String> {
    let normalized = normalize_capabilities_for_backend(
        backend,
        &AcpAgentCapabilities {
            models: available_models.to_vec(),
            ..AcpAgentCapabilities::default()
        },
    );

    let Some(raw) = model_id.map(str::trim).filter(|s| !s.is_empty()) else {
        if backend == AcpBackendKind::Codex {
            return CODEX_DEFAULT_EFFORTS
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
        }
        return Vec::new();
    };

    if backend == AcpBackendKind::Agy && is_acp_orchestrator_model_id(raw) {
        return Vec::new();
    }

    if let Some(opt) = normalized.models.iter().find(|m| m.id == raw) {
        return opt.supported_efforts.clone();
    }

    if let Some((base, _)) = split_raw_effort_suffix(raw) {
        if let Some(opt) = normalized.models.iter().find(|m| m.id == base) {
            return opt.supported_efforts.clone();
        }
        return Vec::new();
    }

    if backend == AcpBackendKind::Codex {
        return CODEX_DEFAULT_EFFORTS
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
    }

    Vec::new()
}

/// Normalized ACP agent capabilities extracted from `initialize` and `session/new`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpAgentCapabilities {
    #[serde(default)]
    pub models: Vec<AcpModelOption>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "current_model_id"
    )]
    pub current_model_id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "current_effort"
    )]
    pub current_effort: Option<String>,
    #[serde(default)]
    pub modes: Vec<AcpModeOption>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "current_mode_id"
    )]
    pub current_mode_id: Option<String>,
    #[serde(default, alias = "supports_image")]
    pub supports_image: bool,
    #[serde(default, alias = "supports_load")]
    pub supports_load: bool,
}

impl AcpAgentCapabilities {
    /// Extracts normalized capabilities from an ACP `initialize` result and optional `session/new` result.
    pub fn from_handshake(
        init: &AcpInitializeResult,
        session_new: Option<&AcpSessionNewResult>,
    ) -> Self {
        let supports_load = init
            .agent_capabilities
            .get("loadSession")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let supports_image = init
            .agent_capabilities
            .get("promptCapabilities")
            .and_then(|p| p.get("image"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let (models, current_model_id, current_effort) = session_new
            .and_then(|s| s.models.as_ref())
            .map(parse_models_value)
            .unwrap_or_default();
        let (modes, current_mode_id) = session_new
            .and_then(|s| s.modes.as_ref())
            .map(parse_modes_value)
            .unwrap_or_default();

        Self {
            models,
            current_model_id,
            current_effort,
            modes,
            current_mode_id,
            supports_image,
            supports_load,
        }
    }
}

fn parse_supported_efforts_field(item: &Value) -> Vec<String> {
    let arr = item
        .get("supportedReasoningEfforts")
        .or_else(|| item.get("supported_reasoning_levels"))
        .or_else(|| item.get("supported_efforts"))
        .or_else(|| item.get("supportedEfforts"))
        .and_then(Value::as_array);
    let Some(entries) = arr else {
        return Vec::new();
    };
    let raw: Vec<String> = entries
        .iter()
        .filter_map(|entry| {
            entry
                .as_str()
                .or_else(|| entry.get("reasoningEffort").and_then(Value::as_str))
                .or_else(|| entry.get("reasoning_effort").and_then(Value::as_str))
                .or_else(|| entry.get("effort").and_then(Value::as_str))
                .or_else(|| entry.get("id").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .collect();
    sort_and_dedup_efforts(raw)
}

fn parse_effort_labels_field(item: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(obj) = item
        .get("effortLabels")
        .or_else(|| item.get("effort_labels"))
        .and_then(Value::as_object)
    else {
        return out;
    };
    for (k, v) in obj {
        if let Some(canon) = normalize_effort_tier(k)
            && let Some(label) = v.as_str().map(str::trim).filter(|s| !s.is_empty())
        {
            out.insert(canon.to_owned(), label.to_owned());
        }
    }
    out
}

fn parse_models_value(val: &Value) -> (Vec<AcpModelOption>, Option<String>, Option<String>) {
    let current = val
        .get("currentModelId")
        .or_else(|| val.get("current_model_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let current_effort = val
        .get("currentReasoningEffort")
        .or_else(|| val.get("current_reasoning_effort"))
        .or_else(|| val.get("currentEffort"))
        .or_else(|| val.get("current_effort"))
        .and_then(Value::as_str)
        .and_then(normalize_effort_tier)
        .map(str::to_owned);
    let arr = val
        .get("availableModels")
        .or_else(|| val.get("available_models"))
        .or_else(|| val.get("models"))
        .and_then(Value::as_array)
        .or_else(|| val.as_array());
    let models = arr
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        return Some(AcpModelOption {
                            id: s.to_owned(),
                            name: s.to_owned(),
                            description: None,
                            supported_efforts: Vec::new(),
                            default_effort: None,
                            effort_labels: BTreeMap::new(),
                        });
                    }
                    let id = item
                        .get("modelId")
                        .or_else(|| item.get("model_id"))
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?
                        .to_owned();
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&id)
                        .to_owned();
                    let description = item
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let supported_efforts = parse_supported_efforts_field(item);
                    let default_effort = item
                        .get("defaultReasoningEffort")
                        .or_else(|| item.get("default_reasoning_effort"))
                        .or_else(|| item.get("default_reasoning_level"))
                        .or_else(|| item.get("defaultReasoningLevel"))
                        .or_else(|| item.get("defaultEffort"))
                        .or_else(|| item.get("default_effort"))
                        .and_then(Value::as_str)
                        .and_then(normalize_effort_tier)
                        .map(str::to_owned);
                    let effort_labels = parse_effort_labels_field(item);
                    Some(AcpModelOption {
                        id,
                        name,
                        description,
                        supported_efforts,
                        default_effort,
                        effort_labels,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    (models, current, current_effort)
}

fn parse_modes_value(val: &Value) -> (Vec<AcpModeOption>, Option<String>) {
    let current = val
        .get("currentModeId")
        .or_else(|| val.get("current_mode_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let arr = val
        .get("availableModes")
        .or_else(|| val.get("available_modes"))
        .or_else(|| val.get("modes"))
        .and_then(Value::as_array)
        .or_else(|| val.as_array());
    let modes = arr
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        return Some(AcpModeOption {
                            id: s.to_owned(),
                            name: s.to_owned(),
                            description: None,
                        });
                    }
                    let id = item
                        .get("id")
                        .or_else(|| item.get("modeId"))
                        .or_else(|| item.get("mode_id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?
                        .to_owned();
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&id)
                        .to_owned();
                    let description = item
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    Some(AcpModeOption {
                        id,
                        name,
                        description,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    (modes, current)
}

/// Slash command or skill advertised by an ACP agent via `available_commands_update`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpAvailableCommand {
    /// Command or skill name without a leading `/` (e.g. `"plan"`, `"compact"`, `"dst"`).
    pub name: String,
    /// Short human-readable description.
    #[serde(default)]
    pub description: String,
    /// Optional argument placeholder hint (from ACP `input.hint`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_hint: Option<String>,
    /// Optional category (`"command"` or `"skill"`) when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Optional origin scope (`"project"` or `"global"`) when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

const MAX_AVAILABLE_COMMANDS: usize = 500;

/// Parses an ACP `session/update` payload when `sessionUpdate == "available_commands_update"`.
///
/// Supports both camelCase (`availableCommands`) and snake_case (`available_commands`) arrays,
/// strips leading `/` from command names, extracts optional `input.hint` / `input_hint` and
/// `kind` (`"command"` / `"skill"`), deduplicates by name preserving order, and caps at 500 items.
pub fn parse_available_commands_update(update: &Value) -> Option<Vec<AcpAvailableCommand>> {
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)?;
    if kind != "available_commands_update" {
        return None;
    }

    let items = update
        .get("availableCommands")
        .or_else(|| update.get("available_commands"))
        .and_then(Value::as_array)?;

    let mut seen = BTreeSet::new();
    let mut commands = Vec::with_capacity(items.len().min(MAX_AVAILABLE_COMMANDS));

    for item in items {
        if commands.len() >= MAX_AVAILABLE_COMMANDS {
            break;
        }
        let Some(raw_name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let name = raw_name.trim().trim_start_matches('/').trim();
        if name.is_empty() {
            continue;
        }
        if !seen.insert(name.to_ascii_lowercase()) {
            continue;
        }
        let name = name.to_owned();

        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();

        let input_hint = item
            .get("input")
            .and_then(|input| {
                input
                    .get("hint")
                    .and_then(Value::as_str)
                    .or_else(|| input.as_str())
            })
            .or_else(|| item.get("input_hint").and_then(Value::as_str))
            .or_else(|| item.get("inputHint").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let kind = item
            .get("kind")
            .or_else(|| item.get("_meta").and_then(|m| m.get("kind")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let scope = item
            .get("scope")
            .or_else(|| item.get("_meta").and_then(|m| m.get("scope")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        commands.push(AcpAvailableCommand {
            name,
            description,
            input_hint,
            kind,
            scope,
        });
    }

    Some(commands)
}

/// Parameters for incoming ACP `session/update` notification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionUpdateParams {
    #[serde(alias = "session_id")]
    pub session_id: String,
    #[serde(default)]
    pub update: Value,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

impl AcpSessionUpdateParams {
    /// Returns the `_meta` object from top-level params or nested inside `update`.
    pub fn effective_meta(&self) -> Option<&Value> {
        self.meta
            .as_ref()
            .filter(|v| !v.is_null())
            .or_else(|| self.update.get("_meta").filter(|v| !v.is_null()))
    }
}

/// Selectable permission option offered by an ACP agent in `session/request_permission`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpPermissionOption {
    pub option_id: String,
    pub name: String,
    #[serde(default)]
    pub kind: String,
}

/// Parameters for incoming server-to-client `session/request_permission` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpPermissionRequestParams {
    pub session_id: String,
    #[serde(default)]
    pub tool_call: Value,
    #[serde(default)]
    pub options: Vec<AcpPermissionOption>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

impl AcpPermissionRequestParams {
    /// Returns the `_meta` object from top-level params or nested inside `tool_call`.
    pub fn effective_meta(&self) -> Option<&Value> {
        self.meta
            .as_ref()
            .filter(|v| !v.is_null())
            .or_else(|| self.tool_call.get("_meta").filter(|v| !v.is_null()))
    }
}

/// User decision returned for an ACP `session/request_permission` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AcpPermissionOutcome {
    Selected {
        #[serde(rename = "optionId")]
        option_id: String,
    },
    Cancelled,
}

/// Response payload for `session/request_permission`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpPermissionResponse {
    pub outcome: AcpPermissionOutcome,
}

impl AcpPermissionResponse {
    pub fn selected(option_id: impl Into<String>) -> Self {
        Self {
            outcome: AcpPermissionOutcome::Selected {
                option_id: option_id.into(),
            },
        }
    }

    pub fn cancelled() -> Self {
        Self {
            outcome: AcpPermissionOutcome::Cancelled,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PermissionWireFormat {
    Acp,
    CodexApproval,
}

/// One-shot handle allowing a consumer to reply directly to an incoming
/// `session/request_permission` (or Codex approval) server-to-client JSON-RPC request.
#[derive(Debug)]
pub struct PermissionResponder {
    request_id: AcpJsonRpcId,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    wire_format: PermissionWireFormat,
    responded: AtomicBool,
}

impl PermissionResponder {
    pub(crate) fn new(request_id: AcpJsonRpcId, outbound_tx: mpsc::Sender<Vec<u8>>) -> Self {
        Self {
            request_id,
            outbound_tx,
            wire_format: PermissionWireFormat::Acp,
            responded: AtomicBool::new(false),
        }
    }

    pub(crate) fn new_codex_approval(
        request_id: AcpJsonRpcId,
        outbound_tx: mpsc::Sender<Vec<u8>>,
    ) -> Self {
        Self {
            request_id,
            outbound_tx,
            wire_format: PermissionWireFormat::CodexApproval,
            responded: AtomicBool::new(false),
        }
    }

    pub fn request_id(&self) -> &AcpJsonRpcId {
        &self.request_id
    }

    /// Sends the JSON-RPC response for this permission request over the wire.
    pub async fn respond(&self, response: AcpPermissionResponse) -> Result<()> {
        if self.responded.swap(true, Ordering::AcqRel) {
            bail!(
                "permission request {:?} has already been answered",
                self.request_id
            );
        }
        let payload = match self.wire_format {
            PermissionWireFormat::Acp => serde_json::to_value(response)?,
            PermissionWireFormat::CodexApproval => encode_codex_approval_result(&response),
        };
        let frame = encode_jsonrpc_response(&self.request_id, payload)?;
        self.outbound_tx
            .send(frame)
            .await
            .map_err(|_| anyhow::anyhow!("ACP outbound writer channel is closed"))
    }
}

pub(crate) fn encode_codex_approval_result(response: &AcpPermissionResponse) -> Value {
    let decision = match &response.outcome {
        AcpPermissionOutcome::Cancelled => "cancel",
        AcpPermissionOutcome::Selected { option_id } => {
            let lower = option_id.to_ascii_lowercase();
            if lower.contains("always") || lower.contains("session") {
                "acceptForSession"
            } else if lower.contains("reject")
                || lower.contains("decline")
                || lower.contains("deny")
            {
                "decline"
            } else {
                "accept"
            }
        }
    };
    json!({ "decision": decision })
}

/// Incoming `session/request_permission` event paired with its responder handle.
#[derive(Debug)]
pub struct AcpPermissionRequest {
    pub id: AcpJsonRpcId,
    pub params: AcpPermissionRequestParams,
    pub responder: PermissionResponder,
}

/// Stream of asynchronous events received from an ACP agent connection.
#[derive(Debug)]
pub enum AcpEvent {
    SessionUpdate(AcpSessionUpdateParams),
    PermissionRequest(AcpPermissionRequest),
    Notification {
        method: String,
        params: Value,
    },
    ProtocolError {
        message: String,
        raw_line: Option<String>,
    },
    /// Synthetic in-band boundary emitted strictly after any pre-steer `SessionUpdate`
    /// frames and strictly before dispatching a native steer (`session/prompt` baton-handoff
    /// or Codex `turn/steer`) on the wire. Instructs the runtime pump to rotate to a fresh
    /// streaming assistant message (`sequence > steer_user.sequence`) upon the next post-steer
    /// output so causal message ordering is preserved.
    SteerBoundary,
    Closed {
        reason: Option<String>,
    },
}

pub(crate) fn encode_jsonrpc_request(
    id: &AcpJsonRpcId,
    method: &str,
    params: Value,
) -> Result<Vec<u8>> {
    let payload = json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "method": method,
        "params": params,
    });
    let mut bytes = serde_json::to_vec(&payload)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(crate) fn encode_jsonrpc_notification(method: &str, params: Value) -> Result<Vec<u8>> {
    let payload = json!({
        "jsonrpc": JSONRPC_VERSION,
        "method": method,
        "params": params,
    });
    let mut bytes = serde_json::to_vec(&payload)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(crate) fn encode_jsonrpc_response(id: &AcpJsonRpcId, result: Value) -> Result<Vec<u8>> {
    let payload = json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "result": result,
    });
    let mut bytes = serde_json::to_vec(&payload)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(crate) fn encode_jsonrpc_error_response(
    id: &AcpJsonRpcId,
    code: i64,
    message: &str,
) -> Result<Vec<u8>> {
    let payload = json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    });
    let mut bytes = serde_json::to_vec(&payload)?;
    bytes.push(b'\n');
    Ok(bytes)
}
