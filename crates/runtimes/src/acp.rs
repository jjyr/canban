//! Additive ACP backend configuration and runtime resolution helpers.
//!
//! Maps supported built-in presets (`agy`, `codex`, `pi`) and user runtimes to
//! their deterministic ACP stdio backend kind, executable, and default arguments.

use crate::catalog::catalog_entry_for_runtime;
use canban_types::RuntimeConfig;
use serde::{Deserialize, Serialize};

/// Supported Agent Client Protocol (ACP) stdio backends.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AcpBackendKind {
    Agy,
    Codex,
    Pi,
}

impl AcpBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Codex => "codex",
            Self::Pi => "pi",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let key = raw.trim();
        let key = key.strip_prefix("herdr:").unwrap_or(key);
        match key.to_ascii_lowercase().as_str() {
            "agy" | "antigravity" => Some(Self::Agy),
            "codex" | "codex-acp" => Some(Self::Codex),
            "pi" | "pi-acp" => Some(Self::Pi),
            _ => None,
        }
    }

    pub fn binary(self) -> &'static str {
        acp_binary_for_backend(self)
    }

    pub fn args(self) -> Vec<String> {
        acp_args_for_backend(self)
    }

    /// True when the backend supports `_meta.antigravity.systemPrompt.append`
    /// on `session/new` rather than prepending a system preamble to the first prompt.
    pub fn supports_system_prompt_meta(self) -> bool {
        matches!(self, Self::Agy)
    }

    /// Returns static subagent & swarm orchestration capabilities for this ACP backend.
    pub fn orchestration_caps(self) -> crate::orchestration::RuntimeOrchestrationCaps {
        crate::orchestration::RuntimeOrchestrationCaps::for_catalog_id(self.as_str())
    }
}

/// Default ACP stdio executable name for a backend kind.
pub fn acp_binary_for_backend(backend: AcpBackendKind) -> &'static str {
    match backend {
        AcpBackendKind::Agy => "agy",
        AcpBackendKind::Codex => "codex",
        AcpBackendKind::Pi => "pi",
    }
}

/// Default ACP stdio command-line arguments for a backend kind.
pub fn acp_args_for_backend(backend: AcpBackendKind) -> Vec<String> {
    match backend {
        AcpBackendKind::Agy => vec!["acp".into(), "--stdio".into()],
        AcpBackendKind::Codex => vec!["app-server".into()],
        AcpBackendKind::Pi => vec!["--mode".into(), "rpc".into()],
    }
}

/// Resolves the local executable for an ACP backend via the injected `CommandRunner`.
///
/// Prefers each backend's primary binary (`agy`, `codex`, `pi`). For [`AcpBackendKind::Pi`],
/// falls back to the legacy `pi-acp` adapter when native `pi` is not installed.
#[cfg(feature = "local-exec")]
pub fn find_acp_executable_with_runner(
    backend: AcpBackendKind,
    env: &std::collections::BTreeMap<String, String>,
    runner: &dyn canban_exec::CommandRunner,
) -> Option<std::path::PathBuf> {
    let primary = acp_binary_for_backend(backend);
    if let Some(found) = crate::find_local_executable_with_runner(primary, env, runner) {
        return Some(found);
    }
    if backend == AcpBackendKind::Pi {
        return crate::find_local_executable_with_runner("pi-acp", env, runner);
    }
    None
}

/// Map a built-in catalog ID or binary name to its ACP backend kind, if supported.
pub fn acp_backend_for_catalog_id(id: &str) -> Option<AcpBackendKind> {
    AcpBackendKind::parse(id)
}

/// Resolve the ACP backend kind for a [`RuntimeConfig`] from its preset, catalog entry,
/// runtime ID, or configured command binary.
pub fn acp_backend_for_runtime(runtime: &RuntimeConfig) -> Option<AcpBackendKind> {
    if let Some(preset) = runtime.preset.as_deref()
        && let Some(kind) = AcpBackendKind::parse(preset)
    {
        return Some(kind);
    }
    if let Some(entry) = catalog_entry_for_runtime(runtime)
        && let Some(kind) = entry.acp_backend
    {
        return Some(kind);
    }
    if !runtime.is_identity()
        && let Some(kind) = AcpBackendKind::parse(&runtime.id)
    {
        return Some(kind);
    }
    AcpBackendKind::parse(&runtime.command_name())
}

/// Resolved ACP launch configuration derived from a [`RuntimeConfig`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcpRuntimeConfig {
    pub backend: AcpBackendKind,
    pub binary: String,
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub role_instruction: String,
}

/// Resolve an [`AcpRuntimeConfig`] for `runtime` when it maps to a supported ACP backend.
pub fn resolve_acp_runtime_config(runtime: &RuntimeConfig) -> Option<AcpRuntimeConfig> {
    let backend = acp_backend_for_runtime(runtime)?;
    Some(AcpRuntimeConfig {
        backend,
        binary: acp_binary_for_backend(backend).to_owned(),
        args: acp_args_for_backend(backend),
        model: runtime.model.clone(),
        effort: runtime.effort.clone(),
        role_instruction: runtime.role_instruction.clone(),
    })
}
