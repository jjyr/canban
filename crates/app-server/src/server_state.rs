//! Cohesive, invariant-owning internal sub-owners for [`AppServer`].
//!
//! Each sub-owner encapsulates its own locks, wakeup coordination, and cross-field
//! invariants so subsystem modules operate directly on their owning state instead
//! of reaching across a flat 100+ field server struct.

use super::*;

/// Immutable / injected runtime platform dependencies (clock, ID generator, PTY backend,
/// command runner, filesystem durability, failpoints, and worker execution policy).
pub(crate) struct RuntimePlatform {
    pub(crate) clock: Arc<dyn canban_types::Clock>,
    pub(crate) id_gen: Arc<dyn canban_types::IdGen>,
    pub(crate) pty_backend: Arc<dyn canban_pty::PtyBackend>,
    pub(crate) pty_backend_injected: bool,
    pub(crate) github_transport: Option<Arc<dyn canban_github::HttpTransport>>,
    pub(crate) inline_workers: bool,
    pub(crate) exec_runner: Arc<dyn canban_exec::CommandRunner>,
    pub(crate) fs_durability: canban_context::FsDurability,
    pub(crate) disable_os_watchers: bool,
    pub(crate) script_execution_mode: ScriptExecutionMode,
    pub(crate) failpoints: Option<Arc<canban_types::Failpoints>>,
}

impl RuntimePlatform {
    #[inline]
    pub(crate) fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    #[inline]
    pub(crate) fn next_id(&self) -> String {
        self.id_gen.next_id()
    }

    #[inline]
    pub(crate) fn next_uuid(&self) -> String {
        self.id_gen.next_uuid().hyphenated().to_string()
    }

    #[inline]
    pub(crate) fn fs_sync(&self) -> bool {
        self.fs_durability == canban_context::FsDurability::Full
    }

    /// Evaluates failpoint `name` with zero lock overhead when `self.failpoints` is `None`.
    #[inline]
    pub(crate) fn check_failpoint(&self, name: &str) -> Result<()> {
        canban_types::Failpoints::check_opt(self.failpoints.as_ref(), name)
            .map_err(|msg| anyhow::anyhow!("failpoint[{name}]: {msg}"))
    }

    /// Returns the injected [`IdGen`] for deterministic vault key/nonce derivation under
    /// non-system runners (DST), and `None` in production so `OsRng` remains the default.
    pub(crate) fn vault_id_gen(&self) -> Option<&dyn canban_types::IdGen> {
        if self.exec_runner.is_system() {
            None
        } else {
            Some(self.id_gen.as_ref())
        }
    }

    pub(crate) fn herdr_client(&self, config: Config) -> canban_pty::Client {
        canban_pty::Client::with_backend_and_runner(
            config,
            Some(self.pty_backend.clone()),
            self.exec_runner.clone(),
        )
    }
}

/// Mutable DST / test instrumentation hooks, overrides, and RPC counters.
pub(crate) struct SimHooks {
    disable_app_subscribe: AtomicBool,
    app_state_calls: AtomicU64,
    runtime_state_calls: AtomicU64,
    subscribe_rejections: AtomicU64,
    pub(crate) tcp_probe_override: Mutex<Option<TcpProbeOverride>>,
    pub(crate) on_batch_tests_hook: Mutex<Option<BatchTestsHook>>,
    pub(crate) peer_forwarder: Mutex<Option<PeerForwarder>>,
    desktop_api_override: Mutex<Option<u32>>,
    pub(crate) sim_abrupt_crash: Arc<AtomicBool>,
}

impl SimHooks {
    pub(crate) fn new(desktop_api_override: Option<u32>) -> Self {
        Self {
            disable_app_subscribe: AtomicBool::new(false),
            app_state_calls: AtomicU64::new(0),
            runtime_state_calls: AtomicU64::new(0),
            subscribe_rejections: AtomicU64::new(0),
            tcp_probe_override: Mutex::new(None),
            on_batch_tests_hook: Mutex::new(None),
            peer_forwarder: Mutex::new(None),
            desktop_api_override: Mutex::new(desktop_api_override),
            sim_abrupt_crash: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn set_disable_app_subscribe(&self, disabled: bool) {
        self.disable_app_subscribe.store(disabled, Ordering::SeqCst);
    }

    pub(crate) fn reject_subscribe_if_disabled(&self) -> bool {
        if self.disable_app_subscribe.load(Ordering::SeqCst) {
            self.subscribe_rejections.fetch_add(1, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    pub(crate) fn record_app_state_call(&self) {
        self.app_state_calls.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn app_state_call_count(&self) -> u64 {
        self.app_state_calls.load(Ordering::SeqCst)
    }

    pub(crate) fn record_runtime_state_call(&self) {
        self.runtime_state_calls.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn runtime_state_call_count(&self) -> u64 {
        self.runtime_state_calls.load(Ordering::SeqCst)
    }

    pub(crate) fn subscribe_rejection_count(&self) -> u64 {
        self.subscribe_rejections.load(Ordering::SeqCst)
    }

    pub(crate) fn api_version(&self) -> u32 {
        self.desktop_api_override
            .lock()
            .unwrap()
            .unwrap_or(API_VERSION)
    }

    pub(crate) fn set_desktop_api_override(&self, api: Option<u32>) {
        *self.desktop_api_override.lock().unwrap() = api;
    }
}

/// GitHub auth, CLI cache, sync scheduling, background job queue, revision counter,
/// notification/probe caches, and exclusive action gate.
pub(crate) struct GithubSyncState {
    pub(crate) auth: Arc<canban_github::auth::Service>,
    pub(crate) cli: Arc<canban_github::cli::Service>,
    pub(crate) sync_due: AtomicBool,
    pub(crate) sync_notify: Arc<tokio::sync::Notify>,
    pub(crate) jobs: Mutex<github::worker::Jobs>,
    pub(crate) job_notify: Arc<tokio::sync::Notify>,
    pub(crate) revision: Arc<AtomicU64>,
    pub(crate) queries: Mutex<std::collections::BTreeMap<String, Value>>,
    pub(crate) notif_pr_updated: Mutex<Option<std::collections::BTreeMap<(String, u64), String>>>,
    pub(crate) focused_project: Mutex<Option<(String, bool, u64)>>,
    pub(crate) branch_pr_probes: Mutex<std::collections::BTreeMap<(String, String), u64>>,
    action_gate: (Mutex<bool>, std::sync::Condvar),
}

impl GithubSyncState {
    pub(crate) fn new(home: &Path, clock: Arc<dyn canban_types::Clock>) -> Self {
        let queries = std::fs::read(home.join("cache/github/queries.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self {
            cli: Arc::new(canban_github::cli::Service::new_with_clock(
                home.join("cache/github/gh"),
                clock.clone(),
            )),
            auth: Arc::new(canban_github::auth::Service::new_with_clock(
                home.to_path_buf(),
                clock,
            )),
            sync_due: AtomicBool::new(true),
            sync_notify: Arc::new(tokio::sync::Notify::new()),
            jobs: Mutex::new(Default::default()),
            job_notify: Arc::new(tokio::sync::Notify::new()),
            revision: Arc::new(AtomicU64::new(0)),
            queries: Mutex::new(queries),
            notif_pr_updated: Mutex::new(None),
            focused_project: Mutex::new(None),
            branch_pr_probes: Mutex::new(std::collections::BTreeMap::new()),
            action_gate: (Mutex::new(false), std::sync::Condvar::new()),
        }
    }

    /// Marks GitHub sync due and wakes the background poller atomically.
    pub(crate) fn trigger_sync(&self) {
        self.sync_due.store(true, Ordering::SeqCst);
        self.sync_notify.notify_one();
    }

    pub(crate) fn notify_shutdown(&self) {
        self.job_notify.notify_waiters();
        self.sync_notify.notify_waiters();
    }

    pub(crate) fn bump_revision(&self) -> u64 {
        self.revision.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    pub(crate) fn acquire_action_gate(
        &self,
        clock: &dyn canban_types::Clock,
        timeout: Duration,
    ) -> Result<GithubActionGateGuard<'_>> {
        let timeout_ms = if timeout.is_zero() {
            0
        } else {
            u64::try_from(timeout.as_millis())
                .unwrap_or(u64::MAX)
                .max(1)
        };
        let deadline_ms = clock.now_ms().saturating_add(timeout_ms);
        let mut busy = self.action_gate.0.lock().unwrap();
        while *busy {
            let remaining_ms = deadline_ms.saturating_sub(clock.now_ms());
            if remaining_ms == 0 {
                bail!("Another GitHub action is pending (timed out waiting for lock)");
            }
            let (next_busy, wait_res) = self
                .action_gate
                .1
                .wait_timeout(busy, Duration::from_millis(remaining_ms))
                .unwrap();
            busy = next_busy;
            if wait_res.timed_out() && *busy {
                bail!("Another GitHub action is pending (timed out waiting for lock)");
            }
        }
        *busy = true;
        Ok(GithubActionGateGuard {
            gate: &self.action_gate,
        })
    }
}

/// Server cryptographic identity, Noise transport keypair, paired device & Tailscale auth
/// registries, revocation bus, web pairing/presence/gateway/push state, and TCP listeners.
pub(crate) struct TransportAuthState {
    pub(crate) identity: String,
    server_keypair: Arc<canban_transport::NoiseKeypair>,
    noise_rng: Arc<dyn canban_transport::NoiseRngFactory>,
    pub(crate) device_store: Arc<auth::AuthorizedDeviceStore>,
    pub(crate) pairing_codes: Arc<auth::PairingCodeStore>,
    pub(crate) web_pairing: web::WebPairingStore,
    pub(crate) web_presence: web::WebPresenceStore,
    pub(crate) web_gateway_controller: Mutex<Option<Arc<dyn web::WebGatewayController>>>,
    pub(crate) web_push_transport: Mutex<Arc<dyn web_push::WebPushTransport>>,
    pub(crate) vapid_keys: Mutex<Option<Arc<web_push::VapidKeys>>>,
    device_revocations: canban_transport::RevocationBus,
    tailscale_devices: Arc<canban_transport::TailscaleSessionRegistry>,
    pub(crate) tailscale_verifier_override:
        Mutex<Option<Arc<dyn canban_transport::TailscalePeerVerifier>>>,
    pub(crate) bound_tcp: Mutex<Vec<String>>,
    tcp_listener_stop: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    pub(crate) active_tcp_connections: Arc<AtomicUsize>,
}

impl TransportAuthState {
    pub(crate) fn open(
        home: &Path,
        identity: String,
        platform: &RuntimePlatform,
        noise_rng: Option<Arc<dyn canban_transport::NoiseRngFactory>>,
        tailscale_verifier: Option<Arc<dyn canban_transport::TailscalePeerVerifier>>,
    ) -> Result<Self> {
        let fs_sync = platform.fs_sync();
        let noise_rng = noise_rng.unwrap_or_else(canban_transport::system_noise_rng);
        let server_keypair = Arc::new(canban_transport::load_or_create_server_keypair(
            home,
            fs_sync,
            noise_rng.as_ref(),
        )?);
        let device_store = Arc::new(
            auth::AuthorizedDeviceStore::open_with_clock(home, platform.clock.clone())
                .with_id_gen(platform.id_gen.clone())
                .with_fs_sync(fs_sync),
        );
        let pairing_codes = Arc::new(
            auth::PairingCodeStore::open_with_clock(home, platform.clock.clone())
                .with_id_gen(platform.id_gen.clone())
                .with_fs_sync(fs_sync),
        );
        let device_revocations = canban_transport::RevocationBus::new();
        let tailscale_devices = Arc::new(
            canban_transport::TailscaleSessionRegistry::new_with_clock(platform.clock.clone()),
        );
        Ok(Self {
            identity,
            server_keypair,
            noise_rng,
            device_store,
            pairing_codes,
            web_pairing: web::WebPairingStore::default(),
            web_presence: web::WebPresenceStore::default(),
            web_gateway_controller: Mutex::new(None),
            web_push_transport: Mutex::new(Arc::new(web_push::UreqWebPushTransport::default())),
            vapid_keys: Mutex::new(None),
            device_revocations,
            tailscale_devices,
            tailscale_verifier_override: Mutex::new(tailscale_verifier),
            bound_tcp: Mutex::new(Vec::new()),
            tcp_listener_stop: Mutex::new(None),
            active_tcp_connections: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// Revokes `device_id` persistently and broadcasts live stream eviction atomically.
    pub(crate) fn revoke_device(&self, device_id: &str) -> Result<bool> {
        let removed = self.device_store.revoke(device_id)?;
        self.device_revocations.revoke(device_id);
        Ok(removed)
    }

    /// Merges paired Noise devices and active Tailscale peer sessions in canonical order.
    pub(crate) fn paired_devices(&self) -> Vec<PairedDevice> {
        let mut items = self.device_store.list();
        items.extend(self.tailscale_devices.list());
        items.sort_by(|a, b| {
            let ka = a.last_seen_at.unwrap_or(a.created_at);
            let kb = b.last_seen_at.unwrap_or(b.created_at);
            kb.cmp(&ka).then_with(|| a.name.cmp(&b.name))
        });
        items
    }

    pub(crate) fn server_pubkey(&self) -> String {
        self.server_keypair.public_b64()
    }

    pub(crate) fn server_pubkey_fingerprint(&self) -> String {
        self.server_keypair.fingerprint()
    }

    /// Installs newly bound TCP listener stop channel and address list atomically.
    pub(crate) fn install_tcp_listeners(
        &self,
        stop_tx: tokio::sync::watch::Sender<bool>,
        addrs: Vec<String>,
    ) {
        *self.tcp_listener_stop.lock().unwrap() = Some(stop_tx);
        *self.bound_tcp.lock().unwrap() = addrs;
    }

    /// Signals any active TCP listeners to stop and returns whether one was running.
    pub(crate) fn stop_tcp_listeners(&self) -> bool {
        if let Some(tx) = self.tcp_listener_stop.lock().unwrap().take() {
            let _ = tx.send(true);
            true
        } else {
            false
        }
    }

    pub(crate) fn build_transport_config(
        &self,
        home: PathBuf,
        api_version: u32,
        tailscale_verifier: Option<Arc<dyn canban_transport::TailscalePeerVerifier>>,
    ) -> Arc<canban_transport::ServerTransportConfig> {
        Arc::new(canban_transport::ServerTransportConfig {
            home,
            server_id: self.identity.clone(),
            api_version,
            server_keypair: self.server_keypair.clone(),
            noise_rng: self.noise_rng.clone(),
            device_store: self.device_store.clone(),
            pairing_codes: self.pairing_codes.clone(),
            revocations: self.device_revocations.clone(),
            active_tcp_connections: self.active_tcp_connections.clone(),
            tailscale_verifier,
            tailscale_devices: self.tailscale_devices.clone(),
        })
    }
}

/// Lifecycle stop coordination, Tokio runtime handle, observer flag, and worker wakeup channels.
pub(crate) struct WorkerCoordination {
    stop: AtomicBool,
    stop_tx: tokio::sync::watch::Sender<bool>,
    stop_cond: (Mutex<bool>, std::sync::Condvar),
    pub(crate) runtime_handle: Mutex<Option<tokio::runtime::Handle>>,
    pub(crate) observer_running: AtomicBool,
    pub(crate) herdr_wake: AtomicBool,
    pub(crate) herdr_notify: Arc<tokio::sync::Notify>,
    pub(crate) check_slots: Mutex<bool>,
    pub(crate) check_signal: std::sync::Condvar,
    pub(crate) runtime_wake: Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub(crate) delivery_wake: Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub(crate) script_wake: Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub(crate) active_parallel_branches:
        Mutex<std::collections::BTreeMap<String, crate::workflow_parallel::ActiveParallelBranch>>,
}

impl WorkerCoordination {
    pub(crate) fn new() -> Self {
        let (stop_tx, _) = tokio::sync::watch::channel(false);
        Self {
            stop: AtomicBool::new(false),
            stop_tx,
            stop_cond: (Mutex::new(false), std::sync::Condvar::new()),
            runtime_handle: Mutex::new(None),
            observer_running: AtomicBool::new(false),
            herdr_wake: AtomicBool::new(false),
            herdr_notify: Arc::new(tokio::sync::Notify::new()),
            check_slots: Mutex::new(false),
            check_signal: std::sync::Condvar::new(),
            runtime_wake: Mutex::new(None),
            delivery_wake: Mutex::new(None),
            script_wake: Mutex::new(None),
            active_parallel_branches: Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    pub(crate) fn begin_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    pub(crate) fn trigger_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.stop_tx.send(true);
        {
            let mut stopped = self.stop_cond.0.lock().unwrap();
            *stopped = true;
            self.stop_cond.1.notify_all();
        }
        self.wake_runtime();
        self.wake_delivery();
        self.wake_scripts();
        self.herdr_notify.notify_waiters();
    }

    pub(crate) fn wait_stopped(&self) {
        let mut guard = self.stop_cond.0.lock().unwrap();
        while !*guard {
            guard = self.stop_cond.1.wait(guard).unwrap();
        }
    }

    pub(crate) fn stop_receiver(&self) -> tokio::sync::watch::Receiver<bool> {
        self.stop_tx.subscribe()
    }

    /// Detaches runtime handle and worker notifiers atomically during server teardown.
    pub(crate) fn clear_runtime_handles(&self) {
        *self.runtime_handle.lock().unwrap() = None;
        *self.runtime_wake.lock().unwrap() = None;
        *self.delivery_wake.lock().unwrap() = None;
        *self.script_wake.lock().unwrap() = None;
    }

    pub(crate) fn wake_herdr(&self) {
        self.herdr_wake.store(true, Ordering::SeqCst);
        self.herdr_notify.notify_one();
    }

    pub(crate) fn wake_runtime(&self) {
        if let Some(notify) = self.runtime_wake.lock().unwrap().as_ref() {
            notify.notify_one();
        }
    }

    pub(crate) fn wake_delivery(&self) {
        if let Some(notify) = self.delivery_wake.lock().unwrap().as_ref() {
            notify.notify_one();
        }
    }

    pub(crate) fn wake_scripts(&self) {
        if let Some(notify) = self.script_wake.lock().unwrap().as_ref() {
            notify.notify_one();
        }
    }
}

/// Directory context queue, filesystem watcher handle, and wakeup notifier.
pub(crate) struct ContextSyncState {
    pub(crate) queue: Mutex<directory::ContextQueue>,
    pub(crate) watcher: Mutex<Option<notify::RecommendedWatcher>>,
    pub(crate) notify: Arc<tokio::sync::Notify>,
}

impl ContextSyncState {
    pub(crate) fn new() -> Self {
        Self {
            queue: Mutex::new(Default::default()),
            watcher: Mutex::new(None),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

/// Multi-platform external channel runtime state, transport factory, and poll wakeup.
pub(crate) struct ChannelSubsystem {
    pub(crate) transport_factory: Arc<dyn channels::ChannelTransportFactory>,
    pub(crate) poll_notify: Arc<tokio::sync::Notify>,
    pub(crate) runtime: Mutex<channels::ChannelRuntimeState>,
}

impl ChannelSubsystem {
    pub(crate) fn new(transport_factory: Arc<dyn channels::ChannelTransportFactory>) -> Self {
        Self {
            transport_factory,
            poll_notify: Arc::new(tokio::sync::Notify::new()),
            runtime: Mutex::new(channels::ChannelRuntimeState::default()),
        }
    }
}

/// Cached model-discovery probe outputs (AGY model list + TTL-indexed runtime probe cache).
pub(crate) struct ModelProbeState {
    pub(crate) probed_agy_models: Mutex<Vec<canban_runtimes::ModelOption>>,
    pub(crate) cache:
        Mutex<std::collections::BTreeMap<String, (u64, Vec<canban_runtimes::ModelOption>)>>,
}

impl ModelProbeState {
    pub(crate) fn new() -> Self {
        Self {
            probed_agy_models: Mutex::new(Vec::new()),
            cache: Mutex::new(std::collections::BTreeMap::new()),
        }
    }
}
