use canban_bots::{CapabilityDomain, PermissionMode, PermissionPolicy, ResourceRef, SourceTrust};
use serde::{Deserialize, Serialize};

use crate::{registry::McpToolSpec, token::McpTokenClaims};

/// Trust classification of the source that triggered an agent session or tool call.
pub type McpSourceTrust = SourceTrust;

/// Propagate trust taint across chained bot/workflow invocations.
/// If either the parent or child context is untrusted, the resulting context is untrusted.
pub fn propagate_source_trust(parent: McpSourceTrust, child: McpSourceTrust) -> McpSourceTrust {
    SourceTrust::combine(parent, child)
}

/// Capability domain grouping for MCP permission policies.
pub type McpCapabilityDomain = CapabilityDomain;

/// Approval policy for a single capability domain.
pub type McpPermissionMode = PermissionMode;

/// Generic resource reference without hardcoding Kanban or workspace domain types.
pub type McpResourceRef = ResourceRef;

/// Per-bot permission policy across the five MCP capability domains.
pub type McpPermissionPolicy = PermissionPolicy;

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
