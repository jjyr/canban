//! Multi-host client (`MultiHostClient`, aliased as `RemoteClient`) driven by pluggable
//! [`HostConnector`] adapters, `Noise_XX` E2EE, Tokio async push streams, `canban-sync`
//! outbox/read-cache replay, and remote PTY transport.
use crate::{
    capabilities::{ClientCapabilities, GlobalEnvSyncProvider, LocalHostDriver},
    connector::{ConnectionLease, HostConnector, TcpConnector},
    pairing::PairingInvite,
    preferences::ClientPreferencesStore,
    push::{HeartbeatTimeout, PushFrame, change_topic, open_async_subscribe, state_marker},
    session::{ApiMismatchError, SingleHostSession},
    store::{
        CachedHostData, CredentialHostStore, CredentialStore, HostStore, load_cache,
        load_global_env_sync_fingerprint, load_or_create_client_keypair_with_store, outbox_path,
        reads_dir, save_cache_with_durability, save_global_env_sync_fingerprint_with_durability,
    },
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use canban_context::FsDurability;
use canban_sync::{
    Outbox, QueueDecision, ReadCache,
    outbox::{Mutation, MutationKind, MutationState, UpdateBase},
    replay::{
        DrainReport, FinishOutcome, MAX_REVISION_REBUILDS_PER_DRAIN, StepAction, finish_step,
        is_drop_target_changed_error, needs_snapshot_refresh_on_error, prepare_next_step,
    },
};
use canban_terminal::{RemotePtyTransport, session::PtyTransport};
use canban_transport::{
    ClientTransport, HostKeyMismatchError, RpcError, pubkey_b64_fingerprint, system_noise_rng,
};
use canban_types::{
    AppEvent, Clock, Config, DiscoveredCanbanHost, EnvEntryMeta, Failpoints,
    GlobalEnvSyncHostFailure, GlobalEnvSyncStatus, GlobalEnvSyncSummary, HostConnectionState,
    HostSummary, HostTransport, IdGen, RuntimeState, SavedHost, SchedulerSettings, Snapshot,
    SyncAction, SyncItemState, SyncItemView, normalize_daemon_addr, system_clock, system_id_gen,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, RwLock, Weak,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, broadcast, mpsc, watch};

const DEFAULT_READ_CACHE_BUDGET: u64 = 20 * 1024 * 1024;
const PUSH_DEBOUNCE: Duration = Duration::from_millis(30);
const PUSH_MAX_DEBOUNCE: Duration = Duration::from_millis(100);
const PUSH_REFRESH_RETRY_BASE_MS: u64 = 200;
const PUSH_REFRESH_RETRY_MAX_MS: u64 = 2_000;
const PUSH_REFRESH_MAX_NON_STORAGE_RETRIES: u32 = 8;
const MAX_BACKOFF: Duration = Duration::from_secs(10);
const API_MISMATCH_RETRY_DELAY: Duration = Duration::from_secs(30);
const LEGACY_POLL_INTERVAL: Duration = Duration::from_secs(5);
const SUBSCRIBE_TOPICS: &[&str] = &["snapshot", "update", "utilities", "usage", "herdr"];

struct AtomicFlagGuard(Arc<AtomicBool>);

impl Drop for AtomicFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn is_unsupported_subscribe_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}");
    msg.contains("Unknown operation") && msg.contains("app.subscribe")
}

fn count_active_agents(s: &Snapshot, now_ms: u64) -> usize {
    canban_scheduler::active_count_at(s, now_ms)
}

fn is_runtime_topic(topic: &str) -> bool {
    matches!(topic, "terminals" | "reclaim")
}

fn merge_push_topic(current: &'static str, incoming: &'static str) -> &'static str {
    if current == "resync" || incoming == "resync" {
        "resync"
    } else if current == "github" || incoming == "github" {
        "github"
    } else if !is_runtime_topic(current) && is_runtime_topic(incoming) {
        current
    } else {
        incoming
    }
}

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

struct RemoteHostSlot {
    saved: SavedHost,
    client: Option<Arc<ClientTransport>>,
    lease: ConnectionLease,
    terminal: Option<Arc<RemotePtyTransport>>,
    connection: HostConnectionState,
    updating: bool,
    cached: CachedHostData,
    cache_gen: u64,
    local_cache_gen: u64,
    remote_write_gen: u64,
    full_snapshot_covered_write_gen: u64,
    home: String,
    notice: Option<String>,
    reconnect_count: u32,
    heartbeat_timeouts: u64,
    last_synced_at: Option<u64>,
    last_marker: Value,
    last_runtime_marker: Value,
    next_retry_at: u64,
    conn_gen: u64,
    supervisor_epoch: u64,
    supervisor_notify: Arc<Notify>,
    refresh_requested: AtomicBool,
    draining: Arc<tokio::sync::Mutex<()>>,
    draining_active: Arc<AtomicBool>,
    push_stream_active: bool,
    last_heartbeat_at: Option<u64>,
    subscribe_heartbeat_timeout_ms: u64,
    consecutive_rpc_timeouts: AtomicU32,
    outbox: Arc<Mutex<Outbox>>,
    reads: Arc<Mutex<ReadCache>>,
    global_env_synced_fingerprint: Option<String>,
}

impl RemoteHostSlot {
    fn from_saved(
        saved: SavedHost,
        data_dir: &Path,
        read_cache_budget: u64,
        fs_durability: FsDurability,
        failpoints: Option<Arc<Failpoints>>,
    ) -> Self {
        let mut cached = load_cache(data_dir, &saved.id).unwrap_or(CachedHostData {
            saved_at: 0,
            snapshot: Snapshot::default(),
            config: Config::default(),
            state_hash: None,
        });
        if cached.saved_at > 0 {
            cached.snapshot.register_host_entities(&saved.id);
        }
        let cached_at = (cached.saved_at > 0).then_some(cached.saved_at);
        let initial_conn = if saved.enabled {
            HostConnectionState::Connecting
        } else {
            HostConnectionState::Offline {
                error: "Disabled".to_owned(),
                cached_at,
            }
        };
        let outbox = Outbox::load_with_durability_and_failpoints(
            outbox_path(data_dir, &saved.id),
            fs_durability,
            failpoints,
        );
        let reads = ReadCache::open_with_durability(
            reads_dir(data_dir, &saved.id),
            read_cache_budget,
            fs_durability,
        );
        let global_env_synced_fingerprint = load_global_env_sync_fingerprint(data_dir, &saved.id);
        Self {
            saved,
            client: None,
            lease: ConnectionLease::none(),
            terminal: None,
            connection: initial_conn,
            updating: false,
            cached,
            cache_gen: 0,
            local_cache_gen: 0,
            remote_write_gen: 0,
            full_snapshot_covered_write_gen: 0,
            home: String::new(),
            notice: None,
            reconnect_count: 0,
            heartbeat_timeouts: 0,
            last_synced_at: cached_at,
            last_marker: Value::Null,
            last_runtime_marker: Value::Null,
            next_retry_at: 0,
            conn_gen: 0,
            supervisor_epoch: 0,
            supervisor_notify: Arc::new(Notify::new()),
            refresh_requested: AtomicBool::new(false),
            draining: Arc::new(tokio::sync::Mutex::new(())),
            draining_active: Arc::new(AtomicBool::new(false)),
            push_stream_active: false,
            last_heartbeat_at: None,
            subscribe_heartbeat_timeout_ms: 45_000,
            consecutive_rpc_timeouts: AtomicU32::new(0),
            outbox: Arc::new(Mutex::new(outbox)),
            reads: Arc::new(Mutex::new(reads)),
            global_env_synced_fingerprint,
        }
    }

    fn summary(&self, now_ms: u64) -> HostSummary {
        let outbox = self.outbox.lock().unwrap();
        let active_agents = count_active_agents(&self.cached.snapshot, now_ms);
        let server_pubkey_fingerprint = match &self.saved.transport {
            HostTransport::Tcp { server_pubkey, .. } => {
                server_pubkey.as_deref().and_then(pubkey_b64_fingerprint)
            }
            _ => None,
        };
        HostSummary {
            id: self.saved.id.clone(),
            name: self.saved.name.clone(),
            is_local: matches!(self.saved.transport, HostTransport::Local)
                || self.saved.id == "local",
            transport_label: self.saved.transport.label().to_owned(),
            endpoint_label: self.saved.transport.endpoint_display(),
            ssh_target: self
                .saved
                .ssh_target
                .clone()
                .or_else(|| match &self.saved.transport {
                    HostTransport::Ssh { target, .. } => Some(target.clone()),
                    _ => None,
                }),
            server_id: self.saved.server_id.clone(),
            server_pubkey_fingerprint,
            connection: self.connection.clone(),
            active_agents,
            max_agents: self.cached.config.scheduler.max_agents,
            project_count: self.cached.snapshot.projects.len(),
            reconnect_count: self.reconnect_count,
            last_synced_at: self.last_synced_at.or_else(|| self.cached_at()),
            pending_mutations: outbox.pending_count(),
            sync_conflicts: outbox.conflict_count(),
            next_retry_at: (self.next_retry_at > 0
                && self.client.is_none()
                && self.saved.enabled
                && !is_halted_connection_state(&self.connection))
            .then_some(self.next_retry_at),
        }
    }

    fn cached_at(&self) -> Option<u64> {
        (self.cached.saved_at > 0).then_some(self.cached.saved_at)
    }

    fn clear_connection(&mut self, next_state: HostConnectionState) {
        if let Some(client) = self.client.take() {
            client.close();
            self.reconnect_count = self.reconnect_count.saturating_add(1);
        }
        self.lease = ConnectionLease::none();
        self.terminal = None;
        self.push_stream_active = false;
        self.last_heartbeat_at = None;
        self.consecutive_rpc_timeouts.store(0, Ordering::SeqCst);
        self.refresh_requested.store(false, Ordering::SeqCst);
        if is_halted_connection_state(&next_state) || !self.saved.enabled {
            self.next_retry_at = 0;
        }
        self.connection = next_state;
        self.conn_gen = self.conn_gen.wrapping_add(1);
    }
}

/// Shared multi-host Canban client managing pluggable transport connections, optional built-in
/// `"local"` primary host, Tokio push streams, offline read cache, and FIFO mutation replay across
/// saved hosts.
pub struct MultiHostClient {
    config: RemoteClientConfig,
    host_store: Arc<dyn HostStore>,
    connector: Arc<dyn HostConnector>,
    capabilities: ClientCapabilities,
    local_host: Option<Arc<dyn LocalHostDriver>>,
    local_preferences: Option<ClientPreferencesStore>,
    local_summary_counts: Mutex<Option<(usize, usize, u64)>>,
    global_env_provider: Option<Arc<dyn GlobalEnvSyncProvider>>,
    min_api_version: Option<u32>,
    clock: Arc<dyn Clock>,
    id_gen: Arc<dyn IdGen>,
    fs_durability: FsDurability,
    failpoints: RwLock<Option<Arc<Failpoints>>>,
    hosts: RwLock<BTreeMap<String, RemoteHostSlot>>,
    entity_hosts: RwLock<BTreeMap<String, String>>,
    acknowledged_owners: Mutex<BTreeMap<String, String>>,
    events: broadcast::Sender<ClientEvent>,
    local_wake_notify: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
    runtime_handle: tokio::runtime::Handle,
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
                slot.terminal = None;
                leases.push(std::mem::replace(&mut slot.lease, ConnectionLease::none()));
                if let Some(c) = slot.client.take() {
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

fn is_connection_error(err: &anyhow::Error) -> bool {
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

/// Deterministic bounded reconnect backoff jitter in `[0%, +25%]` of `base`, capped at
/// `MAX_BACKOFF`, derived purely from `(host_id, attempt)` so multi-host reconnects do not
/// synchronize into thundering-herd storms while remaining 100% deterministic in DST.
fn jittered_reconnect_backoff(base: Duration, host_id: &str, attempt: u32) -> Duration {
    let base_ms = base.as_millis() as u64;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in host_id.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h ^= u64::from(attempt).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    let spread = (base_ms / 4).max(1);
    let jitter_ms = h % (spread + 1);
    Duration::from_millis(base_ms.saturating_add(jitter_ms)).min(MAX_BACKOFF)
}

fn is_auth_error(err: &anyhow::Error) -> bool {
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

fn is_halted_connection_state(conn: &HostConnectionState) -> bool {
    matches!(
        conn,
        HostConnectionState::AuthFailed { .. } | HostConnectionState::KeyMismatch { .. }
    )
}

/// Identifies transient server-side SQLite lock contention or I/O faults that should
/// defer and retry queued outbox mutations rather than permanently failing the FIFO queue.
fn is_transient_storage_error(err: &anyhow::Error) -> bool {
    let lower = format!("{err:#}").to_ascii_lowercase();
    lower.contains("sqlite_busy")
        || lower.contains("sqlite_locked")
        || lower.contains("database is locked")
        || lower.contains("database file is locked")
        || lower.contains("database table is locked")
        || lower.contains("database schema is locked")
        || lower.contains("sqlite_ioerr")
        || lower.contains("disk i/o error")
}

/// Identifies transient server-side per-thread turn overlap or host agent concurrency budget
/// exhaustion when replaying a queued `chat.send` / `chat.steer` against a host/thread that
/// momentarily has an active turn settling or running.
fn is_transient_busy_error(err: &anyhow::Error) -> bool {
    canban_sync::replay::is_transient_busy_error(&format!("{err:#}"))
}

/// Pure bounded exponential backoff (100ms..=2000ms) for deferred outbox retries after
/// transient server storage errors.
fn transient_storage_retry_delay_ms(attempts: u32) -> u64 {
    let shift = attempts.saturating_sub(1).min(5);
    100u64.saturating_mul(1u64 << shift).min(2_000)
}

/// Pure bounded exponential backoff (200ms..=2000ms) for push-supervisor refresh retries
/// after transient non-connection, non-auth errors.
fn push_refresh_retry_delay_ms(attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(4);
    PUSH_REFRESH_RETRY_BASE_MS
        .saturating_mul(1u64 << shift)
        .min(PUSH_REFRESH_RETRY_MAX_MS)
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

fn entity_id_candidates<'a>(method: &str, params: &'a Value) -> Vec<&'a str> {
    let keys: &[&str] = match method {
        m if m.starts_with("terminal.") => &[
            "terminal_id",
            "inherit_terminal_id",
            "card_id",
            "project_id",
            "worktree_id",
        ],
        m if m.starts_with("card.") || m.starts_with("timeline.") || m.starts_with("comment.") => {
            &["card_id", "project_id", "comment_id", "id"]
        }
        m if m.starts_with("project.") => &["project_id", "id"],
        m if m.starts_with("workflow.") => &[
            "run_id",
            "source_id",
            "workflow_id",
            "revision_id",
            "project_id",
            "card_id",
        ],
        m if m.starts_with("schedule.") => &["schedule_id", "schedule_run_id", "project_id"],
        m if m.starts_with("configuration.") => &["session_id", "project_id"],
        m if m.starts_with("merge_batch.") => &["batch_id", "project_id"],
        m if m.starts_with("bot.") => &[
            "bot_id",
            "thread_id",
            "schedule_id",
            "scope_id",
            "project_id",
            "id",
        ],
        m if m.starts_with("chat.") => &[
            "thread_id",
            "scope_id",
            "project_id",
            "bot_id",
            "card_id",
            "id",
        ],
        m if m.starts_with("action.") => &["action_id", "thread_id", "bot_id", "scope_id", "id"],
        m if m.starts_with("agent.run") => &["thread_id", "swarm_id", "run_id", "id"],
        m if m.starts_with("swarm.") => &["thread_id", "swarm_id", "id"],
        m if m.starts_with("channel.") => &[
            "account_id",
            "binding_id",
            "pairing_id",
            "bot_id",
            "default_bot_id",
            "id",
        ],
        _ => &[
            "card_id",
            "project_id",
            "bot_id",
            "thread_id",
            "action_id",
            "acp_session_id",
            "schedule_id",
            "schedule_run_id",
            "run_id",
            "source_id",
            "workflow_id",
            "revision_id",
            "terminal_id",
            "worktree_id",
            "inherit_terminal_id",
            "session_id",
            "batch_id",
            "execution_id",
            "comment_id",
            "notification_id",
            "target_id",
            "id",
        ],
    };
    let mut out = Vec::new();
    for k in keys {
        if let Some(val) = params
            .get(*k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push(val);
            if *k == "thread_id" {
                let raw = canban_types::unqualified_entity_id(val);
                if let Some(card_id) = raw.strip_prefix("thread:card:")
                    && !card_id.is_empty()
                {
                    out.push(card_id);
                }
            }
        }
    }
    out
}

fn normalize_card_thread_id_param(params: &mut Value, host_id: &str) {
    if let Some(tid) = params
        .get("thread_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        && let Some(card_part) = tid.strip_prefix("thread:card:")
        && let Some((h, raw_card_id)) = canban_types::split_qualified_host_id(card_part)
        && h == host_id
        && let Some(obj) = params.as_object_mut()
    {
        obj.insert(
            "thread_id".into(),
            json!(format!("thread:card:{raw_card_id}")),
        );
    }
}

fn snapshot_contains_entity(snap: &Snapshot, id: &str) -> bool {
    snap.entity_hosts.contains_key(id)
        || snap.projects.iter().any(|p| p.id == id)
        || snap.cards.iter().any(|c| c.id == id)
        || snap.terminals.iter().any(|t| t.id == id)
        || snap.workflow_runs.iter().any(|r| r.id == id)
        || snap.workflow_sources.iter().any(|s| s.id == id)
        || snap.schedule_states.iter().any(|s| s.id == id)
        || snap.configuration_sessions.iter().any(|s| s.id == id)
        || snap.merge_batches.iter().any(|b| b.id == id)
        || snap.bots.iter().any(|b| b.id == id)
        || snap.bot_schedules.iter().any(|s| s.id == id)
        || snap.chat_threads.iter().any(|t| t.id == id)
        || snap.pending_actions.iter().any(|a| a.id == id)
        || snap.acp_sessions.iter().any(|s| s.id == id)
        || snap.channel_accounts.iter().any(|a| a.id == id)
        || snap.channel_bindings.iter().any(|b| b.id == id)
        || snap.channel_pairings.iter().any(|p| p.id == id)
}

fn extract_state_hash(state_val: &Value) -> Option<String> {
    state_val
        .get("state_hash")
        .and_then(Value::as_str)
        .or_else(|| {
            state_val
                .get("snapshot")
                .and_then(|s| s.get("state_hash"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_refreshed_snapshot(state_val: &Value, host_id: &str) -> Option<Snapshot> {
    let snap_val = state_val.get("snapshot")?;
    let mut snap = serde_json::from_value::<Snapshot>(snap_val.clone()).ok()?;
    snap.register_host_entities(host_id);
    Some(snap)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StateCursor<'a> {
    identity: &'a str,
    state_instance: &'a str,
    changes: u64,
    state_revision: u64,
}

fn parse_state_cursor(revision: &Value) -> Option<StateCursor<'_>> {
    let arr = revision.as_array()?;
    if arr.len() < 4 {
        return None;
    }
    let identity = arr[0].as_str().filter(|s| !s.is_empty())?;
    let state_instance = arr[1].as_str().filter(|s| !s.is_empty())?;
    let changes = arr[2].as_u64()?;
    let state_revision = arr[3].as_u64()?;
    Some(StateCursor {
        identity,
        state_instance,
        changes,
        state_revision,
    })
}

fn cursor_changed_instance(current_revision: &Value, incoming_revision: &Value) -> bool {
    let (Some(cur), Some(inc)) = (
        parse_state_cursor(current_revision),
        parse_state_cursor(incoming_revision),
    ) else {
        return false;
    };
    cur.identity != inc.identity || cur.state_instance != inc.state_instance
}

/// Returns `true` when `incoming_revision` is strictly older than `current_revision` on the
/// same `(identity, state_instance)` (dominated in both `changes` and `state_revision`).
fn cursor_is_strictly_older(current_revision: &Value, incoming_revision: &Value) -> bool {
    let (Some(cur), Some(inc)) = (
        parse_state_cursor(current_revision),
        parse_state_cursor(incoming_revision),
    ) else {
        return false;
    };
    cur.identity == inc.identity
        && cur.state_instance == inc.state_instance
        && inc.changes <= cur.changes
        && inc.state_revision <= cur.state_revision
        && (inc.changes < cur.changes || inc.state_revision < cur.state_revision)
}

/// Returns `true` when `current_revision` already matches or strictly supersedes
/// `target_revision` on the same server instance.
fn cursor_already_covered_by(target_revision: &Value, current_revision: &Value) -> bool {
    !target_revision.is_null()
        && (*current_revision == *target_revision
            || cursor_is_strictly_older(current_revision, target_revision))
}

fn snapshot_regresses_card_revision(current: &Snapshot, incoming: &Snapshot) -> bool {
    if current.cards.is_empty() || incoming.cards.is_empty() {
        return false;
    }
    let current_revs: std::collections::HashMap<&str, u64> = current
        .cards
        .iter()
        .map(|c| (c.id.as_str(), c.revision))
        .collect();
    incoming.cards.iter().any(|inc| {
        current_revs
            .get(inc.id.as_str())
            .is_some_and(|&cur_rev| inc.revision < cur_rev)
    })
}

fn preserve_monotonic_card_revisions(current: &Snapshot, incoming: &mut Snapshot) {
    if current.cards.is_empty() || incoming.cards.is_empty() {
        return;
    }
    let current_cards: std::collections::HashMap<&str, &canban_types::Card> =
        current.cards.iter().map(|c| (c.id.as_str(), c)).collect();
    for card in &mut incoming.cards {
        if let Some(cur) = current_cards.get(card.id.as_str())
            && card.revision < cur.revision
        {
            *card = (*cur).clone();
        }
    }
}

/// Returns `true` when an incoming `app.state` response is stale relative to the slot's
/// current cursor and cached snapshot on the same `(identity, state_instance)`.
///
/// Always returns `false` when `identity` or `state_instance` differs (server restarted or
/// re-paired) or when either cursor is uninitialized/legacy so fresh post-restart snapshots
/// are never rejected.
fn is_stale_snapshot_cursor(
    current_revision: &Value,
    current_snapshot: &Snapshot,
    incoming_revision: &Value,
    incoming_snapshot: Option<&Snapshot>,
) -> bool {
    let (Some(cur), Some(inc)) = (
        parse_state_cursor(current_revision),
        parse_state_cursor(incoming_revision),
    ) else {
        return false;
    };
    if cur.identity != inc.identity || cur.state_instance != inc.state_instance {
        return false;
    }
    if inc.changes < cur.changes || inc.state_revision < cur.state_revision {
        return true;
    }
    if let Some(inc_snap) = incoming_snapshot
        && snapshot_regresses_card_revision(current_snapshot, inc_snap)
    {
        return true;
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ApplyStateOutcome {
    emitted_topic: Option<&'static str>,
    stale_rejected: bool,
    needs_resync: bool,
    applied_full_snapshot: bool,
}

#[allow(clippy::too_many_arguments)]
fn apply_state_to_slot(
    slot: &mut RemoteHostSlot,
    data_dir: &Path,
    state_val: &Value,
    rtt_ms: Option<u64>,
    probe_val: Option<&Value>,
    preferred_topic: Option<&'static str>,
    fallback_marker: Option<&Value>,
    now_ms: u64,
    fs_durability: FsDurability,
) -> ApplyStateOutcome {
    let unchanged = state_val["unchanged"] == true;
    let changed =
        !unchanged && (state_val["changed"] == true || state_val.get("snapshot").is_some());
    let prev_marker = slot.last_marker.clone();
    let mut next_marker = state_marker(state_val);
    if unchanged
        && next_marker["revision"].is_null()
        && let Some(fb) = fallback_marker
        && !fb["revision"].is_null()
    {
        next_marker = fb.clone();
    }
    let was_connected = matches!(slot.connection, HostConnectionState::Connected { .. });
    let incoming_snap = if changed {
        parse_refreshed_snapshot(state_val, &slot.saved.id)
    } else {
        None
    };
    let stale = is_stale_snapshot_cursor(
        &slot.last_marker["revision"],
        &slot.cached.snapshot,
        &next_marker["revision"],
        incoming_snap.as_ref(),
    );

    if let Some(sid) = state_val["server_id"]
        .as_str()
        .or_else(|| probe_val.and_then(|p| p["server_id"].as_str()))
        && !sid.is_empty()
    {
        slot.saved.server_id = Some(sid.to_owned());
    }
    if let Some(home) = state_val["home"].as_str() {
        slot.home = home.to_owned();
    }
    let prev_notice = slot.notice.clone();
    let mut applied_snapshot = false;
    if !stale {
        if let Some(notice) = state_val["notice"].as_str() {
            slot.notice = (!notice.trim().is_empty()).then(|| notice.to_owned());
        } else if state_val.get("notice").is_some_and(Value::is_null) {
            slot.notice = None;
        }

        if unchanged {
            applied_snapshot = true;
            if let Some(hash) = extract_state_hash(state_val)
                && slot.cached.state_hash.as_deref() != Some(hash.as_str())
            {
                slot.cached.state_hash = Some(hash);
                save_cache_with_durability(data_dir, &slot.saved.id, &slot.cached, fs_durability);
            }
        } else if changed {
            if let Some(snap) = incoming_snap {
                slot.cached.snapshot = snap;
                applied_snapshot = true;
            }
            if let Ok(cfg) = serde_json::from_value::<Config>(state_val["config"].clone()) {
                slot.cached.config = cfg;
            }
            slot.cached.state_hash =
                extract_state_hash(state_val).or_else(|| slot.cached.snapshot.state_hash.clone());
            slot.cache_gen = slot.cache_gen.wrapping_add(1);
            slot.cached.saved_at = now_ms;
            save_cache_with_durability(data_dir, &slot.saved.id, &slot.cached, fs_durability);
        }
    }

    if let Some(probe) = probe_val {
        let api_version = probe["api_version"].as_u64().unwrap_or(0) as u32;
        let version = probe["build"]["version"]
            .as_str()
            .or_else(|| probe["version"].as_str())
            .unwrap_or("unknown")
            .to_owned();
        let platform = probe["build"]["platform"]
            .as_str()
            .or_else(|| probe["platform"].as_str())
            .unwrap_or("unknown")
            .to_owned();
        slot.connection = HostConnectionState::Connected {
            rtt_ms: rtt_ms.unwrap_or(0),
            api_version,
            version,
            platform,
        };
    } else if let HostConnectionState::Connected {
        rtt_ms: ref mut prev_rtt,
        ..
    } = slot.connection
        && let Some(rtt) = rtt_ms
    {
        *prev_rtt = rtt;
    }

    slot.last_synced_at = Some(now_ms);
    if !stale && !next_marker["revision"].is_null() {
        slot.last_marker = next_marker.clone();
        slot.last_runtime_marker = next_marker.clone();
    }

    let notice_changed = !stale && slot.notice != prev_notice;
    let emitted_topic = if !was_connected || preferred_topic == Some("resync") || notice_changed {
        Some("resync")
    } else if changed && !stale {
        Some(
            if prev_marker["github_revision"] != slot.last_marker["github_revision"] {
                "github"
            } else if let Some(topic) = preferred_topic {
                topic
            } else {
                change_topic(true, &prev_marker, &slot.last_marker)
            },
        )
    } else {
        None
    };
    let needs_resync =
        stale && !cursor_is_strictly_older(&slot.last_marker["revision"], &next_marker["revision"]);
    ApplyStateOutcome {
        emitted_topic,
        stale_rejected: stale,
        needs_resync,
        applied_full_snapshot: !stale && applied_snapshot,
    }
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

impl MultiHostClient {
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
        let host_store = Arc::new(CredentialHostStore::new(config.data_dir.clone()));
        Self::from_options(MultiHostClientOptions {
            config,
            host_store,
            connector,
            capabilities,
            local_host: None,
            global_env_provider: None,
            min_api_version: None,
            clock: system_clock(),
            fs_durability: FsDurability::Full,
        })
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
        let host_store = Arc::new(CredentialHostStore::new(config.data_dir.clone()));
        Self::from_options_with_runtime(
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
            },
            runtime_handle,
        )
    }

    /// Creates a new [`MultiHostClient`] owning a multi-thread Tokio runtime from full options
    /// (used by Desktop to inject a local host driver, `config/hosts.json` store, SSH connector,
    /// global-env replication provider, and minimum API version).
    pub fn from_options(options: MultiHostClientOptions) -> Result<Arc<Self>> {
        Self::from_options_with_id_gen(options, system_id_gen())
    }

    /// Creates a new [`MultiHostClient`] owning a multi-thread Tokio runtime from full options
    /// with a custom [`IdGen`] for deterministic client-side IDs, request keys, and AEAD nonces.
    pub fn from_options_with_id_gen(
        options: MultiHostClientOptions,
        id_gen: Arc<dyn IdGen>,
    ) -> Result<Arc<Self>> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("canban-client")
            .build()
            .context("Failed to build MultiHostClient Tokio runtime")?;
        let handle = runtime.handle().clone();
        Self::build(options, handle, Some(runtime), id_gen, None)
    }

    /// Creates a new [`MultiHostClient`] bound to an existing Tokio runtime from full options.
    pub fn from_options_with_runtime(
        options: MultiHostClientOptions,
        runtime_handle: tokio::runtime::Handle,
    ) -> Result<Arc<Self>> {
        Self::from_options_with_runtime_and_id_gen(options, runtime_handle, system_id_gen())
    }

    /// Creates a new [`MultiHostClient`] bound to an existing Tokio runtime from full options
    /// with a custom [`IdGen`] (used in DST to inject `DeterministicIdGen`).
    pub fn from_options_with_runtime_and_id_gen(
        options: MultiHostClientOptions,
        runtime_handle: tokio::runtime::Handle,
        id_gen: Arc<dyn IdGen>,
    ) -> Result<Arc<Self>> {
        Self::build(options, runtime_handle, None, id_gen, None)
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
        Self::build(options, runtime_handle, None, id_gen, failpoints)
    }

    /// Updates the optional per-instance [`Failpoints`] registry on this client and propagates
    /// it to every active remote host outbox.
    pub fn set_failpoints(&self, failpoints: Option<Arc<Failpoints>>) {
        *self.failpoints.write().unwrap() = failpoints.clone();
        let guard = self.hosts.read().unwrap();
        for slot in guard.values() {
            slot.outbox
                .lock()
                .unwrap()
                .set_failpoints(failpoints.clone());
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
            .map_or(0, |slot| slot.heartbeat_timeouts)
    }

    fn build(
        options: MultiHostClientOptions,
        runtime_handle: tokio::runtime::Handle,
        owned_runtime: Option<tokio::runtime::Runtime>,
        id_gen: Arc<dyn IdGen>,
        failpoints: Option<Arc<Failpoints>>,
    ) -> Result<Arc<Self>> {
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
            if slot.cached.saved_at > 0 {
                for (k, v) in &slot.cached.snapshot.entity_hosts {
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
            global_env_provider,
            min_api_version,
            clock,
            id_gen,
            fs_durability,
            failpoints: RwLock::new(failpoints),
            hosts: RwLock::new(slots),
            entity_hosts: RwLock::new(initial_entity_hosts),
            acknowledged_owners: Mutex::new(BTreeMap::new()),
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

    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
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
            if let Some(client) = &slot.client
                && let Some(stats) = client.transport_wire_stats()
            {
                out.push(RemoteTransportWireSnapshot {
                    host_id: host_id.clone(),
                    conn_gen: slot.conn_gen,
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
        if let Some(client) = &slot.client {
            return Ok(Arc::clone(client));
        }
        if let HostConnectionState::AuthFailed { error } = &slot.connection {
            return Err(auth_failed_error(&slot.saved.name, error));
        }
        if let HostConnectionState::KeyMismatch { error, .. } = &slot.connection {
            return Err(anyhow!("Host '{}': {error}", slot.saved.name));
        }
        bail!(
            "Host '{}' is currently unavailable ({})",
            slot.saved.name,
            slot.connection.short_status()
        )
    }

    fn slot_auth_failed_error(&self, host_id: &str) -> Option<anyhow::Error> {
        let guard = self.hosts.read().unwrap();
        guard.get(host_id).and_then(|slot| match &slot.connection {
            HostConnectionState::AuthFailed { error } if slot.client.is_none() => {
                Some(auth_failed_error(&slot.saved.name, error))
            }
            HostConnectionState::KeyMismatch { error, .. } if slot.client.is_none() => {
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
            .is_some_and(|s| s.next_retry_at > now_ms)
    }

    /// Clears any scheduled retry backoff for `host_id` so the next probe runs immediately.
    pub fn clear_retry_backoff(&self, host_id: &str) {
        if let Some(slot) = self.hosts.write().unwrap().get_mut(host_id) {
            slot.next_retry_at = 0;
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
        let acknowledged = self.acknowledged_owners.lock().unwrap();
        let mut eh = self.entity_hosts.write().unwrap();
        eh.retain(|k, v| {
            v != host_id
                || snap_entities.contains_key(k)
                || acknowledged.get(k).map(String::as_str) == Some(host_id)
        });
        for (k, v) in snap_entities {
            match eh.get(k) {
                Some(existing) if existing != v => {
                    eh.insert(canban_types::qualify_host_id(host_id, k), v.clone());
                }
                _ => {
                    eh.insert(k.clone(), v.clone());
                }
            }
        }
    }

    fn qualify_remote_response(&self, host_id: &str, val: &mut Value) {
        let eh = self.entity_hosts.read().unwrap();
        canban_types::qualify_remote_value_ids(val, host_id, &eh);
    }

    fn upgrade_self(&self) -> Option<Arc<Self>> {
        self.self_weak.get().and_then(Weak::upgrade)
    }

    fn emit(&self, event: ClientEvent) {
        let _ = self.events.send(event);
    }

    fn emit_host(&self, host_id: &str, event: AppEvent) {
        self.emit(ClientEvent::Host {
            host_id: host_id.to_owned(),
            event,
        });
    }

    fn schedule_host_retry(&self, host_id: &str, epoch: u64, delay: Duration) {
        let deadline = self.now_ms().saturating_add(delay.as_millis() as u64);
        let changed = {
            let mut guard = self.hosts.write().unwrap();
            if let Some(slot) = guard.get_mut(host_id)
                && slot.saved.enabled
                && slot.supervisor_epoch == epoch
                && slot.client.is_none()
                && !slot.updating
                && !is_halted_connection_state(&slot.connection)
            {
                let prev = slot.next_retry_at;
                slot.next_retry_at = deadline;
                prev != deadline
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

    fn mark_slot_dialing(&self, host_id: &str, epoch: u64) {
        let changed = {
            let mut guard = self.hosts.write().unwrap();
            if let Some(slot) = guard.get_mut(host_id)
                && slot.saved.enabled
                && slot.supervisor_epoch == epoch
                && slot.client.is_none()
                && !slot.updating
            {
                let had_retry = slot.next_retry_at != 0;
                let was_connecting = matches!(slot.connection, HostConnectionState::Connecting);
                slot.next_retry_at = 0;
                slot.connection = HostConnectionState::Connecting;
                had_retry || !was_connecting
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
        let (epoch, old_notify, notify) = {
            let mut guard = self.hosts.write().unwrap();
            let Some(slot) = guard.get_mut(host_id) else {
                return;
            };
            slot.supervisor_epoch = slot.supervisor_epoch.wrapping_add(1);
            let next_notify = Arc::new(Notify::new());
            let prev_notify =
                std::mem::replace(&mut slot.supervisor_notify, Arc::clone(&next_notify));
            (slot.supervisor_epoch, prev_notify, next_notify)
        };
        old_notify.notify_waiters();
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
        let (notifies, changed_ids): (Vec<Arc<Notify>>, Vec<String>) = {
            let mut guard = self.hosts.write().unwrap();
            let mut list = Vec::new();
            let mut changed = Vec::new();
            for (id, slot) in guard.iter_mut() {
                if !slot.saved.enabled || slot.updating {
                    continue;
                }
                if matches!(slot.connection, HostConnectionState::KeyMismatch { .. }) {
                    continue;
                }
                if matches!(slot.connection, HostConnectionState::AuthFailed { .. }) {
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
                let had_retry = slot.next_retry_at != 0;
                slot.next_retry_at = 0;
                let state_changed = slot.client.is_none()
                    && !matches!(slot.connection, HostConnectionState::Connecting);
                if slot.client.is_none() {
                    slot.connection = HostConnectionState::Connecting;
                }
                if had_retry || state_changed {
                    changed.push(id.clone());
                }
                slot.refresh_requested.store(true, Ordering::SeqCst);
                list.push(Arc::clone(&slot.supervisor_notify));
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
        for notify in notifies {
            notify.notify_one();
        }
    }

    /// Wakes reconnect/resync loops for `host_id` (or all enabled hosts when `None`).
    pub fn reconnect(&self, host_id: Option<&str>) {
        let (notifies, changed_ids): (Vec<Arc<Notify>>, Vec<String>) = {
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
                let had_retry = slot.next_retry_at != 0;
                slot.next_retry_at = 0;
                if slot.client.is_some() {
                    slot.clear_connection(HostConnectionState::Connecting);
                    changed.push(id.clone());
                } else if !matches!(slot.connection, HostConnectionState::Connecting) || had_retry {
                    slot.connection = HostConnectionState::Connecting;
                    changed.push(id.clone());
                }
                slot.refresh_requested.store(true, Ordering::SeqCst);
                list.push(Arc::clone(&slot.supervisor_notify));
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
        for notify in notifies {
            notify.notify_one();
        }
    }

    /// Wakes supervisor(s) without tearing down healthy connections or retrying halted hosts.
    pub fn wake_host(&self, host_id: &str) {
        if let Some(notify) = self
            .hosts
            .read()
            .unwrap()
            .get(host_id)
            .filter(|s| !is_halted_connection_state(&s.connection))
            .map(|s| {
                s.refresh_requested.store(true, Ordering::SeqCst);
                Arc::clone(&s.supervisor_notify)
            })
        {
            notify.notify_one();
        }
    }

    /// Wakes a host supervisor to retry deferred outbox mutations without requesting a
    /// redundant full `app.state` refresh when an active push stream is already live.
    fn wake_host_for_outbox_drain(&self, host_id: &str) {
        if let Some(notify) = self
            .hosts
            .read()
            .unwrap()
            .get(host_id)
            .filter(|s| !is_halted_connection_state(&s.connection))
            .map(|s| Arc::clone(&s.supervisor_notify))
        {
            notify.notify_one();
        }
    }

    /// Wakes all remote host supervisors without tearing down healthy connections or retrying halted hosts.
    pub fn wake_all(&self) {
        let notifies: Vec<Arc<Notify>> = self
            .hosts
            .read()
            .unwrap()
            .values()
            .filter(|s| !is_halted_connection_state(&s.connection))
            .map(|s| {
                s.refresh_requested.store(true, Ordering::SeqCst);
                Arc::clone(&s.supervisor_notify)
            })
            .collect();
        for n in notifies {
            n.notify_one();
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
                        && !is_halted_connection_state(&s.connection)
                        && (s.client.is_some() || now_ms >= s.next_retry_at)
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
                guard.get(hid).and_then(|s| s.client.clone())
            } else {
                guard
                    .values()
                    .find(|s| s.connection.is_connected() && s.client.is_some())
                    .or_else(|| guard.values().find(|s| s.client.is_some()))
                    .and_then(|s| s.client.clone())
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
        let session_res = SingleHostSession::connect_checked_async_with_clock_and_etag(
            self.connector.as_ref(),
            preferred_id.as_deref().unwrap_or("pairing"),
            &tcp_transport,
            &self.config.device_name,
            invite.pairing_code.as_deref(),
            Value::Null,
            Some("*"),
            self.min_api_version,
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
                    slot.connection = HostConnectionState::ApiMismatch {
                        server_api: mismatch.server_api,
                        app_api: mismatch.app_api,
                        version: mismatch.version.clone(),
                    };
                    let now_ms = self.now_ms();
                    slot.next_retry_at =
                        now_ms.saturating_add(API_MISMATCH_RETRY_DELAY.as_millis() as u64);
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
                slot.supervisor_epoch = slot.supervisor_epoch.wrapping_add(1);
                slot.clear_connection(HostConnectionState::Connecting);
                slot.next_retry_at = 0;
                slot.saved.enabled = true;
                slot.saved.transport = saved_transport;
                if let Some(target) = ssh_target {
                    slot.saved.ssh_target = Some(target);
                }
                if let Some(name) = display_name.map(str::trim).filter(|s| !s.is_empty()) {
                    slot.saved.name = name.to_owned();
                }
                slot.terminal = Some(Arc::new(RemotePtyTransport::new(
                    Arc::clone(&transport),
                    self.runtime_handle.clone(),
                )));
                slot.lease = lease;
                slot.client = Some(Arc::clone(&transport));
                let now_ms = self.now_ms();
                apply_state_to_slot(
                    slot,
                    &self.config.data_dir,
                    &state_val,
                    Some(rtt_ms),
                    Some(&ping_val),
                    None,
                    None,
                    now_ms,
                    self.fs_durability,
                );
                let entities = slot.cached.snapshot.entity_hosts.clone();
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
                slot.terminal = Some(Arc::new(RemotePtyTransport::new(
                    Arc::clone(&transport),
                    self.runtime_handle.clone(),
                )));
                slot.lease = lease;
                slot.client = Some(Arc::clone(&transport));
                let now_ms = self.now_ms();
                apply_state_to_slot(
                    &mut slot,
                    &self.config.data_dir,
                    &state_val,
                    Some(rtt_ms),
                    Some(&ping_val),
                    None,
                    None,
                    now_ms,
                    self.fs_durability,
                );
                let entities = slot.cached.snapshot.entity_hosts.clone();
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
            let session = SingleHostSession::connect_checked_async_with_clock_and_etag(
                self.connector.as_ref(),
                &host.id,
                &host.transport,
                &self.config.device_name,
                None,
                Value::Null,
                Some("*"),
                self.min_api_version,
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
                slot.terminal = Some(Arc::new(RemotePtyTransport::new(
                    Arc::clone(&transport),
                    self.runtime_handle.clone(),
                )));
                slot.lease = lease;
                slot.client = Some(Arc::clone(&transport));
                let now_ms = self.now_ms();
                apply_state_to_slot(
                    &mut slot,
                    &self.config.data_dir,
                    &hs.state,
                    Some(hs.rtt_ms),
                    Some(&hs.ping),
                    None,
                    None,
                    now_ms,
                    self.fs_durability,
                );
                let entities = slot.cached.snapshot.entity_hosts.clone();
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
            slot.supervisor_epoch = slot.supervisor_epoch.wrapping_add(1);
            slot.clear_connection(HostConnectionState::Offline {
                error: "Removed".to_owned(),
                cached_at: None,
            });
            slot.supervisor_notify.notify_one();
            self.persist_locked(&guard)?;
            slot
        };
        drop(removed);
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
        let (spawn_needed, notify) = {
            let mut guard = self.hosts.write().unwrap();
            let slot = guard
                .get_mut(host_id)
                .with_context(|| format!("Unknown host '{host_id}'"))?;
            let was_enabled = slot.saved.enabled;
            slot.saved.enabled = enabled;
            let (spawn, n) = if enabled {
                if !slot.updating {
                    slot.next_retry_at = 0;
                    if !was_enabled && slot.client.is_none() {
                        slot.connection = HostConnectionState::Connecting;
                    }
                }
                (!was_enabled, Some(Arc::clone(&slot.supervisor_notify)))
            } else {
                let cached_at = slot.cached_at();
                slot.supervisor_epoch = slot.supervisor_epoch.wrapping_add(1);
                slot.clear_connection(HostConnectionState::Offline {
                    error: "Disabled".to_owned(),
                    cached_at,
                });
                (false, Some(Arc::clone(&slot.supervisor_notify)))
            };
            self.persist_locked(&guard)?;
            (spawn, n)
        };
        if spawn_needed {
            self.spawn_supervisor(host_id);
        } else if let Some(n) = notify {
            n.notify_one();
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
    /// full-snapshot causality watermarks (`Snapshot::host_snapshot_watermarks`).
    pub fn remote_write_gen(&self, host_id: &str) -> Option<u64> {
        if host_id.is_empty() || host_id == "local" {
            return None;
        }
        self.hosts
            .read()
            .unwrap()
            .get(host_id)
            .map(|slot| slot.remote_write_gen)
    }

    pub fn config_for_host(&self, host_id: &str) -> Config {
        if (host_id.is_empty() || host_id == "local")
            && let Some(local) = &self.local_host
        {
            return local.config();
        }
        let guard = self.hosts.read().unwrap();
        if let Some(slot) = guard.get(host_id) {
            let mut cfg = slot.cached.config.clone();
            if let Some(client) = &slot.client {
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
        guard
            .get(host_id)
            .and_then(|s| s.terminal.as_ref())
            .map(|t| Arc::clone(t) as Arc<dyn PtyTransport>)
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
                        slot.saved.enabled || slot.cached.saved_at > 0
                    }
                })
                .map(|slot| {
                    let ops = slot.outbox.lock().unwrap().ops.clone();
                    let snap = if slot.cached.saved_at > 0
                        || !slot.cached.snapshot.projects.is_empty()
                        || !slot.cached.snapshot.cards.is_empty()
                        || !slot.cached.snapshot.bots.is_empty()
                        || !slot.cached.snapshot.chat_threads.is_empty()
                        || !slot.cached.snapshot.pending_actions.is_empty()
                    {
                        let mut s = slot.cached.snapshot.clone();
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
                        slot.full_snapshot_covered_write_gen,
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
                merged.host_summaries.insert(host_id.clone(), summary);
            }
            if connected {
                merged
                    .host_snapshot_watermarks
                    .insert(host_id, covered_write_gen);
            }
        }

        self.acknowledged_owners.lock().unwrap().retain(|id, host| {
            if merged.entity_hosts.contains_key(id) || !merged.host_summaries.contains_key(host) {
                return false;
            }
            merged.entity_hosts.insert(id.clone(), host.clone());
            true
        });
        *self.entity_hosts.write().unwrap() = merged.entity_hosts.clone();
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
                        let ops = slot.outbox.lock().unwrap().ops.clone();
                        let snap = if slot.cached.saved_at > 0
                            || !slot.cached.snapshot.projects.is_empty()
                            || !slot.cached.snapshot.cards.is_empty()
                        {
                            let mut s = slot.cached.snapshot.clone();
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

            let entity_owners = self.entity_hosts.read().unwrap().clone();
            for (host_id, remote_rt) in remote_states {
                combined.merge_remote_with_owners(remote_rt, &host_id, &entity_owners);
            }

            let acknowledged: Vec<(String, String)> = self
                .acknowledged_owners
                .lock()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let mut routing = self.entity_hosts.write().unwrap();
            for (tid, host) in &combined.terminal_hosts {
                routing.insert(tid.clone(), host.clone());
            }
            for (id, host) in acknowledged {
                routing.entry(id).or_insert(host);
            }
            return Ok(combined);
        }

        let guard = self.hosts.read().unwrap();
        let mut combined = RuntimeState::default();
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut entity_owners: BTreeMap<String, String> = BTreeMap::new();
        for slot in guard.values() {
            if !slot.saved.enabled && slot.cached.saved_at == 0 {
                continue;
            }
            let outbox = slot.outbox.lock().unwrap();
            let mut host_snap = slot.cached.snapshot.clone();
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
        if let Some(explicit) = params["host_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return explicit.to_owned();
        }
        if self.handles_utility_locally(method, params) {
            return "local".into();
        }
        if self.local_host.is_some() {
            if method == "env.save" {
                return match params["scope"].as_str().unwrap_or("") {
                    "global" => "local".into(),
                    "project" => {
                        let target_id = params["target_id"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let Some(tid) = target_id
                            && let Some((h, _)) = canban_types::split_qualified_host_id(tid)
                        {
                            return h.to_owned();
                        }
                        if let Some(pid) = active_project_id.filter(|s| !s.is_empty())
                            && let Some((h, _)) = canban_types::split_qualified_host_id(pid)
                            && target_id.is_none()
                        {
                            return h.to_owned();
                        }
                        let map = self.entity_hosts.read().unwrap();
                        target_id
                            .and_then(|id| map.get(id).cloned())
                            .or_else(|| {
                                active_project_id
                                    .filter(|s| !s.is_empty())
                                    .and_then(|pid| map.get(pid).cloned())
                            })
                            .unwrap_or_else(|| "local".into())
                    }
                    _ => "local".into(),
                };
            }
            if canban_types::RpcPolicy::for_method(method).local_only {
                return "local".into();
            }
        }

        if (method.starts_with("chat.")
            || method.starts_with("agent.run")
            || method.starts_with("swarm."))
            && let Some(tid) = params["thread_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            if let Some((h, _)) = canban_types::split_qualified_host_id(tid) {
                return h.to_owned();
            }
            let card_id_from_thread = tid.strip_prefix("thread:card:").filter(|s| !s.is_empty());
            if let Some(cid) = card_id_from_thread
                && let Some((h, _)) = canban_types::split_qualified_host_id(cid)
            {
                return h.to_owned();
            }
            {
                let map = self.entity_hosts.read().unwrap();
                if let Some(h) = map.get(tid) {
                    return h.clone();
                }
                if let Some(cid) = card_id_from_thread
                    && let Some(h) = map.get(cid)
                {
                    return h.clone();
                }
            }
            {
                let ack = self.acknowledged_owners.lock().unwrap();
                if let Some(h) = ack.get(tid) {
                    return h.clone();
                }
                if let Some(cid) = card_id_from_thread
                    && let Some(h) = ack.get(cid)
                {
                    return h.clone();
                }
            }
            if self.local_host.is_some() && tid == canban_types::MAIN_THREAD_ID {
                return "local".into();
            }
            let raw_tid = canban_types::unqualified_entity_id(tid);
            let raw_card_id = card_id_from_thread.map(canban_types::unqualified_entity_id);
            let guard = self.hosts.read().unwrap();
            for slot in guard.values() {
                let outbox = slot.outbox.lock().unwrap();
                let in_outbox = outbox.ops.iter().any(|m| {
                    m.card_id == tid
                        || canban_types::unqualified_entity_id(&m.card_id) == raw_tid
                        || raw_card_id.is_some_and(|cid| {
                            m.card_id == cid
                                || canban_types::unqualified_entity_id(&m.card_id) == cid
                        })
                });
                let in_threads =
                    slot.cached.snapshot.chat_threads.iter().any(|t| {
                        t.id == tid || canban_types::unqualified_entity_id(&t.id) == raw_tid
                    });
                let in_cards =
                    raw_card_id.is_some_and(|cid| {
                        slot.cached.snapshot.cards.iter().any(|c| {
                            c.id == cid || canban_types::unqualified_entity_id(&c.id) == cid
                        })
                    });
                if in_outbox || in_threads || in_cards {
                    return slot.saved.id.clone();
                }
            }
        }

        let candidates = entity_id_candidates(method, params);
        for candidate in &candidates {
            if let Some((h, _)) = canban_types::split_qualified_host_id(candidate) {
                return h.to_owned();
            }
        }
        {
            let map = self.entity_hosts.read().unwrap();
            for candidate in &candidates {
                if let Some(h) = map.get(*candidate) {
                    return h.clone();
                }
            }
        }
        let guard = self.hosts.read().unwrap();
        for candidate in candidates {
            if self.local_host.is_some()
                && (candidate == canban_types::MAIN_THREAD_ID
                    || candidate == canban_types::MAIN_BOT_ID)
            {
                continue;
            }
            for slot in guard.values() {
                let outbox = slot.outbox.lock().unwrap();
                let in_outbox = outbox.ops.iter().any(|m| m.card_id == candidate);
                if in_outbox || snapshot_contains_entity(&slot.cached.snapshot, candidate) {
                    return slot.saved.id.clone();
                }
            }
        }
        if let Some(pid) = active_project_id.filter(|s| !s.is_empty()) {
            if let Some((h, _)) = canban_types::split_qualified_host_id(pid) {
                return h.to_owned();
            }
            if let Some(h) = self.entity_hosts.read().unwrap().get(pid) {
                return h.clone();
            }
            for slot in guard.values() {
                if slot.cached.snapshot.projects.iter().any(|p| p.id == pid)
                    || snapshot_contains_entity(&slot.cached.snapshot, pid)
                {
                    return slot.saved.id.clone();
                }
            }
        }
        if self.local_host.is_some() {
            return "local".into();
        }
        guard
            .values()
            .find(|s| s.saved.enabled && s.client.is_some())
            .or_else(|| guard.values().find(|s| s.saved.enabled))
            .or_else(|| guard.values().next())
            .map(|s| s.saved.id.clone())
            .unwrap_or_default()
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
            let outbox = slot.outbox.lock().unwrap();
            let mut reads = slot.reads.lock().unwrap();
            let val = reads.get_cached(method, &clean_params, now_ms)?;
            if method == "timeline.list" {
                let card_id = clean_params["card_id"].as_str().unwrap_or("");
                cache_and_augment_timeline(val, method, &outbox, &slot.cached.snapshot, card_id)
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
                        .filter_map(|(id, slot)| Some((id.clone(), slot.client.clone()?)))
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
                self.acknowledged_owners
                    .lock()
                    .unwrap()
                    .insert(id.to_owned(), "local".to_owned());
                self.entity_hosts
                    .write()
                    .unwrap()
                    .insert(id.to_owned(), "local".to_owned());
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
            let (client_opt, client_gen) = {
                let guard = self.hosts.read().unwrap();
                let slot = guard
                    .get(&host_id)
                    .with_context(|| format!("Unknown host '{host_id}'"))?;
                (slot.client.clone(), slot.conn_gen)
            };
            if let Some(client) = client_opt {
                match client.call_async(method, &params).await {
                    Ok(mut val) => {
                        self.record_rpc_success(&host_id, client_gen);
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
                    Err(err) if is_auth_error(&err) => {
                        self.mark_slot_disconnected(
                            &host_id,
                            Some(client_gen),
                            err.to_string(),
                            true,
                            false,
                        );
                        return Err(err);
                    }
                    Err(err) if is_connection_error(&err) => {
                        self.handle_rpc_connection_error(&host_id, client_gen, &err, true);
                        if let Some(mut val) = self.projected_card_get(&host_id, &params) {
                            self.qualify_remote_response(&host_id, &mut val);
                            return Ok(val);
                        }
                        return Err(err);
                    }
                    Err(err) => return Err(err),
                }
            }
            if let Some(mut val) = self.projected_card_get(&host_id, &params) {
                self.qualify_remote_response(&host_id, &mut val);
                return Ok(val);
            }
            return Err(anyhow!("Remote host is offline"));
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
            let (client_opt, client_gen) = {
                let guard = self.hosts.read().unwrap();
                let slot = guard
                    .get(&host_id)
                    .with_context(|| format!("Unknown host '{host_id}'"))?;
                (slot.client.clone(), slot.conn_gen)
            };
            if let Some(client) = client_opt {
                match client.call_async(method, &params).await {
                    Ok(mut val) => {
                        self.record_rpc_success(&host_id, client_gen);
                        self.record_online_read_cache(&host_id, method, &params, &val);
                        if method == "timeline.list"
                            && let Some(cid) = params["card_id"].as_str().filter(|s| !s.is_empty())
                        {
                            let guard = self.hosts.read().unwrap();
                            if let Some(slot) = guard.get(&host_id) {
                                let outbox = slot.outbox.lock().unwrap();
                                val = cache_and_augment_timeline(
                                    val,
                                    method,
                                    &outbox,
                                    &slot.cached.snapshot,
                                    cid,
                                );
                            }
                        } else if method == "chat.messages.list"
                            && let Some(tid) =
                                params["thread_id"].as_str().filter(|s| !s.is_empty())
                        {
                            let guard = self.hosts.read().unwrap();
                            if let Some(slot) = guard.get(&host_id) {
                                let outbox = slot.outbox.lock().unwrap();
                                val = augment_chat_messages_with_pending(val, &outbox, tid);
                            }
                        }
                        self.qualify_remote_response(&host_id, &mut val);
                        return Ok(val);
                    }
                    Err(err) if is_auth_error(&err) => {
                        self.mark_slot_disconnected(
                            &host_id,
                            Some(client_gen),
                            err.to_string(),
                            true,
                            false,
                        );
                        return Err(err);
                    }
                    Err(err) if is_connection_error(&err) => {
                        self.handle_rpc_connection_error(&host_id, client_gen, &err, true);
                        let mut fallback = self.offline_fallback(&host_id, method, params, err)?;
                        self.qualify_remote_response(&host_id, &mut fallback);
                        return Ok(fallback);
                    }
                    Err(err) => return Err(err),
                }
            }
            let mut fallback =
                self.offline_fallback(&host_id, method, params, anyhow!("Remote host is offline"))?;
            self.qualify_remote_response(&host_id, &mut fallback);
            return Ok(fallback);
        }

        let (host_name, status_str, client_opt, client_gen, card_blocked) = {
            let guard = self.hosts.read().unwrap();
            let slot = guard
                .get(&host_id)
                .with_context(|| format!("Unknown host '{host_id}'"))?;
            let blocked = {
                let ob = slot.outbox.lock().unwrap();
                canban_sync::has_pending_ops_for_entity(&ob, method, &params)
            };
            (
                slot.saved.name.clone(),
                slot.connection.short_status(),
                slot.client.clone(),
                slot.conn_gen,
                blocked,
            )
        };
        let unavailable_err =
            || anyhow!("Host '{host_name}' is currently unavailable ({status_str})");

        let mut res = match canban_sync::classify_remote_mutation(method, &params) {
            QueueDecision::RejectOffline(msg) => {
                if let Some(client) = client_opt.as_ref() {
                    match client.call_async(method, &params).await {
                        Ok(val) => {
                            self.record_rpc_success(&host_id, client_gen);
                            val
                        }
                        Err(err) if is_auth_error(&err) => {
                            self.mark_slot_disconnected(
                                &host_id,
                                Some(client_gen),
                                err.to_string(),
                                true,
                                false,
                            );
                            return Err(err);
                        }
                        Err(err) if is_connection_error(&err) => {
                            self.handle_rpc_connection_error(&host_id, client_gen, &err, true);
                            bail!("{msg} ({host_name})");
                        }
                        Err(err) => return Err(err),
                    }
                } else {
                    bail!("{msg} ({host_name})");
                }
            }
            QueueDecision::NotQueueable => {
                let client = client_opt.as_ref().ok_or_else(unavailable_err)?;
                match client.call_async(method, &params).await {
                    Ok(val) => {
                        self.record_rpc_success(&host_id, client_gen);
                        val
                    }
                    Err(err) if is_auth_error(&err) => {
                        self.mark_slot_disconnected(
                            &host_id,
                            Some(client_gen),
                            err.to_string(),
                            true,
                            false,
                        );
                        return Err(err);
                    }
                    Err(err) if is_connection_error(&err) => {
                        self.handle_rpc_connection_error(&host_id, client_gen, &err, true);
                        return Err(err);
                    }
                    Err(err) => return Err(err),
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
                        let ob = slot.outbox.lock().unwrap();
                        if let Some(existing) = ob.ops.iter().find(|m| m.id == request_key).cloned()
                        {
                            let mut receipt = canban_sync::synthetic_receipt(
                                &existing,
                                &slot.cached.snapshot,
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

                let (live_reply, sent_before_drop, kept_healthy_on_timeout) =
                    if let (Some(client), false) = (client_opt.as_ref(), card_blocked) {
                        match client.call_async(method, &params).await {
                            Ok(val) => {
                                self.record_rpc_success(&host_id, client_gen);
                                (Some(val), false, false)
                            }
                            Err(err) if is_auth_error(&err) => {
                                self.mark_slot_disconnected(
                                    &host_id,
                                    Some(client_gen),
                                    err.to_string(),
                                    true,
                                    false,
                                );
                                return Err(err);
                            }
                            Err(err) if is_connection_error(&err) => {
                                let disconnected = self
                                    .handle_rpc_connection_error(&host_id, client_gen, &err, true);
                                (None, true, !disconnected)
                            }
                            Err(err) => return Err(err),
                        }
                    } else {
                        (None, false, false)
                    };

                if let Some(val) = live_reply {
                    val
                } else {
                    let receipt = self.enqueue_offline_mutation(
                        &host_id,
                        kind,
                        request_key,
                        params,
                        sent_before_drop,
                        client_opt.is_some() && !kept_healthy_on_timeout,
                    )?;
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
        };

        self.finalize_online_remote_call(&host_id, method, client_opt.as_ref(), &mut res)
            .await;
        Ok(res)
    }

    async fn finalize_online_remote_call(
        &self,
        host_id: &str,
        method: &str,
        client_opt: Option<&Arc<ClientTransport>>,
        res: &mut Value,
    ) {
        // File contents and their receipts are on-demand and never refresh the
        // application snapshot or pass through recursive entity ID qualification.
        if matches!(
            method,
            "workspace.file.list"
                | "workspace.file.search"
                | "workspace.file.read"
                | "workspace.file.read_chunk"
                | "workspace.file.save"
                | "workspace.file.save_as"
        ) {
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
                slot.remote_write_gen = slot.remote_write_gen.saturating_add(1);
            }
        }
        let mut emitted_application = false;
        if matches!(
            method,
            "config.agents.save" | "agent.setup" | "scheduler.configure" | "env.save"
        ) {
            let has_active_push = {
                let mut guard = self.hosts.write().unwrap();
                if let Some(slot) = guard.get_mut(host_id) {
                    slot.cache_gen = slot.cache_gen.wrapping_add(1);
                    slot.local_cache_gen = slot.local_cache_gen.wrapping_add(1);
                    slot.cached.state_hash = None;
                    match method {
                        "config.agents.save" | "agent.setup" => {
                            if let Ok(cfg) = serde_json::from_value::<Config>(res.clone()) {
                                slot.cached.config = cfg;
                            }
                        }
                        "scheduler.configure" => {
                            if let Ok(settings) =
                                serde_json::from_value::<SchedulerSettings>(res.clone())
                            {
                                slot.cached.config.scheduler = settings;
                            }
                        }
                        "env.save" => {
                            if let (Some(snap_key), Ok(env_meta)) = (
                                res["snapshot_key"].as_str(),
                                serde_json::from_value::<BTreeMap<String, EnvEntryMeta>>(
                                    res["env"].clone(),
                                ),
                            ) {
                                if env_meta.is_empty() {
                                    slot.cached.snapshot.scoped_env.remove(snap_key);
                                } else {
                                    slot.cached
                                        .snapshot
                                        .scoped_env
                                        .insert(snap_key.to_owned(), env_meta);
                                }
                            }
                        }
                        _ => {}
                    }
                    slot.push_stream_active
                } else {
                    false
                }
            };
            if !has_active_push {
                self.wake_host(host_id);
            }
        } else if matches!(
            method,
            "card.create"
                | "card.update"
                | "card.move"
                | "card.resolve"
                | "card.reopen"
                | "card.hold_auto_merge"
                | "comment.add"
                | "comment.update"
                | "comment.delete"
                | "notifications.read"
                | "schedule.toggle"
                | "github.issue.add"
                | "github.item.add"
                | "terminal.create"
                | "action.resolve"
                | "chat.send"
                | "chat.steer"
                | "chat.cancel"
                | "chat.new_context"
                | "chat.thread.create"
                | "chat.thread.update"
                | "chat.thread.delete"
                | "chat.mark_read"
        ) {
            self.record_chat_mutation_in_read_cache(host_id, method, res);
            if method == "chat.thread.create"
                && let Some(id) = res["thread"]["id"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
            {
                let existing_other = {
                    let eh = self.entity_hosts.read().unwrap();
                    eh.get(&id).is_some_and(|owner| owner != host_id)
                };
                let tracked_id = if existing_other {
                    let q = canban_types::qualify_host_id(host_id, &id);
                    res["thread"]["id"] = json!(q);
                    q
                } else {
                    id
                };
                self.acknowledged_owners
                    .lock()
                    .unwrap()
                    .insert(tracked_id.clone(), host_id.to_owned());
                self.entity_hosts
                    .write()
                    .unwrap()
                    .insert(tracked_id, host_id.to_owned());
            }
            if method == "chat.thread.delete"
                && let Some(id) = res["thread_id"].as_str().filter(|s| !s.trim().is_empty())
            {
                let qualified = canban_types::qualify_host_id(host_id, id);
                let mut owners = self.acknowledged_owners.lock().unwrap();
                owners.remove(id);
                owners.remove(&qualified);
            }
            self.qualify_remote_response(host_id, res);
            if matches!(
                method,
                "card.create" | "github.issue.add" | "github.item.add" | "terminal.create"
            ) && let Some(id) = res["id"].as_str()
            {
                let existing_other = {
                    let eh = self.entity_hosts.read().unwrap();
                    eh.get(id).is_some_and(|owner| owner != host_id)
                };
                let tracked_id = if existing_other {
                    let q = canban_types::qualify_host_id(host_id, id);
                    res["id"] = json!(q);
                    q
                } else {
                    id.to_owned()
                };
                self.acknowledged_owners
                    .lock()
                    .unwrap()
                    .insert(tracked_id.clone(), host_id.to_owned());
                self.entity_hosts
                    .write()
                    .unwrap()
                    .insert(tracked_id, host_id.to_owned());
            }
            // Avoid calling `wake_host` when an active `app.subscribe` push stream is already
            // driving debounced server refreshes. This branch does not mutate
            // `slot.cached.snapshot` locally, so `local_cache_gen` must stay untouched and
            // `apply_state_to_slot`'s cursor monotonicity check guards any concurrent `app.state`.
            let has_active_push = {
                let guard = self.hosts.read().unwrap();
                guard
                    .get(host_id)
                    .is_some_and(|slot| slot.push_stream_active)
            };
            if !has_active_push {
                self.wake_host(host_id);
            }
        } else {
            if method == "bot.create" {
                let mut qualified_bot_id: Option<(String, String)> = None;
                if let Some(id) = res["bot"]["id"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                {
                    let existing_other = {
                        let eh = self.entity_hosts.read().unwrap();
                        eh.get(&id).is_some_and(|owner| owner != host_id)
                    };
                    let tracked_id = if existing_other {
                        let q = canban_types::qualify_host_id(host_id, &id);
                        res["bot"]["id"] = json!(q);
                        qualified_bot_id = Some((id, q.clone()));
                        q
                    } else {
                        id
                    };
                    self.acknowledged_owners
                        .lock()
                        .unwrap()
                        .insert(tracked_id.clone(), host_id.to_owned());
                    self.entity_hosts
                        .write()
                        .unwrap()
                        .insert(tracked_id, host_id.to_owned());
                }
                if let Some((orig_bid, qual_bid)) = qualified_bot_id
                    && let Some(thread_obj) = res.get_mut("thread").and_then(Value::as_object_mut)
                {
                    if thread_obj.get("bot_id").and_then(Value::as_str) == Some(orig_bid.as_str()) {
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
                if let Some(id) = res["thread"]["id"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                {
                    let existing_other = {
                        let eh = self.entity_hosts.read().unwrap();
                        eh.get(&id).is_some_and(|owner| owner != host_id)
                    };
                    let tracked_id = if existing_other {
                        let q = canban_types::qualify_host_id(host_id, &id);
                        res["thread"]["id"] = json!(q);
                        q
                    } else {
                        id
                    };
                    self.acknowledged_owners
                        .lock()
                        .unwrap()
                        .insert(tracked_id.clone(), host_id.to_owned());
                    self.entity_hosts
                        .write()
                        .unwrap()
                        .insert(tracked_id, host_id.to_owned());
                }
            }
            self.qualify_remote_response(host_id, res);
            if let Some(client) = client_opt {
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

    fn enqueue_offline_mutation(
        &self,
        host_id: &str,
        kind: MutationKind,
        mutation_id: String,
        params: Value,
        sent_before_drop: bool,
        should_drain: bool,
    ) -> Result<Value> {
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
                let mut projected = slot.cached.snapshot.clone();
                let existing_ops = slot.outbox.lock().unwrap().ops.clone();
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
            let mut outbox = slot.outbox.lock().unwrap();
            let (stored, _) = outbox.enqueue(mutation)?;
            outbox.save()?;
            canban_sync::synthetic_receipt(&stored, &slot.cached.snapshot, &outbox.ops, host_id)
                .context("Failed to compute offline synthetic receipt")?
        };
        self.record_chat_mutation_in_read_cache(host_id, kind.as_method(), &receipt);
        if matches!(
            kind,
            MutationKind::CreateCard | MutationKind::ChatThreadCreate
        ) && !card_id.is_empty()
        {
            self.acknowledged_owners
                .lock()
                .unwrap()
                .insert(card_id.clone(), host_id.to_owned());
            self.entity_hosts
                .write()
                .unwrap()
                .insert(card_id.clone(), host_id.to_owned());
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
        let client_opt = {
            let guard = self.hosts.read().unwrap();
            guard
                .get(host_id)
                .and_then(|s| s.client.clone().map(|c| (c, s.conn_gen)))
        };
        if let Some((client, client_gen)) = client_opt {
            match client.call_async("card.resolve.preview", params).await {
                Ok(v) => {
                    self.record_rpc_success(host_id, client_gen);
                    return Ok(v);
                }
                Err(err) if is_auth_error(&err) => {
                    self.mark_slot_disconnected(
                        host_id,
                        Some(client_gen),
                        err.to_string(),
                        true,
                        false,
                    );
                    return Err(err);
                }
                Err(err) if !is_connection_error(&err) => return Err(err),
                Err(err) => {
                    self.handle_rpc_connection_error(host_id, client_gen, &err, true);
                }
            }
        }
        let guard = self.hosts.read().unwrap();
        let slot = guard
            .get(host_id)
            .with_context(|| format!("Unknown host '{host_id}'"))?;
        let card_id = params["card_id"]
            .as_str()
            .context("card.resolve.preview requires card_id")?;
        let ops = slot.outbox.lock().unwrap().ops.clone();
        let mut snap = slot.cached.snapshot.clone();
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
                guard.get(host_id).map(|slot| Arc::clone(&slot.reads))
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
            slot.cached
                .snapshot
                .cards
                .iter()
                .find(|c| c.id == cid)
                .map(|c| c.revision)
        });
        let mut reads = slot.reads.lock().unwrap();
        let _ = reads.put(method, params, val, card_id, card_rev, now_ms);
    }

    fn record_chat_mutation_in_read_cache(&self, host_id: &str, method: &str, reply: &Value) {
        let reads = {
            let guard = self.hosts.read().unwrap();
            guard.get(host_id).map(|slot| Arc::clone(&slot.reads))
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

    fn apply_chat_delta_in_memory_to_read_cache(
        &self,
        host_id: &str,
        thread_id: &str,
        patch: Option<&Value>,
        message: Option<&Value>,
    ) -> bool {
        let reads = {
            let guard = self.hosts.read().unwrap();
            guard.get(host_id).map(|slot| Arc::clone(&slot.reads))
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

    fn flush_read_cache(&self, host_id: &str) {
        let reads = {
            let guard = self.hosts.read().unwrap();
            guard.get(host_id).map(|slot| Arc::clone(&slot.reads))
        };
        if let Some(reads) = reads {
            let _ = reads.lock().unwrap().flush_dirty();
        }
    }

    fn record_rpc_success(&self, host_id: &str, client_gen: u64) {
        let guard = self.hosts.read().unwrap();
        if let Some(slot) = guard.get(host_id)
            && slot.conn_gen == client_gen
        {
            slot.consecutive_rpc_timeouts.store(0, Ordering::SeqCst);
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
        guard.get(host_id).is_some_and(|slot| {
            slot.conn_gen == client_gen
                && slot.push_stream_active
                && slot.last_heartbeat_at.is_some_and(|hb| {
                    now_ms.saturating_sub(hb) <= slot.subscribe_heartbeat_timeout_ms
                })
                && slot.consecutive_rpc_timeouts.fetch_add(1, Ordering::SeqCst) == 0
        })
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
        let Some(slot) = guard.get(host_id) else {
            return false;
        };
        slot.outbox
            .lock()
            .unwrap()
            .ops
            .iter()
            .any(|m| m.card_id == thread_id && m.kind == MutationKind::ChatThreadCreate)
    }

    fn has_pending_create(&self, host_id: &str, card_id: &str) -> bool {
        let guard = self.hosts.read().unwrap();
        let Some(slot) = guard.get(host_id) else {
            return false;
        };
        slot.outbox
            .lock()
            .unwrap()
            .ops
            .iter()
            .any(|m| m.card_id == card_id && m.kind == MutationKind::CreateCard)
    }

    fn has_pending_card_ops(&self, host_id: &str, card_id: &str) -> bool {
        let guard = self.hosts.read().unwrap();
        let Some(slot) = guard.get(host_id) else {
            return false;
        };
        slot.outbox.lock().unwrap().ops.iter().any(|m| {
            m.card_id == card_id
                && matches!(
                    m.kind,
                    MutationKind::CreateCard
                        | MutationKind::UpdateCard
                        | MutationKind::MoveCard
                        | MutationKind::ResolveCard
                )
        })
    }

    fn projected_card_get(&self, host_id: &str, params: &Value) -> Option<Value> {
        let guard = self.hosts.read().unwrap();
        let slot = guard.get(host_id)?;
        let outbox = slot.outbox.lock().unwrap();
        let mut projected = slot.cached.snapshot.clone();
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
            let outbox = slot.outbox.lock().unwrap();
            let mut reads = slot.reads.lock().unwrap();
            let now_ms = self.now_ms();
            if let Some(cached) = reads.get(method, &params, now_ms) {
                if method == "timeline.list" {
                    let card_id = params["card_id"].as_str().unwrap_or("");
                    return Ok(cache_and_augment_timeline(
                        cached,
                        method,
                        &outbox,
                        &slot.cached.snapshot,
                        card_id,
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
                    let mut projected = slot.cached.snapshot.clone();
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
                let in_cached_snapshot = slot.cached.snapshot.cards.iter().any(|c| c.id == card_id);
                let pending = canban_sync::pending_comment_events(
                    &outbox.ops,
                    card_id,
                    &slot.cached.snapshot,
                );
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
                        &slot.cached.snapshot,
                        card_id,
                    ));
                }
            }
            return Err(conn_err);
        }
        Err(conn_err)
    }

    fn mark_slot_disconnected(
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
            if slot.updating || expected_gen.is_some_and(|g| slot.conn_gen != g) {
                return;
            }
            let cached_at = slot.cached_at();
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
            let was_conn = slot.client.is_some();
            let had_open_actions = slot
                .cached
                .snapshot
                .pending_actions
                .iter()
                .any(|pa| pa.status.is_open());
            for pa in &mut slot.cached.snapshot.pending_actions {
                pa.host_offline = true;
            }
            slot.clear_connection(next_state);
            if wake_supervisor && was_conn {
                slot.supervisor_notify.notify_one();
            }
            (was_conn, had_open_actions)
        };
        if changed.0 {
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
        let targets: Vec<(String, Arc<ClientTransport>)> = {
            let guard = self.hosts.read().unwrap();
            guard
                .values()
                .filter(|s| s.saved.enabled && s.connection.is_connected())
                .filter_map(|s| Some((s.saved.id.clone(), s.client.clone()?)))
                .collect()
        };
        let mut set = tokio::task::JoinSet::new();
        for (host_id, client) in targets {
            let method_owned = method.to_owned();
            let p = params.clone();
            set.spawn(async move {
                let res = client.call_async(&method_owned, &p).await;
                (host_id, res)
            });
        }
        let mut out = Vec::new();
        if let Some(local) = self.local_host.clone() {
            out.push(("local".to_owned(), local.call(method, params.clone())));
        }
        let mut remote_out = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(item) = joined {
                remote_out.push(item);
            }
        }
        remote_out.sort_by(|a, b| a.0.cmp(&b.0));
        out.extend(remote_out);
        out
    }

    /// Returns queued, in-flight, conflicted, and failed outbox items across all hosts
    /// (excluding internal `SyncGlobalEnv` pointer entries).
    pub fn sync_items(&self) -> Vec<SyncItemView> {
        let guard = self.hosts.read().unwrap();
        let mut items = Vec::new();
        for slot in guard.values() {
            let outbox = slot.outbox.lock().unwrap();
            for op in &outbox.ops {
                if op.kind == MutationKind::SyncGlobalEnv {
                    continue;
                }
                let server_card = slot
                    .cached
                    .snapshot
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
            let server_cards = slot.cached.snapshot.cards.clone();
            let mut outbox = slot.outbox.lock().unwrap();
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
                        .map(|m| (Arc::clone(&slot.reads), m.card_id.clone()));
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
        let targets: Vec<(String, Arc<Mutex<Outbox>>, bool)> = {
            let guard = self.hosts.read().unwrap();
            guard
                .iter()
                .filter(|(id, slot)| {
                    slot.saved.enabled && host_ids.is_none_or(|list| list.iter().any(|x| x == *id))
                })
                .map(|(id, slot)| (id.clone(), slot.outbox.clone(), slot.client.is_some()))
                .collect()
        };
        if targets.is_empty() {
            return;
        }
        for (hid, outbox_arc, _) in &targets {
            let mutation = Mutation {
                id: self.id_gen.next_uuid().to_string(),
                host_id: hid.clone(),
                card_id: String::new(),
                kind: MutationKind::SyncGlobalEnv,
                params: json!({}),
                base: UpdateBase::default(),
                sent_params: Value::Null,
                retry_same_params: false,
                state: MutationState::Queued,
                created_at: self.now_ms(),
                attempts: 0,
            };
            if let Ok(mut ob) = outbox_arc.lock() {
                let _ = ob.enqueue(mutation);
                let _ = ob.save();
            }
        }
        self.emit_host(
            "local",
            AppEvent::Changed {
                topic: "global_env_sync",
                card_id: None,
            },
        );
        if let Some(this) = self.upgrade_self() {
            for (hid, _, connected) in targets {
                if connected {
                    let c = Arc::clone(&this);
                    self.runtime_handle.spawn(async move {
                        let _ = c.drain_outbox_async(&hid).await;
                    });
                }
            }
        }
    }

    /// Manually triggers background replication of Global Environment & Secrets to all enabled remote hosts.
    pub fn sync_global_env_now(&self) {
        self.enqueue_global_env_sync_for(None);
    }

    pub fn global_env_sync_status(&self) -> GlobalEnvSyncStatus {
        let local_fp = self
            .global_env_provider
            .as_ref()
            .and_then(|p| p.current_fingerprint());
        let guard = self.hosts.read().unwrap();
        let mut status = GlobalEnvSyncStatus::default();
        for slot in guard.values() {
            if !slot.saved.enabled {
                continue;
            }
            status.total_remote_hosts += 1;
            let mut failed_message: Option<String> = None;
            let mut has_in_flight = false;
            let mut has_queued = false;
            if let Ok(ob) = slot.outbox.lock() {
                for m in &ob.ops {
                    if m.kind != MutationKind::SyncGlobalEnv {
                        continue;
                    }
                    match &m.state {
                        MutationState::Failed { message } => {
                            if failed_message.is_none() {
                                failed_message = Some(message.clone());
                            }
                        }
                        MutationState::Conflict { .. } => {
                            if failed_message.is_none() {
                                failed_message = Some("Sync conflict".into());
                            }
                        }
                        MutationState::InFlight => has_in_flight = true,
                        MutationState::Queued => has_queued = true,
                    }
                }
            }
            let host_name = slot.saved.name.clone();
            if let Some(message) = failed_message {
                status.failed_hosts.push(GlobalEnvSyncHostFailure {
                    host_id: slot.saved.id.clone(),
                    host_name,
                    message,
                });
            } else if has_in_flight
                || (has_queued
                    && (slot.client.is_some() || slot.draining_active.load(Ordering::SeqCst)))
            {
                status.syncing_hosts.push(host_name);
            } else if has_queued {
                status.queued_hosts.push(host_name);
            } else if local_fp
                .as_deref()
                .is_some_and(|fp| slot.global_env_synced_fingerprint.as_deref() != Some(fp))
            {
                status.unsynced_hosts.push(host_name);
            } else {
                status.synced_hosts.push(host_name);
            }
        }
        status
    }

    pub fn global_env_sync_summary(&self) -> GlobalEnvSyncSummary {
        if self.global_env_provider.is_some() {
            let status = self.global_env_sync_status();
            let mut pending_hosts = Vec::with_capacity(
                status.syncing_hosts.len()
                    + status.queued_hosts.len()
                    + status.unsynced_hosts.len()
                    + status.failed_hosts.len(),
            );
            for name in status
                .syncing_hosts
                .iter()
                .chain(status.queued_hosts.iter())
                .chain(status.unsynced_hosts.iter())
                .chain(status.failed_hosts.iter().map(|f| &f.host_name))
            {
                if !pending_hosts.contains(name) {
                    pending_hosts.push(name.clone());
                }
            }
            return GlobalEnvSyncSummary {
                synced_hosts: status.synced_hosts.len(),
                pending_hosts,
                total_remote_hosts: status.total_remote_hosts,
            };
        }
        let guard = self.hosts.read().unwrap();
        let enabled: Vec<&RemoteHostSlot> = guard.values().filter(|s| s.saved.enabled).collect();
        let total_remote_hosts = enabled.len();
        let mut pending_hosts = Vec::new();
        let mut synced_hosts = 0;
        for slot in enabled {
            let outbox = slot.outbox.lock().unwrap();
            let has_pending_env = outbox
                .ops
                .iter()
                .any(|m| m.kind == MutationKind::SyncGlobalEnv);
            if has_pending_env || slot.client.is_none() {
                pending_hosts.push(slot.saved.name.clone());
            } else {
                synced_hosts += 1;
            }
        }
        GlobalEnvSyncSummary {
            synced_hosts,
            pending_hosts,
            total_remote_hosts,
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
        ensure!(
            host_id != "local",
            "Use Settings -> Updates to update This Mac"
        );
        let (saved, prior_server_id) = {
            let mut guard = self.hosts.write().unwrap();
            let slot = guard
                .get_mut(host_id)
                .with_context(|| format!("Unknown Canban host '{host_id}'"))?;
            if slot.updating || slot.connection.is_updating() {
                bail!(
                    "Daemon update is already in progress on '{}'",
                    slot.saved.name
                );
            }
            if matches!(slot.saved.transport, HostTransport::Local) {
                bail!("Cannot remote-update Local transport");
            }
            slot.updating = true;
            slot.clear_connection(HostConnectionState::Updating {
                version: String::new(),
            });
            (slot.saved.clone(), slot.saved.server_id.clone())
        };

        struct UpdatingGuard<'a> {
            client: &'a MultiHostClient,
            host_id: String,
            active: bool,
        }
        impl Drop for UpdatingGuard<'_> {
            fn drop(&mut self) {
                if !self.active {
                    return;
                }
                {
                    let mut guard = self.client.hosts.write().unwrap();
                    if let Some(slot) = guard.get_mut(&self.host_id) {
                        slot.updating = false;
                        slot.next_retry_at = 0;
                        if slot.connection.is_updating() {
                            slot.connection = if slot.saved.enabled {
                                HostConnectionState::Connecting
                            } else {
                                HostConnectionState::Offline {
                                    error: "Disabled".into(),
                                    cached_at: slot.cached_at(),
                                }
                            };
                        }
                    }
                }
                self.client.emit_host(
                    &self.host_id,
                    AppEvent::Changed {
                        topic: "host",
                        card_id: None,
                    },
                );
                self.client.wake_host(&self.host_id);
            }
        }

        let mut guard = UpdatingGuard {
            client: self,
            host_id: host_id.to_owned(),
            active: true,
        };
        self.emit_host(
            host_id,
            AppEvent::Changed {
                topic: "host",
                card_id: None,
            },
        );
        self.wake_host(host_id);

        let params = json!({ "request_key": self.id_gen.next_id() });
        let rpc_res = match self
            .connector
            .connect(
                &format!("{host_id}-update"),
                &saved.transport,
                &self.config.device_name,
                None,
            )
            .await
        {
            Ok(connected) => {
                let res = connected
                    .transport
                    .call_async("update.daemon", &params)
                    .await;
                connected.transport.close();
                drop(connected.lease);
                res
            }
            Err(err) => Err(err),
        };

        let res = match rpc_res {
            Ok(val) => val,
            Err(err) => {
                guard.active = false;
                self.clear_updating_and_reprobe(host_id).await;
                self.emit_host(
                    host_id,
                    AppEvent::Changed {
                        topic: "host",
                        card_id: None,
                    },
                );
                self.wake_host(host_id);
                return Err(err);
            }
        };

        if res["updated"] == true {
            let target_ver = res["version"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_owned();
            if !target_ver.is_empty() {
                {
                    let mut hguard = self.hosts.write().unwrap();
                    if let Some(slot) = hguard.get_mut(host_id)
                        && slot.updating
                    {
                        slot.connection = HostConnectionState::Updating {
                            version: target_ver.clone(),
                        };
                    }
                }
                self.emit_host(
                    host_id,
                    AppEvent::Changed {
                        topic: "host",
                        card_id: None,
                    },
                );
            }

            let deadline_ms = self.now_ms().saturating_add(10_000);
            let mono_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            tokio::time::sleep(Duration::from_millis(350)).await;
            let mut connected = false;
            while tokio::time::Instant::now() < mono_deadline && self.now_ms() < deadline_ms {
                let (still_enabled, started_write_gen) = {
                    let guard = self.hosts.read().unwrap();
                    guard
                        .get(host_id)
                        .map(|s| (s.saved.enabled, s.remote_write_gen))
                        .unwrap_or((false, 0))
                };
                if !still_enabled {
                    break;
                }
                if let Ok(session) = SingleHostSession::connect_checked_async_with_clock_and_etag(
                    self.connector.as_ref(),
                    host_id,
                    &saved.transport,
                    &self.config.device_name,
                    None,
                    Value::Null,
                    Some("*"),
                    self.min_api_version,
                    self.clock.as_ref(),
                )
                .await
                {
                    let version = session.handshake().ping["build"]["version"]
                        .as_str()
                        .or_else(|| session.handshake().ping["version"].as_str())
                        .unwrap_or("unknown");
                    let new_sid = session.handshake().server_id.as_deref();
                    let sid_changed = prior_server_id
                        .as_deref()
                        .zip(new_sid)
                        .is_some_and(|(old, cur)| old != cur);
                    if target_ver.is_empty() || version == target_ver || sid_changed {
                        let (transport, lease, hs) = session.into_parts();
                        guard.active = false;
                        let entities = {
                            let mut hguard = self.hosts.write().unwrap();
                            let Some(slot) = hguard.get_mut(host_id) else {
                                transport.close();
                                drop(lease);
                                break;
                            };
                            slot.updating = false;
                            slot.next_retry_at = 0;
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
                            slot.terminal = Some(Arc::new(RemotePtyTransport::new(
                                Arc::clone(&transport),
                                self.runtime_handle.clone(),
                            )));
                            slot.lease = lease;
                            slot.client = Some(Arc::clone(&transport));
                            let outcome = apply_state_to_slot(
                                slot,
                                &self.config.data_dir,
                                &hs.state,
                                Some(hs.rtt_ms),
                                Some(&hs.ping),
                                None,
                                None,
                                self.now_ms(),
                                self.fs_durability,
                            );
                            if outcome.applied_full_snapshot {
                                slot.full_snapshot_covered_write_gen =
                                    slot.full_snapshot_covered_write_gen.max(started_write_gen);
                            }
                            let entities = slot.cached.snapshot.entity_hosts.clone();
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
                        connected = true;
                        break;
                    } else {
                        let (transport, lease, _) = session.into_parts();
                        transport.close();
                        drop(lease);
                    }
                }
                tokio::time::sleep(Duration::from_millis(400)).await;
            }

            if !connected {
                guard.active = false;
                self.clear_updating_and_reprobe(host_id).await;
            }

            self.emit_host(
                host_id,
                AppEvent::Changed {
                    topic: if connected { "resync" } else { "host" },
                    card_id: None,
                },
            );
            self.wake_host(host_id);
        } else {
            guard.active = false;
            self.clear_updating_and_reprobe(host_id).await;
            self.emit_host(
                host_id,
                AppEvent::Changed {
                    topic: "host",
                    card_id: None,
                },
            );
            self.wake_host(host_id);
        }
        Ok(res)
    }

    async fn clear_updating_and_reprobe(&self, host_id: &str) {
        {
            let mut guard = self.hosts.write().unwrap();
            if let Some(slot) = guard.get_mut(host_id) {
                slot.updating = false;
                slot.next_retry_at = 0;
                slot.clear_connection(if slot.saved.enabled {
                    HostConnectionState::Connecting
                } else {
                    HostConnectionState::Offline {
                        error: "Disabled".into(),
                        cached_at: slot.cached_at(),
                    }
                });
            }
        }
        let _ = self.sync_one_host_once(host_id).await;
    }

    async fn connect_slot_async(&self, host_id: &str) -> Result<(Arc<ClientTransport>, u64)> {
        let (
            start_epoch,
            start_conn_gen,
            start_transport,
            transport_spec,
            server_id,
            cached_at,
            saved_at,
            cached_state_hash,
            last_marker,
            started_write_gen,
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
                slot.supervisor_epoch,
                slot.conn_gen,
                slot.saved.transport.clone(),
                spec,
                slot.saved.server_id.clone(),
                slot.cached_at(),
                slot.cached.saved_at,
                slot.cached.state_hash.clone(),
                slot.last_marker.clone(),
                slot.remote_write_gen,
            )
        };
        let is_current = |slot: &RemoteHostSlot| {
            !slot.updating
                && slot.supervisor_epoch == start_epoch
                && slot.conn_gen == start_conn_gen
                && slot.saved.transport == start_transport
        };

        let after = if saved_at == 0 {
            Value::Null
        } else {
            last_marker["revision"].clone()
        };
        let if_none_match = if saved_at > 0 {
            cached_state_hash.as_deref().unwrap_or("*")
        } else {
            "*"
        };
        let session = match SingleHostSession::connect_checked_async_with_clock_and_etag(
            self.connector.as_ref(),
            host_id,
            &transport_spec,
            &self.config.device_name,
            None,
            after,
            Some(if_none_match),
            self.min_api_version,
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
                            let prev = slot.connection.clone();
                            slot.reconnect_count = slot.reconnect_count.saturating_add(1);
                            slot.clear_connection(next_state);
                            prev != slot.connection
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
                    let changed = {
                        let mut guard = self.hosts.write().unwrap();
                        if let Some(slot) = guard.get_mut(host_id)
                            && is_current(slot)
                        {
                            let prev = slot.connection.clone();
                            if slot.saved.server_id.is_none()
                                && let Some(sid) = &mismatch.server_id
                            {
                                slot.saved.server_id = Some(sid.clone());
                            }
                            slot.next_retry_at = self
                                .now_ms()
                                .saturating_add(API_MISMATCH_RETRY_DELAY.as_millis() as u64);
                            if slot.client.is_some() {
                                slot.clear_connection(next_state.clone());
                            } else {
                                slot.connection = next_state.clone();
                            }
                            prev != slot.connection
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
                        let prev = slot.connection.clone();
                        slot.reconnect_count = slot.reconnect_count.saturating_add(1);
                        let next_state = if auth {
                            HostConnectionState::AuthFailed { error: err_str }
                        } else {
                            HostConnectionState::Offline {
                                error: err_str,
                                cached_at,
                            }
                        };
                        slot.clear_connection(next_state);
                        prev != slot.connection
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
            slot.next_retry_at = 0;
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
            slot.terminal = Some(Arc::new(RemotePtyTransport::new(
                Arc::clone(&transport),
                self.runtime_handle.clone(),
            )));
            slot.lease = lease;
            slot.client = Some(Arc::clone(&transport));
            let outcome = apply_state_to_slot(
                slot,
                &self.config.data_dir,
                &hs.state,
                Some(hs.rtt_ms),
                Some(&hs.ping),
                None,
                None,
                self.now_ms(),
                self.fs_durability,
            );
            if outcome.applied_full_snapshot {
                slot.full_snapshot_covered_write_gen =
                    slot.full_snapshot_covered_write_gen.max(started_write_gen);
            }
            let conn_gen = slot.conn_gen;
            let entities = slot.cached.snapshot.entity_hosts.clone();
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
        Ok((transport, conn_gen))
    }

    async fn refresh_host_now_async(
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
        let (after, saved_at, cached_state_hash, before_gen, before_local_gen, started_write_gen) = {
            let guard = self.hosts.read().unwrap();
            let slot = guard
                .get(host_id)
                .with_context(|| format!("Unknown host '{host_id}'"))?;
            (
                slot.last_marker.clone(),
                slot.cached.saved_at,
                slot.cached.state_hash.clone(),
                slot.cache_gen,
                slot.local_cache_gen,
                slot.remote_write_gen,
            )
        };
        let req_after = if saved_at == 0 {
            Value::Null
        } else {
            after["revision"].clone()
        };
        let if_none_match = if saved_at > 0 {
            cached_state_hash.as_deref().unwrap_or("*")
        } else {
            "*"
        };
        let started_ms = self.now_ms();
        let state_val = client
            .call_async(
                "app.state",
                &json!({"after": req_after, "if_none_match": if_none_match}),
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

        let (emitted_topic, updated_entities, stale_inflight) = {
            let mut guard = self.hosts.write().unwrap();
            let Some(slot) = guard.get_mut(host_id) else {
                return Ok((false, false));
            };
            slot.consecutive_rpc_timeouts.store(0, Ordering::SeqCst);
            if slot.updating || !slot.saved.enabled {
                return Ok((false, false));
            }
            let incoming_unchanged = state_val["unchanged"] == true;
            let incoming_changed = !incoming_unchanged
                && (state_val["changed"] == true || state_val.get("snapshot").is_some());
            // Reject an in-flight `app.state` if a local non-cursor write (`config.agents.save`,
            // `agent.setup`, `scheduler.configure`, `env.save`, or outbox write-receipt hydration)
            // updated the cache while this RPC was in flight, or if a legacy server without a tuple
            // cursor raced another cache write. When concurrent tuple-cursor refreshes race, defer to
            // `apply_state_to_slot`'s cursor monotonicity check so strictly newer snapshots still
            // apply cleanly while stale snapshots are rejected without redundant round-trips.
            let blocked_by_local_mutation = incoming_changed
                && (slot.local_cache_gen != before_local_gen
                    || (slot.cache_gen != before_gen
                        && parse_state_cursor(&state_val["revision"]).is_none()));
            if blocked_by_local_mutation {
                (None, None, true)
            } else {
                let outcome = apply_state_to_slot(
                    slot,
                    &self.config.data_dir,
                    &state_val,
                    Some(rtt_ms),
                    None,
                    preferred_topic,
                    fallback_marker,
                    finished_ms,
                    self.fs_durability,
                );
                if outcome.applied_full_snapshot {
                    slot.full_snapshot_covered_write_gen =
                        slot.full_snapshot_covered_write_gen.max(started_write_gen);
                }
                let entities = (!outcome.stale_rejected && outcome.emitted_topic.is_some())
                    .then(|| slot.cached.snapshot.entity_hosts.clone());
                (outcome.emitted_topic, entities, outcome.needs_resync)
            }
        };
        if let Some(entities) = updated_entities {
            self.replace_host_entity_owners(host_id, &entities);
        }
        let emitted = if let Some(topic) = emitted_topic {
            self.emit_host(host_id, AppEvent::Changed { topic, card_id });
            true
        } else {
            false
        };
        Ok((emitted, stale_inflight))
    }

    async fn refresh_host_runtime_async(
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
            slot.consecutive_rpc_timeouts.store(0, Ordering::SeqCst);
            slot.cached.snapshot.apply_runtime_state(rt);
            slot.cached.state_hash = None;
            let active_agents = count_active_agents(&slot.cached.snapshot, now_ms);
            if let Some(summary) = slot.cached.snapshot.host_summaries.get_mut(host_id) {
                summary.active_agents = active_agents;
            }
            canban_notifications::reconcile_runtime_reminders_at(&mut slot.cached.snapshot, now_ms);
            slot.cached.snapshot.register_host_entities(host_id);
            slot.last_synced_at = Some(now_ms);
            if let HostConnectionState::Connected {
                rtt_ms: ref mut prev_rtt,
                ..
            } = slot.connection
            {
                *prev_rtt = rtt_ms;
            }
            if !latest_marker["revision"].is_null()
                && !cursor_is_strictly_older(
                    &slot.last_runtime_marker["revision"],
                    &latest_marker["revision"],
                )
            {
                slot.last_runtime_marker = latest_marker.clone();
            }
        }
        self.emit_host(host_id, AppEvent::Changed { topic, card_id });
        Ok(())
    }

    pub async fn drain_outbox_async(&self, host_id: &str) -> Result<DrainReport> {
        let (draining_lock, draining_active) = {
            let guard = self.hosts.read().unwrap();
            let slot = guard
                .get(host_id)
                .with_context(|| format!("Unknown host '{host_id}'"))?;
            (
                Arc::clone(&slot.draining),
                Arc::clone(&slot.draining_active),
            )
        };
        let _drain_guard = draining_lock.lock().await;
        draining_active.store(true, Ordering::SeqCst);
        let _active_guard = AtomicFlagGuard(draining_active);

        let mut report = DrainReport::default();
        let mut blocked = BTreeSet::new();
        let mut rebuild_counts: BTreeMap<String, u32> = BTreeMap::new();
        let mut deferred_retry_ms: Option<u64> = None;
        let mut active_client: Option<Arc<ClientTransport>> = None;

        loop {
            let step = {
                let guard = self.hosts.read().unwrap();
                let Some(slot) = guard.get(host_id) else {
                    break;
                };
                if !slot.saved.enabled
                    || slot.updating
                    || is_halted_connection_state(&slot.connection)
                {
                    break;
                }
                let Some(client) = slot.client.clone() else {
                    break;
                };
                let client_gen = slot.conn_gen;
                active_client = Some(Arc::clone(&client));
                let mut outbox = slot.outbox.lock().unwrap();
                let action = prepare_next_step(
                    &mut outbox,
                    &slot.cached.snapshot,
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
                        was_retry_same_params,
                    } => Some((
                        client,
                        client_gen,
                        mutation_id,
                        method,
                        sent_params,
                        was_retry_same_params,
                    )),
                }
            };

            let Some((client, client_gen, mutation_id, method, sent_params, was_retry_same_params)) =
                step
            else {
                break;
            };

            let allow_rebuild = rebuild_counts.get(&mutation_id).copied().unwrap_or(0)
                < MAX_REVISION_REBUILDS_PER_DRAIN;
            let is_global_env_sync = method == "env.global.sync";
            let (payload, sync_fingerprint) = if is_global_env_sync {
                if let Some(provider) = &self.global_env_provider {
                    match provider.build_sync_payload() {
                        Ok((wire_params, fp)) => (Ok(wire_params), fp),
                        Err(e) => (Err(e), None),
                    }
                } else {
                    (Ok(sent_params), None)
                }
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
                save_global_env_sync_fingerprint_with_durability(
                    &self.config.data_dir,
                    host_id,
                    sync_fingerprint.as_deref(),
                    self.fs_durability,
                );
            }
            enum RefreshedErrorState {
                Unchanged {
                    marker: Value,
                    state_hash: Option<String>,
                    server_id: Option<String>,
                    home: Option<String>,
                    notice: Option<Option<String>>,
                },
                Full {
                    marker: Value,
                    snapshot: Box<Snapshot>,
                    state_hash: Option<String>,
                },
            }

            let (is_conn_err, is_transient_storage, is_transient_busy, refreshed) = match &result {
                Ok(_) => (false, false, false, None),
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
                        let cached_hash = {
                            let guard = self.hosts.read().unwrap();
                            guard.get(host_id).and_then(|s| {
                                (s.cached.saved_at > 0)
                                    .then(|| s.cached.state_hash.clone())
                                    .flatten()
                            })
                        };
                        let if_none_match = cached_hash.as_deref().unwrap_or("*");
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
                    (conn, transient_storage, transient_busy, snap)
                }
            };

            enum DrainStepOutcome {
                Finish(FinishOutcome),
                DeferredTransient { delay_ms: u64, stop_pass: bool },
            }

            let outcome = {
                let mut guard = self.hosts.write().unwrap();
                let Some(slot) = guard.get_mut(host_id) else {
                    break;
                };
                let mut outbox = slot.outbox.lock().unwrap();
                if (is_transient_storage || is_transient_busy) && !is_conn_err {
                    let err_msg = result
                        .as_ref()
                        .err()
                        .map(|e| format!("{e:#}"))
                        .unwrap_or_default();
                    if let Some(pos) = outbox.ops.iter().position(|m| m.id == mutation_id) {
                        let block_key = outbox.ops[pos].block_key();
                        outbox.ops[pos].state = MutationState::Queued;
                        outbox.ops[pos].retry_same_params = !err_msg.contains("revision_conflict")
                            && !(outbox.ops[pos].kind == MutationKind::MoveCard
                                && is_drop_target_changed_error(&err_msg));
                        let attempts = outbox.ops[pos].attempts;
                        let _ = outbox.save();
                        blocked.insert(block_key);
                        report.deferred += 1;
                        DrainStepOutcome::DeferredTransient {
                            delay_ms: transient_storage_retry_delay_ms(attempts),
                            stop_pass: is_transient_storage,
                        }
                    } else {
                        DrainStepOutcome::Finish(FinishOutcome::Continue)
                    }
                } else {
                    let mut snap = slot.cached.snapshot.clone();
                    let mut refreshed_marker_to_apply: Option<Value> = None;
                    let mut refreshed_hash_to_apply: Option<Option<String>> = None;
                    let mut refreshed_new_instance = false;
                    let refreshed_for_step = match refreshed {
                        Some(RefreshedErrorState::Unchanged {
                            marker,
                            state_hash,
                            server_id,
                            home,
                            notice,
                        }) => {
                            if let Some(sid) = server_id {
                                slot.saved.server_id = Some(sid);
                            }
                            if let Some(h) = home {
                                slot.home = h;
                            }
                            let stale = is_stale_snapshot_cursor(
                                &slot.last_marker["revision"],
                                &slot.cached.snapshot,
                                &marker["revision"],
                                None,
                            );
                            if !stale {
                                if let Some(h) = state_hash {
                                    slot.cached.state_hash = Some(h);
                                }
                                if let Some(n) = notice {
                                    slot.notice = n;
                                }
                                if !marker["revision"].is_null() {
                                    slot.last_marker = marker.clone();
                                    slot.last_runtime_marker = marker;
                                }
                            }
                            Some(slot.cached.snapshot.clone())
                        }
                        Some(RefreshedErrorState::Full {
                            marker: refreshed_marker,
                            snapshot: refreshed_snap,
                            state_hash: refreshed_hash,
                        }) => {
                            let stale = is_stale_snapshot_cursor(
                                &slot.last_marker["revision"],
                                &slot.cached.snapshot,
                                &refreshed_marker["revision"],
                                Some(&refreshed_snap),
                            );
                            if stale {
                                Some(slot.cached.snapshot.clone())
                            } else {
                                refreshed_new_instance = cursor_changed_instance(
                                    &slot.last_marker["revision"],
                                    &refreshed_marker["revision"],
                                );
                                refreshed_marker_to_apply = Some(refreshed_marker);
                                refreshed_hash_to_apply = Some(refreshed_hash);
                                Some(*refreshed_snap)
                            }
                        }
                        None => None,
                    };
                    let outcome = finish_step(
                        &mut outbox,
                        &mut snap,
                        &mutation_id,
                        result,
                        was_retry_same_params,
                        is_conn_err,
                        refreshed_for_step,
                        allow_rebuild,
                        &mut blocked,
                        &mut report,
                    );
                    let _ = outbox.save();
                    if is_global_env_sync && sync_succeeded {
                        slot.global_env_synced_fingerprint = sync_fingerprint.clone();
                    }
                    if !refreshed_new_instance {
                        preserve_monotonic_card_revisions(&slot.cached.snapshot, &mut snap);
                    }
                    snap.register_host_entities(host_id);
                    slot.cached.snapshot = snap;
                    slot.cache_gen = slot.cache_gen.wrapping_add(1);
                    if let Some(marker) = refreshed_marker_to_apply {
                        if !marker["revision"].is_null() {
                            slot.last_marker = marker.clone();
                            slot.last_runtime_marker = marker;
                        }
                        if let Some(hash) = refreshed_hash_to_apply {
                            slot.cached.state_hash = hash;
                        }
                    } else if sync_succeeded {
                        slot.local_cache_gen = slot.local_cache_gen.wrapping_add(1);
                        slot.cached.state_hash = None;
                    }
                    slot.cached.saved_at = self.now_ms();
                    save_cache_with_durability(
                        &self.config.data_dir,
                        host_id,
                        &slot.cached,
                        self.fs_durability,
                    );
                    DrainStepOutcome::Finish(outcome)
                }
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
                DrainStepOutcome::Finish(FinishOutcome::Continue) => {}
                DrainStepOutcome::Finish(FinishOutcome::RetryImmediate) => {
                    *rebuild_counts.entry(mutation_id).or_insert(0) += 1;
                }
                DrainStepOutcome::Finish(FinishOutcome::Deferred) => {
                    deferred_retry_ms = Some(deferred_retry_ms.map_or(100, |prev| prev.max(100)));
                }
                DrainStepOutcome::DeferredTransient {
                    delay_ms,
                    stop_pass,
                } => {
                    deferred_retry_ms =
                        Some(deferred_retry_ms.map_or(delay_ms, |prev| prev.max(delay_ms)));
                    if stop_pass {
                        break;
                    }
                }
                DrainStepOutcome::Finish(FinishOutcome::StopConnection) => {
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
        if let Some(delay_ms) = deferred_retry_ms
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

    async fn sync_one_host_once(&self, host_id: &str) -> Result<()> {
        let now_ms = self.now_ms();
        let existing = {
            let guard = self.hosts.read().unwrap();
            let Some(slot) = guard.get(host_id) else {
                return Ok(());
            };
            if !slot.saved.enabled || slot.updating || is_halted_connection_state(&slot.connection)
            {
                return Ok(());
            }
            if slot.client.is_none() && now_ms < slot.next_retry_at {
                return Ok(());
            }
            slot.client.clone().map(|c| (c, slot.conn_gen))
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

async fn local_push_supervisor(
    weak_client: Weak<MultiHostClient>,
    local_host: Arc<dyn LocalHostDriver>,
    wake_notify: Arc<Notify>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut last = Value::Null;
    let mut woken_by_foreground = false;
    loop {
        if *shutdown_rx.borrow() || weak_client.strong_count() == 0 {
            return;
        }
        let transport_res = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => return,
            res = local_host.connect_push_transport() => res,
        };
        let transport = match transport_res {
            Ok(t) => t,
            Err(_) => {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => return,
                    _ = wake_notify.notified() => {
                        woken_by_foreground = true;
                        continue;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
                }
            }
        };
        let open_res = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => return,
            res = open_async_subscribe(&transport, &last["revision"], SUBSCRIBE_TOPICS, None) => res,
        };
        let (mut stream, handshake) = match open_res {
            Ok(v) => v,
            Err(_) => {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => return,
                    _ = wake_notify.notified() => {
                        woken_by_foreground = true;
                        continue;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
                }
            }
        };
        let force_resync = std::mem::take(&mut woken_by_foreground);
        if !handshake.marker["revision"].is_null() {
            last = handshake.marker;
        }
        if handshake.changed || force_resync {
            if let Some(rc) = weak_client.upgrade() {
                rc.emit_host(
                    "local",
                    AppEvent::Changed {
                        topic: "resync",
                        card_id: None,
                    },
                );
            } else {
                return;
            }
        }

        loop {
            let next = tokio::select! {
                biased;
                _ = shutdown_rx.changed() => return,
                _ = wake_notify.notified() => {
                    woken_by_foreground = true;
                    break;
                }
                res = stream.next_frame() => res,
            };
            let Some(rc) = weak_client.upgrade() else {
                return;
            };
            match next {
                Ok(Some(PushFrame::Heartbeat)) => {}
                Ok(Some(PushFrame::StateChanged {
                    topic,
                    card_id,
                    marker,
                })) => {
                    if !marker["revision"].is_null() {
                        last = marker;
                    }
                    rc.emit_host("local", AppEvent::Changed { topic, card_id });
                }
                Ok(Some(PushFrame::UpdateChanged(state))) => {
                    rc.emit(ClientEvent::UpdateChanged {
                        host_id: "local".into(),
                        state,
                    });
                }
                Ok(Some(PushFrame::UtilitiesChanged(state))) => {
                    rc.emit(ClientEvent::UtilitiesChanged {
                        host_id: "local".into(),
                        state,
                    });
                }
                Ok(Some(PushFrame::UsageChanged(state))) => {
                    rc.emit(ClientEvent::UsageChanged {
                        host_id: "local".into(),
                        state,
                    });
                }
                Ok(Some(PushFrame::HerdrInstall(state))) => {
                    rc.emit(ClientEvent::HerdrInstall {
                        host_id: "local".into(),
                        state,
                    });
                }
                Ok(Some(PushFrame::ChatDelta {
                    seq,
                    thread_id,
                    patch,
                    message,
                })) => {
                    rc.emit(ClientEvent::ChatDelta {
                        host_id: "local".into(),
                        seq,
                        thread_id,
                        patch,
                        message,
                    });
                }
                Ok(Some(PushFrame::OrchestrationDelta {
                    seq,
                    thread_id,
                    swarm_id,
                    run_id,
                    board_head_seq,
                })) => {
                    rc.emit(ClientEvent::OrchestrationDelta {
                        host_id: "local".into(),
                        seq,
                        thread_id,
                        swarm_id,
                        run_id,
                        board_head_seq,
                    });
                }
                Ok(None) | Err(_) => break,
            }
        }
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => return,
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
    }
}

#[derive(Clone, Debug)]
struct PendingRefresh {
    topic: &'static str,
    card_id: Option<String>,
    latest_marker: Value,
    deadline: tokio::time::Instant,
    max_deadline: tokio::time::Instant,
    retry_attempts: u32,
}

impl PendingRefresh {
    fn schedule_push(
        pending: &mut Option<Self>,
        topic: &'static str,
        card_id: Option<String>,
        marker: Value,
        now: tokio::time::Instant,
    ) {
        let rev_present = !marker["revision"].is_null();
        match pending {
            Some(p) => {
                p.topic = merge_push_topic(p.topic, topic);
                if p.card_id != card_id {
                    p.card_id = None;
                }
                if rev_present {
                    p.latest_marker = marker;
                }
                if p.retry_attempts == 0 {
                    p.deadline = (now + PUSH_DEBOUNCE).min(p.max_deadline);
                }
            }
            None => {
                *pending = Some(Self {
                    topic,
                    card_id,
                    latest_marker: marker,
                    deadline: now + PUSH_DEBOUNCE,
                    max_deadline: now + PUSH_MAX_DEBOUNCE,
                    retry_attempts: 0,
                });
            }
        }
    }

    fn seed_retry(
        topic: &'static str,
        card_id: Option<String>,
        latest_marker: Value,
        err: &anyhow::Error,
        now: tokio::time::Instant,
    ) -> Option<Self> {
        Self {
            topic,
            card_id,
            latest_marker,
            deadline: now,
            max_deadline: now,
            retry_attempts: 0,
        }
        .requeue_after_error(err, now)
    }

    fn requeue_after_error(
        mut self,
        err: &anyhow::Error,
        now: tokio::time::Instant,
    ) -> Option<Self> {
        let next_attempt = self.retry_attempts.saturating_add(1);
        if !is_transient_storage_error(err) && next_attempt > PUSH_REFRESH_MAX_NON_STORAGE_RETRIES {
            return None;
        }
        let delay = Duration::from_millis(push_refresh_retry_delay_ms(next_attempt));
        self.retry_attempts = next_attempt;
        self.deadline = now + delay;
        self.max_deadline = self.deadline;
        Some(self)
    }
}

async fn run_legacy_poll_loop(
    weak_client: &Weak<MultiHostClient>,
    host_id: &str,
    epoch: u64,
    conn_gen: u64,
    transport: &Arc<ClientTransport>,
    notify: &Arc<Notify>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let slot_active = || {
        let Some(rc) = weak_client.upgrade() else {
            return false;
        };
        let guard = rc.hosts.read().unwrap();
        guard.get(host_id).is_some_and(|s| {
            s.saved.enabled
                && !s.updating
                && s.supervisor_epoch == epoch
                && s.conn_gen == conn_gen
                && s.client.is_some()
        })
    };
    while slot_active() {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => { return true; }
            _ = notify.notified() => {}
            _ = tokio::time::sleep(LEGACY_POLL_INTERVAL) => {}
        }
        if !slot_active() {
            break;
        }
        let Some(rc) = weak_client.upgrade() else {
            return true;
        };
        let drained = rc.drain_outbox_async(host_id).await;
        if let Ok(ref rep) = drained {
            if rep.aborted_by_connection {
                break;
            }
            if rep.applied > 0 || rep.conflicts > 0 || rep.failed > 0 {
                continue;
            }
        }
        match rc
            .refresh_host_now_async(host_id, transport, None, None, None)
            .await
        {
            Ok(_) => {}
            Err(err) if is_connection_error(&err) || is_auth_error(&err) => {
                rc.mark_slot_disconnected(
                    host_id,
                    Some(conn_gen),
                    err.to_string(),
                    is_auth_error(&err),
                    false,
                );
                break;
            }
            Err(_) => {}
        }
    }
    false
}

enum PushControlMsg {
    StateChanged {
        topic: &'static str,
        card_id: Option<String>,
        marker: Value,
    },
    FlushReadCache,
    Closed {
        reason: String,
        is_auth: bool,
        heartbeat_timeout: bool,
    },
}

struct PushReaderGuard {
    weak_client: Weak<MultiHostClient>,
    host_id: String,
    conn_gen: u64,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for PushReaderGuard {
    fn drop(&mut self) {
        self.handle.abort();
        if let Some(rc) = self.weak_client.upgrade() {
            let mut guard = rc.hosts.write().unwrap();
            if let Some(slot) = guard.get_mut(&self.host_id)
                && slot.conn_gen == self.conn_gen
            {
                slot.push_stream_active = false;
            }
        }
    }
}

async fn host_supervisor_task(
    weak_client: Weak<MultiHostClient>,
    host_id: String,
    epoch: u64,
    notify: Arc<Notify>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut backoff = Duration::from_millis(250);
    let mut reconnect_attempt: u32 = 0;
    loop {
        if *shutdown_rx.borrow() || weak_client.strong_count() == 0 {
            return;
        }
        let (enabled, epoch_matches, updating, halted, next_retry_at, now_ms, existing) = {
            let Some(rc) = weak_client.upgrade() else {
                return;
            };
            let now_ms = rc.now_ms();
            let guard = rc.hosts.read().unwrap();
            let Some(slot) = guard.get(&host_id) else {
                return;
            };
            (
                slot.saved.enabled,
                slot.supervisor_epoch == epoch,
                slot.updating,
                is_halted_connection_state(&slot.connection),
                slot.next_retry_at,
                now_ms,
                slot.client
                    .clone()
                    .map(|c| (c, slot.conn_gen, slot.last_marker.clone())),
            )
        };
        if !enabled || !epoch_matches {
            return;
        }
        if updating || halted {
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => { return; }
                _ = notify.notified() => {}
            }
            continue;
        }

        let (transport, conn_gen, last_marker) = if let Some(pair) = existing {
            pair
        } else {
            if next_retry_at > now_ms {
                let wait = Duration::from_millis(next_retry_at.saturating_sub(now_ms));
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => { return; }
                    _ = notify.notified() => {}
                    _ = tokio::time::sleep(wait) => {}
                }
                continue;
            }
            let connect_res = {
                let Some(rc) = weak_client.upgrade() else {
                    return;
                };
                rc.mark_slot_dialing(&host_id, epoch);
                match rc.connect_slot_async(&host_id).await {
                    Ok((c, conn_gen)) => {
                        let marker = rc
                            .hosts
                            .read()
                            .unwrap()
                            .get(&host_id)
                            .map(|s| s.last_marker.clone())
                            .unwrap_or(Value::Null);
                        Ok((c, conn_gen, marker))
                    }
                    Err(err) => Err(err),
                }
            };
            match connect_res {
                Ok(triple) => triple,
                Err(err) => {
                    let still_current = weak_client.upgrade().is_some_and(|rc| {
                        rc.hosts
                            .read()
                            .unwrap()
                            .get(&host_id)
                            .is_some_and(|s| s.saved.enabled && s.supervisor_epoch == epoch)
                    });
                    if !still_current {
                        return;
                    }
                    if err.downcast_ref::<ApiMismatchError>().is_some() {
                        if let Some(rc) = weak_client.upgrade() {
                            rc.schedule_host_retry(&host_id, epoch, API_MISMATCH_RETRY_DELAY);
                        }
                        tokio::select! {
                            biased;
                            _ = shutdown_rx.changed() => { return; }
                            _ = notify.notified() => {
                                backoff = Duration::from_millis(250);
                                reconnect_attempt = 0;
                            }
                            _ = tokio::time::sleep(API_MISMATCH_RETRY_DELAY) => {}
                        }
                    } else if is_auth_error(&err)
                        || err.downcast_ref::<HostKeyMismatchError>().is_some()
                    {
                        tokio::select! {
                            biased;
                            _ = shutdown_rx.changed() => { return; }
                            _ = notify.notified() => {}
                        }
                    } else {
                        let wait = jittered_reconnect_backoff(backoff, &host_id, reconnect_attempt);
                        if let Some(rc) = weak_client.upgrade() {
                            rc.schedule_host_retry(&host_id, epoch, wait);
                        }
                        tokio::select! {
                            biased;
                            _ = shutdown_rx.changed() => { return; }
                            _ = notify.notified() => {
                                backoff = Duration::from_millis(250);
                                reconnect_attempt = 0;
                            }
                            _ = tokio::time::sleep(wait) => {
                                backoff = (backoff * 2).min(MAX_BACKOFF);
                                reconnect_attempt = reconnect_attempt.saturating_add(1);
                            }
                        }
                    }
                    continue;
                }
            }
        };

        if let Some(rc) = weak_client.upgrade() {
            let _ = rc.drain_outbox_async(&host_id).await;
        } else {
            return;
        }

        let sub_res = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => return,
            res = open_async_subscribe(
                &transport,
                &last_marker["revision"],
                SUBSCRIBE_TOPICS,
                Some(15_000),
            ) => res,
        };
        let (mut stream, handshake) = match sub_res {
            Ok(res) => {
                backoff = Duration::from_millis(250);
                reconnect_attempt = 0;
                res
            }
            Err(err) if is_unsupported_subscribe_error(&err) => {
                backoff = Duration::from_millis(250);
                reconnect_attempt = 0;
                if run_legacy_poll_loop(
                    &weak_client,
                    &host_id,
                    epoch,
                    conn_gen,
                    &transport,
                    &notify,
                    &mut shutdown_rx,
                )
                .await
                {
                    return;
                }
                continue;
            }
            Err(err) => {
                let auth = is_auth_error(&err);
                if let Some(rc) = weak_client.upgrade() {
                    rc.mark_slot_disconnected(
                        &host_id,
                        Some(conn_gen),
                        err.to_string(),
                        auth,
                        false,
                    );
                } else {
                    return;
                }
                if auth {
                    tokio::select! {
                        biased;
                        _ = shutdown_rx.changed() => { return; }
                        _ = notify.notified() => {
                            backoff = Duration::from_millis(250);
                            reconnect_attempt = 0;
                        }
                    }
                } else {
                    let wait = jittered_reconnect_backoff(backoff, &host_id, reconnect_attempt);
                    if let Some(rc) = weak_client.upgrade() {
                        rc.schedule_host_retry(&host_id, epoch, wait);
                    }
                    tokio::select! {
                        biased;
                        _ = shutdown_rx.changed() => { return; }
                        _ = notify.notified() => {
                            backoff = Duration::from_millis(250);
                            reconnect_attempt = 0;
                        }
                        _ = tokio::time::sleep(wait) => {
                            backoff = (backoff * 2).min(MAX_BACKOFF);
                            reconnect_attempt = reconnect_attempt.saturating_add(1);
                        }
                    }
                }
                continue;
            }
        };

        let hb_timeout_ms = stream.read_timeout().as_millis() as u64;
        if let Some(rc) = weak_client.upgrade() {
            let now_ms = rc.now_ms();
            let reads_on_reconnect = {
                let mut guard = rc.hosts.write().unwrap();
                if let Some(slot) = guard.get_mut(&host_id)
                    && slot.conn_gen == conn_gen
                {
                    slot.push_stream_active = true;
                    slot.last_heartbeat_at = Some(now_ms);
                    slot.subscribe_heartbeat_timeout_ms = hb_timeout_ms;
                    if !handshake.changed
                        && slot.last_marker["revision"].is_null()
                        && !handshake.marker["revision"].is_null()
                    {
                        slot.last_marker = handshake.marker.clone();
                        slot.last_runtime_marker = handshake.marker.clone();
                    }
                    Some(Arc::clone(&slot.reads))
                } else {
                    None
                }
            };
            if let Some(reads) = reads_on_reconnect {
                let _ = reads
                    .lock()
                    .unwrap()
                    .invalidate_active_orchestration_chat_threads();
            }
        } else {
            return;
        }

        // Dedicated push-reader task decoupled from `refresh_host_now_async` and
        // `drain_outbox_async` so `PushFrame::ChatDelta` and heartbeats are NEVER
        // head-of-line blocked behind multi-second WAN RPCs or disk I/O.
        let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<PushControlMsg>();
        let reader_weak = Weak::clone(&weak_client);
        let reader_host_id = host_id.clone();
        let mut reader_shutdown_rx = shutdown_rx.clone();
        let reader_handle = tokio::spawn(async move {
            loop {
                let frame_res = tokio::select! {
                    biased;
                    _ = reader_shutdown_rx.changed() => break,
                    res = stream.next_frame() => res,
                };
                let Some(rc) = reader_weak.upgrade() else {
                    break;
                };
                match frame_res {
                    Ok(Some(PushFrame::Heartbeat)) => {
                        let now_ms = rc.now_ms();
                        let mut guard = rc.hosts.write().unwrap();
                        if let Some(slot) = guard.get_mut(&reader_host_id)
                            && slot.conn_gen == conn_gen
                        {
                            slot.last_synced_at = Some(now_ms);
                            slot.last_heartbeat_at = Some(now_ms);
                        }
                    }
                    Ok(Some(PushFrame::StateChanged {
                        topic,
                        card_id,
                        marker,
                    })) => {
                        let now_ms = rc.now_ms();
                        {
                            let mut guard = rc.hosts.write().unwrap();
                            if let Some(slot) = guard.get_mut(&reader_host_id)
                                && slot.conn_gen == conn_gen
                            {
                                slot.last_heartbeat_at = Some(now_ms);
                            }
                        }
                        if matches!(topic, "bot_commands" | "acp_runtimes") {
                            rc.emit_host(&reader_host_id, AppEvent::Changed { topic, card_id });
                        } else if ctrl_tx
                            .send(PushControlMsg::StateChanged {
                                topic,
                                card_id,
                                marker,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(Some(PushFrame::UpdateChanged(state))) => {
                        rc.emit(ClientEvent::UpdateChanged {
                            host_id: reader_host_id.clone(),
                            state,
                        });
                    }
                    Ok(Some(PushFrame::UtilitiesChanged(state))) => {
                        rc.emit(ClientEvent::UtilitiesChanged {
                            host_id: reader_host_id.clone(),
                            state,
                        });
                    }
                    Ok(Some(PushFrame::UsageChanged(state))) => {
                        rc.emit(ClientEvent::UsageChanged {
                            host_id: reader_host_id.clone(),
                            state,
                        });
                    }
                    Ok(Some(PushFrame::HerdrInstall(state))) => {
                        rc.emit(ClientEvent::HerdrInstall {
                            host_id: reader_host_id.clone(),
                            state,
                        });
                    }
                    Ok(Some(PushFrame::ChatDelta {
                        seq,
                        thread_id,
                        patch,
                        message,
                    })) => {
                        let patch_for_cache = patch.clone();
                        let message_for_cache = message.clone();
                        let tid_for_cache = thread_id.clone();
                        // Emit `ClientEvent::ChatDelta` to UI subscribers IMMEDIATELY BEFORE
                        // touching `ReadCache` (which runs in-memory only with zero disk I/O).
                        rc.emit(ClientEvent::ChatDelta {
                            host_id: reader_host_id.clone(),
                            seq,
                            thread_id,
                            patch,
                            message,
                        });
                        {
                            let now_ms = rc.now_ms();
                            let mut guard = rc.hosts.write().unwrap();
                            if let Some(slot) = guard.get_mut(&reader_host_id)
                                && slot.conn_gen == conn_gen
                            {
                                slot.last_heartbeat_at = Some(now_ms);
                            }
                        }
                        if rc.apply_chat_delta_in_memory_to_read_cache(
                            &reader_host_id,
                            &tid_for_cache,
                            patch_for_cache.as_ref(),
                            message_for_cache.as_ref(),
                        ) {
                            let _ = ctrl_tx.send(PushControlMsg::FlushReadCache);
                        }
                    }
                    Ok(Some(PushFrame::OrchestrationDelta {
                        seq,
                        thread_id,
                        swarm_id,
                        run_id,
                        board_head_seq,
                    })) => {
                        rc.emit(ClientEvent::OrchestrationDelta {
                            host_id: reader_host_id.clone(),
                            seq,
                            thread_id,
                            swarm_id,
                            run_id,
                            board_head_seq,
                        });
                    }
                    Ok(None) => {
                        let _ = ctrl_tx.send(PushControlMsg::Closed {
                            reason: "Server closed push subscription".into(),
                            is_auth: false,
                            heartbeat_timeout: false,
                        });
                        break;
                    }
                    Err(err) => {
                        let heartbeat_timeout = err
                            .downcast_ref::<std::io::Error>()
                            .and_then(std::io::Error::get_ref)
                            .is_some_and(|cause| cause.is::<HeartbeatTimeout>());
                        let _ = ctrl_tx.send(PushControlMsg::Closed {
                            reason: err.to_string(),
                            is_auth: is_auth_error(&err),
                            heartbeat_timeout,
                        });
                        break;
                    }
                }
            }
        });
        let _push_reader_guard = PushReaderGuard {
            weak_client: Weak::clone(&weak_client),
            host_id: host_id.clone(),
            conn_gen,
            handle: reader_handle,
        };

        let mut pending: Option<PendingRefresh> = None;

        if handshake.changed {
            if let Some(rc) = weak_client.upgrade() {
                let drained = rc.drain_outbox_async(&host_id).await;
                if let Ok(ref rep) = drained
                    && rep.aborted_by_connection
                {
                    continue;
                }
                let already_refreshed = drained
                    .as_ref()
                    .is_ok_and(|rep| rep.applied > 0 || rep.conflicts > 0 || rep.failed > 0);
                if !already_refreshed
                    && let Err(err) = rc
                        .refresh_host_now_async(
                            &host_id,
                            &transport,
                            None,
                            None,
                            Some(&handshake.marker),
                        )
                        .await
                {
                    if is_auth_error(&err) {
                        rc.mark_slot_disconnected(
                            &host_id,
                            Some(conn_gen),
                            err.to_string(),
                            true,
                            false,
                        );
                        continue;
                    }
                    if is_connection_error(&err) {
                        rc.mark_slot_disconnected(
                            &host_id,
                            Some(conn_gen),
                            err.to_string(),
                            false,
                            false,
                        );
                        continue;
                    }
                    pending = PendingRefresh::seed_retry(
                        "resync",
                        None,
                        handshake.marker.clone(),
                        &err,
                        tokio::time::Instant::now(),
                    );
                }
            } else {
                return;
            }
        }

        loop {
            {
                let Some(rc) = weak_client.upgrade() else {
                    return;
                };
                let guard = rc.hosts.read().unwrap();
                let still_valid = guard.get(&host_id).is_some_and(|s| {
                    s.saved.enabled
                        && !s.updating
                        && s.supervisor_epoch == epoch
                        && s.conn_gen == conn_gen
                        && s.client.is_some()
                });
                if !still_valid {
                    break;
                }
            }

            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {
                    return;
                }
                ctrl_msg = ctrl_rx.recv() => {
                    let Some(rc) = weak_client.upgrade() else {
                        return;
                    };
                    match ctrl_msg {
                        Some(PushControlMsg::StateChanged { topic, card_id, marker }) => {
                            let rev = &marker["revision"];
                            let same_marker = {
                                let guard = rc.hosts.read().unwrap();
                                guard.get(&host_id).is_some_and(|s| {
                                    topic != "resync"
                                        && (cursor_already_covered_by(
                                            rev,
                                            &s.last_marker["revision"],
                                        ) || (is_runtime_topic(topic)
                                            && cursor_already_covered_by(
                                                rev,
                                                &s.last_runtime_marker["revision"],
                                            )))
                                })
                            };
                            if same_marker {
                                continue;
                            }
                            PendingRefresh::schedule_push(
                                &mut pending,
                                topic,
                                card_id,
                                marker,
                                tokio::time::Instant::now(),
                            );
                        }
                        Some(PushControlMsg::FlushReadCache) => {
                            rc.flush_read_cache(&host_id);
                        }
                        Some(PushControlMsg::Closed {
                            reason,
                            is_auth,
                            heartbeat_timeout,
                        }) => {
                            if heartbeat_timeout
                                && let Some(slot) = rc.hosts.write().unwrap().get_mut(&host_id)
                                && slot.conn_gen == conn_gen
                            {
                                slot.heartbeat_timeouts += 1;
                            }
                            rc.mark_slot_disconnected(
                                &host_id,
                                Some(conn_gen),
                                reason,
                                is_auth,
                                false,
                            );
                            break;
                        }
                        None => {
                            rc.mark_slot_disconnected(
                                &host_id,
                                Some(conn_gen),
                                "Push reader closed unexpectedly".into(),
                                false,
                                false,
                            );
                            break;
                        }
                    }
                }
                _ = notify.notified() => {
                    let Some(rc) = weak_client.upgrade() else {
                        return;
                    };
                    let (still_valid, explicit_refresh) = {
                        let guard = rc.hosts.read().unwrap();
                        guard
                            .get(&host_id)
                            .map(|s| {
                                let valid = s.saved.enabled
                                    && !s.updating
                                    && s.supervisor_epoch == epoch
                                    && s.conn_gen == conn_gen
                                    && s.client.is_some();
                                let refresh = if valid {
                                    s.refresh_requested.swap(false, Ordering::SeqCst)
                                } else {
                                    false
                                };
                                (valid, refresh)
                            })
                            .unwrap_or((false, false))
                    };
                    if !still_valid {
                        break;
                    }
                    // Drain ready outbox ops BEFORE running a full `app.state` refresh so
                    // offline/queued mutations replay without stalling behind an extra WAN RTT.
                    let drained = rc.drain_outbox_async(&host_id).await;
                    if let Ok(ref rep) = drained {
                        if rep.aborted_by_connection {
                            break;
                        }
                        if rep.applied > 0 || rep.conflicts > 0 || rep.failed > 0 {
                            if pending
                                .as_ref()
                                .is_some_and(|p| p.latest_marker["revision"].is_null())
                            {
                                pending = None;
                            }
                            continue;
                        }
                        if !explicit_refresh && rep.deferred > 0 {
                            let skip_refresh = {
                                let guard = rc.hosts.read().unwrap();
                                guard.get(&host_id).is_some_and(|s| {
                                    s.conn_gen == conn_gen
                                        && s.push_stream_active
                                        && !s.refresh_requested.swap(false, Ordering::SeqCst)
                                })
                            };
                            if skip_refresh {
                                continue;
                            }
                        }
                    }
                    match rc
                        .refresh_host_now_async(&host_id, &transport, None, None, None)
                        .await
                    {
                        Ok(_) => {
                            if pending
                                .as_ref()
                                .is_some_and(|p| p.latest_marker["revision"].is_null())
                            {
                                pending = None;
                            }
                        }
                        Err(err) if is_auth_error(&err) => {
                            rc.mark_slot_disconnected(
                                &host_id,
                                Some(conn_gen),
                                err.to_string(),
                                true,
                                false,
                            );
                            break;
                        }
                        Err(err) if is_connection_error(&err) => {
                            rc.mark_slot_disconnected(
                                &host_id,
                                Some(conn_gen),
                                err.to_string(),
                                false,
                                false,
                            );
                            break;
                        }
                        Err(err) => {
                            let now_i = tokio::time::Instant::now();
                            pending = match pending.take() {
                                Some(existing) => existing.requeue_after_error(&err, now_i),
                                None => PendingRefresh::seed_retry(
                                    "application",
                                    None,
                                    Value::Null,
                                    &err,
                                    now_i,
                                ),
                            };
                        }
                    }
                }
                _ = async {
                    match pending.as_ref() {
                        Some(p) => tokio::time::sleep_until(p.deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    let Some(p) = pending.take() else {
                        continue;
                    };
                    let Some(rc) = weak_client.upgrade() else {
                        return;
                    };
                    let (still_active, already_fetched, can_use_runtime) = {
                        let guard = rc.hosts.read().unwrap();
                        let Some(slot) = guard.get(&host_id) else {
                            break;
                        };
                        let active = slot.saved.enabled
                            && !slot.updating
                            && slot.supervisor_epoch == epoch
                            && slot.conn_gen == conn_gen
                            && slot.client.is_some();
                        let rev = &p.latest_marker["revision"];
                        let up_to_date = p.topic != "resync"
                            && (cursor_already_covered_by(rev, &slot.last_marker["revision"])
                                || (is_runtime_topic(p.topic)
                                    && cursor_already_covered_by(
                                        rev,
                                        &slot.last_runtime_marker["revision"],
                                    )));
                        let can_runtime = is_runtime_topic(p.topic) && slot.cached.saved_at > 0;
                        (active, up_to_date, can_runtime)
                    };
                    if !still_active {
                        break;
                    }
                    if already_fetched {
                        continue;
                    }
                    let refresh_res: Result<()> = if can_use_runtime {
                        rc.refresh_host_runtime_async(
                            &host_id,
                            &transport,
                            p.topic,
                            p.card_id.clone(),
                            &p.latest_marker,
                        )
                        .await
                    } else {
                        rc.refresh_host_now_async(
                            &host_id,
                            &transport,
                            Some(p.topic),
                            p.card_id.clone(),
                            Some(&p.latest_marker),
                        )
                        .await
                        .map(|_| ())
                    };
                    if let Err(err) = refresh_res {
                        if is_auth_error(&err) {
                            rc.mark_slot_disconnected(
                                &host_id,
                                Some(conn_gen),
                                err.to_string(),
                                true,
                                false,
                            );
                            break;
                        }
                        if is_connection_error(&err) {
                            rc.mark_slot_disconnected(
                                &host_id,
                                Some(conn_gen),
                                err.to_string(),
                                false,
                                false,
                            );
                            break;
                        }
                        pending = p.requeue_after_error(&err, tokio::time::Instant::now());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_push_topic_preserves_durable_github_and_resync_precedence() {
        assert_eq!(merge_push_topic("terminals", "reclaim"), "reclaim");
        assert_eq!(merge_push_topic("reclaim", "terminals"), "terminals");
        assert_eq!(merge_push_topic("application", "terminals"), "application");
        assert_eq!(merge_push_topic("application", "reclaim"), "application");
        assert_eq!(merge_push_topic("terminals", "application"), "application");
        assert_eq!(merge_push_topic("github", "application"), "github");
        assert_eq!(merge_push_topic("terminals", "github"), "github");
        assert_eq!(merge_push_topic("github", "resync"), "resync");
        assert_eq!(merge_push_topic("resync", "terminals"), "resync");
    }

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

        assert_eq!(transient_storage_retry_delay_ms(0), 100);
        assert_eq!(transient_storage_retry_delay_ms(1), 100);
        assert_eq!(transient_storage_retry_delay_ms(2), 200);
        assert_eq!(transient_storage_retry_delay_ms(3), 400);
        assert_eq!(transient_storage_retry_delay_ms(4), 800);
        assert_eq!(transient_storage_retry_delay_ms(5), 1_600);
        assert_eq!(transient_storage_retry_delay_ms(6), 2_000);
        assert_eq!(transient_storage_retry_delay_ms(u32::MAX), 2_000);
    }

    fn make_test_snapshot_with_card(card_id: &str, title: &str, revision: u64) -> Snapshot {
        use canban_types::Workflow;
        let mut snap = Snapshot::default();
        snap.projects.push(
            serde_json::from_value(json!({
                "id": "p-mono",
                "name": "Mono Project",
                "directory": "/srv/mono",
                "workflow": Workflow::default(),
                "created_at": 1000,
            }))
            .unwrap(),
        );
        snap.cards.push(
            serde_json::from_value(json!({
                "id": card_id,
                "project_id": "p-mono",
                "number": 1,
                "title": title,
                "body": "Body",
                "stage": "backlog",
                "revision": revision,
                "created_at": 1000,
            }))
            .unwrap(),
        );
        snap
    }

    #[test]
    fn snapshot_cursor_monotonicity_and_restart_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let saved = SavedHost {
            id: "remote-mono".into(),
            name: "Mono Host".into(),
            transport: HostTransport::Tcp {
                addr: "127.0.0.1:7680".into(),
                server_pubkey: None,
                tailscale_auth: false,
            },
            ssh_target: None,
            server_id: Some("srv-mono".into()),
            enabled: true,
            added_at: 1000,
        };
        let mut slot = RemoteHostSlot::from_saved(
            saved,
            dir.path(),
            DEFAULT_READ_CACHE_BUDGET,
            FsDurability::Full,
            None,
        );
        assert_eq!(slot.cache_gen, 0);

        // Uninitialized / malformed cursors must never block initial snapshot application.
        let snap_rev1 = make_test_snapshot_with_card("c-1", "Rev 1", 1);
        assert!(!is_stale_snapshot_cursor(
            &Value::Null,
            &slot.cached.snapshot,
            &json!(["srv-mono", "inst-1", 1, 1, 0]),
            Some(&snap_rev1),
        ));
        assert!(!is_stale_snapshot_cursor(
            &json!(["", "inst-1", 99, 99, 0]),
            &snap_rev1,
            &json!(["srv-mono", "inst-1", 1, 1, 0]),
            Some(&snap_rev1),
        ));
        assert!(!is_stale_snapshot_cursor(
            &json!([0, "inst-1", 99, 99, 0]),
            &snap_rev1,
            &json!(["srv-mono", "inst-1", 1, 1, 0]),
            Some(&snap_rev1),
        ));

        // 1. Apply rev 3 (cursor changes=12, state_revision=3).
        let state_rev3 = json!({
            "changed": true,
            "revision": ["srv-mono", "inst-1", 12, 3, 100],
            "github_revision": 0,
            "server_id": "srv-mono",
            "snapshot": make_test_snapshot_with_card("c-1", "Rev 3", 3),
            "config": Config::default(),
            "home": "/srv/mono",
        });
        let probe = json!({
            "server_id": "srv-mono",
            "api_version": 90,
            "version": "test",
            "platform": "macos",
        });
        let out1 = apply_state_to_slot(
            &mut slot,
            dir.path(),
            &state_rev3,
            Some(5),
            Some(&probe),
            None,
            None,
            1001,
            FsDurability::Full,
        );
        assert!(!out1.stale_rejected);
        assert!(!out1.needs_resync);
        assert_eq!(slot.cache_gen, 1);
        assert_eq!(slot.cached.snapshot.cards[0].revision, 3);
        assert_eq!(slot.cached.snapshot.cards[0].title, "Rev 3");
        assert_eq!(
            slot.last_marker["revision"],
            json!(["srv-mono", "inst-1", 12, 3, 100])
        );

        // 2. Out-of-order older cursor on same `(identity, state_instance)` (rev 2, cursor 10/2)
        // must be rejected without mutating snapshot, marker, or cache_gen.
        let state_rev2_stale = json!({
            "changed": true,
            "revision": ["srv-mono", "inst-1", 10, 2, 90],
            "github_revision": 0,
            "server_id": "srv-mono",
            "snapshot": make_test_snapshot_with_card("c-1", "Stale Rev 2", 2),
            "config": Config::default(),
            "home": "/srv/mono",
        });
        let out2 = apply_state_to_slot(
            &mut slot,
            dir.path(),
            &state_rev2_stale,
            Some(4),
            None,
            None,
            None,
            1002,
            FsDurability::Full,
        );
        assert!(out2.stale_rejected);
        assert!(!out2.needs_resync);
        assert_eq!(out2.emitted_topic, None);
        assert_eq!(slot.cache_gen, 1);
        assert_eq!(slot.cached.snapshot.cards[0].revision, 3);
        assert_eq!(slot.cached.snapshot.cards[0].title, "Rev 3");
        assert_eq!(
            slot.last_marker["revision"],
            json!(["srv-mono", "inst-1", 12, 3, 100])
        );

        // 3. Tied cursor (or cursor ahead of stale last_marker) that regresses card revision
        // (e.g., after local write-receipt hydration bumped card to rev 4) must be rejected and
        // request a resync.
        slot.cached.snapshot.cards[0].revision = 4;
        slot.cached.snapshot.cards[0].title = "Hydrated Rev 4".into();
        let state_tied_regressing = json!({
            "changed": true,
            "revision": ["srv-mono", "inst-1", 12, 3, 100],
            "github_revision": 0,
            "server_id": "srv-mono",
            "snapshot": make_test_snapshot_with_card("c-1", "Regressing Rev 3", 3),
            "config": Config::default(),
            "home": "/srv/mono",
        });
        let out3 = apply_state_to_slot(
            &mut slot,
            dir.path(),
            &state_tied_regressing,
            Some(4),
            None,
            None,
            None,
            1003,
            FsDurability::Full,
        );
        assert!(out3.stale_rejected);
        assert!(out3.needs_resync);
        assert_eq!(slot.cached.snapshot.cards[0].revision, 4);
        assert_eq!(slot.cached.snapshot.cards[0].title, "Hydrated Rev 4");

        // 4. Tied cursor with non-regressing card revision (e.g., mock server with static cursor)
        // must still be accepted.
        let state_tied_advancing = json!({
            "changed": true,
            "revision": ["srv-mono", "inst-1", 12, 3, 100],
            "github_revision": 0,
            "server_id": "srv-mono",
            "snapshot": make_test_snapshot_with_card("c-1", "Rev 5", 5),
            "config": Config::default(),
            "home": "/srv/mono",
        });
        let out4 = apply_state_to_slot(
            &mut slot,
            dir.path(),
            &state_tied_advancing,
            Some(4),
            None,
            None,
            None,
            1004,
            FsDurability::Full,
        );
        assert!(!out4.stale_rejected);
        assert_eq!(slot.cache_gen, 2);
        assert_eq!(slot.cached.snapshot.cards[0].revision, 5);

        // 5. Server reboot (`state_instance` changed to `inst-2`, counters reset to 1/1) MUST
        // replace `slot.cached.snapshot` and `slot.last_marker`.
        let state_post_reboot = json!({
            "changed": true,
            "revision": ["srv-mono", "inst-2", 1, 1, 0],
            "github_revision": 0,
            "server_id": "srv-mono",
            "snapshot": make_test_snapshot_with_card("c-1", "Post Reboot", 1),
            "config": Config::default(),
            "home": "/srv/mono",
        });
        let out5 = apply_state_to_slot(
            &mut slot,
            dir.path(),
            &state_post_reboot,
            Some(3),
            None,
            None,
            None,
            1005,
            FsDurability::Full,
        );
        assert!(!out5.stale_rejected);
        assert_eq!(slot.cache_gen, 3);
        assert_eq!(slot.cached.snapshot.cards[0].revision, 1);
        assert_eq!(slot.cached.snapshot.cards[0].title, "Post Reboot");
        assert_eq!(
            slot.last_marker["revision"],
            json!(["srv-mono", "inst-2", 1, 1, 0])
        );

        // 6. `preserve_monotonic_card_revisions` blocks idempotent replay rev regression.
        let current_rev3 = make_test_snapshot_with_card("c-1", "Current Rev 3", 3);
        let mut replay_rev2 = make_test_snapshot_with_card("c-1", "Old Replay Rev 2", 2);
        preserve_monotonic_card_revisions(&current_rev3, &mut replay_rev2);
        assert_eq!(replay_rev2.cards[0].revision, 3);
        assert_eq!(replay_rev2.cards[0].title, "Current Rev 3");
    }

    #[test]
    fn push_refresh_retry_state_machine_and_backoff_bounds() {
        assert_eq!(push_refresh_retry_delay_ms(0), 200);
        assert_eq!(push_refresh_retry_delay_ms(1), 200);
        assert_eq!(push_refresh_retry_delay_ms(2), 400);
        assert_eq!(push_refresh_retry_delay_ms(3), 800);
        assert_eq!(push_refresh_retry_delay_ms(4), 1_600);
        assert_eq!(push_refresh_retry_delay_ms(5), 2_000);
        assert_eq!(push_refresh_retry_delay_ms(u32::MAX), 2_000);

        let t0 = tokio::time::Instant::now();
        let mut pending: Option<PendingRefresh> = None;

        // Initial push schedules debounce at +30ms (max +100ms).
        PendingRefresh::schedule_push(
            &mut pending,
            "application",
            Some("c-1".into()),
            json!({"revision": ["srv", "i1", 2, 2, 0], "github_revision": 0}),
            t0,
        );
        let p = pending.as_ref().unwrap();
        assert_eq!(p.deadline, t0 + PUSH_DEBOUNCE);
        assert_eq!(p.max_deadline, t0 + PUSH_MAX_DEBOUNCE);
        assert_eq!(p.retry_attempts, 0);

        // Transient SQLITE_BUSY re-queues with bounded exponential backoff and keeps retrying
        // past the non-storage retry cap while connected.
        let busy_err =
            anyhow!("injected SQLITE_BUSY fault: Error code 5: The database file is locked");
        let mut cur = pending.take().unwrap();
        let mut now = t0 + PUSH_DEBOUNCE;
        let expected_delays = [
            200, 400, 800, 1_600, 2_000, 2_000, 2_000, 2_000, 2_000, 2_000,
        ];
        for (idx, expected_ms) in expected_delays.iter().enumerate() {
            cur = cur
                .requeue_after_error(&busy_err, now)
                .expect("transient storage error must keep re-scheduling");
            assert_eq!(cur.retry_attempts, (idx + 1) as u32);
            assert_eq!(cur.deadline, now + Duration::from_millis(*expected_ms));
            now = cur.deadline;
        }

        // A newer push frame arriving during backoff merges topic/marker WITHOUT resetting the
        // backoff deadline back to 30ms (prevents busy-spinning during a fault storm).
        let backoff_deadline = cur.deadline;
        let mut backed_off = Some(cur);
        PendingRefresh::schedule_push(
            &mut backed_off,
            "github",
            Some("c-2".into()),
            json!({"revision": ["srv", "i1", 5, 5, 0], "github_revision": 1}),
            now - Duration::from_millis(500),
        );
        let merged = backed_off.unwrap();
        assert_eq!(merged.topic, "github");
        assert_eq!(merged.card_id, None);
        assert_eq!(
            merged.latest_marker["revision"],
            json!(["srv", "i1", 5, 5, 0])
        );
        assert_eq!(merged.deadline, backoff_deadline);

        // Non-storage RPC errors also retry with bounded backoff, then cap cleanly.
        let generic_err = anyhow!("temporary internal rpc error");
        let mut generic = PendingRefresh::seed_retry(
            "application",
            None,
            json!({"revision": ["srv", "i1", 6, 6, 0], "github_revision": 0}),
            &generic_err,
            t0,
        )
        .expect("first retry scheduled");
        assert_eq!(generic.retry_attempts, 1);
        for attempt in 2..=PUSH_REFRESH_MAX_NON_STORAGE_RETRIES {
            let next_now = generic.deadline;
            generic = generic
                .requeue_after_error(&generic_err, next_now)
                .expect("within non-storage retry cap");
            assert_eq!(generic.retry_attempts, attempt);
        }
        let final_now = generic.deadline;
        assert!(
            generic
                .requeue_after_error(&generic_err, final_now)
                .is_none(),
            "non-storage error must cap retries to avoid infinite loops"
        );
    }
}
