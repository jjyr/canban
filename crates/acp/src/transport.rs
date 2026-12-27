use std::{future::Future, pin::Pin, sync::Arc};

use anyhow::Result;
use serde_json::Value;

use crate::{
    launch::AcpLaunchConfig,
    normalize::{AgentRunControlAction, ChildTranscriptPage, UnsupportedCapabilityError},
    protocol::{
        AcpEvent, AcpInitializeParams, AcpInitializeResult, AcpJsonRpcId, AcpPermissionResponse,
        AcpSessionCancelParams, AcpSessionLoadParams, AcpSessionLoadResult, AcpSessionNewParams,
        AcpSessionNewResult, AcpSessionPromptParams, AcpSessionPromptResult,
        AcpSessionSetModeParams, AcpSessionSetModelParams, AcpSessionSteerParams,
        AcpSessionSteerResult,
    },
};

/// Object-safe boxed future used by [`StructuredSession`] and [`AgentTransport`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Structured bidirectional agent session abstraction.
///
/// Implemented by [`crate::AcpStdioClient`] and [`crate::SpawnedAcpSession`] in Phase 1,
/// and ready for Direct API backends in Phase 2.
pub trait StructuredSession: Send + Sync {
    fn initialize(&self, params: AcpInitializeParams)
    -> BoxFuture<'_, Result<AcpInitializeResult>>;

    fn session_new(
        &self,
        params: AcpSessionNewParams,
    ) -> BoxFuture<'_, Result<AcpSessionNewResult>>;

    fn session_load(
        &self,
        params: AcpSessionLoadParams,
    ) -> BoxFuture<'_, Result<AcpSessionLoadResult>>;

    fn session_prompt(
        &self,
        params: AcpSessionPromptParams,
    ) -> BoxFuture<'_, Result<AcpSessionPromptResult>>;

    fn session_cancel(&self, params: AcpSessionCancelParams) -> BoxFuture<'_, Result<()>>;

    /// Whether this session supports native in-turn steering (e.g. Codex `turn/steer`) without
    /// cancelling and re-prompting.
    fn supports_native_steer(&self) -> bool {
        false
    }

    /// Injects a steering prompt into the currently active turn without cancelling or respawning
    /// the session. Backends without native steer return [`UnsupportedCapabilityError`].
    fn session_steer(
        &self,
        _params: AcpSessionSteerParams,
    ) -> BoxFuture<'_, Result<AcpSessionSteerResult>> {
        Box::pin(async { Err(UnsupportedCapabilityError::new("native session steer").into()) })
    }

    fn session_set_model(&self, params: AcpSessionSetModelParams) -> BoxFuture<'_, Result<()>>;

    fn session_set_mode(&self, params: AcpSessionSetModeParams) -> BoxFuture<'_, Result<()>>;

    /// Sets or clears the per-turn reasoning effort (`low | medium | high | xhigh`) for backends
    /// that support it (such as Codex `app-server`). Backends without native reasoning-effort
    /// control treat this as a no-op.
    fn set_reasoning_effort(&self, _effort: Option<String>) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn respond_permission(
        &self,
        request_id: AcpJsonRpcId,
        response: AcpPermissionResponse,
    ) -> BoxFuture<'_, Result<()>>;

    fn next_event(&self) -> BoxFuture<'_, Option<AcpEvent>>;

    /// Non-blocking drain of any already-buffered ACP event (used after `session_prompt`
    /// completes so trailing `session/update` frames queued ahead of the response are never lost).
    fn try_next_event(&self) -> Option<AcpEvent> {
        None
    }

    /// Fetches a paginated transcript for a live child session/thread on demand.
    /// Backends without native child-session transcript RPCs return [`UnsupportedCapabilityError`].
    fn fetch_child_transcript(
        &self,
        _child_session_id: &str,
        _cursor: Option<&str>,
        _limit: usize,
    ) -> BoxFuture<'_, Result<ChildTranscriptPage>> {
        Box::pin(async {
            Err(UnsupportedCapabilityError::new("on-demand child transcript fetch").into())
        })
    }

    /// Issues an interactive control action (`steer`, `interrupt`, `cancel`, `resume`) against a
    /// live child session/thread. Backends without interactive child control return
    /// [`UnsupportedCapabilityError`].
    fn control_child(
        &self,
        _child_session_id: &str,
        _action: AgentRunControlAction,
    ) -> BoxFuture<'_, Result<Value>> {
        Box::pin(async {
            Err(UnsupportedCapabilityError::new("interactive child run control").into())
        })
    }

    /// Variant of [`Self::control_child`] that forwards optional JSON-RPC `_meta` correlation
    /// metadata (e.g. `_meta.canban.client_request_key`). Defaults to [`Self::control_child`].
    fn control_child_with_meta(
        &self,
        child_session_id: &str,
        action: AgentRunControlAction,
        _meta: Option<Value>,
    ) -> BoxFuture<'_, Result<Value>> {
        self.control_child(child_session_id, action)
    }

    /// Terminates the underlying agent child process (if any) and waits for it to exit so an
    /// evicted or cancel-timed-out session can never overlap with a replacement session on the
    /// same thread. Backends without an owned child process default to a no-op.
    fn kill(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// Factory transport that connects to or spawns a [`StructuredSession`].
pub trait AgentTransport: Send + Sync {
    fn backend_name(&self) -> &str;

    fn connect(
        &self,
        config: &AcpLaunchConfig,
    ) -> BoxFuture<'_, Result<Arc<dyn StructuredSession>>>;
}
