use std::{future::Future, pin::Pin, sync::Arc};

use anyhow::Result;

use crate::{
    launch::AcpLaunchConfig,
    protocol::{
        AcpEvent, AcpInitializeParams, AcpInitializeResult, AcpJsonRpcId, AcpPermissionResponse,
        AcpSessionCancelParams, AcpSessionLoadParams, AcpSessionLoadResult, AcpSessionNewParams,
        AcpSessionNewResult, AcpSessionPromptParams, AcpSessionPromptResult,
        AcpSessionSetModeParams, AcpSessionSetModelParams,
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

    fn session_set_model(&self, params: AcpSessionSetModelParams) -> BoxFuture<'_, Result<()>>;

    fn session_set_mode(&self, params: AcpSessionSetModeParams) -> BoxFuture<'_, Result<()>>;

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
}

/// Factory transport that connects to or spawns a [`StructuredSession`].
pub trait AgentTransport: Send + Sync {
    fn backend_name(&self) -> &str;

    fn connect(
        &self,
        config: &AcpLaunchConfig,
    ) -> BoxFuture<'_, Result<Arc<dyn StructuredSession>>>;
}
