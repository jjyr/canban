//! Transport-agnostic UI backend abstraction (`UiBackend` + `BackendEvent`).
//!
//! All RPC routing, merged snapshots, host summaries, host configs, event
//! subscriptions, and draft persistence route through [`UiBackend`] backed by
//! the single unified [`ClientBackend`] wrapping [`canban_client::MultiHostClient`]
//! for both Desktop (with local host driver + SSH/discovery providers) and Mobile
//! (pure-remote TCP + Tailscale `ts_auto`).

use anyhow::Result;
use canban_types::{
    AgentRunControlAction, AgentRunRecord, AppEvent, ChildTranscriptItem, Config, HostSummary,
    RuntimeState, SavedHost, Snapshot, SwarmBoardMessageRecord, SwarmGroupRecord, SwarmPlanStep,
    SyncAction, SyncItemView,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentRunsListResponse {
    #[serde(default)]
    pub runs: Vec<AgentRunRecord>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct AgentRunTranscriptResponse {
    pub run: AgentRunRecord,
    #[serde(default)]
    pub items: Vec<ChildTranscriptItem>,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub target_thread_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SwarmGetResponse {
    pub swarm: SwarmGroupRecord,
    #[serde(default)]
    pub roster: Vec<AgentRunRecord>,
    #[serde(default)]
    pub plan_steps: Vec<SwarmPlanStep>,
    #[serde(default)]
    pub board_head_seq: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SwarmBoardListResponse {
    #[serde(default)]
    pub messages: Vec<SwarmBoardMessageRecord>,
    #[serde(default)]
    pub head_seq: u64,
    #[serde(default)]
    pub has_more: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct AgentRunControlResponse {
    #[serde(default)]
    pub ok: bool,
    pub run: AgentRunRecord,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub provider_result: Value,
}

pub fn agent_runs_list_params(
    thread_id: &str,
    message_id: Option<&str>,
    swarm_id: Option<&str>,
    include_nested: bool,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("thread_id".into(), json!(thread_id));
    if let Some(mid) = message_id.map(str::trim).filter(|s| !s.is_empty()) {
        obj.insert("message_id".into(), json!(mid));
    }
    if let Some(sid) = swarm_id.map(str::trim).filter(|s| !s.is_empty()) {
        obj.insert("swarm_id".into(), json!(sid));
    }
    obj.insert("include_nested".into(), json!(include_nested));
    Value::Object(obj)
}

pub fn agent_run_transcript_params(
    thread_id: &str,
    run_id: &str,
    before_sequence: Option<u64>,
    after_sequence: Option<u64>,
    limit: Option<usize>,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("thread_id".into(), json!(thread_id));
    obj.insert("run_id".into(), json!(run_id));
    if let Some(before) = before_sequence {
        obj.insert("before_sequence".into(), json!(before));
    }
    if let Some(after) = after_sequence {
        obj.insert("after_sequence".into(), json!(after));
    }
    if let Some(lim) = limit {
        obj.insert("limit".into(), json!(lim));
    }
    Value::Object(obj)
}

pub fn swarm_get_params(thread_id: &str, swarm_id: &str) -> Value {
    json!({
        "thread_id": thread_id,
        "swarm_id": swarm_id,
    })
}

pub fn swarm_board_list_params(
    thread_id: &str,
    swarm_id: &str,
    before_seq: Option<u64>,
    after_seq: Option<u64>,
    limit: Option<usize>,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("thread_id".into(), json!(thread_id));
    obj.insert("swarm_id".into(), json!(swarm_id));
    if let Some(before) = before_seq {
        obj.insert("before_seq".into(), json!(before));
    }
    if let Some(after) = after_seq {
        obj.insert("after_seq".into(), json!(after));
    }
    if let Some(lim) = limit {
        obj.insert("limit".into(), json!(lim));
    }
    Value::Object(obj)
}

pub fn agent_run_control_params(
    thread_id: &str,
    run_id: &str,
    action: &AgentRunControlAction,
    client_request_key: Option<&str>,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("thread_id".into(), json!(thread_id));
    obj.insert("run_id".into(), json!(run_id));
    obj.insert("action".into(), json!(action.kind_str()));
    match action {
        AgentRunControlAction::Steer { text } => {
            obj.insert("text".into(), json!(text));
        }
        AgentRunControlAction::Resume { text: Some(text) } => {
            obj.insert("text".into(), json!(text));
        }
        AgentRunControlAction::Interrupt
        | AgentRunControlAction::Cancel
        | AgentRunControlAction::Resume { text: None } => {}
    }
    if let Some(key) = client_request_key.map(str::trim).filter(|s| !s.is_empty()) {
        obj.insert("client_request_key".into(), json!(key));
    }
    Value::Object(obj)
}
#[cfg(feature = "native-client")]
use std::sync::OnceLock;
use std::{path::PathBuf, sync::Arc};

/// Host-scoped event or side-channel push payload delivered by a [`UiBackend`] subscription.
#[derive(Clone, Debug)]
pub enum BackendEvent {
    Host {
        host_id: String,
        event: AppEvent,
    },
    UpdateChanged {
        host_id: String,
        state: Value,
    },
    UtilitiesChanged {
        host_id: String,
        state: Value,
    },
    UsageChanged {
        host_id: String,
        state: Value,
    },
    HerdrInstall {
        host_id: String,
        state: Value,
    },
    ChatDelta {
        host_id: String,
        thread_id: String,
        patch: Option<Value>,
        message: Option<Value>,
    },
    /// WebUI outbox replay succeeded for `chat.send` / `chat.steer`, delivering
    /// server turn metadata (`assistant_message_id`, `native_steer`, `user_message_sequence`)
    /// so `pending_turns` stays synchronized with the server turn.
    ChatOutboxApplied {
        host_id: String,
        thread_id: String,
        request_key: String,
        assistant_message_id: Option<String>,
        native_steer: bool,
        user_message_sequence: Option<u64>,
    },
    /// WebUI outbox replay hit a terminal server failure (`PermanentFailed` or `Conflict`)
    /// for `chat.send` / `chat.steer`, so the UI can roll back `pending_turns`, remove the
    /// orphaned `optimistic:<key>` placeholder, and surface the error.
    ChatOutboxFailed {
        host_id: String,
        thread_id: String,
        request_key: String,
        error: String,
    },
    OrchestrationDelta {
        host_id: String,
        seq: u64,
        thread_id: String,
        swarm_id: Option<String>,
        run_id: Option<String>,
        board_head_seq: Option<u64>,
    },
    /// Lightweight host connection / outbox badge update that refreshes `ui.hosts`
    /// without triggering a full `app.state` HTTP/RPC refresh.
    HostStatusChanged,
}

impl BackendEvent {
    #[cfg(feature = "native-client")]
    pub fn from_client_event(ev: canban_client::ClientEvent) -> Self {
        match ev {
            canban_client::ClientEvent::Host { host_id, event } => Self::Host { host_id, event },
            canban_client::ClientEvent::UpdateChanged { host_id, state } => {
                Self::UpdateChanged { host_id, state }
            }
            canban_client::ClientEvent::UtilitiesChanged { host_id, state } => {
                Self::UtilitiesChanged { host_id, state }
            }
            canban_client::ClientEvent::UsageChanged { host_id, state } => {
                Self::UsageChanged { host_id, state }
            }
            canban_client::ClientEvent::HerdrInstall { host_id, state } => {
                Self::HerdrInstall { host_id, state }
            }
            canban_client::ClientEvent::ChatDelta {
                host_id,
                seq: _,
                thread_id,
                patch,
                message,
            } => Self::ChatDelta {
                host_id,
                thread_id,
                patch,
                message,
            },
            canban_client::ClientEvent::OrchestrationDelta {
                host_id,
                seq,
                thread_id,
                swarm_id,
                run_id,
                board_head_seq,
            } => Self::OrchestrationDelta {
                host_id,
                seq,
                thread_id,
                swarm_id,
                run_id,
                board_head_seq,
            },
        }
    }

    pub fn local(event: AppEvent) -> Self {
        Self::Host {
            host_id: "local".into(),
            event,
        }
    }

    pub fn host(host_id: impl Into<String>, event: AppEvent) -> Self {
        Self::Host {
            host_id: host_id.into(),
            event,
        }
    }

    pub fn host_id(&self) -> &str {
        match self {
            Self::Host { host_id, .. }
            | Self::UpdateChanged { host_id, .. }
            | Self::UtilitiesChanged { host_id, .. }
            | Self::UsageChanged { host_id, .. }
            | Self::HerdrInstall { host_id, .. }
            | Self::ChatDelta { host_id, .. }
            | Self::ChatOutboxApplied { host_id, .. }
            | Self::ChatOutboxFailed { host_id, .. }
            | Self::OrchestrationDelta { host_id, .. } => host_id,
            Self::HostStatusChanged => "local",
        }
    }

    pub fn app_event(&self) -> Option<&AppEvent> {
        match self {
            Self::Host { event, .. } => Some(event),
            _ => None,
        }
    }
}

/// Transport-agnostic backend interface consumed by `canban-ui` screens and presenters.
pub trait UiBackend: Send + Sync + 'static {
    /// Route an RPC call to the appropriate host based on `method`, `params`, and
    /// `active_project_id`.
    fn call_routed(
        &self,
        method: &str,
        params: Value,
        active_project_id: Option<&str>,
    ) -> Result<Value>;

    /// Send an RPC call directly to the primary/local host (used for local
    /// preferences, drafts, GitHub CLI, and updater queries).
    fn call_local(&self, method: &str, params: Value) -> Result<Value> {
        self.call_routed(method, params, None)
    }

    /// Broadcast an RPC call to every connected host.
    fn call_all_hosts(&self, method: &str, params: Value) -> Vec<(String, Result<Value>)>;

    /// Fetch the merged multi-host workspace snapshot.
    fn merged_snapshot(&self) -> Result<Snapshot>;

    /// Fetch the lightweight merged runtime slice (`terminals`, `terminal_contexts`,
    /// `reclaim_status`, `merging_cards`). Returns `Ok(None)` when unsupported.
    fn merged_runtime_state(&self) -> Result<Option<RuntimeState>> {
        Ok(None)
    }

    /// When `true`, `*_async_with` helpers invoke `UiBackend` methods inline instead of
    /// offloading onto Tokio's blocking OS thread pool (`nsh_core::prelude::blocking`),
    /// eliminating OS thread scheduling nondeterminism in deterministic simulation (`canban-sim`).
    /// Production backends keep the default `false`.
    fn inline_blocking(&self) -> bool {
        false
    }

    /// Return summaries for all known hosts.
    fn host_summaries(&self) -> Vec<HostSummary>;

    /// Return the monotonic completed-mutation generation for a remote host slot,
    /// used by `CommittedWrites` to enforce exact remote full-snapshot causality.
    fn remote_write_gen(&self, _host_id: &str) -> Option<u64> {
        None
    }

    /// Return the effective configuration for `host_id`.
    fn config_for_host(&self, host_id: &str) -> Config;

    /// Optional explicit PTY transport override for `host_id` (used by pure-remote clients).
    #[cfg(feature = "native-client")]
    fn terminal_transport(
        &self,
        _host_id: &str,
    ) -> Option<std::sync::Arc<dyn canban_terminal::session::PtyTransport>> {
        None
    }

    /// Resolve which host ID an RPC call will target.
    fn resolve_target_host(
        &self,
        method: &str,
        params: &Value,
        active_project_id: Option<&str>,
    ) -> String;

    /// Synchronously read a cached response for a read-only RPC (e.g. `chat.messages.list`),
    /// returning `None` when uncached or unsupported.
    fn cached_read(
        &self,
        _method: &str,
        _params: &Value,
        _active_project_id: Option<&str>,
    ) -> Option<Value> {
        None
    }

    /// Optional banner notice reported by the connected server.
    fn server_notice(&self) -> Option<String> {
        None
    }

    /// Subscribe to async host/application change events and side-channel push updates.
    fn subscribe(&self) -> tokio::sync::mpsc::UnboundedReceiver<BackendEvent>;

    /// Return the display home directory path for `host_id` (e.g. `~/.canban`).
    fn home_for(&self, host_id: &str) -> String {
        if host_id.is_empty() || host_id == "local" {
            "/preview/.canban".into()
        } else {
            "/home/builder/.canban".into()
        }
    }

    /// Local filesystem home directory, when backed by a local desktop daemon.
    fn local_home(&self) -> Option<PathBuf> {
        None
    }

    /// Whether this backend supports multi-host registry management operations.
    fn has_host_registry(&self) -> bool {
        false
    }

    fn saved_hosts(&self) -> Vec<SavedHost> {
        Vec::new()
    }

    fn add_host(&self, _host: SavedHost) -> Result<HostSummary> {
        anyhow::bail!("Host management is not supported by this backend")
    }

    fn add_host_with_pairing_code(
        &self,
        host: SavedHost,
        _pairing_code: Option<&str>,
    ) -> Result<HostSummary> {
        self.add_host(host)
    }

    fn remove_host(&self, _host_id: &str) -> Result<()> {
        anyhow::bail!("Host management is not supported by this backend")
    }

    fn rename_host(&self, _host_id: &str, _new_name: &str) -> Result<()> {
        anyhow::bail!("Host management is not supported by this backend")
    }

    fn set_host_enabled(&self, _host_id: &str, _enabled: bool) -> Result<()> {
        anyhow::bail!("Host management is not supported by this backend")
    }

    fn reconnect_host(&self, _host_id: Option<&str>) {}

    fn poll_remotes_once(&self) {}

    fn update_remote_daemon(&self, _host_id: &str) -> Result<Value> {
        anyhow::bail!("Remote daemon updates are not supported by this backend")
    }

    fn sync_items(&self) -> Vec<SyncItemView> {
        Vec::new()
    }

    fn sync_action(&self, _host_id: &str, _mutation_id: &str, _action: SyncAction) -> Result<()> {
        anyhow::bail!("Offline sync is not supported by this backend")
    }

    fn global_env_sync_summary(&self) -> canban_types::GlobalEnvSyncSummary {
        Default::default()
    }

    fn global_env_sync_status(&self) -> canban_types::GlobalEnvSyncStatus {
        let summary = self.global_env_sync_summary();
        canban_types::GlobalEnvSyncStatus {
            total_remote_hosts: summary.total_remote_hosts,
            synced_hosts: (0..summary.synced_hosts)
                .map(|i| format!("Host {}", i + 1))
                .collect(),
            syncing_hosts: Vec::new(),
            queued_hosts: summary.pending_hosts,
            unsynced_hosts: Vec::new(),
            failed_hosts: Vec::new(),
        }
    }

    fn trigger_global_env_sync(&self) -> Result<()> {
        anyhow::bail!("Global environment sync is not supported by this backend")
    }

    /// Returns runtime capabilities supported by this backend (local daemon, SSH, local discovery, updater).
    #[cfg(feature = "native-client")]
    fn capabilities(&self) -> canban_client::ClientCapabilities {
        canban_client::ClientCapabilities::mobile()
    }

    /// Optional local discovery provider (`tailscale status` + `~/.ssh/config`) when supported.
    #[cfg(feature = "native-client")]
    fn discovery_provider(&self) -> Option<Arc<dyn canban_client::LocalDiscoveryProvider>> {
        None
    }

    /// Optional SSH pairing/bootstrap capability provider when supported.
    #[cfg(feature = "native-client")]
    fn ssh_provider(&self) -> Option<Arc<dyn canban_client::SshCapabilityProvider>> {
        None
    }

    /// Notifies a pure-remote client that the mobile/desktop app returned to foreground.
    fn on_foreground(&self) {}

    /// Returns the underlying [`canban_client::RemoteClient`] when running pure-remote.
    #[cfg(feature = "native-client")]
    fn remote_client(&self) -> Option<Arc<canban_client::RemoteClient>> {
        None
    }

    fn agent_runs_list(
        &self,
        thread_id: &str,
        message_id: Option<&str>,
        swarm_id: Option<&str>,
        include_nested: bool,
    ) -> Result<AgentRunsListResponse> {
        let val = self.call_routed(
            "agent.runs.list",
            agent_runs_list_params(thread_id, message_id, swarm_id, include_nested),
            None,
        )?;
        Ok(serde_json::from_value(val)?)
    }

    fn agent_run_transcript(
        &self,
        thread_id: &str,
        run_id: &str,
        before_sequence: Option<u64>,
        after_sequence: Option<u64>,
        limit: Option<usize>,
    ) -> Result<AgentRunTranscriptResponse> {
        let val = self.call_routed(
            "agent.run.transcript",
            agent_run_transcript_params(thread_id, run_id, before_sequence, after_sequence, limit),
            None,
        )?;
        Ok(serde_json::from_value(val)?)
    }

    fn swarm_get(&self, thread_id: &str, swarm_id: &str) -> Result<SwarmGetResponse> {
        let val = self.call_routed("swarm.get", swarm_get_params(thread_id, swarm_id), None)?;
        Ok(serde_json::from_value(val)?)
    }

    fn swarm_board_list(
        &self,
        thread_id: &str,
        swarm_id: &str,
        before_seq: Option<u64>,
        after_seq: Option<u64>,
        limit: Option<usize>,
    ) -> Result<SwarmBoardListResponse> {
        let val = self.call_routed(
            "swarm.board.list",
            swarm_board_list_params(thread_id, swarm_id, before_seq, after_seq, limit),
            None,
        )?;
        Ok(serde_json::from_value(val)?)
    }

    fn agent_run_control(
        &self,
        thread_id: &str,
        run_id: &str,
        action: &AgentRunControlAction,
        client_request_key: Option<&str>,
    ) -> Result<AgentRunControlResponse> {
        let val = self.call_routed(
            "agent.run.control",
            agent_run_control_params(thread_id, run_id, action, client_request_key),
            None,
        )?;
        Ok(serde_json::from_value(val)?)
    }
}

#[cfg(feature = "native-client")]
static BACKEND: OnceLock<Arc<dyn UiBackend>> = OnceLock::new();

/// Install the active [`UiBackend`] for this UI process.
#[cfg(feature = "native-client")]
pub fn set(backend: Arc<dyn UiBackend>) -> std::result::Result<(), Arc<dyn UiBackend>> {
    BACKEND.set(backend)
}

/// Return the currently registered [`UiBackend`], if any.
pub fn get() -> Option<Arc<dyn UiBackend>> {
    #[cfg(feature = "native-client")]
    {
        BACKEND.get().cloned()
    }
    #[cfg(not(feature = "native-client"))]
    {
        None
    }
}

/// Returns `true` when a live backend is connected (as opposed to Gallery preview).
pub fn is_connected() -> bool {
    #[cfg(feature = "native-client")]
    {
        BACKEND.get().is_some()
    }
    #[cfg(all(not(feature = "native-client"), target_arch = "wasm32"))]
    {
        crate::backend_web::is_connected()
    }
    #[cfg(all(not(feature = "native-client"), not(target_arch = "wasm32")))]
    {
        false
    }
}

pub async fn call_routed_async(
    method: &str,
    params: Value,
    active_project_id: Option<&str>,
) -> Result<Value> {
    call_routed_async_with(get(), method, params, active_project_id).await
}

pub async fn call_routed_async_with(
    backend: Option<Arc<dyn UiBackend>>,
    method: &str,
    params: Value,
    active_project_id: Option<&str>,
) -> Result<Value> {
    if let Some(backend) = backend {
        let params = crate::with_ui_projection(method, params);
        #[cfg(target_arch = "wasm32")]
        {
            return backend.call_routed(method, params, active_project_id);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if backend.inline_blocking() {
                return backend.call_routed(method, params, active_project_id);
            }
            let method = method.to_owned();
            let project = active_project_id.map(str::to_owned);
            return nsh_core::prelude::blocking(move || {
                backend.call_routed(&method, params, project.as_deref())
            })
            .await
            .map_err(|err| anyhow::anyhow!("Background task cancelled: {err}"))?;
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::backend_web::call_routed(method, params, active_project_id).await
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (method, params, active_project_id);
        anyhow::bail!("Gallery preview: no AppServer connected")
    }
}

pub async fn call_local_async(method: &str, params: Value) -> Result<Value> {
    call_local_async_with(get(), method, params).await
}

pub async fn call_local_async_with(
    backend: Option<Arc<dyn UiBackend>>,
    method: &str,
    params: Value,
) -> Result<Value> {
    if let Some(backend) = backend {
        let params = crate::with_ui_projection(method, params);
        #[cfg(target_arch = "wasm32")]
        {
            return backend.call_local(method, params);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if backend.inline_blocking() {
                return backend.call_local(method, params);
            }
            let method = method.to_owned();
            return nsh_core::prelude::blocking(move || backend.call_local(&method, params))
                .await
                .map_err(|err| anyhow::anyhow!("Background task cancelled: {err}"))?;
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::backend_web::call_local(method, params).await
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (method, params);
        anyhow::bail!("Gallery preview: no AppServer connected")
    }
}

pub async fn call_all_hosts_async(method: &str, params: Value) -> Vec<(String, Result<Value>)> {
    call_all_hosts_async_with(get(), method, params).await
}

pub async fn call_all_hosts_async_with(
    backend: Option<Arc<dyn UiBackend>>,
    method: &str,
    params: Value,
) -> Vec<(String, Result<Value>)> {
    if let Some(backend) = backend {
        let params = crate::with_ui_projection(method, params);
        #[cfg(target_arch = "wasm32")]
        {
            return backend.call_all_hosts(method, params);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if backend.inline_blocking() {
                return backend.call_all_hosts(method, params);
            }
            let method = method.to_owned();
            return nsh_core::prelude::blocking(move || backend.call_all_hosts(&method, params))
                .await
                .unwrap_or_else(|err| {
                    vec![(
                        "local".to_owned(),
                        Err(anyhow::anyhow!("Background task cancelled: {err}")),
                    )]
                });
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::backend_web::call_all_hosts(method, params).await
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (method, params);
        vec![(
            "local".to_owned(),
            Err(anyhow::anyhow!("Gallery preview: no AppServer connected")),
        )]
    }
}

pub async fn merged_snapshot_async_with(backend: Option<Arc<dyn UiBackend>>) -> Result<Snapshot> {
    if let Some(backend) = backend {
        #[cfg(target_arch = "wasm32")]
        {
            return backend.merged_snapshot();
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if backend.inline_blocking() {
                return backend.merged_snapshot();
            }
            return nsh_core::prelude::blocking(move || backend.merged_snapshot())
                .await
                .map_err(|err| anyhow::anyhow!("Background task cancelled: {err}"))?;
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::backend_web::merged_snapshot().await
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        anyhow::bail!("Gallery preview: no AppServer connected")
    }
}

pub async fn merged_snapshot_if_changed_async() -> Result<Option<Snapshot>> {
    merged_snapshot_if_changed_async_with(get()).await
}

pub async fn merged_snapshot_if_changed_async_with(
    backend: Option<Arc<dyn UiBackend>>,
) -> Result<Option<Snapshot>> {
    if backend.is_some() {
        return merged_snapshot_async_with(backend).await.map(Some);
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::backend_web::merged_snapshot_if_changed().await
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        merged_snapshot_async_with(None).await.map(Some)
    }
}

pub fn commit_snapshot_hash(_hash: Option<String>) {
    #[cfg(target_arch = "wasm32")]
    crate::backend_web::commit_snapshot_hash(_hash);
}

pub fn clear_snapshot_hash() {
    #[cfg(target_arch = "wasm32")]
    crate::backend_web::clear_snapshot_hash();
}

pub async fn merged_runtime_state_async() -> Result<Option<RuntimeState>> {
    merged_runtime_state_async_with(get()).await
}

pub async fn merged_runtime_state_async_with(
    backend: Option<Arc<dyn UiBackend>>,
) -> Result<Option<RuntimeState>> {
    if let Some(backend) = backend {
        #[cfg(target_arch = "wasm32")]
        {
            return backend.merged_runtime_state();
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if backend.inline_blocking() {
                return backend.merged_runtime_state();
            }
            return nsh_core::prelude::blocking(move || backend.merged_runtime_state())
                .await
                .map_err(|err| anyhow::anyhow!("Background task cancelled: {err}"))?;
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::backend_web::merged_runtime_state().await
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        Ok(None)
    }
}

pub fn call_routed(method: &str, params: Value, active_project_id: Option<&str>) -> Result<Value> {
    #[cfg(feature = "native-client")]
    {
        let params = crate::with_ui_projection(method, params);
        let backend = BACKEND
            .get()
            .ok_or_else(|| anyhow::anyhow!("Gallery preview: no AppServer connected"))?;
        backend.call_routed(method, params, active_project_id)
    }
    #[cfg(not(feature = "native-client"))]
    {
        let _ = (method, params, active_project_id);
        anyhow::bail!("Synchronous RPC is not supported on this target")
    }
}

pub fn call_local(method: &str, params: Value) -> Result<Value> {
    #[cfg(feature = "native-client")]
    {
        let params = crate::with_ui_projection(method, params);
        let backend = BACKEND
            .get()
            .ok_or_else(|| anyhow::anyhow!("Gallery preview: no AppServer connected"))?;
        backend.call_local(method, params)
    }
    #[cfg(not(feature = "native-client"))]
    {
        let _ = (method, params);
        anyhow::bail!("Synchronous RPC is not supported on this target")
    }
}

pub fn call_all_hosts(method: &str, params: Value) -> Vec<(String, Result<Value>)> {
    #[cfg(feature = "native-client")]
    {
        let params = crate::with_ui_projection(method, params);
        if let Some(backend) = BACKEND.get() {
            return backend.call_all_hosts(method, params);
        }
        vec![(
            "local".to_string(),
            Err(anyhow::anyhow!("Gallery preview: no AppServer connected")),
        )]
    }
    #[cfg(not(feature = "native-client"))]
    {
        let _ = (method, params);
        vec![(
            "local".to_string(),
            Err(anyhow::anyhow!(
                "Synchronous RPC is not supported on this target"
            )),
        )]
    }
}

pub fn merged_snapshot() -> Result<Snapshot> {
    #[cfg(feature = "native-client")]
    {
        let backend = BACKEND
            .get()
            .ok_or_else(|| anyhow::anyhow!("Gallery preview: no AppServer connected"))?;
        backend.merged_snapshot()
    }
    #[cfg(not(feature = "native-client"))]
    {
        anyhow::bail!("Synchronous snapshot is not supported on this target")
    }
}

pub fn merged_runtime_state() -> Result<Option<RuntimeState>> {
    #[cfg(feature = "native-client")]
    {
        let backend = BACKEND
            .get()
            .ok_or_else(|| anyhow::anyhow!("Gallery preview: no AppServer connected"))?;
        backend.merged_runtime_state()
    }
    #[cfg(not(feature = "native-client"))]
    {
        Ok(None)
    }
}

pub fn host_summaries() -> Vec<HostSummary> {
    #[cfg(feature = "native-client")]
    {
        BACKEND
            .get()
            .map(|b| b.host_summaries())
            .unwrap_or_default()
    }
    #[cfg(all(not(feature = "native-client"), target_arch = "wasm32"))]
    {
        crate::backend_web::host_summaries()
    }
    #[cfg(all(not(feature = "native-client"), not(target_arch = "wasm32")))]
    {
        Vec::new()
    }
}

pub fn remote_write_gen(host_id: &str) -> Option<u64> {
    #[cfg(feature = "native-client")]
    {
        BACKEND.get().and_then(|b| b.remote_write_gen(host_id))
    }
    #[cfg(not(feature = "native-client"))]
    {
        let _ = host_id;
        None
    }
}

pub fn config_for_host(host_id: &str) -> Config {
    #[cfg(feature = "native-client")]
    {
        BACKEND
            .get()
            .map(|b| b.config_for_host(host_id))
            .unwrap_or_default()
    }
    #[cfg(all(not(feature = "native-client"), target_arch = "wasm32"))]
    {
        crate::backend_web::config_for_host(host_id)
    }
    #[cfg(all(not(feature = "native-client"), not(target_arch = "wasm32")))]
    {
        let _ = host_id;
        Config::default()
    }
}

#[cfg(feature = "native-client")]
pub fn terminal_transport(
    host_id: &str,
) -> Option<std::sync::Arc<dyn canban_terminal::session::PtyTransport>> {
    BACKEND.get().and_then(|b| b.terminal_transport(host_id))
}

pub fn resolve_target_host(
    method: &str,
    params: &Value,
    active_project_id: Option<&str>,
) -> String {
    let explicit_host = || {
        params
            .get("host_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("local")
            .to_owned()
    };
    #[cfg(feature = "native-client")]
    {
        BACKEND
            .get()
            .map(|b| b.resolve_target_host(method, params, active_project_id))
            .unwrap_or_else(explicit_host)
    }
    #[cfg(all(not(feature = "native-client"), target_arch = "wasm32"))]
    {
        let _ = explicit_host;
        crate::backend_web::resolve_target_host(method, params, active_project_id)
    }
    #[cfg(all(not(feature = "native-client"), not(target_arch = "wasm32")))]
    {
        let _ = (method, active_project_id);
        explicit_host()
    }
}

pub fn server_notice() -> Option<String> {
    #[cfg(feature = "native-client")]
    {
        BACKEND.get().and_then(|b| b.server_notice())
    }
    #[cfg(all(not(feature = "native-client"), target_arch = "wasm32"))]
    {
        crate::backend_web::server_notice()
    }
    #[cfg(all(not(feature = "native-client"), not(target_arch = "wasm32")))]
    {
        None
    }
}

pub fn subscribe() -> Option<tokio::sync::mpsc::UnboundedReceiver<BackendEvent>> {
    #[cfg(feature = "native-client")]
    {
        BACKEND.get().map(|b| b.subscribe())
    }
    #[cfg(all(not(feature = "native-client"), target_arch = "wasm32"))]
    {
        crate::backend_web::subscribe()
    }
    #[cfg(all(not(feature = "native-client"), not(target_arch = "wasm32")))]
    {
        None
    }
}

pub fn home_for(host_id: &str) -> String {
    #[cfg(feature = "native-client")]
    if let Some(backend) = BACKEND.get() {
        return backend.home_for(host_id);
    }
    #[cfg(all(not(feature = "native-client"), target_arch = "wasm32"))]
    {
        return crate::backend_web::home_for(host_id);
    }
    #[allow(unreachable_code)]
    if host_id.is_empty() || host_id == "local" {
        "/preview/.canban".into()
    } else {
        "/home/builder/.canban".into()
    }
}

pub fn local_home() -> Option<PathBuf> {
    #[cfg(feature = "native-client")]
    {
        BACKEND.get().and_then(|b| b.local_home())
    }
    #[cfg(not(feature = "native-client"))]
    {
        None
    }
}

pub fn cached_read(method: &str, params: &Value, active_project_id: Option<&str>) -> Option<Value> {
    #[cfg(feature = "native-client")]
    {
        BACKEND
            .get()
            .and_then(|b| b.cached_read(method, params, active_project_id))
    }
    #[cfg(all(not(feature = "native-client"), target_arch = "wasm32"))]
    {
        crate::backend_web::cached_read(method, params, active_project_id)
    }
    #[cfg(all(not(feature = "native-client"), not(target_arch = "wasm32")))]
    {
        let _ = (method, params, active_project_id);
        None
    }
}

pub fn sync_items() -> Vec<SyncItemView> {
    #[cfg(feature = "native-client")]
    {
        BACKEND.get().map(|b| b.sync_items()).unwrap_or_default()
    }
    #[cfg(all(not(feature = "native-client"), target_arch = "wasm32"))]
    {
        crate::backend_web::sync_items()
    }
    #[cfg(all(not(feature = "native-client"), not(target_arch = "wasm32")))]
    {
        Vec::new()
    }
}

pub fn sync_action(host_id: &str, mutation_id: &str, action: SyncAction) -> Result<()> {
    #[cfg(feature = "native-client")]
    {
        let backend = BACKEND
            .get()
            .ok_or_else(|| anyhow::anyhow!("Gallery preview: no AppServer connected"))?;
        backend.sync_action(host_id, mutation_id, action)
    }
    #[cfg(all(not(feature = "native-client"), target_arch = "wasm32"))]
    {
        crate::backend_web::sync_action(host_id, mutation_id, action)
    }
    #[cfg(all(not(feature = "native-client"), not(target_arch = "wasm32")))]
    {
        let _ = (host_id, mutation_id, action);
        anyhow::bail!("Offline sync is not supported on this target")
    }
}

pub fn global_env_sync_summary() -> canban_types::GlobalEnvSyncSummary {
    #[cfg(feature = "native-client")]
    {
        BACKEND
            .get()
            .map(|b| b.global_env_sync_summary())
            .unwrap_or_default()
    }
    #[cfg(not(feature = "native-client"))]
    {
        Default::default()
    }
}

pub fn global_env_sync_status() -> canban_types::GlobalEnvSyncStatus {
    #[cfg(feature = "native-client")]
    {
        BACKEND
            .get()
            .map(|b| b.global_env_sync_status())
            .unwrap_or_default()
    }
    #[cfg(not(feature = "native-client"))]
    {
        Default::default()
    }
}

pub fn trigger_global_env_sync() -> Result<()> {
    #[cfg(feature = "native-client")]
    {
        let backend = BACKEND
            .get()
            .ok_or_else(|| anyhow::anyhow!("Gallery preview: no AppServer connected"))?;
        backend.trigger_global_env_sync()
    }
    #[cfg(not(feature = "native-client"))]
    {
        anyhow::bail!("Global environment sync is not supported on this target")
    }
}

pub fn on_foreground() {
    #[cfg(feature = "native-client")]
    if let Some(backend) = BACKEND.get() {
        backend.on_foreground();
    }
    #[cfg(all(not(feature = "native-client"), target_arch = "wasm32"))]
    {
        crate::backend_web::on_foreground();
    }
}

#[cfg(feature = "native-client")]
pub fn remote_client() -> Option<Arc<canban_client::RemoteClient>> {
    BACKEND.get().and_then(|b| b.remote_client())
}

/// Runtime capabilities of the active [`UiBackend`] (falls back to compile-time defaults in Gallery preview).
#[cfg(feature = "native-client")]
pub fn capabilities() -> canban_client::ClientCapabilities {
    if let Some(backend) = BACKEND.get() {
        return backend.capabilities();
    }
    #[cfg(feature = "local-host")]
    {
        canban_client::ClientCapabilities::desktop()
    }
    #[cfg(not(feature = "local-host"))]
    {
        canban_client::ClientCapabilities::mobile()
    }
}

/// Optional local host discovery provider (`tailscale status` + `~/.ssh/config`) from the active backend.
#[cfg(feature = "native-client")]
pub fn discovery_provider() -> Option<Arc<dyn canban_client::LocalDiscoveryProvider>> {
    BACKEND.get().and_then(|b| b.discovery_provider())
}

/// Optional SSH pairing & bootstrap provider from the active backend.
#[cfg(feature = "native-client")]
pub fn ssh_provider() -> Option<Arc<dyn canban_client::SshCapabilityProvider>> {
    BACKEND.get().and_then(|b| b.ssh_provider())
}

/// Desktop API version used for compatibility displays and fixture metadata.
pub(crate) fn desktop_api() -> u32 {
    #[cfg(feature = "local-host")]
    {
        canban_updater::DESKTOP_API
    }
    #[cfg(not(feature = "local-host"))]
    {
        0
    }
}

/// Current build metadata serialized as JSON for UI status/update panels.
pub(crate) fn build_info() -> Value {
    #[cfg(feature = "local-host")]
    {
        json!(canban_updater::Build::current())
    }
    #[cfg(not(feature = "local-host"))]
    {
        json!({
            "version": build_version(),
            "commit": build_commit(),
            "schema": 0,
            "api": desktop_api(),
            "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        })
    }
}

pub(crate) fn build_version() -> String {
    #[cfg(feature = "local-host")]
    {
        canban_updater::Build::current().version
    }
    #[cfg(not(feature = "local-host"))]
    {
        option_env!("CANBAN_RELEASE_VERSION")
            .unwrap_or("development")
            .into()
    }
}

pub(crate) fn build_commit() -> String {
    #[cfg(feature = "local-host")]
    {
        canban_updater::Build::current().commit
    }
    #[cfg(not(feature = "local-host"))]
    {
        option_env!("CANBAN_RELEASE_COMMIT")
            .unwrap_or("unknown")
            .into()
    }
}

/// Count currently active agent execution slots from a [`Snapshot`].
pub(crate) fn active_agent_count(snapshot: &Snapshot) -> usize {
    #[cfg(feature = "local-host")]
    {
        canban_scheduler::active_count(snapshot)
    }
    #[cfg(not(feature = "local-host"))]
    {
        let bound = snapshot
            .terminals
            .iter()
            .filter_map(|t| t.agent.as_ref())
            .filter(|a| {
                (a.terminal.is_some()
                    && !a.finished()
                    && (a.close_state == "closing"
                        || !matches!(
                            a.runtime_status(),
                            "closed" | "blocked" | "idle" | "done" | "error"
                        )))
                    || (a.terminal.is_none() && matches!(a.state.as_str(), "starting" | "unknown"))
            })
            .count();
        bound
            + snapshot
                .configuration_sessions
                .iter()
                .filter(|s| {
                    matches!(
                        s.state.as_str(),
                        "starting" | "unknown" | "running" | "working"
                    )
                })
                .count()
            + snapshot
                .merge_batches
                .iter()
                .filter(|b| {
                    matches!(
                        b.state.as_str(),
                        "starting" | "unknown" | "running" | "working"
                    )
                })
                .count()
            + snapshot
                .scheduled_runs
                .iter()
                .filter(|r| {
                    !r.creates_card
                        && r.terminal_id.is_some()
                        && matches!(
                            r.state.as_str(),
                            "starting" | "unknown" | "running" | "working"
                        )
                })
                .count()
    }
}

/// Unified [`UiBackend`] backed by [`canban_client::MultiHostClient`] for both Desktop
/// (with a built-in `"local"` host driver and optional SSH/discovery capability providers)
/// and Mobile (pure-remote TCP + Tailscale `ts_auto`, zero local server/SQLite/subprocess deps).
#[cfg(feature = "native-client")]
pub struct ClientBackend {
    client: Arc<canban_client::MultiHostClient>,
    discovery_provider: Option<Arc<dyn canban_client::LocalDiscoveryProvider>>,
    ssh_provider: Option<Arc<dyn canban_client::SshCapabilityProvider>>,
}

/// Backward-compatible alias for mobile callers (`canban-ios`, `canban-android`).
#[cfg(feature = "native-client")]
pub type RemoteBackend = ClientBackend;

#[cfg(feature = "native-client")]
impl ClientBackend {
    /// Constructs a pure-remote [`ClientBackend`] without desktop local-discovery or SSH providers.
    pub fn new(client: Arc<canban_client::MultiHostClient>) -> Self {
        Self {
            client,
            discovery_provider: None,
            ssh_provider: None,
        }
    }

    /// Constructs a [`ClientBackend`] with optional desktop platform capability providers.
    pub fn with_providers(
        client: Arc<canban_client::MultiHostClient>,
        discovery_provider: Option<Arc<dyn canban_client::LocalDiscoveryProvider>>,
        ssh_provider: Option<Arc<dyn canban_client::SshCapabilityProvider>>,
    ) -> Self {
        Self {
            client,
            discovery_provider,
            ssh_provider,
        }
    }

    pub fn client(&self) -> &Arc<canban_client::MultiHostClient> {
        &self.client
    }
}

#[cfg(feature = "native-client")]
impl UiBackend for ClientBackend {
    fn call_routed(
        &self,
        method: &str,
        params: Value,
        active_project_id: Option<&str>,
    ) -> Result<Value> {
        self.client.call_routed(method, params, active_project_id)
    }

    fn call_local(&self, method: &str, params: Value) -> Result<Value> {
        self.client.call_local(method, params)
    }

    fn call_all_hosts(&self, method: &str, params: Value) -> Vec<(String, Result<Value>)> {
        self.client.call_all_hosts(method, params)
    }

    fn merged_snapshot(&self) -> Result<Snapshot> {
        self.client.merged_snapshot()
    }

    fn merged_runtime_state(&self) -> Result<Option<RuntimeState>> {
        Ok(Some(self.client.merged_runtime_state()?))
    }

    fn host_summaries(&self) -> Vec<HostSummary> {
        self.client.host_summaries()
    }

    fn remote_write_gen(&self, host_id: &str) -> Option<u64> {
        self.client.remote_write_gen(host_id)
    }

    fn config_for_host(&self, host_id: &str) -> Config {
        self.client.config_for_host(host_id)
    }

    fn terminal_transport(
        &self,
        host_id: &str,
    ) -> Option<std::sync::Arc<dyn canban_terminal::session::PtyTransport>> {
        self.client.terminal_transport(host_id)
    }

    fn resolve_target_host(
        &self,
        method: &str,
        params: &Value,
        active_project_id: Option<&str>,
    ) -> String {
        self.client
            .resolve_target_host(method, params, active_project_id)
    }

    fn cached_read(
        &self,
        method: &str,
        params: &Value,
        active_project_id: Option<&str>,
    ) -> Option<Value> {
        self.client
            .read_cached_response(method, params, active_project_id)
    }

    fn server_notice(&self) -> Option<String> {
        self.client.server_notice()
    }

    fn subscribe(&self) -> tokio::sync::mpsc::UnboundedReceiver<BackendEvent> {
        self.client
            .subscribe_mapped(BackendEvent::from_client_event)
    }

    fn home_for(&self, host_id: &str) -> String {
        self.client.home_for(host_id)
    }

    fn local_home(&self) -> Option<PathBuf> {
        self.client.local_home()
    }

    fn has_host_registry(&self) -> bool {
        true
    }

    fn saved_hosts(&self) -> Vec<SavedHost> {
        self.client.saved_hosts()
    }

    fn add_host(&self, host: SavedHost) -> Result<HostSummary> {
        self.client.add_host(host)
    }

    fn add_host_with_pairing_code(
        &self,
        host: SavedHost,
        pairing_code: Option<&str>,
    ) -> Result<HostSummary> {
        self.client
            .add_host_with_pairing_code(host, pairing_code.map(str::to_owned))
    }

    fn remove_host(&self, host_id: &str) -> Result<()> {
        self.client.remove_host(host_id)
    }

    fn rename_host(&self, host_id: &str, new_name: &str) -> Result<()> {
        self.client.rename_host(host_id, new_name)
    }

    fn set_host_enabled(&self, host_id: &str, enabled: bool) -> Result<()> {
        self.client.set_host_enabled(host_id, enabled)
    }

    fn reconnect_host(&self, host_id: Option<&str>) {
        self.client.reconnect(host_id);
    }

    fn poll_remotes_once(&self) {
        self.client.poll_remotes_once();
    }

    fn update_remote_daemon(&self, host_id: &str) -> Result<Value> {
        self.client.update_remote_daemon(host_id)
    }

    fn sync_items(&self) -> Vec<SyncItemView> {
        self.client.sync_items()
    }

    fn sync_action(&self, host_id: &str, mutation_id: &str, action: SyncAction) -> Result<()> {
        self.client.sync_action(host_id, mutation_id, action)
    }

    fn global_env_sync_summary(&self) -> canban_types::GlobalEnvSyncSummary {
        self.client.global_env_sync_summary()
    }

    fn global_env_sync_status(&self) -> canban_types::GlobalEnvSyncStatus {
        self.client.global_env_sync_status()
    }

    fn trigger_global_env_sync(&self) -> Result<()> {
        self.client.sync_global_env_now();
        Ok(())
    }

    fn capabilities(&self) -> canban_client::ClientCapabilities {
        self.client.capabilities()
    }

    fn discovery_provider(&self) -> Option<Arc<dyn canban_client::LocalDiscoveryProvider>> {
        self.discovery_provider.clone()
    }

    fn ssh_provider(&self) -> Option<Arc<dyn canban_client::SshCapabilityProvider>> {
        self.ssh_provider.clone()
    }

    fn on_foreground(&self) {
        self.client.on_foreground();
    }

    fn remote_client(&self) -> Option<Arc<canban_client::RemoteClient>> {
        (!self.client.has_local_host()).then(|| self.client.clone())
    }
}
