//! Multi-host client (`MultiHostClient`, aliased as `RemoteClient`) driven by pluggable
//! [`HostConnector`] adapters, `Noise_XX` E2EE, Tokio async push streams, `canban-sync`
//! outbox/read-cache replay, and remote PTY transport.
use crate::{
    capabilities::{ClientCapabilities, GlobalEnvSyncProvider, LocalHostDriver},
    connector::{ConnectionLease, HostConnector, TcpConnector},
    entity_router::{EntityOwnershipIndex, normalize_card_thread_id_param},
    env_replication::GlobalEnvReplicator,
    pairing::PairingInvite,
    preferences::ClientPreferencesStore,
    push::{HeartbeatTimeout, state_marker},
    push_supervisor::{API_MISMATCH_RETRY_DELAY, host_supervisor_task, local_push_supervisor},
    remote_updater,
    session::{ApiMismatchError, SessionConnectRequest, SingleHostSession},
    slot::{
        OutboxStepCommit, RefreshedErrorState, RemoteHostSlot, StateUpdate, WakeFlags, WakeTicket,
        count_active_agents, extract_state_hash, parse_refreshed_snapshot,
    },
    snippet_replication::GlobalSnippetReplicator,
    store::{
        CredentialHostStore, CredentialStore, HostStore, load_or_create_client_keypair_with_store,
        outbox_path,
    },
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use canban_context::FsDurability;
use canban_sync::{
    Outbox, QueueDecision,
    outbox::{Mutation, MutationKind, MutationState, UpdateBase},
    replay::{
        DrainReport, FinishOutcome, MAX_REVISION_REBUILDS_PER_DRAIN, StepAction, StepDelivery,
        finish_step, needs_snapshot_refresh_on_error, prepare_next_step,
    },
};
use canban_terminal::session::PtyTransport;
use canban_transport::{ClientTransport, HostKeyMismatchError, RpcError, system_noise_rng};
use canban_types::{
    AppEvent, Clock, Config, DiscoveredCanbanHost, Failpoints, GlobalEnvSyncStatus,
    GlobalEnvSyncSummary, HostConnectionState, HostSummary, HostTransport, IdGen, RuntimeState,
    SavedHost, Snapshot, SyncAction, SyncItemState, SyncItemView, normalize_daemon_addr,
    system_clock, system_id_gen,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, RwLock, Weak},
    time::Duration,
};
use tokio::sync::{Notify, broadcast, mpsc, watch};

const DEFAULT_READ_CACHE_BUDGET: u64 = 20 * 1024 * 1024;

/// Configuration for [`RemoteClient`].
#[derive(Clone, Debug)]
pub struct RemoteClientConfig {
    pub data_dir: PathBuf,
    pub device_name: String,
    pub read_cache_budget_bytes: u64,
}

impl RemoteClientConfig {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            device_name: "Canban Mobile".to_owned(),
            read_cache_budget_bytes: DEFAULT_READ_CACHE_BUDGET,
        }
    }
}

/// Configuration options for constructing a [`MultiHostClient`] with custom storage, connectors,
/// capabilities, optional built-in `"local"` host, optional global-env replication provider, and
/// optional minimum remote API version.
pub struct MultiHostClientOptions {
    pub config: RemoteClientConfig,
    pub host_store: Arc<dyn HostStore>,
    pub connector: Arc<dyn HostConnector>,
    pub capabilities: ClientCapabilities,
    pub local_host: Option<Arc<dyn LocalHostDriver>>,
    pub global_env_provider: Option<Arc<dyn GlobalEnvSyncProvider>>,
    pub min_api_version: Option<u32>,
    pub clock: Arc<dyn Clock>,
    pub fs_durability: FsDurability,
}

/// Snapshot of a connected remote host's `Noise_XX + yamux/1` transport wire compression stats.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteTransportWireSnapshot {
    pub host_id: String,
    pub conn_gen: u64,
    pub zstd_enabled: bool,
    pub stats: canban_transport::TransportWireStats,
}

/// Real-time events emitted by [`RemoteClient`] across all connected hosts.
#[derive(Clone, Debug)]
pub enum ClientEvent {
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
        seq: u64,
        thread_id: String,
        patch: Option<Value>,
        message: Option<Value>,
    },
    OrchestrationDelta {
        host_id: String,
        seq: u64,
        thread_id: String,
        swarm_id: Option<String>,
        run_id: Option<String>,
        board_head_seq: Option<u64>,
    },
}

/// Shared multi-host Canban client managing pluggable transport connections, optional built-in
/// `"local"` primary host, Tokio push streams, offline read cache, and FIFO mutation replay across
/// saved hosts.
/// Read-only per-host resource snapshot for quiescence leak checks.
#[derive(Clone, Debug, Default)]
pub struct HostLeakProbe {
    pub host_id: String,
    pub outbox_len: usize,
    pub outbox_queued: usize,
    pub outbox_in_flight: usize,
    pub outbox_conflict: usize,
    pub outbox_failed: usize,
    pub draining: bool,
    pub has_transport: bool,
    pub read_cache_entries: usize,
    pub read_cache_resident: usize,
    pub read_cache_bytes: u64,
    pub read_cache_budget: u64,
}

pub struct MultiHostClient {
    config: RemoteClientConfig,
    host_store: Arc<dyn HostStore>,
    connector: Arc<dyn HostConnector>,
    capabilities: ClientCapabilities,
    pub(crate) local_host: Option<Arc<dyn LocalHostDriver>>,
    local_preferences: Option<ClientPreferencesStore>,
    local_summary_counts: Mutex<Option<(usize, usize, u64)>>,
    env_replicator: GlobalEnvReplicator,
    pub(crate) snippet_replicator: GlobalSnippetReplicator,
    min_api_version: Option<u32>,
    clock: Arc<dyn Clock>,
    id_gen: Arc<dyn IdGen>,
    fs_durability: FsDurability,
    failpoints: RwLock<Option<Arc<Failpoints>>>,
    pub(crate) hosts: RwLock<BTreeMap<String, RemoteHostSlot>>,
    entity_ownership: EntityOwnershipIndex,
    events: broadcast::Sender<ClientEvent>,
    local_wake_notify: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
    pub(crate) runtime_handle: tokio::runtime::Handle,
    owned_runtime: Option<tokio::runtime::Runtime>,
    self_weak: OnceLock<Weak<Self>>,
}

/// Backward-compatible alias for pure-remote callers (`canban-ios`, `canban-android`).
pub type RemoteClient = MultiHostClient;

impl Drop for MultiHostClient {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        let (clients, leases): (Vec<Arc<ClientTransport>>, Vec<ConnectionLease>) = {
            let mut guard = self.hosts.write().unwrap();
            let mut out = Vec::new();
            let mut leases = Vec::new();
            for slot in guard.values_mut() {
                let (client, lease) = slot.conn.detach_for_drop();
                leases.push(lease);
                if let Some(c) = client {
                    out.push(c);
                }
            }
            (out, leases)
        };
        for client in clients {
            client.close();
        }
        drop(leases);
        if let Some(rt) = self.owned_runtime.take() {
            if tokio::runtime::Handle::try_current().is_ok() {
                let _ = std::thread::spawn(move || {
                    rt.shutdown_timeout(Duration::from_secs(2));
                })
                .join();
            } else {
                rt.shutdown_timeout(Duration::from_secs(2));
            }
        }
    }
}

pub(crate) fn is_connection_error(err: &anyhow::Error) -> bool {
    if err
        .chain()
        .any(|cause| cause.downcast_ref::<RpcError>().is_some())
    {
        return false;
    }
    if err.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::WouldBlock
            )
        })
    }) {
        return true;
    }
    let msg = format!("{err:#}");
    let lower = msg.to_ascii_lowercase();
    lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
        || lower.contains("timed out")
        || lower.contains("not connected")
        || lower.contains("closed")
        || lower.contains("failed to connect")
        || lower.contains("network is unreachable")
        || lower.contains("host is unreachable")
}

fn is_timeout_error(err: &anyhow::Error) -> bool {
    if err
        .chain()
        .any(|cause| cause.downcast_ref::<RpcError>().is_some())
    {
        return false;
    }
    if err
        .chain()
        .any(|cause| cause.downcast_ref::<HeartbeatTimeout>().is_some())
    {
        return false;
    }
    if err.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
            )
        })
    }) {
        return false;
    }
    if err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
    }) {
        return true;
    }
    let lower = format!("{err:#}").to_ascii_lowercase();
    lower.contains("timed out")
        && !lower.contains("connection refused")
        && !lower.contains("connection reset")
        && !lower.contains("broken pipe")
        && !lower.contains("unexpected eof")
        && !lower.contains("closed")
}

pub(crate) fn is_auth_error(err: &anyhow::Error) -> bool {
    if let Some(rpc) = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<RpcError>())
    {
        return rpc.is_auth_failed();
    }
    let msg = format!("{err:#}").to_ascii_lowercase();
    msg.contains("auth_failed")
        || msg.contains("authentication failed")
        || msg.contains("unauthorized")
        || msg.contains("revoked")
        || msg.contains("invalid pairing")
        || msg.contains("not authorized")
        || msg.contains("-32001")
}

/// Identifies transient server-side SQLite lock contention or I/O faults that should
/// defer and retry queued outbox mutations rather than permanently failing the FIFO queue.
pub(crate) fn is_transient_storage_error(err: &anyhow::Error) -> bool {
    canban_sync::replay::is_transient_storage_error(&format!("{err:#}"))
}

/// Identifies transient server-side per-thread turn overlap or host agent concurrency budget
/// exhaustion when replaying a queued `chat.send` / `chat.steer` against a host/thread that
/// momentarily has an active turn settling or running.
fn is_transient_busy_error(err: &anyhow::Error) -> bool {
    canban_sync::replay::is_transient_busy_error(&format!("{err:#}"))
}

fn auth_failed_error(host_name: &str, error: &str) -> anyhow::Error {
    let trimmed = error.trim();
    if trimmed.to_ascii_lowercase().contains("auth_failed") {
        anyhow!("Host '{host_name}': {trimmed}")
    } else if trimmed.is_empty() {
        anyhow!("auth_failed: Host '{host_name}' requires re-authentication")
    } else {
        anyhow!("auth_failed: Host '{host_name}': {trimmed}")
    }
}

fn block_on_rt<F, T>(handle: &tokio::runtime::Handle, fut: F) -> T
where
    F: std::future::Future<Output = T> + Send,
    T: Send,
{
    if tokio::runtime::Handle::try_current().is_err() {
        return handle.block_on(fut);
    }
    std::thread::scope(|scope| {
        let h = handle.clone();
        scope
            .spawn(move || h.block_on(fut))
            .join()
            .expect("blocking Tokio bridge panicked")
    })
}

fn cache_and_augment_timeline(
    mut response: Value,
    method: &str,
    outbox: &Outbox,
    snapshot: &Snapshot,
    card_id: &str,
) -> Value {
    if method == "timeline.list" {
        canban_sync::augment_timeline_with_pending(outbox, snapshot, card_id, &mut response);
    }
    response
}

fn augment_chat_messages_with_pending(
    mut response: Value,
    outbox: &Outbox,
    thread_id: &str,
) -> Value {
    canban_sync::augment_chat_messages_with_pending(outbox, thread_id, &mut response);
    response
}

/// Outcome of a single remote RPC invocation with uniform success/auth/connection classification.
enum RemoteRpcOutcome {
    Ok {
        value: Value,
        client: Arc<ClientTransport>,
    },
    AuthDisconnected(anyhow::Error),
    ConnectionDropped {
        err: anyhow::Error,
        disconnected: bool,
    },
    RpcError(anyhow::Error),
    NotConnected,
}

/// Cohesive parameter bundle for [`MultiHostClient::enqueue_offline_mutation`].
struct PendingOfflineMutation<'a> {
    host_id: &'a str,
    kind: MutationKind,
    mutation_id: String,
    params: Value,
    sent_before_drop: bool,
    should_drain: bool,
}

#[derive(Clone, Copy)]
enum PostWriteStrategy {
    /// On-demand workspace file operations: skip snapshot write-gen, qualification, and events.
    Passthrough,
    /// Config/env writes: apply locally into slot cache and wake host if push stream is inactive.
    LocalConfigWrite,
    /// Standard mutations: update read cache, claim/forget entities, qualify response, and wake
    /// host only when push stream is inactive.
    PushOrWake,
    /// Structural mutations (default): claim entities, qualify response, and perform an immediate
    /// inline `app.state` refresh.
    ImmediateRefresh,
}

#[derive(Clone, Copy)]
enum EntityOwnershipOp {
    /// Claim entity ID at a JSON object path and rewrite in place if host-qualified on collision.
    ClaimPath(&'static [&'static str]),
    /// Forget acknowledged ownership of an entity ID at a JSON object path after deletion.
    ForgetPath(&'static [&'static str]),
    /// Claim `workflow.trigger` started card (`card.id` or `card_id`, propagating `card_thread_id`
    /// and `run.card_id`) and run (`run.id`).
    ClaimWorkflowTrigger,
    /// Claim `bot.create` bot (`bot.id`, propagating `thread.bot_id` and `thread.owner.bot_id`)
    /// and thread (`thread.id`).
    ClaimBotCreate,
}

#[derive(Clone, Copy)]
struct PostWriteSpec {
    strategy: PostWriteStrategy,
    pre_qualify: &'static [EntityOwnershipOp],
    post_qualify: &'static [EntityOwnershipOp],
}

impl PostWriteSpec {
    fn for_method(method: &str) -> Self {
        match method {
            "workspace.file.list"
            | "workspace.file.search"
            | "workspace.file.read"
            | "workspace.file.read_chunk"
            | "workspace.file.save"
            | "workspace.file.save_as" => Self {
                strategy: PostWriteStrategy::Passthrough,
                pre_qualify: &[],
                post_qualify: &[],
            },
            "config.agents.save" | "agent.setup" | "scheduler.configure" | "env.save" => Self {
                strategy: PostWriteStrategy::LocalConfigWrite,
                pre_qualify: &[],
                post_qualify: &[],
            },
            "card.create" | "github.issue.add" | "github.item.add" | "terminal.create" => Self {
                strategy: PostWriteStrategy::PushOrWake,
                pre_qualify: &[],
                post_qualify: &[EntityOwnershipOp::ClaimPath(&["id"])],
            },
            "chat.thread.create" => Self {
                strategy: PostWriteStrategy::PushOrWake,
                pre_qualify: &[EntityOwnershipOp::ClaimPath(&["thread", "id"])],
                post_qualify: &[],
            },
            "chat.thread.delete" => Self {
                strategy: PostWriteStrategy::PushOrWake,
                pre_qualify: &[EntityOwnershipOp::ForgetPath(&["thread_id"])],
                post_qualify: &[],
            },
            "snippet.create" => Self {
                strategy: PostWriteStrategy::PushOrWake,
                pre_qualify: &[EntityOwnershipOp::ClaimPath(&["snippet", "id"])],
                post_qualify: &[],
            },
            "snippet.delete" => Self {
                strategy: PostWriteStrategy::PushOrWake,
                pre_qualify: &[EntityOwnershipOp::ForgetPath(&["id"])],
                post_qualify: &[],
            },
            "workflow.trigger" => Self {
                strategy: PostWriteStrategy::PushOrWake,
                pre_qualify: &[EntityOwnershipOp::ClaimWorkflowTrigger],
                post_qualify: &[],
            },
            "autopilot.start" | "autopilot.pause" | "autopilot.drain" | "autopilot.resume"
            | "autopilot.stop" | "autopilot.update" => Self {
                strategy: PostWriteStrategy::PushOrWake,
                pre_qualify: &[EntityOwnershipOp::ClaimPath(&["autopilot", "thread_id"])],
                post_qualify: &[],
            },
            "card.update"
            | "card.move"
            | "card.resolve"
            | "card.reopen"
            | "card.hold_auto_merge"
            | "comment.add"
            | "comment.update"
            | "comment.delete"
            | "notifications.read"
            | "schedule.toggle"
            | "action.resolve"
            | "chat.send"
            | "chat.steer"
            | "chat.cancel"
            | "chat.new_context"
            | "chat.thread.update"
            | "chat.mark_read"
            | "snippet.update"
            | "snippet.record_use"
            | "workflow.queue.cancel" => Self {
                strategy: PostWriteStrategy::PushOrWake,
                pre_qualify: &[],
                post_qualify: &[],
            },
            "bot.create" => Self {
                strategy: PostWriteStrategy::ImmediateRefresh,
                pre_qualify: &[EntityOwnershipOp::ClaimBotCreate],
                post_qualify: &[],
            },
            _ => Self {
                strategy: PostWriteStrategy::ImmediateRefresh,
                pre_qualify: &[],
                post_qualify: &[],
            },
        }
    }
}

fn json_str_at_path<'a>(val: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = val;
    for &key in path {
        cur = cur.get(key)?;
    }
    cur.as_str().filter(|s| !s.trim().is_empty())
}

fn set_json_str_at_path(val: &mut Value, path: &[&str], replacement: String) {
    let Some((&last, parents)) = path.split_last() else {
        return;
    };
    let mut cur = val;
    for &key in parents {
        let Some(next) = cur.get_mut(key) else {
            return;
        };
        cur = next;
    }
    if let Some(obj) = cur.as_object_mut() {
        obj.insert(last.to_owned(), json!(replacement));
    }
}

impl MultiHostClient {
    fn default_remote_options(
        config: RemoteClientConfig,
        connector: Arc<dyn HostConnector>,
        capabilities: ClientCapabilities,
    ) -> MultiHostClientOptions {
        let host_store = Arc::new(CredentialHostStore::new(config.data_dir.clone()));
        MultiHostClientOptions {
            config,
            host_store,
            connector,
            capabilities,
            local_host: None,
            global_env_provider: None,
            min_api_version: None,
            clock: system_clock(),
            fs_durability: FsDurability::Full,
        }
    }

    /// Creates a new [`MultiHostClient`] owning a multi-thread Tokio runtime using the built-in
    /// [`TcpConnector`] and [`ClientCapabilities::mobile()`].
    pub fn new(config: RemoteClientConfig, creds: Arc<dyn CredentialStore>) -> Result<Arc<Self>> {
        let kp = Arc::new(load_or_create_client_keypair_with_store(
            creds.as_ref(),
            system_noise_rng().as_ref(),
        )?);
        Self::with_connector(
            config,
            creds,
            Arc::new(TcpConnector::new(kp)),
            ClientCapabilities::mobile(),
        )
    }

    /// Creates a new [`MultiHostClient`] with custom transport connector(s) and runtime capabilities.
    pub fn with_connector(
        config: RemoteClientConfig,
        _creds: Arc<dyn CredentialStore>,
        connector: Arc<dyn HostConnector>,
        capabilities: ClientCapabilities,
    ) -> Result<Arc<Self>> {
        Self::from_options(Self::default_remote_options(
            config,
            connector,
            capabilities,
        ))
    }

    /// Creates a new [`MultiHostClient`] bound to an existing caller Tokio runtime handle.
    pub fn with_runtime(
        config: RemoteClientConfig,
        creds: Arc<dyn CredentialStore>,
        runtime_handle: tokio::runtime::Handle,
    ) -> Result<Arc<Self>> {
        let kp = Arc::new(load_or_create_client_keypair_with_store(
            creds.as_ref(),
            system_noise_rng().as_ref(),
        )?);
        Self::with_runtime_and_connector(
            config,
            creds,
            Arc::new(TcpConnector::new(kp)),
            ClientCapabilities::mobile(),
            runtime_handle,
        )
    }

    /// Creates a new [`MultiHostClient`] bound to an existing runtime with custom connector(s) and capabilities.
    pub fn with_runtime_and_connector(
        config: RemoteClientConfig,
        _creds: Arc<dyn CredentialStore>,
        connector: Arc<dyn HostConnector>,
        capabilities: ClientCapabilities,
        runtime_handle: tokio::runtime::Handle,
    ) -> Result<Arc<Self>> {
        Self::from_options_with_runtime(
            Self::default_remote_options(config, connector, capabilities),
            runtime_handle,
        )
    }

    /// Creates a new [`MultiHostClient`] owning a multi-thread Tokio runtime from full options
    /// (used by Desktop to inject a local host driver, `config/hosts.json` store, SSH connector,
    /// global-env replication provider, and minimum API version).
    pub fn from_options(options: MultiHostClientOptions) -> Result<Arc<Self>> {
        Self::build(options, None, system_id_gen(), None)
    }

    /// Creates a new [`MultiHostClient`] owning a multi-thread Tokio runtime from full options
    /// with a custom [`IdGen`] for deterministic client-side IDs, request keys, and AEAD nonces.
    pub fn from_options_with_id_gen(
        options: MultiHostClientOptions,
        id_gen: Arc<dyn IdGen>,
    ) -> Result<Arc<Self>> {
        Self::build(options, None, id_gen, None)
    }

    /// Creates a new [`MultiHostClient`] bound to an existing Tokio runtime from full options.
    pub fn from_options_with_runtime(
        options: MultiHostClientOptions,
        runtime_handle: tokio::runtime::Handle,
    ) -> Result<Arc<Self>> {
        Self::build(options, Some(runtime_handle), system_id_gen(), None)
    }

    /// Creates a new [`MultiHostClient`] bound to an existing Tokio runtime from full options
    /// with a custom [`IdGen`] (used in DST to inject `DeterministicIdGen`).
    pub fn from_options_with_runtime_and_id_gen(
        options: MultiHostClientOptions,
        runtime_handle: tokio::runtime::Handle,
        id_gen: Arc<dyn IdGen>,
    ) -> Result<Arc<Self>> {
        Self::build(options, Some(runtime_handle), id_gen, None)
    }

    /// Creates a new [`MultiHostClient`] bound to an existing Tokio runtime from full options
    /// with a custom [`IdGen`] and optional per-instance [`Failpoints`] registry (used in DST
    /// for outbox mid-write truncation crash windows).
    pub fn from_options_with_runtime_id_gen_and_failpoints(
        options: MultiHostClientOptions,
        runtime_handle: tokio::runtime::Handle,
        id_gen: Arc<dyn IdGen>,
        failpoints: Option<Arc<Failpoints>>,
    ) -> Result<Arc<Self>> {
        Self::build(options, Some(runtime_handle), id_gen, failpoints)
    }

    /// Updates the optional per-instance [`Failpoints`] registry on this client and propagates
    /// it to every active remote host outbox.
    pub fn set_failpoints(&self, failpoints: Option<Arc<Failpoints>>) {
        *self.failpoints.write().unwrap() = failpoints.clone();
        let guard = self.hosts.read().unwrap();
        for slot in guard.values() {
            slot.sync.set_failpoints(failpoints.clone());
        }
    }

    /// Returns the optional per-instance [`Failpoints`] registry attached to this client.
    pub fn failpoints(&self) -> Option<Arc<Failpoints>> {
        self.failpoints.read().unwrap().clone()
    }

    /// Number of subscription heartbeat timeouts observed for this remote slot.
    pub fn heartbeat_timeouts(&self, host_id: &str) -> u64 {
        self.hosts
            .read()
            .unwrap()
            .get(host_id)
            .map_or(0, |slot| slot.conn.heartbeat_timeouts())
    }

    fn build(
        options: MultiHostClientOptions,
        runtime_handle: Option<tokio::runtime::Handle>,
        id_gen: Arc<dyn IdGen>,
        failpoints: Option<Arc<Failpoints>>,
    ) -> Result<Arc<Self>> {
        let (runtime_handle, owned_runtime) = match runtime_handle {
            Some(handle) => (handle, None),
            None => {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .thread_name("canban-client")
                    .build()
                    .context("Failed to build MultiHostClient Tokio runtime")?;
                let handle = runtime.handle().clone();
                (handle, Some(runtime))
            }
        };
        let _rt_guard = runtime_handle.enter();
        let MultiHostClientOptions {
            config,
            host_store,
            connector,
            capabilities,
            local_host,
            global_env_provider,
            min_api_version,
            clock,
            fs_durability,
        } = options;
        let saved = host_store.load_hosts();
        let mut slots = BTreeMap::new();
        let mut initial_entity_hosts = BTreeMap::new();
        for host in saved {
            if !connector.supports(&host.transport) {
                continue;
            }
            let slot = RemoteHostSlot::from_saved(
                host,
                &config.data_dir,
                config.read_cache_budget_bytes,
                fs_durability,
                failpoints.clone(),
            );
            if slot.cache.has_cached_data() {
                for (k, v) in &slot.cache.snapshot().client.entity_hosts {
                    initial_entity_hosts.insert(k.clone(), v.clone());
                }
            }
            slots.insert(slot.saved.id.clone(), slot);
        }

        let (events, _) = broadcast::channel(2048);
        let (shutdown_tx, _) = watch::channel(false);
        let local_preferences = local_host
            .is_none()
            .then(|| ClientPreferencesStore::open(&config.data_dir, fs_durability));
        let client = Arc::new(Self {
            config,
            host_store,
            connector,
            capabilities,
            local_host,
            local_preferences,
            local_summary_counts: Mutex::new(None),
            env_replicator: GlobalEnvReplicator::new(global_env_provider),
            snippet_replicator: GlobalSnippetReplicator::new(),
            min_api_version,
            clock,
            id_gen,
            fs_durability,
            failpoints: RwLock::new(failpoints),
            hosts: RwLock::new(slots),
            entity_ownership: EntityOwnershipIndex::new(initial_entity_hosts),
            events,
            local_wake_notify: Arc::new(Notify::new()),
            shutdown_tx,
            runtime_handle,
            owned_runtime,
            self_weak: OnceLock::new(),
        });
        let _ = client.self_weak.set(Arc::downgrade(&client));

        if let Some(local) = client.local_host.clone() {
            let weak = Arc::downgrade(&client);
            let shutdown_rx = client.shutdown_tx.subscribe();
            let local_wake = Arc::clone(&client.local_wake_notify);
            client.runtime_handle.spawn(async move {
                local_push_supervisor(weak, local, local_wake, shutdown_rx).await;
            });
        }

        let enabled_ids: Vec<String> = {
            let guard = client.hosts.read().unwrap();
            guard
                .values()
                .filter(|s| s.saved.enabled)
                .map(|s| s.saved.id.clone())
                .collect()
        };
        for host_id in enabled_ids {
            client.spawn_supervisor(&host_id);
        }

        Ok(client)
    }

    /// Runtime capabilities advertised by this client instance.
    pub fn capabilities(&self) -> ClientCapabilities {
        self.capabilities
    }

    pub(crate) fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    pub(crate) fn hosts_lock(&self) -> &RwLock<BTreeMap<String, RemoteHostSlot>> {
        &self.hosts
    }

    pub(crate) fn next_id(&self) -> String {
        self.id_gen.next_id()
    }

    pub(crate) fn connector_ref(&self) -> &dyn HostConnector {
        self.connector.as_ref()
    }

    pub(crate) fn device_name(&self) -> &str {
        &self.config.device_name
    }

    pub(crate) fn min_api_version(&self) -> Option<u32> {
        self.min_api_version
    }

    pub(crate) fn clock_ref(&self) -> &dyn Clock {
        self.clock.as_ref()
    }

    pub(crate) fn is_active_host_session(&self, host_id: &str, epoch: u64, conn_gen: u64) -> bool {
        let guard = self.hosts.read().unwrap();
        guard
            .get(host_id)
            .is_some_and(|s| s.is_active_session(epoch, conn_gen))
    }

    pub(crate) fn deactivate_push_stream(&self, host_id: &str, conn_gen: u64) {
        let mut guard = self.hosts.write().unwrap();
        if let Some(slot) = guard.get_mut(host_id) {
            slot.conn.deactivate_push_stream(conn_gen);
        }
    }

    /// Returns `true` when this client's configured [`HostConnector`] supports `transport`.
    pub fn supports_transport(&self, transport: &HostTransport) -> bool {
        self.connector.supports(transport)
    }

    /// Returns the local daemon home directory when backed by a built-in `"local"` host.
    pub fn local_home(&self) -> Option<PathBuf> {
        self.local_host.as_ref().map(|l| l.home().to_path_buf())
    }

    /// Returns `true` when this client manages a built-in `"local"` primary host.
    pub fn has_local_host(&self) -> bool {
        self.local_host.is_some()
    }

    fn handles_utility_locally(&self, method: &str, params: &Value) -> bool {
        self.local_preferences.is_some()
            && matches!(method, "utilities.state" | "utilities.configure")
            && params["host_id"]
                .as_str()
                .map(str::trim)
                .is_none_or(|h| h.is_empty() || h == "local")
    }

    fn call_local_preferences(&self, method: &str, params: Value) -> Result<Value> {
        let store = self
            .local_preferences
            .as_ref()
            .context("Local client preferences unavailable")?;
        match method {
            "utilities.state" => {
                ensure!(
                    params["execution"].is_null(),
                    "Desktop utilities require a user action"
                );
                Ok(store.state())
            }
            "utilities.configure" => {
                let (state, changed) = store.configure(params)?;
                if changed {
                    self.emit(ClientEvent::UtilitiesChanged {
                        host_id: "local".into(),
                        state: state.clone(),
                    });
                }
                Ok(state)
            }
            _ => bail!("Unknown local preference operation: {method}"),
        }
    }

    /// Sends an RPC directly to the built-in `"local"` primary host (or device-local preferences
    /// store for `utilities.state`/`utilities.configure`, falling back to [`Self::call_routed`]
    /// when running pure-remote without a local daemon).
    pub fn call_local(&self, method: &str, params: Value) -> Result<Value> {
        if let Some(local) = &self.local_host {
            local.call(method, params)
        } else if self.handles_utility_locally(method, &params) {
            self.call_local_preferences(method, params)
        } else {
            self.call_routed(method, params, None)
        }
    }

    /// Returns `Noise_XX + yamux/1` transport wire compression stats for every currently connected
    /// remote host.
    pub fn remote_transport_wire_stats(&self) -> Vec<RemoteTransportWireSnapshot> {
        let guard = self.hosts.read().unwrap();
        let mut out = Vec::new();
        for (host_id, slot) in guard.iter() {
            if let Some(client) = slot.conn.client()
                && let Some(stats) = client.transport_wire_stats()
            {
                out.push(RemoteTransportWireSnapshot {
                    host_id: host_id.clone(),
                    conn_gen: slot.conn.conn_gen(),
                    zstd_enabled: client.zstd_enabled(),
                    stats,
                });
            }
        }
        out
    }

    /// Returns the active underlying [`ClientTransport`] for `host_id` (including `"local"`).
    pub fn transport_for_host(&self, host_id: &str) -> Result<Arc<ClientTransport>> {
        if (host_id.is_empty() || host_id == "local")
            && let Some(local) = &self.local_host
        {
            return Ok(local.transport());
        }
        let guard = self.hosts.read().unwrap();
        let slot = guard
            .get(host_id)
            .with_context(|| format!("Unknown Canban host '{host_id}'"))?;
        if let Some(client) = slot.conn.client_cloned() {
            return Ok(client);
        }
        if let HostConnectionState::AuthFailed { error } = slot.conn.state() {
            return Err(auth_failed_error(&slot.saved.name, error));
        }
        if let HostConnectionState::KeyMismatch { error, .. } = slot.conn.state() {
            return Err(anyhow!("Host '{}': {error}", slot.saved.name));
        }
        bail!(
            "Host '{}' is currently unavailable ({})",
            slot.saved.name,
            slot.conn.state().short_status()
        )
    }

    fn slot_auth_failed_error(&self, host_id: &str) -> Option<anyhow::Error> {
        let guard = self.hosts.read().unwrap();
        guard.get(host_id).and_then(|slot| match slot.conn.state() {
            HostConnectionState::AuthFailed { error } if !slot.conn.has_client() => {
                Some(auth_failed_error(&slot.saved.name, error))
            }
            HostConnectionState::KeyMismatch { error, .. } if !slot.conn.has_client() => {
                Some(anyhow!("Host '{}': {error}", slot.saved.name))
            }
            _ => None,
        })
    }

    /// Returns `true` when `host_id` is currently waiting for a scheduled retry deadline
    /// (for example, the 30-second backoff after an `ApiMismatch` probe).
    pub fn is_retry_backed_off(&self, host_id: &str) -> bool {
        let now_ms = self.now_ms();
        self.hosts
            .read()
            .unwrap()
            .get(host_id)
            .is_some_and(|s| s.wake.is_backed_off(now_ms))
    }

    /// Clears any scheduled retry backoff for `host_id` so the next probe runs immediately.
    pub fn clear_retry_backoff(&self, host_id: &str) {
        if let Some(slot) = self.hosts.write().unwrap().get_mut(host_id) {
            slot.wake.clear_retry();
        }
    }

    fn local_summary(&self, local: &dyn LocalHostDriver) -> HostSummary {
        let local_cfg = local.config();
        let (local_active, local_projects, last_synced_at) = self
            .local_summary_counts
            .lock()
            .unwrap()
            .map(|(active, projects, synced_at)| (active, projects, Some(synced_at)))
            .unwrap_or((0, 0, None));
        HostSummary {
            id: "local".into(),
            name: canban_types::LOCAL_HOST_NAME.into(),
            is_local: true,
            transport_label: "Local socket".into(),
            endpoint_label: local.endpoint_label(),
            ssh_target: None,
            server_id: local.server_id(),
            server_pubkey_fingerprint: None,
            connection: HostConnectionState::Connected {
                rtt_ms: 0,
                api_version: local.api_version(),
                version: local.version(),
                platform: local.platform(),
            },
            active_agents: local_active,
            max_agents: local_cfg.scheduler.max_agents,
            project_count: local_projects,
            reconnect_count: 0,
            last_synced_at,
            pending_mutations: 0,
            sync_conflicts: 0,
            next_retry_at: None,
        }
    }

    fn replace_host_entity_owners(&self, host_id: &str, snap_entities: &BTreeMap<String, String>) {
        assert!(
            !host_id.is_empty() && host_id != "local",
            "client entity_hosts invariant violated: replace_host_entity_owners called with invalid remote host_id '{host_id}'"
        );
        if self.local_host.is_some() {
            // On Desktop, `"local"` owns all Global prompt snippets (replicated bidirectionally
            // via `GlobalSnippetReplicator`); never let remote snapshots claim Global snippet IDs.
            let remote_global_snippet_ids: std::collections::BTreeSet<String> = {
                let guard = self.hosts.read().unwrap();
                guard
                    .get(host_id)
                    .map(|slot| {
                        slot.cache
                            .snapshot()
                            .prompt_snippets
                            .iter()
                            .filter(|ps| ps.scope == canban_types::PromptSnippetScope::Global)
                            .map(|ps| ps.id.clone())
                            .collect()
                    })
                    .unwrap_or_default()
            };
            if !remote_global_snippet_ids.is_empty() {
                let filtered: BTreeMap<String, String> = snap_entities
                    .iter()
                    .filter(|(k, _)| !remote_global_snippet_ids.contains(*k))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                self.entity_ownership
                    .replace_host_owners(host_id, &filtered);
                return;
            }
        }
        self.entity_ownership
            .replace_host_owners(host_id, snap_entities);
    }

    fn qualify_remote_response(&self, host_id: &str, val: &mut Value) {
        assert!(
            !host_id.is_empty() && host_id != "local",
            "client entity_hosts invariant violated: qualify_remote_response called with invalid remote host_id '{host_id}'"
        );
        self.entity_ownership.qualify_remote_response(host_id, val);
    }

    fn upgrade_self(&self) -> Option<Arc<Self>> {
        self.self_weak.get().and_then(Weak::upgrade)
    }

    pub(crate) fn emit(&self, event: ClientEvent) {
        let _ = self.events.send(event);
    }

    pub(crate) fn emit_host(&self, host_id: &str, event: AppEvent) {
        self.emit(ClientEvent::Host {
            host_id: host_id.to_owned(),
            event,
        });
    }

    pub(crate) fn schedule_host_retry(&self, host_id: &str, epoch: u64, delay: Duration) {
        let now_ms = self.now_ms();
        let changed = {
            let mut guard = self.hosts.write().unwrap();
            if let Some(slot) = guard.get_mut(host_id)
                && slot.can_schedule_retry(epoch)
            {
                slot.wake.schedule_retry(now_ms, delay)
            } else {
                false
            }
        };
        if changed {
            self.emit_host(
                host_id,
                AppEvent::Changed {
                    topic: "host",
                    card_id: None,
                },
            );
        }
    }

    pub(crate) fn mark_slot_dialing(&self, host_id: &str, epoch: u64) {
        let changed = {
            let mut guard = self.hosts.write().unwrap();
            if let Some(slot) = guard.get_mut(host_id)
                && slot.saved.enabled
                && slot.conn.supervisor_epoch() == epoch
                && !slot.conn.has_client()
                && !slot.updating
            {
                let had_retry = slot.wake.clear_retry();
                let state_changed = slot.conn.set_state(HostConnectionState::Connecting);
                had_retry || state_changed
            } else {
                false
            }
        };
        if changed {
            self.emit_host(
                host_id,
                AppEvent::Changed {
                    topic: "host",
                    card_id: None,
                },
            );
        }
    }

    fn persist_locked(&self, hosts: &BTreeMap<String, RemoteHostSlot>) -> Result<()> {
        let saved: Vec<SavedHost> = hosts.values().map(|s| s.saved.clone()).collect();
        self.host_store.save_hosts(&saved)
    }

    fn spawn_supervisor(&self, host_id: &str) {
        let Some(this) = self.upgrade_self() else {
            return;
        };
        let (epoch, old_ticket, notify) = {
            let mut guard = self.hosts.write().unwrap();
            let Some(slot) = guard.get_mut(host_id) else {
                return;
            };
            let epoch = slot.conn.bump_supervisor_epoch();
            let (prev_ticket, next_notify) = slot.wake.replace_channel();
            (epoch, prev_ticket, next_notify)
        };
        old_ticket.wake_all_waiters();
        let weak = Arc::downgrade(&this);
        let hid = host_id.to_owned();
        let shutdown_rx = self.shutdown_tx.subscribe();
        self.runtime_handle.spawn(async move {
            host_supervisor_task(weak, hid, epoch, notify, shutdown_rx).await;
        });
    }

    /// Executes a future on this client's managed multi-thread Tokio runtime.
    pub fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.runtime_handle.block_on(future)
    }

    /// Subscribes to [`ClientEvent`] notifications on an unbounded mpsc channel.
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<ClientEvent> {
        self.subscribe_mapped(|ev| ev)
    }

    /// Subscribes and transforms each [`ClientEvent`] inside `canban-client`'s own Tokio runtime.
    pub fn subscribe_mapped<T, F>(&self, map: F) -> mpsc::UnboundedReceiver<T>
    where
        T: Send + 'static,
        F: Fn(ClientEvent) -> T + Send + Sync + 'static,
    {
        let mut rx = self.events.subscribe();
        let weak = self.self_weak.get().cloned();
        let has_local = self.local_host.is_some();
        let (tx, out_rx) = mpsc::unbounded_channel();
        self.runtime_handle.spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        if tx.send(map(ev)).is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        canban_types::dst_mark!("multi_host.push_lag_resync");
                        // A lagged broadcast window may have dropped `ChatDelta(Completed)` or
                        // `StateChanged` frames; synthesize `topic: "resync"` so subscribers
                        // bump `ui.chats.epoch` and perform a full snapshot + thread reconcile.
                        let mut host_ids: Vec<String> = Vec::new();
                        if has_local {
                            host_ids.push("local".into());
                        }
                        if let Some(rc) = weak.as_ref().and_then(Weak::upgrade) {
                            let guard = rc.hosts.read().unwrap();
                            for (id, slot) in guard.iter() {
                                if slot.saved.enabled {
                                    host_ids.push(id.clone());
                                }
                            }
                        }
                        if host_ids.is_empty() {
                            host_ids.push("local".into());
                        }
                        let mut receiver_closed = false;
                        for host_id in host_ids {
                            if tx
                                .send(map(ClientEvent::Host {
                                    host_id,
                                    event: AppEvent::Changed {
                                        topic: "resync",
                                        card_id: None,
                                    },
                                }))
                                .is_err()
                            {
                                receiver_closed = true;
                                break;
                            }
                        }
                        if receiver_closed {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        out_rx
    }

    /// Notifies supervisors when the host OS brings the client app back to the foreground.
    pub fn on_foreground(&self) {
        let (tickets, changed_ids): (Vec<WakeTicket>, Vec<String>) = {
            let mut guard = self.hosts.write().unwrap();
            let mut list = Vec::new();
            let mut changed = Vec::new();
            for (id, slot) in guard.iter_mut() {
                if !slot.saved.enabled || slot.updating {
                    continue;
                }
                if matches!(slot.conn.state(), HostConnectionState::KeyMismatch { .. }) {
                    continue;
                }
                if matches!(slot.conn.state(), HostConnectionState::AuthFailed { .. }) {
                    let is_tailscale = matches!(
                        &slot.saved.transport,
                        HostTransport::Tcp {
                            tailscale_auth: true,
                            ..
                        }
                    );
                    if !is_tailscale {
                        continue;
                    }
                }
                let had_retry = slot.wake.clear_retry();
                let state_changed =
                    !slot.conn.has_client() && slot.conn.set_state(HostConnectionState::Connecting);
                if had_retry || state_changed {
                    changed.push(id.clone());
                }
                list.push(
                    slot.wake
                        .signal(WakeFlags::EXPLICIT_REFRESH | WakeFlags::RECONNECT),
                );
            }
            (list, changed)
        };
        for id in changed_ids {
            self.emit_host(
                &id,
                AppEvent::Changed {
                    topic: "host",
                    card_id: None,
                },
            );
        }
        self.local_wake_notify.notify_one();
        for ticket in tickets {
            ticket.wake();
        }
    }

    /// Wakes reconnect/resync loops for `host_id` (or all enabled hosts when `None`).
    pub fn reconnect(&self, host_id: Option<&str>) {
        let (tickets, changed_ids): (Vec<WakeTicket>, Vec<String>) = {
            let mut guard = self.hosts.write().unwrap();
            let mut list = Vec::new();
            let mut changed = Vec::new();
            for (id, slot) in guard.iter_mut() {
                if host_id.is_some_and(|target| target != id) {
                    continue;
                }
                if !slot.saved.enabled || slot.updating {
                    continue;
                }
                let had_retry = slot.wake.clear_retry();
                if slot.conn.has_client() {
                    slot.clear_connection(HostConnectionState::Connecting);
                    changed.push(id.clone());
                } else if slot.conn.set_state(HostConnectionState::Connecting) || had_retry {
                    changed.push(id.clone());
                }
                list.push(
                    slot.wake
                        .signal(WakeFlags::RECONNECT | WakeFlags::EXPLICIT_REFRESH),
                );
            }
            (list, changed)
        };
        for id in changed_ids {
            self.emit_host(
                &id,
                AppEvent::Changed {
                    topic: "host",
                    card_id: None,
                },
            );
        }
        if host_id.is_none() || host_id == Some("local") {
            self.local_wake_notify.notify_one();
        }
        for ticket in tickets {
            ticket.wake();
        }
    }

    /// Wakes supervisor(s) without tearing down healthy connections or retrying halted hosts.
    pub fn wake_host(&self, host_id: &str) {
        if let Some(ticket) = self
            .hosts
            .read()
            .unwrap()
            .get(host_id)
            .filter(|s| !s.conn.is_halted())
            .map(|s| s.wake.signal(WakeFlags::EXPLICIT_REFRESH))
        {
            ticket.wake();
        }
    }

    /// Wakes a host supervisor to retry deferred outbox mutations without requesting a
    /// redundant full `app.state` refresh when an active push stream is already live.
    fn wake_host_for_outbox_drain(&self, host_id: &str) {
        if let Some(ticket) = self
            .hosts
            .read()
            .unwrap()
            .get(host_id)
            .filter(|s| !s.conn.is_halted())
            .map(|s| s.wake.signal(WakeFlags::OUTBOX_DRAIN))
        {
            ticket.wake();
        }
    }

    /// Wakes all remote host supervisors without tearing down healthy connections or retrying halted hosts.
    pub fn wake_all(&self) {
        let tickets: Vec<WakeTicket> = self
            .hosts
            .read()
            .unwrap()
            .values()
            .filter(|s| !s.conn.is_halted())
            .map(|s| s.wake.signal(WakeFlags::EXPLICIT_REFRESH))
            .collect();
        for t in tickets {
            t.wake();
        }
    }

    /// Blocks until every enabled host completes one connect/refresh + outbox drain pass.
    pub fn poll_remotes_once(&self) {
        block_on_rt(&self.runtime_handle, self.poll_remotes_once_async());
    }

    /// Runs one immediate connect/refresh + outbox drain pass across all enabled hosts.
    pub async fn poll_remotes_once_async(&self) {
        let Some(this) = self.upgrade_self() else {
            return;
        };
        let now_ms = self.now_ms();
        let host_ids: Vec<String> = {
            let guard = self.hosts.read().unwrap();
            guard
                .values()
                .filter(|s| {
                    s.saved.enabled
                        && !s.updating
                        && !s.conn.is_halted()
                        && (s.conn.has_client() || !s.wake.is_backed_off(now_ms))
                })
                .map(|s| s.saved.id.clone())
                .collect()
        };
        let mut set = tokio::task::JoinSet::new();
        for host_id in host_ids {
            let c = Arc::clone(&this);
            set.spawn(async move {
                let _ = c.sync_one_host_once(&host_id).await;
            });
        }
        while set.join_next().await.is_some() {}
    }

    /// Pairs with the exact single address encoded in a QR/deep-link [`PairingInvite`].
    pub async fn pair_with_invite(
        &self,
        invite: &PairingInvite,
        display_name: Option<&str>,
    ) -> Result<HostSummary> {
        self.pair_internal(None, invite, display_name, None, false)
            .await
    }

    /// Pairs directly with a same-account Tailscale Canban daemon without a pairing URI/code.
    pub async fn pair_tailscale_host(
        &self,
        addr: &str,
        display_name: Option<&str>,
        server_id: Option<&str>,
    ) -> Result<HostSummary> {
        let invite = PairingInvite::tailscale(addr, display_name, server_id).ok_or_else(|| {
            anyhow!(
                "Address `{addr}` is not a Tailscale endpoint; pair with a canban:// URI instead"
            )
        })?;
        self.pair_with_invite(&invite, display_name).await
    }

    /// Queries an already-connected host (`via_host_id` or the first connected host) for
    /// reachable Canban daemons on its saved host list and Tailnet, excluding already-paired hosts.
    pub async fn discover_canban_hosts(
        &self,
        via_host_id: Option<&str>,
    ) -> Result<Vec<DiscoveredCanbanHost>> {
        let via_client = {
            let guard = self.hosts.read().unwrap();
            if let Some(hid) = via_host_id {
                guard.get(hid).and_then(|s| s.conn.client_cloned())
            } else {
                guard
                    .values()
                    .find(|s| s.conn.is_connected() && s.conn.has_client())
                    .or_else(|| guard.values().find(|s| s.conn.has_client()))
                    .and_then(|s| s.conn.client_cloned())
            }
        }
        .context("Connect to at least one Canban host before discovering Tailnet machines")?;

        let raw = match via_client
            .call_async("host.discover_canban", &json!({}))
            .await
        {
            Ok(val) => val,
            Err(err) => {
                let msg = format!("{err:#}");
                if msg.contains("Unknown operation") && msg.contains("host.discover_canban") {
                    return Ok(Vec::new());
                }
                return Err(err);
            }
        };

        let items: Vec<DiscoveredCanbanHost> =
            serde_json::from_value(raw["hosts"].clone()).unwrap_or_default();
        let (known_sids, known_addrs) = {
            let guard = self.hosts.read().unwrap();
            let mut sids = BTreeSet::new();
            let mut addrs = BTreeSet::new();
            for slot in guard.values() {
                if let Some(sid) = slot.saved.server_id.as_deref() {
                    sids.insert(sid.to_owned());
                }
                if let HostTransport::Tcp { addr, .. } = &slot.saved.transport {
                    addrs.insert(normalize_daemon_addr(addr));
                }
            }
            (sids, addrs)
        };

        Ok(items
            .into_iter()
            .filter(|h| {
                let norm = normalize_daemon_addr(&h.addr);
                !known_addrs.contains(&norm)
                    && !h
                        .server_id
                        .as_deref()
                        .is_some_and(|sid| known_sids.contains(sid))
            })
            .collect())
    }

    async fn pair_internal(
        &self,
        preferred_id: Option<String>,
        invite: &PairingInvite,
        display_name: Option<&str>,
        ssh_target: Option<String>,
        reject_duplicate_server_id: bool,
    ) -> Result<HostSummary> {
        let addr = normalize_daemon_addr(&invite.addr);
        ensure!(
            !addr.is_empty(),
            "Pairing invite does not contain an address"
        );
        let check_id = preferred_id.as_deref().unwrap_or("");
        self.validate_remote_server_id(
            check_id,
            invite.server_id.as_deref(),
            reject_duplicate_server_id,
        )?;

        let tcp_transport = HostTransport::Tcp {
            addr: addr.clone(),
            server_pubkey: invite.server_pubkey.clone(),
            tailscale_auth: invite.tailscale_auth,
        };
        let session_res = SingleHostSession::connect_with_request(
            self.connector.as_ref(),
            SessionConnectRequest::new(
                preferred_id.as_deref().unwrap_or("pairing"),
                &tcp_transport,
                &self.config.device_name,
            )
            .pairing_code(invite.pairing_code.as_deref())
            .if_none_match(Some("*"))
            .min_api_version(self.min_api_version),
            self.clock.as_ref(),
        )
        .await;
        let session = match session_res {
            Ok(session) => session,
            Err(err) => {
                if let Some(mismatch) = err.downcast_ref::<ApiMismatchError>() {
                    let hid = preferred_id
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| self.id_gen.next_id());
                    let server_id = mismatch
                        .server_id
                        .clone()
                        .or_else(|| invite.server_id.clone());
                    self.validate_remote_server_id(
                        &hid,
                        server_id.as_deref(),
                        reject_duplicate_server_id,
                    )?;
                    let host_name = display_name
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .or_else(|| invite.host_name.as_deref().filter(|s| !s.trim().is_empty()))
                        .unwrap_or("Remote Host")
                        .to_owned();
                    let pinned_pk = mismatch.ping["server_pubkey"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned)
                        .or_else(|| invite.server_pubkey.clone());
                    let saved = SavedHost {
                        id: hid.clone(),
                        name: host_name,
                        transport: HostTransport::Tcp {
                            addr: addr.clone(),
                            server_pubkey: pinned_pk,
                            tailscale_auth: invite.tailscale_auth,
                        },
                        ssh_target,
                        server_id,
                        enabled: true,
                        added_at: self.now_ms(),
                    };
                    let mut slot = RemoteHostSlot::from_saved(
                        saved,
                        &self.config.data_dir,
                        self.config.read_cache_budget_bytes,
                        self.fs_durability,
                        self.failpoints(),
                    );
                    slot.conn.set_state(HostConnectionState::ApiMismatch {
                        server_api: mismatch.server_api,
                        app_api: mismatch.app_api,
                        version: mismatch.version.clone(),
                    });
                    let now_ms = self.now_ms();
                    slot.wake.schedule_retry(now_ms, API_MISMATCH_RETRY_DELAY);
                    let summary = slot.summary(now_ms);
                    {
                        let mut guard = self.hosts.write().unwrap();
                        guard.insert(hid.clone(), slot);
                        self.persist_locked(&guard)?;
                    }
                    self.spawn_supervisor(&hid);
                    self.emit_host(
                        &hid,
                        AppEvent::Changed {
                            topic: "host",
                            card_id: None,
                        },
                    );
                    return Ok(summary);
                }
                return Err(err);
            }
        };
        let (transport, lease, hs) = session.into_parts();
        let pinned_pubkey = hs
            .server_pubkey
            .clone()
            .or_else(|| invite.server_pubkey.clone());
        let saved_transport = HostTransport::Tcp {
            addr,
            server_pubkey: pinned_pubkey,
            tailscale_auth: invite.tailscale_auth,
        };
        let rtt_ms = hs.rtt_ms;
        let ping_val = hs.ping;
        let state_val = hs.state;

        let server_id = hs
            .server_id
            .or_else(|| invite.server_id.clone())
            .filter(|s| !s.trim().is_empty());

        let check_id = preferred_id.as_deref().unwrap_or("");
        if let Err(err) = self.validate_remote_server_id(
            check_id,
            server_id.as_deref(),
            reject_duplicate_server_id,
        ) {
            transport.close();
            drop(lease);
            return Err(err);
        }

        let host_name = display_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| invite.host_name.as_deref().filter(|s| !s.trim().is_empty()))
            .or_else(|| hs.hostname.as_deref().filter(|s| !s.trim().is_empty()))
            .unwrap_or("Remote Host")
            .to_owned();

        let (host_id, summary, updated_entities) = {
            let mut guard = self.hosts.write().unwrap();
            let existing_id = if reject_duplicate_server_id {
                preferred_id
                    .as_deref()
                    .filter(|id| guard.contains_key(*id))
                    .map(str::to_owned)
            } else {
                server_id
                    .as_ref()
                    .and_then(|sid| {
                        guard
                            .values()
                            .find(|s| s.saved.server_id.as_deref() == Some(sid.as_str()))
                            .map(|s| s.saved.id.clone())
                    })
                    .or_else(|| {
                        preferred_id
                            .as_deref()
                            .filter(|id| guard.contains_key(*id))
                            .map(str::to_owned)
                    })
            };

            if let Some(hid) = existing_id {
                let slot = guard.get_mut(&hid).expect("existing host slot");
                // Invalidate any in-flight supervisor dial before replacing credentials
                // so a stale auth/network error cannot tear down this new session.
                slot.conn.bump_supervisor_epoch();
                slot.clear_connection(HostConnectionState::Connecting);
                slot.wake.clear_retry();
                slot.saved.enabled = true;
                slot.saved.transport = saved_transport;
                if let Some(target) = ssh_target {
                    slot.saved.ssh_target = Some(target);
                }
                if let Some(name) = display_name.map(str::trim).filter(|s| !s.is_empty()) {
                    slot.saved.name = name.to_owned();
                }
                slot.conn.mark_connected(
                    Arc::clone(&transport),
                    lease,
                    self.runtime_handle.clone(),
                );
                let now_ms = self.now_ms();
                slot.apply_state(
                    StateUpdate {
                        data_dir: &self.config.data_dir,
                        state_val: &state_val,
                        rtt_ms: Some(rtt_ms),
                        probe_val: Some(&ping_val),
                        preferred_topic: None,
                        fallback_marker: None,
                        now_ms,
                        fs_durability: self.fs_durability,
                    },
                    None,
                );
                let entities = slot.cache.snapshot().client.entity_hosts.clone();
                let summary = slot.summary(now_ms);
                self.persist_locked(&guard)?;
                (hid, summary, entities)
            } else {
                let hid = preferred_id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| self.id_gen.next_id());
                let saved = SavedHost {
                    id: hid.clone(),
                    name: host_name,
                    transport: saved_transport,
                    ssh_target,
                    server_id,
                    enabled: true,
                    added_at: self.now_ms(),
                };
                let mut slot = RemoteHostSlot::from_saved(
                    saved,
                    &self.config.data_dir,
                    self.config.read_cache_budget_bytes,
                    self.fs_durability,
                    self.failpoints(),
                );
                slot.conn.mark_connected(
                    Arc::clone(&transport),
                    lease,
                    self.runtime_handle.clone(),
                );
                let now_ms = self.now_ms();
                slot.apply_state(
                    StateUpdate {
                        data_dir: &self.config.data_dir,
                        state_val: &state_val,
                        rtt_ms: Some(rtt_ms),
                        probe_val: Some(&ping_val),
                        preferred_topic: None,
                        fallback_marker: None,
                        now_ms,
                        fs_durability: self.fs_durability,
                    },
                    None,
                );
                let entities = slot.cache.snapshot().client.entity_hosts.clone();
                let summary = slot.summary(now_ms);
                guard.insert(hid.clone(), slot);
                self.persist_locked(&guard)?;
                (hid, summary, entities)
            }
        };

        if !updated_entities.is_empty() {
            self.replace_host_entity_owners(&host_id, &updated_entities);
        }
        self.spawn_supervisor(&host_id);
        self.emit_host(
            &host_id,
            AppEvent::Changed {
                topic: "resync",
                card_id: None,
            },
        );
        self.trigger_global_snippet_sync(Some(&host_id), true);
        Ok(summary)
    }

    fn validate_remote_server_id(
        &self,
        host_id: &str,
        server_id: Option<&str>,
        reject_duplicate: bool,
    ) -> Result<()> {
        let Some(sid) = server_id.filter(|s| !s.trim().is_empty()) else {
            return Ok(());
        };
        if let Some(local) = &self.local_host
            && local.server_id().as_deref() == Some(sid)
        {
            bail!(
                "That address points to This Mac's own Canban service ({sid}), which is already connected locally."
            );
        }
        if reject_duplicate {
            let guard = self.hosts.read().unwrap();
            if let Some(dup) = guard
                .values()
                .find(|s| s.saved.id != host_id && s.saved.server_id.as_deref() == Some(sid))
            {
                bail!(
                    "That Canban daemon is already connected under '{}'.",
                    dup.saved.name
                );
            }
        }
        Ok(())
    }

    /// Adds or updates a host synchronously and connects immediately when `host.enabled`.
    pub fn add_host(&self, host: SavedHost) -> Result<HostSummary> {
        block_on_rt(&self.runtime_handle, self.add_host_async(host))
    }

    /// Adds or updates a host synchronously using an optional one-time `pair_...` pairing code.
    pub fn add_host_with_pairing_code(
        &self,
        host: SavedHost,
        pairing_code: Option<String>,
    ) -> Result<HostSummary> {
        block_on_rt(
            &self.runtime_handle,
            self.add_host_with_pairing_code_async(host, pairing_code),
        )
    }

    /// Adds or updates a host asynchronously and connects immediately when `host.enabled`.
    pub async fn add_host_async(&self, host: SavedHost) -> Result<HostSummary> {
        self.add_host_with_pairing_code_async(host, None).await
    }

    /// Adds or updates a host asynchronously using an optional one-time `pair_...` pairing code.
    pub async fn add_host_with_pairing_code_async(
        &self,
        mut host: SavedHost,
        pairing_code: Option<String>,
    ) -> Result<HostSummary> {
        if self.local_host.is_some() {
            ensure!(host.id != "local", "Invalid remote host ID");
        }
        ensure!(
            self.connector.supports(&host.transport),
            "Transport {} is not supported by this client",
            host.transport.label()
        );
        if let HostTransport::Tcp {
            addr,
            server_pubkey,
            ..
        } = &mut host.transport
        {
            *addr = normalize_daemon_addr(addr);
            *server_pubkey = server_pubkey
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            ensure!(!addr.is_empty(), "Host address cannot be empty");
            if !canban_types::is_tailscale_addr(addr) {
                ensure!(
                    server_pubkey.is_some(),
                    "Non-Tailscale TCP hosts require a pinned host public key (?pk=...)"
                );
            }
        }
        if host.id.trim().is_empty() {
            host.id = self.id_gen.next_id();
        }
        if host.added_at == 0 {
            host.added_at = self.now_ms();
        }

        let reject_dup = self.local_host.is_some();
        if host.enabled
            && let HostTransport::Tcp {
                addr,
                server_pubkey,
                tailscale_auth,
            } = &host.transport
        {
            let invite = PairingInvite {
                addr: addr.clone(),
                server_pubkey: server_pubkey.clone(),
                server_id: host.server_id.clone(),
                host_name: (!host.name.trim().is_empty()).then(|| host.name.clone()),
                pairing_code,
                tailscale_auth: *tailscale_auth,
            };
            let display = (!host.name.trim().is_empty()).then_some(host.name.as_str());
            return self
                .pair_internal(Some(host.id), &invite, display, host.ssh_target, reject_dup)
                .await;
        }

        if host.enabled {
            let session = SingleHostSession::connect_with_request(
                self.connector.as_ref(),
                SessionConnectRequest::new(&host.id, &host.transport, &self.config.device_name)
                    .if_none_match(Some("*"))
                    .min_api_version(self.min_api_version),
                self.clock.as_ref(),
            )
            .await?;
            let (transport, lease, hs) = session.into_parts();
            if host.server_id.is_none() {
                host.server_id = hs.server_id;
            }
            if let Err(err) =
                self.validate_remote_server_id(&host.id, host.server_id.as_deref(), reject_dup)
            {
                transport.close();
                drop(lease);
                return Err(err);
            }
            if host.name.trim().is_empty() {
                host.name = hs.hostname.unwrap_or_else(|| host.id.clone());
            }
            let hid = host.id.clone();
            let (summary, entities) = {
                let mut guard = self.hosts.write().unwrap();
                let mut slot = RemoteHostSlot::from_saved(
                    host,
                    &self.config.data_dir,
                    self.config.read_cache_budget_bytes,
                    self.fs_durability,
                    self.failpoints(),
                );
                slot.conn.mark_connected(
                    Arc::clone(&transport),
                    lease,
                    self.runtime_handle.clone(),
                );
                let now_ms = self.now_ms();
                slot.apply_state(
                    StateUpdate {
                        data_dir: &self.config.data_dir,
                        state_val: &hs.state,
                        rtt_ms: Some(hs.rtt_ms),
                        probe_val: Some(&hs.ping),
                        preferred_topic: None,
                        fallback_marker: None,
                        now_ms,
                        fs_durability: self.fs_durability,
                    },
                    None,
                );
                let entities = slot.cache.snapshot().client.entity_hosts.clone();
                let sum = slot.summary(now_ms);
                guard.insert(hid.clone(), slot);
                self.persist_locked(&guard)?;
                (sum, entities)
            };
            if !entities.is_empty() {
                self.replace_host_entity_owners(&hid, &entities);
            }
            self.spawn_supervisor(&hid);
            self.emit_host(
                &hid,
                AppEvent::Changed {
                    topic: "resync",
                    card_id: None,
                },
            );
            self.trigger_global_snippet_sync(Some(&hid), true);
            return Ok(summary);
        }

        let hid = host.id.clone();
        let summary = {
            let mut guard = self.hosts.write().unwrap();
            let slot = RemoteHostSlot::from_saved(
                host,
                &self.config.data_dir,
                self.config.read_cache_budget_bytes,
                self.fs_durability,
                self.failpoints(),
            );
            let sum = slot.summary(self.now_ms());
            guard.insert(hid.clone(), slot);
            self.persist_locked(&guard)?;
            sum
        };
        self.emit_host(
            &hid,
            AppEvent::Changed {
                topic: "resync",
                card_id: None,
            },
        );
        Ok(summary)
    }

    /// Removes a saved host and deletes its persisted token, cache, outbox, and read cache.
    pub fn remove_host(&self, host_id: &str) -> Result<()> {
        if self.local_host.is_some() {
            ensure!(host_id != "local", "Cannot remove This Mac");
        }
        let removed = {
            let mut guard = self.hosts.write().unwrap();
            let mut slot = guard
                .remove(host_id)
                .with_context(|| format!("Unknown host '{host_id}'"))?;
            slot.conn.bump_supervisor_epoch();
            slot.clear_connection(HostConnectionState::Offline {
                error: "Removed".to_owned(),
                cached_at: None,
            });
            slot.wake.signal_now(WakeFlags::NONE);
            self.persist_locked(&guard)?;
            slot
        };
        drop(removed);
        self.snippet_replicator.remove_host(host_id);
        self.host_store.delete_credentials(host_id);
        let _ = std::fs::remove_file(crate::store::cache_path(&self.config.data_dir, host_id));
        let _ = std::fs::remove_file(outbox_path(&self.config.data_dir, host_id));
        let _ =
            std::fs::remove_dir_all(crate::store::host_cache_dir(&self.config.data_dir, host_id));
        self.emit_host(
            host_id,
            AppEvent::Changed {
                topic: "resync",
                card_id: None,
            },
        );
        Ok(())
    }

    /// Renames a saved host and persists the updated host registry.
    pub fn rename_host(&self, host_id: &str, new_name: &str) -> Result<()> {
        if self.local_host.is_some() {
            ensure!(host_id != "local", "Cannot rename This Mac");
        }
        let trimmed = new_name.trim();
        ensure!(!trimmed.is_empty(), "Host name cannot be empty");
        {
            let mut guard = self.hosts.write().unwrap();
            let slot = guard
                .get_mut(host_id)
                .with_context(|| format!("Unknown host '{host_id}'"))?;
            slot.saved.name = trimmed.to_owned();
            self.persist_locked(&guard)?;
        }
        self.emit_host(
            host_id,
            AppEvent::Changed {
                topic: "resync",
                card_id: None,
            },
        );
        Ok(())
    }

    /// Enables or disables a saved host, disconnecting cleanly or spawning/waking its supervisor.
    pub fn set_host_enabled(&self, host_id: &str, enabled: bool) -> Result<()> {
        if self.local_host.is_some() {
            ensure!(host_id != "local", "Cannot disable This Mac");
        }
        let (spawn_needed, ticket) = {
            let mut guard = self.hosts.write().unwrap();
            let slot = guard
                .get_mut(host_id)
                .with_context(|| format!("Unknown host '{host_id}'"))?;
            let was_enabled = slot.saved.enabled;
            slot.saved.enabled = enabled;
            let (spawn, t) = if enabled {
                if !slot.updating {
                    slot.wake.clear_retry();
                    if !was_enabled && !slot.conn.has_client() {
                        slot.conn.set_state(HostConnectionState::Connecting);
                    }
                }
                (
                    !was_enabled,
                    was_enabled.then(|| slot.wake.signal(WakeFlags::NONE)),
                )
            } else {
                let cached_at = slot.cache.cached_at();
                slot.conn.bump_supervisor_epoch();
                slot.clear_connection(HostConnectionState::Offline {
                    error: "Disabled".to_owned(),
                    cached_at,
                });
                (false, Some(slot.wake.signal(WakeFlags::NONE)))
            };
            self.persist_locked(&guard)?;
            (spawn, t)
        };
        if spawn_needed {
            self.spawn_supervisor(host_id);
        } else if let Some(t) = ticket {
            t.wake();
        }
        self.emit_host(
            host_id,
            AppEvent::Changed {
                topic: "resync",
                card_id: None,
            },
        );
        Ok(())
    }

    pub fn saved_hosts(&self) -> Vec<SavedHost> {
        let guard = self.hosts.read().unwrap();
        guard.values().map(|s| s.saved.clone()).collect()
    }

    pub fn host_summaries(&self) -> Vec<HostSummary> {
        let mut out = Vec::new();
        if let Some(local) = &self.local_host {
            out.push(self.local_summary(local.as_ref()));
        }
        let now_ms = self.now_ms();
        let guard = self.hosts.read().unwrap();
        out.extend(guard.values().map(|s| s.summary(now_ms)));
        out
    }

    /// Returns the monotonic completed-mutation generation for a remote host slot,
    /// used by `CommittedWrites` to stamp remote receipts against exact per-host
    /// full-snapshot causality watermarks (`ClientSnapshotMeta::host_snapshot_watermarks`).
    pub fn remote_write_gen(&self, host_id: &str) -> Option<u64> {
        if host_id.is_empty() || host_id == "local" {
            return None;
        }
        self.hosts
            .read()
            .unwrap()
            .get(host_id)
            .map(|slot| slot.cache.remote_write_gen())
    }

    pub fn config_for_host(&self, host_id: &str) -> Config {
        if (host_id.is_empty() || host_id == "local")
            && let Some(local) = &self.local_host
        {
            return local.config();
        }
        let guard = self.hosts.read().unwrap();
        if let Some(slot) = guard.get(host_id) {
            let mut cfg = slot.cache.config().clone();
            if let Some(client) = slot.conn.client() {
                cfg.relay_endpoint = Some(client.relay_endpoint());
                cfg.relay_token = None;
            } else if self.local_host.is_some() {
                cfg.relay_endpoint = Some(format!("mux://offline:{host_id}"));
                cfg.relay_token = None;
            }
            return cfg;
        }
        if let Some(local) = &self.local_host {
            let mut cfg = local.config();
            cfg.relay_endpoint = Some(format!("mux://offline:{host_id}"));
            cfg.relay_token = None;
            return cfg;
        }
        Config::default()
    }

    pub fn home_for(&self, host_id: &str) -> String {
        if (host_id.is_empty() || host_id == "local")
            && let Some(local) = &self.local_host
        {
            return local.home().to_string_lossy().into_owned();
        }
        let guard = self.hosts.read().unwrap();
        if let Some(slot) = guard.get(host_id)
            && !slot.home.is_empty()
        {
            return slot.home.clone();
        }
        if self.local_host.is_some() {
            "~/.canban".into()
        } else {
            String::new()
        }
    }

    pub fn server_notice(&self) -> Option<String> {
        if let Some(notice) = self.local_host.as_ref().and_then(|l| l.server_notice()) {
            return Some(notice);
        }
        let guard = self.hosts.read().unwrap();
        guard.values().find_map(|s| s.notice.clone())
    }

    pub fn terminal_transport(&self, host_id: &str) -> Option<Arc<dyn PtyTransport>> {
        let guard = self.hosts.read().unwrap();
        guard.get(host_id).and_then(|s| s.conn.terminal_transport())
    }

    /// Merges the built-in `"local"` host (when present) and all enabled (plus mobile offline-cached)
    /// remote hosts with optimistic `canban-sync` projections, refreshing the O(1) routing table.
    pub fn merged_snapshot(&self) -> Result<Snapshot> {
        let now_ms = self.now_ms();
        let mut merged = if let Some(local) = &self.local_host {
            let mut combined = local.snapshot()?;
            let local_active = count_active_agents(&combined, now_ms);
            let local_projects = combined.projects.len();
            *self.local_summary_counts.lock().unwrap() =
                Some((local_active, local_projects, now_ms));
            combined.register_host_entities("local");
            combined
                .client
                .host_summaries
                .insert("local".into(), self.local_summary(local.as_ref()));
            combined
        } else {
            Snapshot::default()
        };

        let remote_snapshots: Vec<(Option<Snapshot>, HostSummary, u64)> = {
            let guard = self.hosts.read().unwrap();
            guard
                .values()
                .filter(|slot| {
                    if self.local_host.is_some() {
                        slot.saved.enabled
                    } else {
                        slot.saved.enabled || slot.cache.has_cached_data()
                    }
                })
                .map(|slot| {
                    let ops = slot.sync.clone_ops();
                    let cached_snap = slot.cache.snapshot();
                    let snap = if slot.cache.has_cached_data()
                        || !cached_snap.projects.is_empty()
                        || !cached_snap.cards.is_empty()
                        || !cached_snap.bots.is_empty()
                        || !cached_snap.chat_threads.is_empty()
                        || !cached_snap.pending_actions.is_empty()
                    {
                        let mut s = cached_snap.clone();
                        if !ops.is_empty() {
                            canban_sync::apply(&mut s, &slot.saved.id, &ops);
                        }
                        canban_notifications::reconcile_runtime_reminders_at(&mut s, now_ms);
                        s.register_host_entities(&slot.saved.id);
                        Some(s)
                    } else if !ops.is_empty() {
                        let mut s = Snapshot::default();
                        canban_sync::apply(&mut s, &slot.saved.id, &ops);
                        s.register_host_entities(&slot.saved.id);
                        Some(s)
                    } else {
                        None
                    };
                    (
                        snap,
                        slot.summary(now_ms),
                        slot.cache.full_snapshot_covered_write_gen(),
                    )
                })
                .collect()
        };

        for (snap_opt, summary, covered_write_gen) in remote_snapshots {
            let host_id = summary.id.clone();
            let connected = !summary.is_local && summary.connection.is_connected();
            if let Some(remote_snap) = snap_opt {
                merged.merge_remote_snapshot(remote_snap, summary);
            } else {
                merged
                    .client
                    .host_summaries
                    .insert(host_id.clone(), summary);
            }
            if connected {
                merged
                    .client
                    .host_snapshot_watermarks
                    .insert(host_id, covered_write_gen);
            }
        }

        self.entity_ownership.sync_from_merged_snapshot(&mut merged);
        Ok(merged)
    }

    /// Merges the lightweight runtime state (`terminals`, `terminal_contexts`, `reclaim_status`,
    /// `merging_cards`) across `"local"` (when present) and enabled remote hosts.
    pub fn merged_runtime_state(&self) -> Result<RuntimeState> {
        use std::collections::HashSet;

        let now_ms = self.now_ms();
        if let Some(local) = &self.local_host {
            let mut combined = local.runtime_state()?;
            let local_active = combined
                .host_active_agents
                .get("local")
                .copied()
                .unwrap_or(0);
            {
                let mut counts = self.local_summary_counts.lock().unwrap();
                let prev_projects = counts.map(|(_, p, _)| p).unwrap_or(0);
                *counts = Some((local_active, prev_projects, now_ms));
            }
            combined.register_host("local");

            let remote_states: Vec<(String, RuntimeState)> = {
                let guard = self.hosts.read().unwrap();
                guard
                    .values()
                    .filter(|slot| slot.saved.enabled)
                    .filter_map(|slot| {
                        let ops = slot.sync.clone_ops();
                        let cached_snap = slot.cache.snapshot();
                        let snap = if slot.cache.has_cached_data()
                            || !cached_snap.projects.is_empty()
                            || !cached_snap.cards.is_empty()
                        {
                            let mut s = cached_snap.clone();
                            if !ops.is_empty() {
                                canban_sync::apply(&mut s, &slot.saved.id, &ops);
                            }
                            Some(s)
                        } else if !ops.is_empty() {
                            let mut s = Snapshot::default();
                            canban_sync::apply(&mut s, &slot.saved.id, &ops);
                            Some(s)
                        } else {
                            None
                        }?;
                        let active_agents = count_active_agents(&snap, now_ms);
                        let rt = RuntimeState {
                            terminals: snap.terminals,
                            terminal_contexts: snap.terminal_contexts,
                            reclaim_status: snap.reclaim_status,
                            merging_cards: snap.merging_cards,
                            active_reviews: snap.active_reviews,
                            terminal_hosts: BTreeMap::new(),
                            host_active_agents: BTreeMap::from([(
                                slot.saved.id.clone(),
                                active_agents,
                            )]),
                        };
                        Some((slot.saved.id.clone(), rt))
                    })
                    .collect()
            };

            let entity_owners = self.entity_ownership.snapshot_owners();
            for (host_id, remote_rt) in remote_states {
                combined.merge_remote_with_owners(remote_rt, &host_id, &entity_owners);
            }

            self.entity_ownership
                .merge_terminal_owners(&combined.terminal_hosts);
            return Ok(combined);
        }

        let guard = self.hosts.read().unwrap();
        let mut combined = RuntimeState::default();
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut entity_owners: BTreeMap<String, String> = BTreeMap::new();
        for slot in guard.values() {
            if !slot.saved.enabled && !slot.cache.has_cached_data() {
                continue;
            }
            let outbox = slot.sync.lock_outbox();
            let mut host_snap = slot.cache.snapshot().clone();
            if !outbox.ops.is_empty() {
                canban_sync::apply(&mut host_snap, &slot.saved.id, &outbox.ops);
            }
            for id in host_snap
                .projects
                .iter()
                .map(|p| &p.id)
                .chain(host_snap.cards.iter().map(|c| &c.id))
                .chain(host_snap.terminals.iter().map(|t| &t.id))
            {
                if !seen_ids.insert(id.clone()) {
                    let q = canban_types::qualify_host_id(&slot.saved.id, id);
                    entity_owners.insert(q, slot.saved.id.clone());
                } else {
                    entity_owners
                        .entry(id.clone())
                        .or_insert_with(|| slot.saved.id.clone());
                }
            }
            let active_agents = count_active_agents(&host_snap, now_ms);
            let has_durable = !host_snap.projects.is_empty() || !host_snap.cards.is_empty();
            let rt = RuntimeState {
                terminals: host_snap.terminals,
                terminal_contexts: host_snap.terminal_contexts,
                reclaim_status: host_snap.reclaim_status,
                merging_cards: host_snap.merging_cards,
                active_reviews: host_snap.active_reviews,
                terminal_hosts: BTreeMap::new(),
                host_active_agents: BTreeMap::from([(slot.saved.id.clone(), active_agents)]),
            };
            if slot.saved.enabled || has_durable || !rt.terminals.is_empty() {
                combined.merge_remote_with_owners(rt, &slot.saved.id, &entity_owners);
            }
        }
        Ok(combined)
    }

    /// Resolves which host (`"local"` or a saved remote host ID) owns the target entity/project.
    pub fn resolve_target_host(
        &self,
        method: &str,
        params: &Value,
        active_project_id: Option<&str>,
    ) -> String {
        canban_types::dst_mark!("multi_host.route_resolved");
        self.entity_ownership.resolve_target_host(
            method,
            params,
            active_project_id,
            self.local_host.is_some(),
            self.handles_utility_locally(method, params),
            &self.hosts,
        )
    }

    /// Synchronously returns a locally cached response for cacheable read methods
    /// (such as `chat.messages.list` and `timeline.list`) with zero network I/O.
    pub fn read_cached_response(
        &self,
        method: &str,
        params: &serde_json::Value,
        active_project_id: Option<&str>,
    ) -> Option<serde_json::Value> {
        if !canban_sync::is_read_cacheable_method(method) {
            return None;
        }
        let host_id = self.resolve_target_host(method, params, active_project_id);
        if host_id.is_empty() || host_id == "local" {
            return None;
        }
        let mut clean_params = params.clone();
        if let Some(obj) = clean_params.as_object_mut() {
            obj.remove("host_id");
        }
        canban_types::strip_qualified_host_ids(&mut clean_params, &host_id);
        normalize_card_thread_id_param(&mut clean_params, &host_id);

        let now_ms = self.now_ms();
        let mut cached = {
            let guard = self.hosts.read().unwrap();
            let slot = guard.get(&host_id)?;
            let outbox = slot.sync.lock_outbox();
            let mut reads = slot.sync.lock_reads();
            let val = reads.get_cached(method, &clean_params, now_ms)?;
            if method == "timeline.list" {
                let card_id = clean_params["card_id"].as_str().unwrap_or("");
                cache_and_augment_timeline(val, method, &outbox, slot.cache.snapshot(), card_id)
            } else if method == "chat.messages.list" {
                let thread_id = clean_params["thread_id"].as_str().unwrap_or("");
                augment_chat_messages_with_pending(val, &outbox, thread_id)
            } else {
                val
            }
        };
        self.qualify_remote_response(&host_id, &mut cached);
        Some(cached)
    }

    /// Executes an entity-routed RPC synchronously (with offline outbox/cache fallback).
    pub fn call_routed(
        &self,
        method: &str,
        params: Value,
        active_project_id: Option<&str>,
    ) -> Result<Value> {
        block_on_rt(
            &self.runtime_handle,
            self.call_routed_async(method, params, active_project_id),
        )
    }

    /// Executes an entity-routed RPC asynchronously (with offline outbox/cache fallback).
    pub async fn call_routed_async(
        &self,
        method: &str,
        mut params: Value,
        active_project_id: Option<&str>,
    ) -> Result<Value> {
        if self.handles_utility_locally(method, &params) {
            return self.call_local_preferences(method, params);
        }
        if let Some(local) = &self.local_host {
            if method == "env.save" && params["scope"].as_str() == Some("global") {
                if let Some(obj) = params.as_object_mut() {
                    obj.remove("host_id");
                }
                let res = local.call(method, params)?;
                self.emit_host(
                    "local",
                    AppEvent::Changed {
                        topic: "configuration",
                        card_id: None,
                    },
                );
                self.wake_all();
                return Ok(res);
            }
            if method == "notifications.read_all"
                && params["host_id"].is_null()
                && params["project_id"]
                    .as_str()
                    .is_none_or(|s| s.trim().is_empty())
            {
                let local_res = local.call(method, params.clone())?;
                let remote_clients: Vec<(String, Arc<ClientTransport>)> = {
                    let guard = self.hosts.read().unwrap();
                    guard
                        .iter()
                        .filter_map(|(id, slot)| Some((id.clone(), slot.conn.client_cloned()?)))
                        .collect()
                };
                for (hid, client) in remote_clients {
                    if client.call_async(method, &params).await.is_ok() {
                        let _ = self
                            .refresh_host_now_async(&hid, &client, None, None, None)
                            .await;
                    }
                }
                return Ok(local_res);
            }
        }

        let host_id = self.resolve_target_host(method, &params, active_project_id);
        ensure!(!host_id.is_empty(), "No remote Canban host configured");
        if let Some(obj) = params.as_object_mut() {
            obj.remove("host_id");
        }
        if host_id == "local"
            && let Some(local) = &self.local_host
        {
            let res = local.call(method, params)?;
            if method == "chat.thread.create"
                && let Some(id) = res["thread"]["id"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
            {
                self.entity_ownership
                    .record_acknowledged(id.to_owned(), "local");
            }
            if method == "snippet.create"
                && let Some(id) = res["snippet"]["id"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
            {
                self.entity_ownership
                    .record_acknowledged(id.to_owned(), "local");
            }
            if matches!(
                method,
                "snippet.create" | "snippet.update" | "snippet.delete" | "snippet.record_use"
            ) {
                self.trigger_global_snippet_sync(None, false);
            }
            return Ok(res);
        }
        canban_types::strip_qualified_host_ids(&mut params, &host_id);
        normalize_card_thread_id_param(&mut params, &host_id);
        if let Some(auth_err) = self.slot_auth_failed_error(&host_id) {
            return Err(auth_err);
        }

        if method == "card.resolve.preview" {
            return self.handle_resolve_preview_async(&host_id, &params).await;
        }

        if matches!(method, "card.get" | "card.show") {
            let requested_card_id = params["card_id"].as_str().unwrap_or("");
            if !requested_card_id.is_empty()
                && self.has_pending_create(&host_id, requested_card_id)
                && let Some(mut val) = self.projected_card_get(&host_id, &params)
            {
                self.qualify_remote_response(&host_id, &mut val);
                return Ok(val);
            }
            match self.execute_remote_rpc(&host_id, method, &params).await? {
                RemoteRpcOutcome::Ok { value: mut val, .. } => {
                    if params.get("view").and_then(Value::as_str) == Some("full")
                        && !requested_card_id.is_empty()
                        && self.has_pending_card_ops(&host_id, requested_card_id)
                        && let Some(projected) = self.projected_card_get(&host_id, &params)
                    {
                        val = projected;
                    }
                    self.qualify_remote_response(&host_id, &mut val);
                    return Ok(val);
                }
                RemoteRpcOutcome::AuthDisconnected(err) | RemoteRpcOutcome::RpcError(err) => {
                    return Err(err);
                }
                RemoteRpcOutcome::ConnectionDropped { err, .. } => {
                    if let Some(mut val) = self.projected_card_get(&host_id, &params) {
                        self.qualify_remote_response(&host_id, &mut val);
                        return Ok(val);
                    }
                    return Err(err);
                }
                RemoteRpcOutcome::NotConnected => {
                    if let Some(mut val) = self.projected_card_get(&host_id, &params) {
                        self.qualify_remote_response(&host_id, &mut val);
                        return Ok(val);
                    }
                    return Err(anyhow!("Remote host is offline"));
                }
            }
        }

        if canban_sync::is_read_cacheable_method(method) {
            if method == "timeline.list"
                && let Some(cid) = params["card_id"].as_str().filter(|s| !s.is_empty())
                && self.has_pending_create(&host_id, cid)
            {
                let mut fallback = self.offline_fallback(
                    &host_id,
                    method,
                    params,
                    anyhow!("Card creation is still syncing"),
                )?;
                self.qualify_remote_response(&host_id, &mut fallback);
                return Ok(fallback);
            }
            if method == "chat.messages.list"
                && let Some(tid) = params["thread_id"].as_str().filter(|s| !s.is_empty())
                && self.has_pending_chat_thread_create(&host_id, tid)
            {
                let mut fallback = self.offline_fallback(
                    &host_id,
                    method,
                    params,
                    anyhow!("Conversation creation is still syncing"),
                )?;
                self.qualify_remote_response(&host_id, &mut fallback);
                return Ok(fallback);
            }
            match self.execute_remote_rpc(&host_id, method, &params).await? {
                RemoteRpcOutcome::Ok { value: mut val, .. } => {
                    self.record_online_read_cache(&host_id, method, &params, &val);
                    if method == "timeline.list"
                        && let Some(cid) = params["card_id"].as_str().filter(|s| !s.is_empty())
                    {
                        let guard = self.hosts.read().unwrap();
                        if let Some(slot) = guard.get(&host_id) {
                            let outbox = slot.sync.lock_outbox();
                            val = cache_and_augment_timeline(
                                val,
                                method,
                                &outbox,
                                slot.cache.snapshot(),
                                cid,
                            );
                        }
                    } else if method == "chat.messages.list"
                        && let Some(tid) = params["thread_id"].as_str().filter(|s| !s.is_empty())
                    {
                        let guard = self.hosts.read().unwrap();
                        if let Some(slot) = guard.get(&host_id) {
                            let outbox = slot.sync.lock_outbox();
                            val = augment_chat_messages_with_pending(val, &outbox, tid);
                        }
                    }
                    self.qualify_remote_response(&host_id, &mut val);
                    return Ok(val);
                }
                RemoteRpcOutcome::AuthDisconnected(err) | RemoteRpcOutcome::RpcError(err) => {
                    return Err(err);
                }
                RemoteRpcOutcome::ConnectionDropped { err, .. } => {
                    let mut fallback = self.offline_fallback(&host_id, method, params, err)?;
                    self.qualify_remote_response(&host_id, &mut fallback);
                    return Ok(fallback);
                }
                RemoteRpcOutcome::NotConnected => {
                    let mut fallback = self.offline_fallback(
                        &host_id,
                        method,
                        params,
                        anyhow!("Remote host is offline"),
                    )?;
                    self.qualify_remote_response(&host_id, &mut fallback);
                    return Ok(fallback);
                }
            }
        }

        let (host_name, status_str, has_client, card_blocked) = {
            let guard = self.hosts.read().unwrap();
            let slot = guard
                .get(&host_id)
                .with_context(|| format!("Unknown host '{host_id}'"))?;
            let blocked = slot.sync.has_pending_ops_for_entity(method, &params);
            (
                slot.saved.name.clone(),
                slot.conn.state().short_status(),
                slot.conn.has_client(),
                blocked,
            )
        };
        let unavailable_err =
            || anyhow!("Host '{host_name}' is currently unavailable ({status_str})");

        let (mut res, client) = match canban_sync::classify_remote_mutation(method, &params) {
            QueueDecision::RejectOffline(msg) => {
                match self.execute_remote_rpc(&host_id, method, &params).await? {
                    RemoteRpcOutcome::Ok { value, client } => (value, client),
                    RemoteRpcOutcome::AuthDisconnected(err) | RemoteRpcOutcome::RpcError(err) => {
                        return Err(err);
                    }
                    RemoteRpcOutcome::ConnectionDropped { .. } | RemoteRpcOutcome::NotConnected => {
                        bail!("{msg} ({host_name})");
                    }
                }
            }
            QueueDecision::NotQueueable => {
                match self.execute_remote_rpc(&host_id, method, &params).await? {
                    RemoteRpcOutcome::Ok { value, client } => (value, client),
                    RemoteRpcOutcome::AuthDisconnected(err)
                    | RemoteRpcOutcome::ConnectionDropped { err, .. }
                    | RemoteRpcOutcome::RpcError(err) => return Err(err),
                    RemoteRpcOutcome::NotConnected => return Err(unavailable_err()),
                }
            }
            QueueDecision::Queue(kind) => {
                params = canban_sync::prepare_online_mutation_params_with_ids(
                    method,
                    params,
                    || self.id_gen.next_uuid().to_string(),
                    || self.id_gen.next_id(),
                );
                let request_key = params["request_key"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.id_gen.next_uuid().to_string());
                {
                    let guard = self.hosts.read().unwrap();
                    if let Some(slot) = guard.get(&host_id) {
                        let ob = slot.sync.lock_outbox();
                        if let Some(existing) = ob.ops.iter().find(|m| m.id == request_key).cloned()
                        {
                            let mut receipt = canban_sync::synthetic_receipt(
                                &existing,
                                slot.cache.snapshot(),
                                &ob.ops,
                                &host_id,
                            )?;
                            drop(ob);
                            drop(guard);
                            self.qualify_remote_response(&host_id, &mut receipt);
                            return Ok(receipt);
                        }
                    }
                }

                let live_outcome = if card_blocked {
                    None
                } else {
                    Some(self.execute_remote_rpc(&host_id, method, &params).await?)
                };
                match live_outcome {
                    Some(RemoteRpcOutcome::Ok { value, client }) => (value, client),
                    Some(
                        RemoteRpcOutcome::AuthDisconnected(err) | RemoteRpcOutcome::RpcError(err),
                    ) => return Err(err),
                    other => {
                        let (sent_before_drop, kept_healthy_on_timeout, should_drain) = match other
                        {
                            Some(RemoteRpcOutcome::ConnectionDropped { disconnected, .. }) => {
                                (true, !disconnected, disconnected)
                            }
                            Some(RemoteRpcOutcome::NotConnected) => (false, false, false),
                            None => (false, false, has_client),
                            Some(
                                RemoteRpcOutcome::Ok { .. }
                                | RemoteRpcOutcome::AuthDisconnected(_)
                                | RemoteRpcOutcome::RpcError(_),
                            ) => unreachable!(),
                        };
                        let receipt = self.enqueue_offline_mutation(PendingOfflineMutation {
                            host_id: &host_id,
                            kind,
                            mutation_id: request_key,
                            params,
                            sent_before_drop,
                            should_drain,
                        })?;
                        if kept_healthy_on_timeout && let Some(this) = self.upgrade_self() {
                            let hid = host_id.clone();
                            let mut shutdown_rx = self.shutdown_tx.subscribe();
                            self.runtime_handle.spawn(async move {
                                tokio::select! {
                                    biased;
                                    _ = shutdown_rx.changed() => {}
                                    _ = tokio::time::sleep(Duration::from_millis(500)) => {
                                        this.wake_host(&hid);
                                    }
                                }
                            });
                        }
                        return Ok(receipt);
                    }
                }
            }
        };

        self.finalize_online_remote_call(&host_id, method, &client, &mut res)
            .await;
        Ok(res)
    }

    fn apply_entity_ownership_ops(
        &self,
        host_id: &str,
        ops: &[EntityOwnershipOp],
        res: &mut Value,
    ) {
        assert!(
            !host_id.is_empty(),
            "client entity_ownership invariant violated: empty host_id in apply_entity_ownership_ops"
        );
        for &op in ops {
            match op {
                EntityOwnershipOp::ClaimPath(path) => {
                    if let Some(id) = json_str_at_path(res, path).map(str::to_owned) {
                        canban_types::dst_mark!("multi_host.entity_claimed");
                        let (tracked_id, qualified) =
                            self.entity_ownership.claim_entity_id(host_id, &id);
                        assert!(
                            !tracked_id.is_empty()
                                && (qualified && tracked_id != id
                                    || !qualified && tracked_id == id),
                            "client entity_ownership claim pair invariant violated for host '{host_id}' raw_id '{id}': tracked_id='{tracked_id}' qualified={qualified}"
                        );
                        if qualified {
                            set_json_str_at_path(res, path, tracked_id);
                        }
                    }
                }
                EntityOwnershipOp::ForgetPath(path) => {
                    if let Some(id) = json_str_at_path(res, path) {
                        assert!(
                            !id.is_empty(),
                            "client entity_ownership forget invariant violated: empty entity id for host '{host_id}'"
                        );
                        self.entity_ownership.forget_acknowledged(host_id, id);
                    }
                }
                EntityOwnershipOp::ClaimWorkflowTrigger => {
                    if res["status"].as_str() != Some("started") {
                        continue;
                    }
                    if let Some(cid) = json_str_at_path(res, &["card", "id"])
                        .or_else(|| json_str_at_path(res, &["card_id"]))
                        .map(str::to_owned)
                    {
                        let (tracked_cid, qualified) =
                            self.entity_ownership.claim_entity_id(host_id, &cid);
                        assert!(
                            !tracked_cid.is_empty()
                                && (qualified && tracked_cid != cid
                                    || !qualified && tracked_cid == cid),
                            "client entity_ownership workflow card claim pair invariant violated for host '{host_id}' raw_id '{cid}': tracked_id='{tracked_cid}' qualified={qualified}"
                        );
                        if qualified {
                            if res["card"].is_object() {
                                res["card"]["id"] = json!(&tracked_cid);
                            }
                            res["card_id"] = json!(&tracked_cid);
                            res["card_thread_id"] = json!(format!("thread:card:{tracked_cid}"));
                            if res["run"].is_object() {
                                res["run"]["card_id"] = json!(&tracked_cid);
                            }
                        }
                    }
                    if let Some(rid) = json_str_at_path(res, &["run", "id"]).map(str::to_owned) {
                        let (tracked_rid, qualified) =
                            self.entity_ownership.claim_entity_id(host_id, &rid);
                        assert!(
                            !tracked_rid.is_empty()
                                && (qualified && tracked_rid != rid
                                    || !qualified && tracked_rid == rid),
                            "client entity_ownership workflow run claim pair invariant violated for host '{host_id}' raw_id '{rid}': tracked_id='{tracked_rid}' qualified={qualified}"
                        );
                        if qualified {
                            res["run"]["id"] = json!(tracked_rid);
                        }
                    }
                }
                EntityOwnershipOp::ClaimBotCreate => {
                    let mut qualified_bot_id: Option<(String, String)> = None;
                    if let Some(id) = json_str_at_path(res, &["bot", "id"]).map(str::to_owned) {
                        let (tracked_id, qualified) =
                            self.entity_ownership.claim_entity_id(host_id, &id);
                        assert!(
                            !tracked_id.is_empty()
                                && (qualified && tracked_id != id
                                    || !qualified && tracked_id == id),
                            "client entity_ownership bot claim pair invariant violated for host '{host_id}' raw_id '{id}': tracked_id='{tracked_id}' qualified={qualified}"
                        );
                        if qualified {
                            res["bot"]["id"] = json!(&tracked_id);
                            qualified_bot_id = Some((id, tracked_id));
                        }
                    }
                    if let Some((orig_bid, qual_bid)) = qualified_bot_id
                        && let Some(thread_obj) =
                            res.get_mut("thread").and_then(Value::as_object_mut)
                    {
                        if thread_obj.get("bot_id").and_then(Value::as_str)
                            == Some(orig_bid.as_str())
                        {
                            thread_obj.insert("bot_id".to_owned(), json!(&qual_bid));
                        }
                        if let Some(owner_obj) =
                            thread_obj.get_mut("owner").and_then(Value::as_object_mut)
                            && owner_obj.get("bot_id").and_then(Value::as_str)
                                == Some(orig_bid.as_str())
                        {
                            owner_obj.insert("bot_id".to_owned(), json!(&qual_bid));
                        }
                    }
                    if let Some(id) = json_str_at_path(res, &["thread", "id"]).map(str::to_owned) {
                        let (tracked_id, qualified) =
                            self.entity_ownership.claim_entity_id(host_id, &id);
                        assert!(
                            !tracked_id.is_empty()
                                && (qualified && tracked_id != id
                                    || !qualified && tracked_id == id),
                            "client entity_ownership bot thread claim pair invariant violated for host '{host_id}' raw_id '{id}': tracked_id='{tracked_id}' qualified={qualified}"
                        );
                        if qualified {
                            res["thread"]["id"] = json!(tracked_id);
                        }
                    }
                }
            }
        }
    }

    async fn finalize_online_remote_call(
        &self,
        host_id: &str,
        method: &str,
        client: &Arc<ClientTransport>,
        res: &mut Value,
    ) {
        let spec = PostWriteSpec::for_method(method);
        if matches!(spec.strategy, PostWriteStrategy::Passthrough) {
            return;
        }
        if canban_types::RpcPolicy::for_method(method).read_only {
            self.qualify_remote_response(host_id, res);
            return;
        }
        // Advance this remote host's monotonic write generation BEFORE any inline
        // `refresh_host_now_async` so:
        // - Any full `app.state` refresh that was ALREADY in flight captured an older
        //   `started_write_gen` and cannot advance `full_snapshot_covered_write_gen` past it.
        // - Any inline or subsequent full `app.state` refresh started after this point
        //   captures `>= remote_write_gen` and advances the watermark upon clean commit.
        {
            let mut guard = self.hosts.write().unwrap();
            if let Some(slot) = guard.get_mut(host_id) {
                slot.cache.record_remote_write();
            }
        }
        let mut emitted_application = false;
        match spec.strategy {
            PostWriteStrategy::Passthrough => unreachable!(),
            PostWriteStrategy::LocalConfigWrite => {
                let has_active_push = {
                    let mut guard = self.hosts.write().unwrap();
                    if let Some(slot) = guard.get_mut(host_id) {
                        slot.cache.apply_local_config_write(method, res);
                        slot.conn.push_stream_active()
                    } else {
                        false
                    }
                };
                if !has_active_push {
                    self.wake_host(host_id);
                }
            }
            PostWriteStrategy::PushOrWake => {
                self.record_chat_mutation_in_read_cache(host_id, method, res);
                self.apply_entity_ownership_ops(host_id, spec.pre_qualify, res);
                self.qualify_remote_response(host_id, res);
                self.apply_entity_ownership_ops(host_id, spec.post_qualify, res);
                // Avoid calling `wake_host` when an active `app.subscribe` push stream is already
                // driving debounced server refreshes. This branch does not mutate
                // `slot.cached.snapshot` locally, so `local_cache_gen` must stay untouched and
                // `apply_state_to_slot`'s cursor monotonicity check guards any concurrent `app.state`.
                let has_active_push = {
                    let guard = self.hosts.read().unwrap();
                    guard
                        .get(host_id)
                        .is_some_and(|slot| slot.conn.push_stream_active())
                };
                if !has_active_push {
                    self.wake_host(host_id);
                }
            }
            PostWriteStrategy::ImmediateRefresh => {
                self.apply_entity_ownership_ops(host_id, spec.pre_qualify, res);
                self.qualify_remote_response(host_id, res);
                self.apply_entity_ownership_ops(host_id, spec.post_qualify, res);
                emitted_application = self
                    .refresh_host_now_async(host_id, client, None, None, None)
                    .await
                    .unwrap_or(false);
            }
        }
        if !emitted_application {
            self.emit_host(
                host_id,
                AppEvent::Changed {
                    topic: "application",
                    card_id: None,
                },
            );
        }
    }

    fn enqueue_offline_mutation(&self, req: PendingOfflineMutation<'_>) -> Result<Value> {
        let PendingOfflineMutation {
            host_id,
            kind,
            mutation_id,
            params,
            sent_before_drop,
            should_drain,
        } = req;
        let card_id = match kind {
            MutationKind::SyncGlobalEnv => String::new(),
            MutationKind::CreateCard => {
                canban_sync::mutation_entity_id(kind, &params).unwrap_or_default()
            }
            MutationKind::ChatSend
            | MutationKind::ChatSteer
            | MutationKind::ChatCancel
            | MutationKind::ChatNewContext
            | MutationKind::ChatMarkRead
            | MutationKind::ChatThreadCreate
            | MutationKind::ChatThreadUpdate
            | MutationKind::ChatThreadDelete
            | MutationKind::ActionResolve => {
                canban_sync::mutation_entity_id(kind, &params).unwrap_or_default()
            }
            _ => canban_sync::mutation_entity_id(kind, &params)
                .unwrap_or_else(|| self.id_gen.next_id()),
        };
        let mut receipt = {
            let guard = self.hosts.read().unwrap();
            let slot = guard
                .get(host_id)
                .with_context(|| format!("Unknown host '{host_id}'"))?;
            let base = if kind == MutationKind::UpdateCard {
                let mut projected = slot.cache.snapshot().clone();
                let existing_ops = slot.sync.clone_ops();
                canban_sync::apply(&mut projected, host_id, &existing_ops);
                canban_sync::build_update_base(&projected, &card_id, &params)
            } else {
                UpdateBase::default()
            };
            let mutation = Mutation {
                id: mutation_id,
                host_id: host_id.to_owned(),
                card_id: card_id.clone(),
                kind,
                params: params.clone(),
                base,
                sent_params: if sent_before_drop {
                    params
                } else {
                    Value::Null
                },
                retry_same_params: sent_before_drop,
                state: MutationState::Queued,
                created_at: self.now_ms(),
                attempts: u32::from(sent_before_drop),
            };
            let mut outbox = slot.sync.lock_outbox();
            let (stored, _) = outbox.enqueue(mutation)?;
            outbox.save()?;
            canban_sync::synthetic_receipt(&stored, slot.cache.snapshot(), &outbox.ops, host_id)
                .context("Failed to compute offline synthetic receipt")?
        };
        self.record_chat_mutation_in_read_cache(host_id, kind.as_method(), &receipt);
        if matches!(
            kind,
            MutationKind::CreateCard | MutationKind::ChatThreadCreate
        ) && !card_id.is_empty()
        {
            assert!(
                !host_id.is_empty() && host_id != "local",
                "client entity_ownership invariant violated: offline mutation acknowledged on invalid remote host '{host_id}'"
            );
            self.entity_ownership
                .record_acknowledged(card_id.clone(), host_id);
        }
        self.qualify_remote_response(host_id, &mut receipt);
        self.emit_host(
            host_id,
            AppEvent::Changed {
                topic: "application",
                card_id: (!card_id.is_empty()).then_some(card_id),
            },
        );
        if should_drain && let Some(this) = self.upgrade_self() {
            let hid = host_id.to_owned();
            self.runtime_handle.spawn(async move {
                let _ = this.drain_outbox_async(&hid).await;
            });
        }
        Ok(receipt)
    }

    async fn handle_resolve_preview_async(&self, host_id: &str, params: &Value) -> Result<Value> {
        match self
            .execute_remote_rpc(host_id, "card.resolve.preview", params)
            .await?
        {
            RemoteRpcOutcome::Ok { value, .. } => return Ok(value),
            RemoteRpcOutcome::AuthDisconnected(err) | RemoteRpcOutcome::RpcError(err) => {
                return Err(err);
            }
            RemoteRpcOutcome::ConnectionDropped { .. } | RemoteRpcOutcome::NotConnected => {}
        }
        let guard = self.hosts.read().unwrap();
        let slot = guard
            .get(host_id)
            .with_context(|| format!("Unknown host '{host_id}'"))?;
        let card_id = params["card_id"]
            .as_str()
            .context("card.resolve.preview requires card_id")?;
        let ops = slot.sync.clone_ops();
        let mut snap = slot.cache.snapshot().clone();
        if !ops.is_empty() {
            canban_sync::apply(&mut snap, host_id, &ops);
        }
        canban_sync::offline_resolve_preview(&snap, card_id, &slot.saved.name)
    }

    fn record_online_read_cache(&self, host_id: &str, method: &str, params: &Value, val: &Value) {
        if !canban_sync::is_read_cacheable_method(method) {
            return;
        }
        let now_ms = self.now_ms();
        if method == "chat.messages.list" {
            let Some(tid) = params
                .get("thread_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return;
            };
            let reads = {
                let guard = self.hosts.read().unwrap();
                guard.get(host_id).map(|slot| slot.sync.reads_arc())
            };
            if let Some(reads) = reads {
                let _ = reads
                    .lock()
                    .unwrap()
                    .put_chat_messages_page(tid, params, val, now_ms);
            }
            return;
        }
        let guard = self.hosts.read().unwrap();
        let Some(slot) = guard.get(host_id) else {
            return;
        };
        let card_id = params.get("card_id").and_then(Value::as_str);
        let card_rev = card_id.and_then(|cid| {
            slot.cache
                .snapshot()
                .cards
                .iter()
                .find(|c| c.id == cid)
                .map(|c| c.revision)
        });
        let mut reads = slot.sync.lock_reads();
        let _ = reads.put(method, params, val, card_id, card_rev, now_ms);
    }

    fn record_chat_mutation_in_read_cache(&self, host_id: &str, method: &str, reply: &Value) {
        let reads = {
            let guard = self.hosts.read().unwrap();
            guard.get(host_id).map(|slot| slot.sync.reads_arc())
        };
        let Some(reads) = reads else {
            return;
        };
        let now_ms = self.now_ms();
        match method {
            "chat.send" | "chat.steer" => {
                if reply.get("offline_queued").and_then(Value::as_bool) == Some(true) {
                    return;
                }
                if let Some(msg_val) = reply.get("message")
                    && let Ok(msg) =
                        serde_json::from_value::<canban_types::ChatMessage>(msg_val.clone())
                    && !msg.id.starts_with("optimistic:")
                {
                    let _ = reads.lock().unwrap().upsert_chat_message_if_cached(
                        &msg.thread_id,
                        &msg,
                        now_ms,
                    );
                }
            }
            "chat.thread.create" => {
                if let Some(th_val) = reply.get("thread")
                    && let Ok(thread) =
                        serde_json::from_value::<canban_types::ChatThread>(th_val.clone())
                {
                    let _ = reads
                        .lock()
                        .unwrap()
                        .init_chat_thread_if_absent(&thread, now_ms);
                }
            }
            "chat.thread.delete" => {
                if let Some(tid) = reply
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let _ = reads.lock().unwrap().remove_chat_thread(tid);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn apply_chat_delta_in_memory_to_read_cache(
        &self,
        host_id: &str,
        thread_id: &str,
        patch: Option<&Value>,
        message: Option<&Value>,
    ) -> bool {
        let reads = {
            let guard = self.hosts.read().unwrap();
            guard.get(host_id).map(|slot| slot.sync.reads_arc())
        };
        let Some(reads) = reads else {
            return false;
        };
        reads
            .lock()
            .unwrap()
            .apply_chat_delta_in_memory_if_cached(thread_id, patch, message, self.now_ms())
            .map(|(_, wants_flush)| wants_flush)
            .unwrap_or(false)
    }

    pub(crate) fn flush_read_cache(&self, host_id: &str) {
        let reads = {
            let guard = self.hosts.read().unwrap();
            guard.get(host_id).map(|slot| slot.sync.reads_arc())
        };
        if let Some(reads) = reads {
            let _ = reads.lock().unwrap().flush_dirty();
        }
    }

    /// Executes a single remote RPC on `host_id` with uniform slot lookup, `conn_gen` capture,
    /// transport invocation, and success/auth/connection-error classification.
    async fn execute_remote_rpc(
        &self,
        host_id: &str,
        method: &str,
        params: &Value,
    ) -> Result<RemoteRpcOutcome> {
        let client_opt = {
            let guard = self.hosts.read().unwrap();
            let slot = guard
                .get(host_id)
                .with_context(|| format!("Unknown host '{host_id}'"))?;
            slot.conn.client_with_gen()
        };
        let Some((client, client_gen)) = client_opt else {
            return Ok(RemoteRpcOutcome::NotConnected);
        };
        let raw_res = client.call_async(method, params).await;
        Ok(self.classify_remote_rpc_result(host_id, client, client_gen, raw_res))
    }

    fn classify_remote_rpc_result(
        &self,
        host_id: &str,
        client: Arc<ClientTransport>,
        client_gen: u64,
        raw_res: Result<Value>,
    ) -> RemoteRpcOutcome {
        match raw_res {
            Ok(value) => {
                self.record_rpc_success(host_id, client_gen);
                RemoteRpcOutcome::Ok { value, client }
            }
            Err(err) if is_auth_error(&err) => {
                self.mark_slot_disconnected(
                    host_id,
                    Some(client_gen),
                    err.to_string(),
                    true,
                    false,
                );
                RemoteRpcOutcome::AuthDisconnected(err)
            }
            Err(err) if is_connection_error(&err) => {
                canban_types::dst_mark!("multi_host.rpc_connection_dropped");
                let disconnected =
                    self.handle_rpc_connection_error(host_id, client_gen, &err, true);
                RemoteRpcOutcome::ConnectionDropped { err, disconnected }
            }
            Err(err) => RemoteRpcOutcome::RpcError(err),
        }
    }

    fn record_rpc_success(&self, host_id: &str, client_gen: u64) {
        let guard = self.hosts.read().unwrap();
        if let Some(slot) = guard.get(host_id) {
            slot.conn.record_rpc_success(client_gen);
        }
    }

    fn should_keep_connection_on_rpc_timeout(
        &self,
        host_id: &str,
        client_gen: u64,
        err: &anyhow::Error,
    ) -> bool {
        if !is_timeout_error(err) {
            return false;
        }
        let now_ms = self.now_ms();
        let guard = self.hosts.read().unwrap();
        guard
            .get(host_id)
            .is_some_and(|slot| slot.conn.should_keep_on_rpc_timeout(client_gen, now_ms))
    }

    fn handle_rpc_connection_error(
        &self,
        host_id: &str,
        client_gen: u64,
        err: &anyhow::Error,
        retry_immediately: bool,
    ) -> bool {
        if self.should_keep_connection_on_rpc_timeout(host_id, client_gen, err) {
            return false;
        }
        self.mark_slot_disconnected(
            host_id,
            Some(client_gen),
            err.to_string(),
            false,
            retry_immediately,
        );
        true
    }

    fn has_pending_chat_thread_create(&self, host_id: &str, thread_id: &str) -> bool {
        let guard = self.hosts.read().unwrap();
        guard
            .get(host_id)
            .is_some_and(|slot| slot.sync.has_pending_chat_thread_create(thread_id))
    }

    fn has_pending_create(&self, host_id: &str, card_id: &str) -> bool {
        let guard = self.hosts.read().unwrap();
        guard
            .get(host_id)
            .is_some_and(|slot| slot.sync.has_pending_create(card_id))
    }

    fn has_pending_card_ops(&self, host_id: &str, card_id: &str) -> bool {
        let guard = self.hosts.read().unwrap();
        guard
            .get(host_id)
            .is_some_and(|slot| slot.sync.has_pending_card_ops(card_id))
    }

    fn projected_card_get(&self, host_id: &str, params: &Value) -> Option<Value> {
        let guard = self.hosts.read().unwrap();
        let slot = guard.get(host_id)?;
        let outbox = slot.sync.lock_outbox();
        let mut projected = slot.cache.snapshot().clone();
        canban_sync::apply(&mut projected, host_id, &outbox.ops);
        let card = if let Some(cid) = params["card_id"].as_str().filter(|s| !s.is_empty()) {
            projected.cards.into_iter().find(|c| c.id == cid)
        } else if let Some(num) = params["card"].as_u64() {
            let pid = params["project_id"].as_str().unwrap_or("");
            projected
                .cards
                .into_iter()
                .find(|c| c.number == num && (pid.is_empty() || c.project_id == pid))
        } else {
            None
        }?;
        serde_json::to_value(card).ok()
    }

    fn offline_fallback(
        &self,
        host_id: &str,
        method: &str,
        params: Value,
        conn_err: anyhow::Error,
    ) -> Result<Value> {
        if canban_sync::is_read_cacheable_method(method) {
            let guard = self.hosts.read().unwrap();
            let slot = guard
                .get(host_id)
                .with_context(|| format!("Unknown host '{host_id}'"))?;
            let outbox = slot.sync.lock_outbox();
            let mut reads = slot.sync.lock_reads();
            let snap = slot.cache.snapshot();
            let now_ms = self.now_ms();
            if let Some(cached) = reads.get(method, &params, now_ms) {
                if method == "timeline.list" {
                    let card_id = params["card_id"].as_str().unwrap_or("");
                    return Ok(cache_and_augment_timeline(
                        cached, method, &outbox, snap, card_id,
                    ));
                }
                if method == "chat.messages.list" {
                    let thread_id = params["thread_id"].as_str().unwrap_or("");
                    return Ok(augment_chat_messages_with_pending(
                        cached, &outbox, thread_id,
                    ));
                }
                return Ok(cached);
            }
            if method == "chat.messages.list" {
                let thread_id = params["thread_id"].as_str().unwrap_or("");
                let is_created_offline = outbox
                    .ops
                    .iter()
                    .any(|m| m.card_id == thread_id && m.kind == MutationKind::ChatThreadCreate);
                let pending = canban_sync::pending_chat_messages(&outbox.ops, thread_id);
                if is_created_offline || !pending.is_empty() {
                    let mut projected = snap.clone();
                    canban_sync::apply(&mut projected, host_id, &outbox.ops);
                    let thread_val = projected
                        .chat_threads
                        .iter()
                        .find(|t| t.id == thread_id)
                        .and_then(|t| serde_json::to_value(t).ok())
                        .unwrap_or(Value::Null);
                    return Ok(json!({
                        "thread": thread_val,
                        "messages": pending,
                        "read_cursor": Value::Null,
                        "offline_partial": !is_created_offline,
                    }));
                }
            }
            if method == "timeline.list" {
                let card_id = params["card_id"].as_str().unwrap_or("");
                let is_created_offline = outbox
                    .ops
                    .iter()
                    .any(|m| m.card_id == card_id && m.kind == MutationKind::CreateCard);
                let in_cached_snapshot = snap.cards.iter().any(|c| c.id == card_id);
                let pending = canban_sync::pending_comment_events(&outbox.ops, card_id, snap);
                if is_created_offline || !pending.is_empty() || in_cached_snapshot {
                    return Ok(cache_and_augment_timeline(
                        json!({
                            "events": [],
                            "next_cursor": Value::Null,
                            "last_sequence": 0,
                            "highwater": 0,
                            "has_more_before": false,
                            "oldest_sequence": Value::Null,
                            "offline_partial": !is_created_offline,
                        }),
                        method,
                        &outbox,
                        snap,
                        card_id,
                    ));
                }
            }
            return Err(conn_err);
        }
        Err(conn_err)
    }

    pub(crate) fn mark_slot_disconnected(
        &self,
        host_id: &str,
        expected_gen: Option<u64>,
        err_msg: String,
        auth_failed: bool,
        wake_supervisor: bool,
    ) {
        let changed = {
            let mut guard = self.hosts.write().unwrap();
            let Some(slot) = guard.get_mut(host_id) else {
                return;
            };
            if slot.updating || expected_gen.is_some_and(|g| slot.conn.conn_gen() != g) {
                return;
            }
            let cached_at = slot.cache.cached_at();
            let next_state = if !slot.saved.enabled {
                HostConnectionState::Offline {
                    error: "Disabled".to_owned(),
                    cached_at,
                }
            } else if auth_failed {
                HostConnectionState::AuthFailed { error: err_msg }
            } else {
                HostConnectionState::Offline {
                    error: err_msg,
                    cached_at,
                }
            };
            let had_open_actions = slot.cache.mark_pending_actions_offline();
            let was_conn = slot.clear_connection(next_state);
            if wake_supervisor && was_conn {
                slot.wake.signal_now(WakeFlags::RECONNECT);
            }
            (was_conn, had_open_actions)
        };
        if changed.0 {
            canban_types::dst_mark!("multi_host.slot_disconnected");
            self.emit_host(
                host_id,
                AppEvent::Changed {
                    topic: "host",
                    card_id: None,
                },
            );
            if changed.1 {
                self.emit_host(
                    host_id,
                    AppEvent::Changed {
                        topic: "application",
                        card_id: None,
                    },
                );
            }
        }
    }

    /// Fans out `method` across `"local"` (when present) and all connected remote hosts synchronously.
    pub fn call_all_hosts(&self, method: &str, params: Value) -> Vec<(String, Result<Value>)> {
        block_on_rt(
            &self.runtime_handle,
            self.call_all_hosts_async(method, params),
        )
    }

    /// Fans out `method` across `"local"` (when present) and all connected remote hosts concurrently
    /// (skipping offline/disabled hosts).
    pub async fn call_all_hosts_async(
        &self,
        method: &str,
        params: Value,
    ) -> Vec<(String, Result<Value>)> {
        let targets: Vec<(String, Arc<ClientTransport>, u64)> = {
            let guard = self.hosts.read().unwrap();
            guard
                .values()
                .filter(|s| s.saved.enabled && s.conn.is_connected())
                .filter_map(|s| {
                    let (client, client_gen) = s.conn.client_with_gen()?;
                    Some((s.saved.id.clone(), client, client_gen))
                })
                .collect()
        };
        let mut set = tokio::task::JoinSet::new();
        for (host_id, client, client_gen) in targets {
            let method_owned = method.to_owned();
            let p = params.clone();
            set.spawn(async move {
                let res = client.call_async(&method_owned, &p).await;
                (host_id, client, client_gen, res)
            });
        }
        let mut out = Vec::new();
        if let Some(local) = self.local_host.clone() {
            out.push(("local".to_owned(), local.call(method, params.clone())));
        }
        let mut remote_out = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok((host_id, client, client_gen, raw_res)) = joined {
                let res =
                    match self.classify_remote_rpc_result(&host_id, client, client_gen, raw_res) {
                        RemoteRpcOutcome::Ok { value, .. } => Ok(value),
                        RemoteRpcOutcome::AuthDisconnected(err)
                        | RemoteRpcOutcome::ConnectionDropped { err, .. }
                        | RemoteRpcOutcome::RpcError(err) => Err(err),
                        RemoteRpcOutcome::NotConnected => Err(anyhow!("Remote host is offline")),
                    };
                remote_out.push((host_id, res));
            }
        }
        remote_out.sort_by(|a, b| a.0.cmp(&b.0));
        out.extend(remote_out);
        out
    }

    /// Read-only resource-leak probe per remote host (outbox states, read-cache size, drain flag,
    /// live transport). Used by the DST quiescence leak gate.
    pub fn leak_probe(&self) -> Vec<HostLeakProbe> {
        let guard = self.hosts.read().unwrap();
        guard
            .iter()
            .map(|(id, slot)| {
                let mut p = slot.sync.leak_probe(id);
                p.has_transport = slot.conn.has_transport();
                p
            })
            .collect()
    }

    /// Returns queued, in-flight, conflicted, and failed outbox items across all hosts
    /// (excluding internal `SyncGlobalEnv` pointer entries).
    pub fn sync_items(&self) -> Vec<SyncItemView> {
        let guard = self.hosts.read().unwrap();
        let mut items = Vec::new();
        for slot in guard.values() {
            let outbox = slot.sync.lock_outbox();
            for op in &outbox.ops {
                if op.kind == MutationKind::SyncGlobalEnv {
                    continue;
                }
                let server_card = slot
                    .cache
                    .snapshot()
                    .cards
                    .iter()
                    .find(|c| c.id == op.card_id);
                let (state, message, conflict_fields, mine, server) = match &op.state {
                    MutationState::Queued => (
                        SyncItemState::Queued,
                        String::new(),
                        Vec::new(),
                        BTreeMap::new(),
                        BTreeMap::new(),
                    ),
                    MutationState::InFlight => (
                        SyncItemState::InFlight,
                        String::new(),
                        Vec::new(),
                        BTreeMap::new(),
                        BTreeMap::new(),
                    ),
                    MutationState::Conflict { .. } => {
                        let (fields, mine, server) = canban_sync::conflict_details(op, server_card);
                        (
                            SyncItemState::Conflict,
                            "Concurrent edit on server".to_owned(),
                            fields,
                            mine,
                            server,
                        )
                    }
                    MutationState::Failed { message } => (
                        SyncItemState::Failed,
                        message.clone(),
                        Vec::new(),
                        BTreeMap::new(),
                        BTreeMap::new(),
                    ),
                };
                let card_title = server_card
                    .map(|c| c.title.clone())
                    .or_else(|| {
                        op.params
                            .get("title")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| op.kind.label().to_owned());
                items.push(SyncItemView {
                    host_id: slot.saved.id.clone(),
                    host_name: slot.saved.name.clone(),
                    mutation_id: op.id.clone(),
                    card_id: op.card_id.clone(),
                    card_title,
                    kind: op.kind.label().to_owned(),
                    state,
                    message,
                    conflict_fields,
                    mine,
                    server,
                });
            }
        }
        items
    }

    /// Applies a user resolution or retry/discard action to an outbox mutation.
    pub fn sync_action(&self, host_id: &str, mutation_id: &str, action: SyncAction) -> Result<()> {
        let (card_id, wake_drain, discarded_created_thread) = {
            let guard = self.hosts.read().unwrap();
            let slot = guard
                .get(host_id)
                .with_context(|| format!("Unknown host '{host_id}'"))?;
            let server_cards = slot.cache.snapshot().cards.clone();
            let mut outbox = slot.sync.lock_outbox();
            match action {
                SyncAction::Discard => {
                    let removed = outbox.remove_by_id(mutation_id)?;
                    // Removing a failed or conflicting head can unblock queued writes.
                    let wake = slot.saved.enabled
                        && removed.is_some()
                        && outbox
                            .ops
                            .iter()
                            .any(|op| matches!(op.state, MutationState::Queued));
                    let discarded_created_thread = removed
                        .as_ref()
                        .filter(|m| {
                            m.kind == MutationKind::ChatThreadCreate && !m.card_id.is_empty()
                        })
                        .map(|m| (slot.sync.reads_arc(), m.card_id.clone()));
                    (removed.map(|m| m.card_id), wake, discarded_created_thread)
                }
                SyncAction::Retry => {
                    let op = outbox
                        .ops
                        .iter_mut()
                        .find(|m| m.id == mutation_id)
                        .with_context(|| format!("Unknown mutation '{mutation_id}'"))?;
                    op.state = MutationState::Queued;
                    op.retry_same_params = false;
                    let cid = op.card_id.clone();
                    outbox.save()?;
                    (Some(cid), slot.saved.enabled, None)
                }
                SyncAction::UseMine => {
                    let op = outbox
                        .ops
                        .iter_mut()
                        .find(|m| m.id == mutation_id)
                        .with_context(|| format!("Unknown mutation '{mutation_id}'"))?;
                    let srv = server_cards.iter().find(|c| c.id == op.card_id);
                    if let Some(obj) = op.params.as_object_mut() {
                        if let Some(base_t) = op.base.title.as_deref()
                            && obj
                                .get("title")
                                .and_then(Value::as_str)
                                .is_some_and(|t| t.trim() == base_t.trim())
                        {
                            obj.remove("title");
                        }
                        if let Some(base_b) = op.base.body.as_deref()
                            && obj.get("body").and_then(Value::as_str) == Some(base_b)
                        {
                            obj.remove("body");
                        }
                        if let Some(c) = srv
                            && obj.contains_key("revision")
                        {
                            obj.insert("revision".into(), json!(c.revision));
                        }
                        obj.insert("force".into(), json!(true));
                    }
                    if let Some(c) = srv {
                        op.base.title = op.params.get("title").is_some().then(|| c.title.clone());
                        op.base.body = op.params.get("body").is_some().then(|| c.body.clone());
                    }
                    op.sent_params = Value::Null;
                    op.retry_same_params = false;
                    op.state = MutationState::Queued;
                    let cid = op.card_id.clone();
                    outbox.save()?;
                    (Some(cid), slot.saved.enabled, None)
                }
                SyncAction::UseEdited { fields } => {
                    let op = outbox
                        .ops
                        .iter_mut()
                        .find(|m| m.id == mutation_id)
                        .with_context(|| format!("Unknown mutation '{mutation_id}'"))?;
                    let srv = server_cards.iter().find(|c| c.id == op.card_id);
                    if let Some(obj) = op.params.as_object_mut() {
                        if !fields.contains_key("title")
                            && let Some(base_t) = op.base.title.as_deref()
                            && obj
                                .get("title")
                                .and_then(Value::as_str)
                                .is_some_and(|t| t.trim() == base_t.trim())
                        {
                            obj.remove("title");
                        }
                        if !fields.contains_key("body")
                            && let Some(base_b) = op.base.body.as_deref()
                            && obj.get("body").and_then(Value::as_str) == Some(base_b)
                        {
                            obj.remove("body");
                        }
                        for (k, v) in &fields {
                            obj.insert(k.clone(), json!(v));
                        }
                        if let Some(c) = srv
                            && obj.contains_key("revision")
                        {
                            obj.insert("revision".into(), json!(c.revision));
                        }
                        obj.insert("force".into(), json!(true));
                    }
                    if let Some(c) = srv {
                        op.base.title = op.params.get("title").is_some().then(|| c.title.clone());
                        op.base.body = op.params.get("body").is_some().then(|| c.body.clone());
                    }
                    op.sent_params = Value::Null;
                    op.retry_same_params = false;
                    op.state = MutationState::Queued;
                    let cid = op.card_id.clone();
                    outbox.save()?;
                    (Some(cid), slot.saved.enabled, None)
                }
            }
        };
        if let Some((reads, thread_id)) = discarded_created_thread {
            let _ = reads.lock().unwrap().remove_chat_thread(&thread_id);
        }

        self.emit_host(
            host_id,
            AppEvent::Changed {
                topic: "application",
                card_id,
            },
        );
        if wake_drain && let Some(this) = self.upgrade_self() {
            let hid = host_id.to_owned();
            self.runtime_handle.spawn(async move {
                let _ = this.drain_outbox_async(&hid).await;
            });
        }
        Ok(())
    }

    /// Enqueues a pointer-only `SyncGlobalEnv` mutation into matching enabled remote hosts' outboxes
    /// and immediately triggers drain on connected hosts. Zero secrets are persisted to `.outbox.json`.
    pub fn enqueue_global_env_sync_for(&self, host_ids: Option<&[String]>) {
        let (enqueued, connected_targets) = self.env_replicator.enqueue_for(
            &self.hosts,
            host_ids,
            self.id_gen.as_ref(),
            self.now_ms(),
        );
        if !enqueued {
            return;
        }
        self.emit_host(
            "local",
            AppEvent::Changed {
                topic: "global_env_sync",
                card_id: None,
            },
        );
        if let Some(this) = self.upgrade_self() {
            for hid in connected_targets {
                let c = Arc::clone(&this);
                self.runtime_handle.spawn(async move {
                    let _ = c.drain_outbox_async(&hid).await;
                });
            }
        }
    }

    /// Manually triggers background replication of Global Environment & Secrets to all enabled remote hosts.
    pub fn sync_global_env_now(&self) {
        self.enqueue_global_env_sync_for(None);
    }

    pub fn global_env_sync_status(&self) -> GlobalEnvSyncStatus {
        self.env_replicator.status(&self.hosts)
    }

    pub fn global_env_sync_summary(&self) -> GlobalEnvSyncSummary {
        self.env_replicator.summary(&self.hosts)
    }

    /// Triggers fingerprint-gated bidirectional Global Prompt Snippet sync for `target_host_id`
    /// (or all connected enabled remote hosts when `None`).
    pub(crate) fn trigger_global_snippet_sync(
        &self,
        target_host_id: Option<&str>,
        reset_host_state: bool,
    ) {
        if let Some(this) = self.upgrade_self() {
            self.snippet_replicator
                .trigger(&this, target_host_id, None, reset_host_state);
        }
    }

    /// Triggers `update.daemon` on a remote host (even when held in `ApiMismatch`), transitions
    /// the host through `Updating`, and waits within a bounded window for the restarted daemon to
    /// recover to `Connected`.
    pub fn update_remote_daemon(&self, host_id: &str) -> Result<Value> {
        block_on_rt(
            &self.runtime_handle,
            self.update_remote_daemon_async(host_id),
        )
    }

    /// Async implementation of [`Self::update_remote_daemon`].
    pub async fn update_remote_daemon_async(&self, host_id: &str) -> Result<Value> {
        remote_updater::update_remote_daemon_async(self, host_id).await
    }

    pub(crate) fn adopt_restarted_session(
        &self,
        host_id: &str,
        session: SingleHostSession,
        started_write_gen: u64,
    ) -> bool {
        let (transport, lease, hs) = session.into_parts();
        let entities = {
            let mut hguard = self.hosts.write().unwrap();
            let Some(slot) = hguard.get_mut(host_id) else {
                transport.close();
                drop(lease);
                return false;
            };
            slot.updating = false;
            slot.wake.clear_retry();
            slot.clear_connection(HostConnectionState::Connecting);
            let mut persist_needed = false;
            if let HostTransport::Tcp {
                server_pubkey: cur_pk,
                ..
            } = &mut slot.saved.transport
                && cur_pk.is_none()
                && let Some(pk) = hs.server_pubkey.clone()
            {
                *cur_pk = Some(pk);
                persist_needed = true;
            }
            if let Some(sid) = hs.server_id.clone() {
                slot.saved.server_id = Some(sid);
            }
            slot.conn
                .mark_connected(Arc::clone(&transport), lease, self.runtime_handle.clone());
            slot.apply_state(
                StateUpdate {
                    data_dir: &self.config.data_dir,
                    state_val: &hs.state,
                    rtt_ms: Some(hs.rtt_ms),
                    probe_val: Some(&hs.ping),
                    preferred_topic: None,
                    fallback_marker: None,
                    now_ms: self.now_ms(),
                    fs_durability: self.fs_durability,
                },
                Some(started_write_gen),
            );
            let entities = slot.cache.snapshot().client.entity_hosts.clone();
            if persist_needed {
                let _ = self.persist_locked(&hguard);
            }
            entities
        };
        if !entities.is_empty() {
            self.replace_host_entity_owners(host_id, &entities);
        }
        if let Some(this) = self.upgrade_self() {
            let hid = host_id.to_owned();
            self.runtime_handle.spawn(async move {
                let _ = this.drain_outbox_async(&hid).await;
            });
        }
        self.trigger_global_snippet_sync(Some(host_id), true);
        true
    }

    pub(crate) async fn connect_slot_async(
        &self,
        host_id: &str,
    ) -> Result<(Arc<ClientTransport>, u64)> {
        let (
            start_epoch,
            start_conn_gen,
            start_transport,
            transport_spec,
            server_id,
            cached_at,
            refresh_token,
        ) = {
            let guard = self.hosts.read().unwrap();
            let slot = guard
                .get(host_id)
                .with_context(|| format!("Unknown host '{host_id}'"))?;
            ensure!(slot.saved.enabled, "Host '{host_id}' is disabled");
            ensure!(!slot.updating, "Host '{host_id}' is updating");
            let spec = match &slot.saved.transport {
                HostTransport::Tcp {
                    addr,
                    server_pubkey,
                    tailscale_auth,
                } => {
                    let norm = normalize_daemon_addr(addr.as_str());
                    ensure!(!norm.is_empty(), "No TCP address configured for host");
                    if !canban_types::is_tailscale_addr(&norm) {
                        ensure!(
                            server_pubkey.is_some(),
                            "No pinned host public key found for host '{host_id}'"
                        );
                    }
                    HostTransport::Tcp {
                        addr: norm,
                        server_pubkey: server_pubkey.clone(),
                        tailscale_auth: *tailscale_auth,
                    }
                }
                other => other.clone(),
            };
            (
                slot.conn.supervisor_epoch(),
                slot.conn.conn_gen(),
                slot.saved.transport.clone(),
                spec,
                slot.saved.server_id.clone(),
                slot.cache.cached_at(),
                slot.cache.begin_refresh(),
            )
        };
        let is_current = |slot: &RemoteHostSlot| {
            !slot.updating
                && slot.conn.supervisor_epoch() == start_epoch
                && slot.conn.conn_gen() == start_conn_gen
                && slot.saved.transport == start_transport
        };

        let session = match SingleHostSession::connect_with_request(
            self.connector.as_ref(),
            SessionConnectRequest::new(host_id, &transport_spec, &self.config.device_name)
                .after(refresh_token.after_revision().clone())
                .if_none_match(Some(refresh_token.if_none_match()))
                .min_api_version(self.min_api_version),
            self.clock.as_ref(),
        )
        .await
        {
            Ok(session) => session,
            Err(err) => {
                if let Some(km) = err.downcast_ref::<HostKeyMismatchError>() {
                    let next_state = HostConnectionState::KeyMismatch {
                        expected_fingerprint: km.expected_fingerprint.clone(),
                        actual_fingerprint: km.actual_fingerprint.clone(),
                        error: km.to_string(),
                    };
                    let changed = {
                        let mut guard = self.hosts.write().unwrap();
                        if let Some(slot) = guard.get_mut(host_id)
                            && is_current(slot)
                        {
                            let prev = slot.conn.state().clone();
                            slot.conn.increment_reconnect_count();
                            slot.clear_connection(next_state);
                            prev != *slot.conn.state()
                        } else {
                            false
                        }
                    };
                    if changed {
                        self.emit_host(
                            host_id,
                            AppEvent::Changed {
                                topic: "host",
                                card_id: None,
                            },
                        );
                    }
                    return Err(err);
                }
                if let Some(mismatch) = err.downcast_ref::<ApiMismatchError>() {
                    let next_state = HostConnectionState::ApiMismatch {
                        server_api: mismatch.server_api,
                        app_api: mismatch.app_api,
                        version: mismatch.version.clone(),
                    };
                    let now_ms = self.now_ms();
                    let changed = {
                        let mut guard = self.hosts.write().unwrap();
                        if let Some(slot) = guard.get_mut(host_id)
                            && is_current(slot)
                        {
                            let prev = slot.conn.state().clone();
                            if slot.saved.server_id.is_none()
                                && let Some(sid) = &mismatch.server_id
                            {
                                slot.saved.server_id = Some(sid.clone());
                            }
                            slot.wake.schedule_retry(now_ms, API_MISMATCH_RETRY_DELAY);
                            if slot.conn.has_client() {
                                slot.clear_connection(next_state.clone());
                            } else {
                                slot.conn.set_state(next_state.clone());
                            }
                            prev != *slot.conn.state()
                        } else {
                            false
                        }
                    };
                    if changed {
                        self.emit_host(
                            host_id,
                            AppEvent::Changed {
                                topic: "host",
                                card_id: None,
                            },
                        );
                    }
                    return Err(err);
                }
                let err_str = err.to_string();
                let auth = is_auth_error(&err);
                let changed = {
                    let mut guard = self.hosts.write().unwrap();
                    if let Some(slot) = guard.get_mut(host_id)
                        && is_current(slot)
                    {
                        let prev = slot.conn.state().clone();
                        slot.conn.increment_reconnect_count();
                        let next_state = if auth {
                            HostConnectionState::AuthFailed { error: err_str }
                        } else {
                            HostConnectionState::Offline {
                                error: err_str,
                                cached_at,
                            }
                        };
                        slot.clear_connection(next_state);
                        prev != *slot.conn.state()
                    } else {
                        false
                    }
                };
                if changed {
                    self.emit_host(
                        host_id,
                        AppEvent::Changed {
                            topic: "resync",
                            card_id: None,
                        },
                    );
                }
                return Err(err);
            }
        };

        let (transport, lease, hs) = session.into_parts();

        if let Some(expected_sid) = server_id.as_deref()
            && let Some(actual_sid) = hs.server_id.as_deref()
            && actual_sid != expected_sid
        {
            transport.close();
            drop(lease);
            let err_msg =
                format!("Connected to wrong server (expected {expected_sid}, got {actual_sid})");
            let mut guard = self.hosts.write().unwrap();
            if let Some(slot) = guard.get_mut(host_id)
                && is_current(slot)
            {
                slot.clear_connection(HostConnectionState::AuthFailed {
                    error: err_msg.clone(),
                });
            }
            bail!("{err_msg}");
        }

        let (conn_gen, entities) = {
            let mut guard = self.hosts.write().unwrap();
            let Some(slot) = guard.get_mut(host_id) else {
                transport.close();
                drop(lease);
                bail!("Host '{host_id}' was removed");
            };
            if !slot.saved.enabled || !is_current(slot) {
                transport.close();
                drop(lease);
                bail!("Host '{host_id}' state changed during connect");
            }
            slot.clear_connection(HostConnectionState::Connecting);
            slot.wake.clear_retry();
            let mut persist_needed = false;
            if let HostTransport::Tcp {
                server_pubkey: cur_pk,
                ..
            } = &mut slot.saved.transport
                && cur_pk.is_none()
                && let Some(pk) = hs.server_pubkey.clone()
            {
                *cur_pk = Some(pk);
                persist_needed = true;
            }
            slot.conn
                .mark_connected(Arc::clone(&transport), lease, self.runtime_handle.clone());
            slot.apply_state(
                StateUpdate {
                    data_dir: &self.config.data_dir,
                    state_val: &hs.state,
                    rtt_ms: Some(hs.rtt_ms),
                    probe_val: Some(&hs.ping),
                    preferred_topic: None,
                    fallback_marker: None,
                    now_ms: self.now_ms(),
                    fs_durability: self.fs_durability,
                },
                Some(refresh_token.started_write_gen()),
            );
            let conn_gen = slot.conn.conn_gen();
            let entities = slot.cache.snapshot().client.entity_hosts.clone();
            if persist_needed {
                let _ = self.persist_locked(&guard);
            }
            (conn_gen, entities)
        };

        if !entities.is_empty() {
            self.replace_host_entity_owners(host_id, &entities);
        }
        self.emit_host(
            host_id,
            AppEvent::Changed {
                topic: "resync",
                card_id: None,
            },
        );
        self.trigger_global_snippet_sync(Some(host_id), true);
        Ok((transport, conn_gen))
    }

    pub(crate) async fn refresh_host_now_async(
        &self,
        host_id: &str,
        client: &Arc<ClientTransport>,
        preferred_topic: Option<&'static str>,
        card_id: Option<String>,
        fallback_marker: Option<&Value>,
    ) -> Result<bool> {
        let (emitted, stale_inflight) = self
            .refresh_host_now_detailed_async(
                host_id,
                client,
                preferred_topic,
                card_id,
                fallback_marker,
            )
            .await?;
        if stale_inflight {
            self.wake_host(host_id);
        }
        Ok(emitted)
    }

    async fn refresh_host_now_detailed_async(
        &self,
        host_id: &str,
        client: &Arc<ClientTransport>,
        preferred_topic: Option<&'static str>,
        card_id: Option<String>,
        fallback_marker: Option<&Value>,
    ) -> Result<(bool, bool)> {
        if let Some(fp) = self.failpoints()
            && let Err(msg) = fp.check("client.refresh_host_now.before_rpc")
        {
            return Err(anyhow!(msg));
        }
        let refresh_token = {
            let guard = self.hosts.read().unwrap();
            let slot = guard
                .get(host_id)
                .with_context(|| format!("Unknown host '{host_id}'"))?;
            slot.cache.begin_refresh()
        };
        let started_ms = self.now_ms();
        let state_val = client
            .call_async(
                "app.state",
                &json!({
                    "after": refresh_token.after_revision(),
                    "if_none_match": refresh_token.if_none_match(),
                }),
            )
            .await?;
        if let Some(fp) = self.failpoints()
            && let Err(delay_ms) = fp.check("client.refresh_host_now.delay_before_commit")
            && let Ok(ms) = delay_ms.parse::<u64>()
        {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        let finished_ms = self.now_ms();
        let rtt_ms = finished_ms.saturating_sub(started_ms);

        let outcome = {
            let mut guard = self.hosts.write().unwrap();
            let Some(slot) = guard.get_mut(host_id) else {
                return Ok((false, false));
            };
            slot.apply_refreshed_state(
                &refresh_token,
                StateUpdate {
                    data_dir: &self.config.data_dir,
                    state_val: &state_val,
                    rtt_ms: Some(rtt_ms),
                    probe_val: None,
                    preferred_topic,
                    fallback_marker,
                    now_ms: finished_ms,
                    fs_durability: self.fs_durability,
                },
            )
        };
        if let Some(entities) = outcome.updated_entities {
            self.replace_host_entity_owners(host_id, &entities);
        }
        let emitted = if let Some(topic) = outcome.emitted_topic {
            self.emit_host(host_id, AppEvent::Changed { topic, card_id });
            true
        } else {
            false
        };
        if emitted {
            self.trigger_global_snippet_sync(Some(host_id), false);
        }
        Ok((emitted, outcome.needs_resync))
    }

    pub(crate) async fn refresh_host_runtime_async(
        &self,
        host_id: &str,
        client: &Arc<ClientTransport>,
        topic: &'static str,
        card_id: Option<String>,
        latest_marker: &Value,
    ) -> Result<()> {
        let started_ms = self.now_ms();
        let mut val = match client.call_async("runtime.state", &json!({})).await {
            Ok(v) => v,
            Err(err) if !is_connection_error(&err) => {
                let _ = self
                    .refresh_host_now_async(
                        host_id,
                        client,
                        Some(topic),
                        card_id,
                        Some(latest_marker),
                    )
                    .await?;
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        let now_ms = self.now_ms();
        let rtt_ms = now_ms.saturating_sub(started_ms);
        let Ok(mut rt) = serde_json::from_value::<RuntimeState>(val["runtime"].take()) else {
            let _ = self
                .refresh_host_now_async(host_id, client, Some(topic), card_id, Some(latest_marker))
                .await?;
            return Ok(());
        };
        rt.terminal_hosts.clear();
        rt.host_active_agents.clear();
        rt.register_host(host_id);

        {
            let mut guard = self.hosts.write().unwrap();
            let Some(slot) = guard.get_mut(host_id) else {
                return Ok(());
            };
            slot.conn.reset_rpc_timeouts();
            slot.cache
                .apply_runtime_state(host_id, rt, latest_marker, now_ms);
            slot.conn.apply_probe_or_rtt(None, Some(rtt_ms));
        }
        self.emit_host(host_id, AppEvent::Changed { topic, card_id });
        Ok(())
    }

    pub async fn drain_outbox_async(&self, host_id: &str) -> Result<DrainReport> {
        let drain_handle = {
            let guard = self.hosts.read().unwrap();
            let slot = guard
                .get(host_id)
                .with_context(|| format!("Unknown host '{host_id}'"))?;
            slot.sync.prepare_drain()
        };
        let _drain_guard = drain_handle.acquire().await;

        let mut report = DrainReport::default();
        let mut blocked = BTreeSet::new();
        let mut rebuild_counts: BTreeMap<String, u32> = BTreeMap::new();
        let mut active_client: Option<Arc<ClientTransport>> = None;

        loop {
            let step = {
                let guard = self.hosts.read().unwrap();
                let Some(slot) = guard.get(host_id) else {
                    break;
                };
                if !slot.saved.enabled || slot.updating || slot.conn.is_halted() {
                    break;
                }
                let Some((client, client_gen)) = slot.conn.client_with_gen() else {
                    break;
                };
                active_client = Some(Arc::clone(&client));
                let mut outbox = slot.sync.lock_outbox();
                let action = prepare_next_step(
                    &mut outbox,
                    slot.cache.snapshot(),
                    &mut blocked,
                    &mut report,
                );
                if !matches!(action, StepAction::Idle) {
                    let _ = outbox.save();
                }
                match action {
                    StepAction::Idle => None,
                    StepAction::Send {
                        mutation_id,
                        method,
                        sent_params,
                        ..
                    } => Some((client, client_gen, mutation_id, method, sent_params)),
                }
            };

            let Some((client, client_gen, mutation_id, method, sent_params)) = step else {
                break;
            };

            let allow_rebuild = rebuild_counts.get(&mutation_id).copied().unwrap_or(0)
                < MAX_REVISION_REBUILDS_PER_DRAIN;
            let is_global_env_sync = method == "env.global.sync";
            let (payload, sync_fingerprint) = if is_global_env_sync {
                self.env_replicator.build_wire_payload(sent_params)
            } else {
                (Ok(sent_params), None)
            };
            let result = match payload {
                Ok(params_to_send) => client.call_async(method, &params_to_send).await,
                Err(e) => Err(e),
            };
            let sync_succeeded = result.is_ok();
            if sync_succeeded {
                self.record_rpc_success(host_id, client_gen);
            }
            if let Ok(ref reply) = result {
                self.record_chat_mutation_in_read_cache(host_id, method, reply);
            }
            if is_global_env_sync && sync_succeeded {
                self.env_replicator.persist_synced_fingerprint(
                    &self.config.data_dir,
                    host_id,
                    sync_fingerprint.as_deref(),
                    self.fs_durability,
                );
            }
            let (is_conn_err, is_transient_storage, refreshed) = match &result {
                Ok(_) => (false, false, None),
                Err(err) => {
                    let mut conn = is_connection_error(err);
                    let mut transient_storage = !conn && is_transient_storage_error(err);
                    let transient_busy =
                        !conn && !transient_storage && is_transient_busy_error(err);
                    let msg = format!("{err:#}");
                    let need_refresh = !conn
                        && !transient_storage
                        && !transient_busy
                        && needs_snapshot_refresh_on_error(&msg);
                    let snap = if need_refresh {
                        let if_none_match = {
                            let guard = self.hosts.read().unwrap();
                            guard
                                .get(host_id)
                                .map(|s| s.cache.etag_if_none_match())
                                .unwrap_or_else(|| "*".to_owned())
                        };
                        match client
                            .call_async("app.state", &json!({"if_none_match": if_none_match}))
                            .await
                        {
                            Ok(v) if v["unchanged"] == true => {
                                self.record_rpc_success(host_id, client_gen);
                                let notice = if let Some(n) = v["notice"].as_str() {
                                    Some((!n.trim().is_empty()).then(|| n.to_owned()))
                                } else if v.get("notice").is_some_and(Value::is_null) {
                                    Some(None)
                                } else {
                                    None
                                };
                                Some(RefreshedErrorState::Unchanged {
                                    marker: state_marker(&v),
                                    state_hash: extract_state_hash(&v),
                                    server_id: v["server_id"]
                                        .as_str()
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_owned),
                                    home: v["home"].as_str().map(str::to_owned),
                                    notice,
                                })
                            }
                            Ok(v) => {
                                self.record_rpc_success(host_id, client_gen);
                                parse_refreshed_snapshot(&v, host_id).map(|s| {
                                    RefreshedErrorState::Full {
                                        marker: state_marker(&v),
                                        state_hash: extract_state_hash(&v)
                                            .or_else(|| s.state_hash.clone()),
                                        snapshot: Box::new(s),
                                    }
                                })
                            }
                            Err(refresh_err) => {
                                if is_connection_error(&refresh_err) {
                                    conn = true;
                                } else if is_transient_storage_error(&refresh_err) {
                                    transient_storage = true;
                                }
                                None
                            }
                        }
                    } else {
                        None
                    };
                    (conn, transient_storage, snap)
                }
            };

            let outcome = {
                let mut guard = self.hosts.write().unwrap();
                let Some(slot) = guard.get_mut(host_id) else {
                    break;
                };
                let had_refreshed = refreshed.is_some();
                let (mut snap, mut error_refresh_plan) =
                    slot.prepare_outbox_error_refresh(refreshed);
                let delivery = match result {
                    Ok(reply) => StepDelivery::Reply(reply),
                    Err(err) if is_conn_err => StepDelivery::ConnectionError(err),
                    Err(err) if is_transient_storage => StepDelivery::TransientStorageError(err),
                    Err(err) => StepDelivery::rejected(
                        err,
                        error_refresh_plan.refreshed_snapshot.take(),
                        allow_rebuild,
                    ),
                };
                let outcome = {
                    let mut outbox = slot.sync.lock_outbox();
                    let outcome = finish_step(
                        &mut outbox,
                        &mut snap,
                        &mutation_id,
                        delivery,
                        &mut blocked,
                        &mut report,
                    );
                    let _ = outbox.save();
                    outcome
                };
                if !matches!(
                    outcome,
                    FinishOutcome::Deferred | FinishOutcome::StopDeferred
                ) || had_refreshed
                {
                    slot.cache.commit_outbox_step(
                        host_id,
                        snap,
                        error_refresh_plan,
                        OutboxStepCommit {
                            data_dir: &self.config.data_dir,
                            now_ms: self.now_ms(),
                            fs_durability: self.fs_durability,
                            sync_succeeded,
                            global_env_fingerprint: (is_global_env_sync && sync_succeeded)
                                .then(|| sync_fingerprint.clone()),
                        },
                    );
                }
                outcome
            };
            if is_global_env_sync {
                self.emit_host(
                    host_id,
                    AppEvent::Changed {
                        topic: "global_env_sync",
                        card_id: None,
                    },
                );
            }

            match outcome {
                FinishOutcome::Continue | FinishOutcome::Deferred => {}
                FinishOutcome::RetryImmediate => {
                    *rebuild_counts.entry(mutation_id).or_insert(0) += 1;
                }
                FinishOutcome::StopDeferred => break,
                FinishOutcome::StopConnection => {
                    self.mark_slot_disconnected(
                        host_id,
                        Some(client_gen),
                        "Connection lost during outbox replay".to_owned(),
                        false,
                        true,
                    );
                    break;
                }
            }
        }

        if report.applied > 0 || report.conflicts > 0 || report.failed > 0 {
            let mut emitted_application = false;
            if !report.aborted_by_connection
                && let Some(client) = active_client
            {
                emitted_application = self
                    .refresh_host_now_async(host_id, &client, Some("application"), None, None)
                    .await
                    .unwrap_or(false);
            }
            if !emitted_application {
                self.emit_host(
                    host_id,
                    AppEvent::Changed {
                        topic: "application",
                        card_id: None,
                    },
                );
            }
        }
        if let Some(delay_ms) = report.deferred_retry_ms
            && !report.aborted_by_connection
            && let Some(this) = self.upgrade_self()
        {
            let hid = host_id.to_owned();
            let mut shutdown_rx = self.shutdown_tx.subscribe();
            self.runtime_handle.spawn(async move {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {}
                    _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {
                        this.wake_host_for_outbox_drain(&hid);
                    }
                }
            });
        }
        Ok(report)
    }

    pub(crate) async fn sync_one_host_once(&self, host_id: &str) -> Result<()> {
        let now_ms = self.now_ms();
        let existing = {
            let guard = self.hosts.read().unwrap();
            let Some(slot) = guard.get(host_id) else {
                return Ok(());
            };
            if !slot.saved.enabled || slot.updating || slot.conn.is_halted() {
                return Ok(());
            }
            if !slot.conn.has_client() && slot.wake.is_backed_off(now_ms) {
                return Ok(());
            }
            slot.conn.client_with_gen()
        };
        match existing {
            Some((c, client_gen)) => {
                const MAX_STALE_REFRESH_RETRIES: usize = 2;
                let mut stale_inflight = false;
                let mut reconnect_err = None;
                for attempt in 0..=MAX_STALE_REFRESH_RETRIES {
                    match self
                        .refresh_host_now_detailed_async(host_id, &c, None, None, None)
                        .await
                    {
                        Ok((_, stale)) => {
                            stale_inflight = stale;
                            if !stale || attempt == MAX_STALE_REFRESH_RETRIES {
                                break;
                            }
                        }
                        Err(err) => {
                            if is_connection_error(&err) {
                                reconnect_err = Some(err);
                                break;
                            }
                            return Err(err);
                        }
                    }
                }
                if let Some(err) = reconnect_err {
                    self.mark_slot_disconnected(
                        host_id,
                        Some(client_gen),
                        err.to_string(),
                        false,
                        true,
                    );
                    self.connect_slot_async(host_id).await?.0
                } else {
                    if stale_inflight {
                        self.wake_host(host_id);
                    }
                    c
                }
            }
            None => self.connect_slot_async(host_id).await?.0,
        };
        self.drain_outbox_async(host_id).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_storage_error_classification_and_backoff_bounds() {
        for msg in [
            "injected SQLITE_BUSY fault: Error code 5: The database file is locked",
            "database is locked",
            "Error code 5: The database file is locked",
            "database table is locked",
            "SQLITE_LOCKED: database schema is locked",
            "injected SQLITE_IOERR fault: Error code 10: Some kind of disk I/O error occurred",
            "disk I/O error",
        ] {
            assert!(
                is_transient_storage_error(&anyhow!("{msg}")),
                "expected transient storage error for: {msg}"
            );
        }
        for msg in [
            "Card is archived or removed; restore it before syncing edits",
            "revision_conflict: expected revision 1, current revision 2",
            "request_key_conflict: payload differs",
            "Unknown card 'c-1'",
            "auth_failed: token revoked",
            "Card title is required",
        ] {
            assert!(
                !is_transient_storage_error(&anyhow!("{msg}")),
                "must NOT treat permanent error as transient storage error: {msg}"
            );
        }

        assert_eq!(canban_sync::replay::transient_retry_delay_ms(0), 100);
        assert_eq!(canban_sync::replay::transient_retry_delay_ms(1), 100);
        assert_eq!(canban_sync::replay::transient_retry_delay_ms(2), 200);
        assert_eq!(canban_sync::replay::transient_retry_delay_ms(3), 400);
        assert_eq!(canban_sync::replay::transient_retry_delay_ms(4), 800);
        assert_eq!(canban_sync::replay::transient_retry_delay_ms(5), 1_600);
        assert_eq!(canban_sync::replay::transient_retry_delay_ms(6), 2_000);
        assert_eq!(
            canban_sync::replay::transient_retry_delay_ms(u32::MAX),
            2_000
        );
    }
}
