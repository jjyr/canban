use serde::{Deserialize, Serialize};

use crate::{registry::McpToolSpec, token::McpTokenClaims};

/// Trust classification of the source that triggered an agent session or tool call.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum McpSourceTrust {
    /// Initiated directly by the trusted workspace owner or an owner-approved action.
    #[default]
    TrustedOwner,
    /// Initiated or tainted by external/untrusted input (e.g., external PR, webhook, external IM).
    UntrustedExternal,
}

/// Propagate trust taint across chained bot/workflow invocations.
/// If either the parent or child context is untrusted, the resulting context is untrusted.
pub fn propagate_source_trust(parent: McpSourceTrust, child: McpSourceTrust) -> McpSourceTrust {
    match (parent, child) {
        (McpSourceTrust::UntrustedExternal, _) | (_, McpSourceTrust::UntrustedExternal) => {
            McpSourceTrust::UntrustedExternal
        }
        (McpSourceTrust::TrustedOwner, McpSourceTrust::TrustedOwner) => {
            McpSourceTrust::TrustedOwner
        }
    }
}

/// Capability domain grouping for MCP permission policies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpCapabilityDomain {
    Read,
    Memory,
    Dispatch,
    Decision,
    Config,
}

impl McpCapabilityDomain {
    pub const ALL: [Self; 5] = [
        Self::Read,
        Self::Memory,
        Self::Dispatch,
        Self::Decision,
        Self::Config,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Memory => "memory",
            Self::Dispatch => "dispatch",
            Self::Decision => "decision",
            Self::Config => "config",
        }
    }
}

/// Approval policy for a single capability domain.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum McpPermissionMode {
    AutoApprove,
    #[default]
    RequireApproval,
}

/// Generic resource reference without hardcoding Kanban or workspace domain types.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct McpResourceRef {
    pub kind: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
}

/// Per-bot permission policy across the five MCP capability domains.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPermissionPolicy {
    #[serde(default = "default_read_mode")]
    pub read: McpPermissionMode,
    #[serde(default)]
    pub memory: McpPermissionMode,
    #[serde(default)]
    pub dispatch: McpPermissionMode,
    #[serde(default)]
    pub decision: McpPermissionMode,
    #[serde(default)]
    pub config: McpPermissionMode,
}

fn default_read_mode() -> McpPermissionMode {
    McpPermissionMode::AutoApprove
}

impl Default for McpPermissionPolicy {
    fn default() -> Self {
        Self::conservative_default()
    }
}

impl McpPermissionPolicy {
    /// Safe default policy: `Read` is auto-approved; all mutating/decision domains require approval.
    pub fn conservative_default() -> Self {
        Self {
            read: McpPermissionMode::AutoApprove,
            memory: McpPermissionMode::RequireApproval,
            dispatch: McpPermissionMode::RequireApproval,
            decision: McpPermissionMode::RequireApproval,
            config: McpPermissionMode::RequireApproval,
        }
    }

    /// Balanced default policy: `Read`, `Memory`, and `Dispatch` are auto-approved;
    /// `Decision` and `Config` require approval.
    pub fn balanced_default() -> Self {
        Self {
            read: McpPermissionMode::AutoApprove,
            memory: McpPermissionMode::AutoApprove,
            dispatch: McpPermissionMode::AutoApprove,
            decision: McpPermissionMode::RequireApproval,
            config: McpPermissionMode::RequireApproval,
        }
    }

    /// Fully autonomous policy (still subject to the `UntrustedExternal` hard wall).
    pub fn all_auto_approve() -> Self {
        Self {
            read: McpPermissionMode::AutoApprove,
            memory: McpPermissionMode::AutoApprove,
            dispatch: McpPermissionMode::AutoApprove,
            decision: McpPermissionMode::AutoApprove,
            config: McpPermissionMode::AutoApprove,
        }
    }

    /// Strict policy requiring approval for every domain, including `Read`.
    pub fn all_require_approval() -> Self {
        Self {
            read: McpPermissionMode::RequireApproval,
            memory: McpPermissionMode::RequireApproval,
            dispatch: McpPermissionMode::RequireApproval,
            decision: McpPermissionMode::RequireApproval,
            config: McpPermissionMode::RequireApproval,
        }
    }

    pub fn mode_for(&self, domain: McpCapabilityDomain) -> McpPermissionMode {
        match domain {
            McpCapabilityDomain::Read => self.read,
            McpCapabilityDomain::Memory => self.memory,
            McpCapabilityDomain::Dispatch => self.dispatch,
            McpCapabilityDomain::Decision => self.decision,
            McpCapabilityDomain::Config => self.config,
        }
    }

    pub fn set_mode(&mut self, domain: McpCapabilityDomain, mode: McpPermissionMode) {
        match domain {
            McpCapabilityDomain::Read => self.read = mode,
            McpCapabilityDomain::Memory => self.memory = mode,
            McpCapabilityDomain::Dispatch => self.dispatch = mode,
            McpCapabilityDomain::Decision => self.decision = mode,
            McpCapabilityDomain::Config => self.config = mode,
        }
    }
}

/// Outcome of evaluating an MCP tool invocation against token claims and bot policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PermissionDecision {
    Allow,
    RequireApproval { reason: String },
    Deny { reason: String },
}

impl PermissionDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow)
    }
}

/// Stateless, deterministic evaluator for MCP tool execution permissions.
///
/// Enforcement order:
/// 1. Token expiration (`now_ms >= claims.expires_at` -> `Deny`).
/// 2. Toolset allowlist (`tool.toolset` must be present in `claims.enabled_toolsets` -> `Deny`).
/// 3. `UntrustedExternal` hard wall: NEVER auto-approves `Memory`, `Decision`, `Config`, or
///    `high_risk_write` tools regardless of `McpPermissionPolicy` -> `RequireApproval`.
/// 4. `Bot x CapabilityDomain` policy (`AutoApprove` -> `Allow`, `RequireApproval` -> `RequireApproval`).
#[derive(Clone, Copy, Debug, Default)]
pub struct PermissionEvaluator;

impl PermissionEvaluator {
    pub fn evaluate(
        claims: &McpTokenClaims,
        policy: &McpPermissionPolicy,
        tool: &McpToolSpec,
        now_ms: i64,
    ) -> PermissionDecision {
        if claims.is_expired(now_ms) {
            return PermissionDecision::Deny {
                reason: "MCP token has expired".to_owned(),
            };
        }

        if !claims.allows_toolset(&tool.toolset) {
            return PermissionDecision::Deny {
                reason: format!(
                    "toolset '{}' is not enabled for this MCP session",
                    tool.toolset
                ),
            };
        }

        if claims.source_trust == McpSourceTrust::UntrustedExternal
            && (matches!(
                tool.domain,
                McpCapabilityDomain::Memory
                    | McpCapabilityDomain::Decision
                    | McpCapabilityDomain::Config
            ) || tool.high_risk_write)
        {
            return PermissionDecision::RequireApproval {
                reason: format!(
                    "untrusted external source cannot auto-approve '{}' (domain={}, high_risk_write={})",
                    tool.name,
                    tool.domain.as_str(),
                    tool.high_risk_write
                ),
            };
        }

        match policy.mode_for(tool.domain) {
            McpPermissionMode::AutoApprove => PermissionDecision::Allow,
            McpPermissionMode::RequireApproval => PermissionDecision::RequireApproval {
                reason: format!(
                    "policy requires approval for capability domain '{}'",
                    tool.domain.as_str()
                ),
            },
        }
    }
}
