//! Core `turmoil`-backed Deterministic Simulation World (`SimWorld`).
//!
//! Runs 1..N real [`AppServer`] nodes (each with real SQLite, Workflow Engine, Scheduler,
//! Notifications, GitHub sync, and Herdr observation in `inline_workers` mode) and 1..M real
//! [`canban_client::MultiHostClient`] nodes (`"ui-client"` plus optional extra clients) inside
//! a single-threaded `turmoil::Sim` stepped deterministically via `sim.step()`.
//!
//! Partitioned by private information ownership:
//! - [`mod.rs`](self): core `SimWorld` composition, virtual clock stepper, server/client host
//!   bootstrapping, `SimTailscaleVerifier`, and retained unit tests.
//! - [`local_driver`]: framed local TCP transport (`SIM_LOCAL_FRAMED_PORT`), `SimLocalHostDriver`,
//!   `SimClientLocalDispatcher`, and `ClientCallHandle`.
//! - [`web`]: WebUI HTTP/1.1 wire client, keep-alive pool, Axum `turmoil` listener, `WebWireLog`,
//!   and WebUI pairing / RPC helpers.
//! - [`rpc`]: `SimTelemetryState`, coverage & wire-dedup accounting, and client/server RPC +
//!   merged-state operations.
//! - [`faults`]: `SimFaultState`, network partition/hold/drop injection, crash/bounce/reboot
//!   lifecycles, natural quiescence, and heal-and-quiesce recovery.

mod faults;
mod local_driver;
mod rpc;
mod web;

pub use crate::acp_fake::AcpDiskSessionSurvival;
pub use canban_app_server::{FsDurability, ScriptExecutionMode};
pub use canban_storage::{StorageFaultInjector, StorageFaultKind};
pub use faults::RebootHostOptions;
pub use local_driver::{ClientCallHandle, SimClientLocalDispatcher};
pub(crate) use web::ConnectInfoMakeService;
pub use web::{
    SimHttpKeepAlivePool, SimHttpRequest, SimHttpResponse, SimWebRouterGuard, WebHttpWireCall,
    WebWireLog, WebWsWireFrame, extract_session_cookie_token,
};

use self::{
    faults::SimFaultState,
    local_driver::{
        ClientCommand, FramedLocalState, SimLocalHostDriver, connect_local_transport,
        run_framed_local_watcher,
    },
    rpc::SimTelemetryState,
    web::{SimWebClientState, TurmoilAxumListener, WebClientCommand},
};
use crate::{
    acp_fake::SimAcpTransport,
    channel_fake::SimChannelTransport,
    clock::TurmoilClock,
    exec::SimExec,
    github::{SimGitHub, SimGitHubHost},
    herdr::SimHerdr,
    net::{FaultyTurmoilConnector, StreamFaultPolicy, serve_turmoil_listener_with_faults},
    trace::EventTrace,
    web_push_fake::SimWebPushTransport,
    wire_telemetry::WireChannel,
};
use anyhow::{Context, Result, anyhow, bail};
use canban_app_server::{AppServer, ServerRuntimeEnv, hosts::DesktopGlobalEnvProvider};
use canban_client::{
    ClientCapabilities, ClientEvent, ConnectFuture, HostConnector, InlineHostsFileStore,
    LocalHostDriver, MultiHostClient, MultiHostClientOptions, RemoteClientConfig,
};
use canban_transport::{
    DeterministicNoiseRng, NoiseKeypair, TailscalePeerIdentity, TailscalePeerVerifier,
    load_or_create_client_keypair,
};
use canban_types::{Config, FailpointEvent, Failpoints, HostTransport, SavedHost};
use rand::{SeedableRng, rngs::StdRng};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio::sync::mpsc;

pub const SIM_PORT: u16 = 7680;
/// Simulated local framed JSON-RPC port serving [`AppServer::serve_local_stream`] over `turmoil::net`
/// when [`SimWorldConfig::framed_local_transport`] is enabled.
pub const SIM_LOCAL_FRAMED_PORT: u16 = SIM_PORT + 1;
/// Simulated WebUI HTTP/WebSocket gateway port serving real [`canban_web::router`] over `turmoil::net`.
pub const SIM_WEB_PORT: u16 = SIM_PORT + 2;
pub const PRIMARY_CLIENT: &str = "ui-client";
/// Dedicated simulated browser / WebUI client host inside `turmoil` (separate from all servers
/// and `"ui-client"`), so every WebUI HTTP & WebSocket connection traverses cross-host `turmoil` TCP.
pub const WEB_CLIENT_HOST: &str = "web-client";
const MAX_BUFFERED_CLIENT_EVENTS: usize = 2_048;

/// Private virtual-clock stepping and periodic Herdr heartbeat sub-owner on [`SimWorld`].
///
/// Encapsulates virtual step accounting, shared elapsed-ms atomic clock, and the 15s periodic
/// Herdr control-plane heartbeat cadence.
struct SimStepperState {
    shared_elapsed_ms: Arc<AtomicU64>,
    step_count: u64,
    suppress_herdr_heartbeats: bool,
    last_herdr_heartbeat_ms: u64,
}

impl SimStepperState {
    fn new(shared_elapsed_ms: Arc<AtomicU64>) -> Self {
        Self {
            shared_elapsed_ms,
            step_count: 0,
            suppress_herdr_heartbeats: false,
            last_herdr_heartbeat_ms: 0,
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.shared_elapsed_ms.load(Ordering::SeqCst)
    }

    fn step_count(&self) -> u64 {
        self.step_count
    }

    fn shared_elapsed_ms(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.shared_elapsed_ms)
    }

    fn set_suppress_herdr_heartbeats(&mut self, suppress: bool) {
        self.suppress_herdr_heartbeats = suppress;
    }

    /// Advances the virtual step counter and elapsed clock; returns `true` when the periodic 15s
    /// Herdr heartbeat interval has elapsed and heartbeats are not suppressed.
    fn record_step(&mut self, elapsed_ms: u64) -> bool {
        self.step_count += 1;
        self.shared_elapsed_ms.store(elapsed_ms, Ordering::SeqCst);
        if !self.suppress_herdr_heartbeats
            && elapsed_ms.saturating_sub(self.last_herdr_heartbeat_ms) >= 15_000
        {
            self.last_herdr_heartbeat_ms = elapsed_ms;
            true
        } else {
            false
        }
    }
}

fn make_observed_failpoints() -> Arc<Failpoints> {
    let fp = Failpoints::shared();
    fp.set_observer(Some(Arc::new(|name, ev| match ev {
        FailpointEvent::Armed => crate::trace::record_fault_armed(name),
        FailpointEvent::Fired => crate::trace::record_fault_fired(name),
        FailpointEvent::Reached => {}
    })));
    fp
}

struct CountingHostConnector<C> {
    inner: C,
    dial_counts: Arc<Mutex<BTreeMap<String, u64>>>,
}

impl<C: HostConnector> HostConnector for CountingHostConnector<C> {
    fn supports(&self, transport: &HostTransport) -> bool {
        self.inner.supports(transport)
    }

    fn connect<'a>(
        &'a self,
        host_id: &'a str,
        transport: &'a HostTransport,
        device_name: &'a str,
        pairing_code: Option<&'a str>,
    ) -> ConnectFuture<'a> {
        {
            let mut counts = self.dial_counts.lock().unwrap();
            *counts.entry(host_id.to_owned()).or_insert(0) += 1;
        }
        self.inner
            .connect(host_id, transport, device_name, pairing_code)
    }
}

/// Controllable deterministic [`TailscalePeerVerifier`] for DST (`transport_auth`).
#[derive(Clone, Default)]
pub struct SimTailscaleVerifier {
    inner: Arc<Mutex<SimTailscaleVerifierState>>,
}

#[derive(Default)]
struct SimTailscaleVerifierState {
    enabled: bool,
    default_identity: Option<TailscalePeerIdentity>,
    peer_overrides: BTreeMap<IpAddr, Option<TailscalePeerIdentity>>,
    attempts: Vec<(SocketAddr, bool)>,
}

impl std::fmt::Debug for SimTailscaleVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let st = self.inner.lock().unwrap();
        f.debug_struct("SimTailscaleVerifier")
            .field("enabled", &st.enabled)
            .field("default_identity", &st.default_identity)
            .field("overrides", &st.peer_overrides.len())
            .field("attempts", &st.attempts.len())
            .finish()
    }
}

impl SimTailscaleVerifier {
    pub fn accepting(
        node_id: impl Into<String>,
        device_name: impl Into<String>,
        login_name: impl Into<String>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SimTailscaleVerifierState {
                enabled: true,
                default_identity: Some(TailscalePeerIdentity {
                    node_id: node_id.into(),
                    device_name: device_name.into(),
                    login_name: login_name.into(),
                }),
                peer_overrides: BTreeMap::new(),
                attempts: Vec::new(),
            })),
        }
    }

    pub fn rejecting() -> Self {
        Self::default()
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.inner.lock().unwrap().enabled = enabled;
    }

    pub fn set_default_identity(&self, identity: Option<TailscalePeerIdentity>) {
        self.inner.lock().unwrap().default_identity = identity;
    }

    pub fn set_peer_identity(&self, ip: IpAddr, identity: Option<TailscalePeerIdentity>) {
        self.inner
            .lock()
            .unwrap()
            .peer_overrides
            .insert(ip, identity);
    }

    pub fn clear_peer_overrides(&self) {
        self.inner.lock().unwrap().peer_overrides.clear();
    }

    pub fn attempts(&self) -> Vec<(SocketAddr, bool)> {
        self.inner.lock().unwrap().attempts.clone()
    }
}

impl TailscalePeerVerifier for SimTailscaleVerifier {
    fn verify_peer(&self, peer_addr: SocketAddr) -> Option<TailscalePeerIdentity> {
        let mut st = self.inner.lock().unwrap();
        let res = if !st.enabled {
            None
        } else if let Some(ov) = st.peer_overrides.get(&peer_addr.ip()) {
            ov.clone()
        } else {
            st.default_identity.clone()
        };
        st.attempts.push((peer_addr, res.is_some()));
        res
    }
}

/// Crash-consistency fault mode for [`SimWorld::crash_server_with_wal_truncate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalTruncateMode {
    /// Appends a torn partial WAL frame tail to `canban.sqlite-wal` after abrupt crash,
    /// testing SQLite WAL recovery against mid-write power loss without corrupting committed frames.
    AppendTornTail,
    /// Writes a torn partial WAL header/frame boundary (truncated mid-write after any committed
    /// WAL bytes) to simulate abrupt power loss during WAL header/frame flush.
    TruncatePartialFrame,
    /// Appends a full 4120-byte WAL frame with corrupted checksum bytes to `canban.sqlite-wal`,
    /// simulating a misdirected/corrupted uncommitted WAL write.
    CorruptUncommittedFrame,
}

/// Derives a deterministic, platform-independent 64-bit seed for a simulated host and boot
/// generation (FNV-1a + SplitMix64 mixing; no randomized hasher).
///
/// Boot generation `0` is initial startup; each [`SimWorld::bounce_server`] increments the host's
/// boot generation so post-bounce `DeterministicIdGen` sequences never collide with pre-bounce IDs
/// while remaining 100% reproducible for the same world seed.
pub(crate) fn derive_host_seed(world_seed: u64, host_name: &str, boot_generation: u64) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ world_seed;
    for &b in host_name.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= 0xff ^ boot_generation.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h = h.wrapping_add(0x9e37_79b9_7f4a_7c15);
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// Options controlling a simulated full OS host reboot (`SimWorld::reboot_host*`).
/// Configuration for constructing a [`SimWorld`].
#[derive(Clone, Debug)]
pub struct SimWorldConfig {
    pub seed: u64,
    pub scenario: String,
    /// Whether `"ui-client"` includes a Desktop `"local"` primary host + `DesktopGlobalEnvProvider`.
    pub desktop_local: bool,
    /// Names of remote `AppServer` hosts (e.g. `["remote-a", "remote-b"]`).
    pub remote_hosts: Vec<String>,
    /// Optional per-host wall-clock skew in milliseconds (useful for Global Env LWW tests).
    pub host_clock_skew_ms: BTreeMap<String, i64>,
    /// Network latency bounds in virtual milliseconds.
    pub min_latency_ms: u64,
    pub max_latency_ms: u64,
    /// Initial Turmoil link packet-failure rate (`0.0..=1.0`).
    pub fail_rate: f64,
    /// Simulation tick duration in virtual milliseconds.
    pub tick_ms: u64,
    /// Filesystem fsync durability mode for servers and clients (defaults to `NoSync` in DST).
    pub fs_durability: FsDurability,
    /// Whether server SQLite databases run with `PRAGMA synchronous = OFF` (defaults to `true`).
    pub sqlite_synchronous_off: bool,
    /// Whether background OS file watchers are disabled inside DST (defaults to `true`).
    pub disable_os_watchers: bool,
    /// Whether Turmoil randomizes host step order deterministically from seed (defaults to `true`).
    pub enable_random_order: bool,
    /// Optional shared [`StreamFaultPolicy`] injected into remote TCP streams (defaults to a fresh clean policy).
    pub stream_fault_policy: Option<StreamFaultPolicy>,
    /// Optional secondary simulated client host names (e.g. `["ui-client-2"]`) for multi-client races.
    pub extra_clients: Vec<String>,
    /// Optional per-host [`SimTailscaleVerifier`] injected into `ServerRuntimeEnv::tailscale_verifier`.
    pub tailscale_verifiers: BTreeMap<String, SimTailscaleVerifier>,
    /// Optional per-host API version override injected into `ServerRuntimeEnv::desktop_api_override`.
    pub desktop_api_overrides: BTreeMap<String, u32>,
    /// Default script execution mode injected into `ServerRuntimeEnv::script_execution_mode`.
    pub script_execution_mode: ScriptExecutionMode,
    /// Optional per-host override for `ServerRuntimeEnv::script_execution_mode`.
    pub host_script_execution_modes: BTreeMap<String, ScriptExecutionMode>,
    /// When `true` (default for desktop worlds), binds a local framed `turmoil::net::TcpListener`
    /// serving `AppServer::serve_local_stream` and routes `SimLocalHostDriver` RPCs over framed
    /// JSON-RPC instead of direct in-process `Arc<AppServer>` calls.
    pub framed_local_transport: bool,
    /// Optional per-host `MultiHostClient` `ReadCache` byte-budget override (defaults to
    /// `RemoteClientConfig::new`'s 20 MiB when `None`).
    pub read_cache_budget_bytes: Option<u64>,
}

impl SimWorldConfig {
    pub fn desktop_default(seed: u64, scenario: impl Into<String>) -> Self {
        Self {
            seed,
            scenario: scenario.into(),
            desktop_local: true,
            remote_hosts: vec!["remote-a".into(), "remote-b".into()],
            host_clock_skew_ms: BTreeMap::new(),
            min_latency_ms: 2,
            max_latency_ms: 15,
            fail_rate: 0.0,
            tick_ms: 20,
            fs_durability: FsDurability::NoSync,
            sqlite_synchronous_off: true,
            disable_os_watchers: true,
            enable_random_order: true,
            stream_fault_policy: None,
            extra_clients: Vec::new(),
            tailscale_verifiers: BTreeMap::new(),
            desktop_api_overrides: BTreeMap::new(),
            script_execution_mode: ScriptExecutionMode::Auto,
            host_script_execution_modes: BTreeMap::new(),
            framed_local_transport: true,
            read_cache_budget_bytes: None,
        }
    }

    pub fn mobile_default(seed: u64, scenario: impl Into<String>) -> Self {
        Self {
            seed,
            scenario: scenario.into(),
            desktop_local: false,
            remote_hosts: vec!["remote-a".into(), "remote-b".into()],
            host_clock_skew_ms: BTreeMap::new(),
            min_latency_ms: 2,
            max_latency_ms: 15,
            fail_rate: 0.0,
            tick_ms: 20,
            fs_durability: FsDurability::NoSync,
            sqlite_synchronous_off: true,
            disable_os_watchers: true,
            enable_random_order: true,
            stream_fault_policy: None,
            extra_clients: Vec::new(),
            tailscale_verifiers: BTreeMap::new(),
            desktop_api_overrides: BTreeMap::new(),
            script_execution_mode: ScriptExecutionMode::Auto,
            host_script_execution_modes: BTreeMap::new(),
            framed_local_transport: false,
            read_cache_budget_bytes: None,
        }
    }
}

pub struct SimServerHandle {
    pub name: String,
    pub home: PathBuf,
    pub herdr: Arc<SimHerdr>,
    pub acp: Arc<SimAcpTransport>,
    pub swarm_source: Arc<crate::swarm_fake::SimSwarmSource>,
    pub channel_transport: Arc<SimChannelTransport>,
    pub web_push: Arc<SimWebPushTransport>,
    pub github: Arc<SimGitHubHost>,
    pub exec: Arc<SimExec>,
    pub clock: Arc<TurmoilClock>,
    pub storage_faults: Arc<StorageFaultInjector>,
    pub failpoints: Arc<Failpoints>,
    pub tailscale_verifier: Arc<Mutex<Option<SimTailscaleVerifier>>>,
    pub desktop_api_override: Arc<Mutex<Option<u32>>>,
    pub server_slot: Arc<Mutex<Option<Arc<AppServer>>>>,
    pub rt_handle: Arc<Mutex<Option<tokio::runtime::Handle>>>,
    pub abrupt_crash: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    pub server_pubkey: Arc<Mutex<Option<String>>>,
    pub crashed: Arc<AtomicBool>,
    pub ever_bounced: Arc<AtomicBool>,
    pub boot_generation: Arc<AtomicU64>,
}

impl SimServerHandle {
    pub fn server(&self) -> Option<Arc<AppServer>> {
        self.server_slot.lock().unwrap().clone()
    }

    pub fn server_pubkey(&self) -> Option<String> {
        self.server_pubkey.lock().unwrap().clone()
    }
}

/// Shared handles for a simulated [`MultiHostClient`] host (primary `"ui-client"` or secondary).
pub struct SimClientHandle {
    pub name: String,
    pub data_dir: PathBuf,
    pub client_keypair: Arc<NoiseKeypair>,
    pub failpoints: Arc<Failpoints>,
    pub dial_counts: Arc<Mutex<BTreeMap<String, u64>>>,
    pub client_slot: Arc<Mutex<Option<Arc<MultiHostClient>>>>,
    pub rt_handle: Arc<Mutex<Option<tokio::runtime::Handle>>>,
    cmd_tx: Arc<Mutex<Option<mpsc::UnboundedSender<ClientCommand>>>>,
    local_driver: Arc<Mutex<Option<Arc<SimLocalHostDriver>>>>,
    events: Arc<Mutex<VecDeque<ClientEvent>>>,
    total_events: Arc<AtomicU64>,
    pub crashed: Arc<AtomicBool>,
    pub boot_generation: Arc<AtomicU64>,
}

impl SimClientHandle {
    pub fn client(&self) -> Option<Arc<MultiHostClient>> {
        self.client_slot.lock().unwrap().clone()
    }

    pub(super) fn with_runtime<T>(&self, f: impl FnOnce(&MultiHostClient) -> T) -> Result<T> {
        let client = self
            .client_slot
            .lock()
            .unwrap()
            .clone()
            .with_context(|| format!("Simulated client '{}' is not running", self.name))?;
        let rt = self.rt_handle.lock().unwrap().clone();
        let _guard = rt.as_ref().map(tokio::runtime::Handle::enter);
        Ok(f(&client))
    }

    pub fn total_events(&self) -> u64 {
        self.total_events.load(Ordering::SeqCst)
    }
}

/// Deterministic per-`(seed, scenario)` temporary root directory with automatic cleanup and
/// collision-safe fallback to `tempfile::TempDir` when duplicate `(seed, scenario)` runs execute
/// concurrently. Eliminates OS-random directory suffixes from `app.state` / `project.directory`
/// so compressed (`zstd`/`gzip`) wire frame lengths are bit-identical across runs.
enum SimTempDir {
    Deterministic(PathBuf),
    Fallback(TempDir),
}

impl SimTempDir {
    fn create(seed: u64, scenario: &str) -> Result<Self> {
        let mut h: u32 = 0x811c_9dc5;
        for b in scenario.as_bytes() {
            h ^= u32::from(*b);
            h = h.wrapping_mul(0x0100_0193);
        }
        let dir = std::env::temp_dir().join(format!("canban-sim-{seed}-{h:08x}"));
        match std::fs::create_dir(&dir) {
            Ok(()) => Ok(Self::Deterministic(dir)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let fallback = tempfile::Builder::new()
                    .prefix(&format!("canban-sim-{seed}-"))
                    .tempdir()
                    .context("create fallback sim tempdir")?;
                Ok(Self::Fallback(fallback))
            }
            Err(err) => Err(err).context("create deterministic sim tempdir"),
        }
    }

    fn path(&self) -> &std::path::Path {
        match self {
            Self::Deterministic(p) => p.as_path(),
            Self::Fallback(td) => td.path(),
        }
    }
}

impl Drop for SimTempDir {
    fn drop(&mut self) {
        if let Self::Deterministic(p) = self {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

/// Deterministic simulation world orchestrating `turmoil::Sim`, server nodes, and `MultiHostClient`s.
pub struct SimWorld {
    _tempdir: SimTempDir,
    pub config: SimWorldConfig,
    pub rng: StdRng,
    pub trace: EventTrace,
    pub github: Arc<SimGitHub>,
    pub client_data_dir: PathBuf,
    pub servers: BTreeMap<String, SimServerHandle>,
    pub clients: BTreeMap<String, SimClientHandle>,
    sim: turmoil::Sim<'static>,
    stepper: SimStepperState,
    faults: SimFaultState,
    telemetry: SimTelemetryState,
    web: SimWebClientState,
    _id_gen_scope: canban_types::IdGenScopeGuard,
}

impl SimWorld {
    pub fn new(config: SimWorldConfig) -> Result<Self> {
        let id_gen_scope = canban_types::enter_id_gen_scope(canban_types::deterministic_id_gen(
            config.seed ^ 0x517c_c1b7_2722_0a95,
        ));
        let tempdir = SimTempDir::create(config.seed, &config.scenario)?;
        let root = tempdir.path().to_path_buf();
        let client_data_dir = root.join(PRIMARY_CLIENT);
        std::fs::create_dir_all(&client_data_dir)?;

        let mut builder = turmoil::Builder::new();
        builder
            .rng_seed(config.seed ^ 0x9e37_79b9_7f4a_7c15)
            .tick_duration(Duration::from_millis(config.tick_ms.max(1)))
            .simulation_duration(Duration::from_secs(24 * 60 * 60))
            .min_message_latency(Duration::from_millis(config.min_latency_ms))
            .max_message_latency(Duration::from_millis(
                config.max_latency_ms.max(config.min_latency_ms),
            ))
            .fail_rate(config.fail_rate);
        if config.enable_random_order {
            builder.enable_random_order();
        }

        let mut sim = builder.build();
        let shared_elapsed_ms = Arc::new(AtomicU64::new(0));
        let github_clock = Arc::new(TurmoilClock::new(Arc::clone(&shared_elapsed_ms)));
        let github = SimGitHub::with_clock(github_clock);
        let stream_fault_policy = config.stream_fault_policy.clone().unwrap_or_default();

        let mut servers = BTreeMap::new();
        let mut host_names = Vec::new();
        if config.desktop_local {
            host_names.push("local-server".to_owned());
        }
        host_names.extend(config.remote_hosts.clone());

        for host_name in &host_names {
            let home = root.join(format!("srv-{host_name}"));
            let config_dir = home.join("config");
            std::fs::create_dir_all(&config_dir)?;
            let cfg_path = config_dir.join("agents.json");
            if !cfg_path.exists() {
                let mut sim_cfg = Config::default();
                for rt in &mut sim_cfg.runtimes {
                    rt.argv = Some(vec!["/bin/echo".into(), "{prompt}".into()]);
                    rt.resume_argv = Some(vec![
                        "/bin/echo".into(),
                        "--resume".into(),
                        "{session_id}".into(),
                        "{prompt}".into(),
                    ]);
                    rt.exit = Some(canban_types::ExitAction::Input {
                        text: "/exit\r".into(),
                    });
                }
                std::fs::write(&cfg_path, serde_json::to_vec_pretty(&sim_cfg)?)?;
            }

            let skew = config
                .host_clock_skew_ms
                .get(host_name)
                .copied()
                .unwrap_or(0);
            let clock = Arc::new(TurmoilClock::with_skew(
                Arc::clone(&shared_elapsed_ms),
                skew,
            ));
            let herdr = SimHerdr::new(format!("core-{host_name}"), clock.clone());
            let host_github = github.for_host(host_name.clone());
            let exec = SimExec::new(host_name.clone());
            let storage_faults = Arc::new(StorageFaultInjector::new());
            let slow_io_clock = Arc::clone(&clock);
            storage_faults.set_slow_io_observer(Some(Arc::new(move |delay_ms| {
                slow_io_clock.jump_ms(i64::try_from(delay_ms).unwrap_or(i64::MAX));
                crate::trace::record_fault_fired("fault.storage_slow_io");
                crate::trace::record_coverage_hit("fault.storage_slow_io");
            })));
            let failpoints = make_observed_failpoints();
            let tailscale_verifier_slot: Arc<Mutex<Option<SimTailscaleVerifier>>> = Arc::new(
                Mutex::new(config.tailscale_verifiers.get(host_name).cloned()),
            );
            let desktop_api_override_slot: Arc<Mutex<Option<u32>>> = Arc::new(Mutex::new(
                config.desktop_api_overrides.get(host_name).copied(),
            ));
            let server_slot: Arc<Mutex<Option<Arc<AppServer>>>> = Arc::new(Mutex::new(None));
            let abrupt_slot: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::new(Mutex::new(None));
            let server_pubkey_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let crashed = Arc::new(AtomicBool::new(false));
            let ever_bounced = Arc::new(AtomicBool::new(false));
            let boot_generation = Arc::new(AtomicU64::new(0));

            let h_home = home.clone();
            let h_clock = clock.clone();
            let acp = Arc::new(SimAcpTransport::new(
                "sim-acp",
                clock.clone(),
                canban_types::deterministic_id_gen(derive_host_seed(
                    config.seed,
                    &format!("{host_name}:acp"),
                    0,
                )),
                Arc::clone(&failpoints),
            ));
            let channel_transport = Arc::new(SimChannelTransport::new());
            let swarm_source = Arc::new(crate::swarm_fake::SimSwarmSource::with_failpoints(
                Arc::clone(&failpoints),
            ));
            let web_push = Arc::new(SimWebPushTransport::new());
            let h_herdr = herdr.clone();
            let h_acp = Arc::clone(&acp);
            let h_swarm_source = Arc::clone(&swarm_source);
            let h_channel_transport = Arc::clone(&channel_transport);
            let h_web_push = Arc::clone(&web_push);
            let h_github = host_github.clone();
            let h_exec = exec.clone();
            let h_storage_faults = Arc::clone(&storage_faults);
            let h_failpoints = Arc::clone(&failpoints);
            let h_ts_verifier = Arc::clone(&tailscale_verifier_slot);
            let h_api_override = Arc::clone(&desktop_api_override_slot);
            let h_slot = Arc::clone(&server_slot);
            let rt_handle_slot: Arc<Mutex<Option<tokio::runtime::Handle>>> =
                Arc::new(Mutex::new(None));
            let h_rt_handle = Arc::clone(&rt_handle_slot);
            let h_abrupt = Arc::clone(&abrupt_slot);
            let h_pubkey = Arc::clone(&server_pubkey_slot);
            let h_boot_gen = Arc::clone(&boot_generation);
            let h_name = host_name.clone();
            let h_seed = config.seed;
            let h_durability = config.fs_durability;
            let h_sqlite_sync_off = config.sqlite_synchronous_off;
            let h_disable_watchers = config.disable_os_watchers;
            let h_framed_local = config.framed_local_transport && host_name == "local-server";
            let h_script_mode = config
                .host_script_execution_modes
                .get(host_name)
                .copied()
                .unwrap_or(config.script_execution_mode);
            let h_stream_policy = if host_name == "local-server" {
                None
            } else {
                Some(stream_fault_policy.clone())
            };

            sim.host(host_name.as_str(), move || {
                let home = h_home.clone();
                let clock = h_clock.clone();
                let herdr = h_herdr.clone();
                let acp = Arc::clone(&h_acp);
                let swarm_source = Arc::clone(&h_swarm_source);
                let channel_transport = Arc::clone(&h_channel_transport);
                let web_push = Arc::clone(&h_web_push);
                let host_github = h_github.clone();
                let exec = h_exec.clone();
                let storage_faults = Arc::clone(&h_storage_faults);
                let failpoints = Arc::clone(&h_failpoints);
                let ts_verifier_slot = Arc::clone(&h_ts_verifier);
                let api_override_slot = Arc::clone(&h_api_override);
                let slot = Arc::clone(&h_slot);
                let rt_handle_slot = Arc::clone(&h_rt_handle);
                let abrupt_slot = Arc::clone(&h_abrupt);
                let pubkey_slot = Arc::clone(&h_pubkey);
                let boot_gen = h_boot_gen.fetch_add(1, Ordering::SeqCst);
                let host_label = h_name.clone();
                let id_gen = canban_types::deterministic_id_gen(derive_host_seed(
                    h_seed,
                    &host_label,
                    boot_gen,
                ));
                let noise_rng = DeterministicNoiseRng::arc(canban_types::deterministic_id_gen(
                    derive_host_seed(h_seed, &format!("{host_label}:noise"), boot_gen),
                ));
                let stream_policy = h_stream_policy.clone();
                async move {
                    let tailscale_verifier: Option<Arc<dyn TailscalePeerVerifier>> =
                        ts_verifier_slot
                            .lock()
                            .unwrap()
                            .clone()
                            .map(|v| Arc::new(v) as Arc<dyn TailscalePeerVerifier>);
                    let desktop_api_override = *api_override_slot.lock().unwrap();
                    let env = ServerRuntimeEnv {
                        clock,
                        id_gen,
                        herdr_backend: Some(herdr),
                        github_transport: Some(host_github),
                        inline_workers: true,
                        exec_runner: exec,
                        fs_durability: h_durability,
                        sqlite_synchronous_off: h_sqlite_sync_off,
                        disable_os_watchers: h_disable_watchers,
                        tailscale_verifier,
                        desktop_api_override,
                        script_execution_mode: h_script_mode,
                        storage_faults: Some(storage_faults),
                        failpoints: Some(failpoints),
                        noise_rng: Some(noise_rng),
                        acp_transport: Some(acp),
                        channel_transport_factory: Some(channel_transport),
                        swarm_observation_source: Some(swarm_source),
                    };
                    let server = AppServer::open_with_env(home, PathBuf::from("/bin/echo"), env)
                        .map_err(|e| format!("open_with_env({host_label}): {e:#}"))?;
                    server.set_web_push_transport(web_push);
                    *pubkey_slot.lock().unwrap() = Some(server.server_pubkey());
                    let running = server
                        .start_in_runtime(tokio::runtime::Handle::current())
                        .map_err(|e| format!("start_in_runtime({host_label}): {e:#}"))?;
                    *rt_handle_slot.lock().unwrap() = Some(tokio::runtime::Handle::current());
                    *abrupt_slot.lock().unwrap() = Some(running.abrupt_crash_flag());
                    let listener = turmoil::net::TcpListener::bind(("0.0.0.0", SIM_PORT))
                        .await
                        .map_err(|e| format!("bind({host_label}): {e:#}"))?;
                    let web_listener = turmoil::net::TcpListener::bind(("0.0.0.0", SIM_WEB_PORT))
                        .await
                        .map_err(|e| format!("bind_web({host_label}): {e:#}"))?;
                    let web_gateway_task = {
                        let web_app = canban_web::router(
                            canban_web::GatewayBackend::InProcess(Arc::clone(&server)),
                            None,
                        );
                        let mut web_stop = server.stop_receiver();
                        tokio::spawn(async move {
                            let _ = axum::serve(
                                TurmoilAxumListener(web_listener),
                                ConnectInfoMakeService(web_app),
                            )
                            .with_graceful_shutdown(async move {
                                while !*web_stop.borrow() {
                                    if web_stop.changed().await.is_err() {
                                        break;
                                    }
                                }
                            })
                            .await;
                        })
                    };
                    let local_framed_task = if h_framed_local {
                        let framed_listener =
                            turmoil::net::TcpListener::bind(("0.0.0.0", SIM_LOCAL_FRAMED_PORT))
                                .await
                                .map_err(|e| format!("bind_framed({host_label}): {e:#}"))?;
                        let framed_srv = Arc::clone(&server);
                        let mut framed_stop = server.stop_receiver();
                        Some(tokio::spawn(async move {
                            loop {
                                if *framed_stop.borrow() || framed_srv.stopped() {
                                    break;
                                }
                                tokio::select! {
                                    biased;
                                    _ = framed_stop.changed() => break,
                                    res = framed_listener.accept() => {
                                        match res {
                                            Ok((stream, _peer)) => {
                                                let srv = Arc::clone(&framed_srv);
                                                tokio::spawn(async move {
                                                    let _ = srv.serve_local_stream(stream).await;
                                                });
                                            }
                                            Err(_) => {
                                                if *framed_stop.borrow() || framed_srv.stopped() {
                                                    break;
                                                }
                                                tokio::time::sleep(Duration::from_millis(5)).await;
                                            }
                                        }
                                    }
                                }
                            }
                        }))
                    } else {
                        None
                    };
                    *slot.lock().unwrap() = Some(Arc::clone(&server));
                    let res = serve_turmoil_listener_with_faults(
                        Arc::clone(&server),
                        listener,
                        stream_policy,
                        Some(host_label.clone()),
                    )
                    .await;
                    web_gateway_task.abort();
                    if let Some(task) = local_framed_task {
                        task.abort();
                    }
                    *slot.lock().unwrap() = None;
                    *rt_handle_slot.lock().unwrap() = None;
                    *abrupt_slot.lock().unwrap() = None;
                    drop(running);
                    res.map_err(|e| format!("serve({host_label}): {e:#}").into())
                }
            });

            servers.insert(
                host_name.clone(),
                SimServerHandle {
                    name: host_name.clone(),
                    home,
                    herdr,
                    acp,
                    swarm_source,
                    channel_transport,
                    web_push,
                    github: host_github,
                    exec,
                    clock,
                    storage_faults,
                    failpoints,
                    tailscale_verifier: tailscale_verifier_slot,
                    desktop_api_override: desktop_api_override_slot,
                    server_slot,
                    rt_handle: rt_handle_slot,
                    abrupt_crash: abrupt_slot,
                    server_pubkey: server_pubkey_slot,
                    crashed,
                    ever_bounced,
                    boot_generation,
                },
            );
        }

        // Register dedicated `"web-client"` Turmoil host (separate from all server hosts and
        // `"ui-client"`) with a `LocalSet` command runner supporting both Send and `!Send`
        // (e.g. `WebClientEngine<SimWebHost>`) async tasks over cross-host `turmoil::net::TcpStream`.
        let web_client_rt: Arc<Mutex<Option<tokio::runtime::Handle>>> = Arc::new(Mutex::new(None));
        let web_client_cmd_tx: Arc<Mutex<Option<mpsc::UnboundedSender<WebClientCommand>>>> =
            Arc::new(Mutex::new(None));
        let web_http_pool = Arc::new(SimHttpKeepAlivePool::default());
        {
            let rt_slot = Arc::clone(&web_client_rt);
            let tx_slot = Arc::clone(&web_client_cmd_tx);
            sim.host(WEB_CLIENT_HOST, move || {
                let rt_slot = Arc::clone(&rt_slot);
                let tx_slot = Arc::clone(&tx_slot);
                async move {
                    let local = tokio::task::LocalSet::new();
                    local
                        .run_until(async move {
                            let (tx, mut rx) = mpsc::unbounded_channel::<WebClientCommand>();
                            *rt_slot.lock().unwrap() = Some(tokio::runtime::Handle::current());
                            *tx_slot.lock().unwrap() = Some(tx);
                            while let Some(cmd) = rx.recv().await {
                                tokio::task::spawn_local((cmd.run)());
                            }
                            *tx_slot.lock().unwrap() = None;
                            *rt_slot.lock().unwrap() = None;
                        })
                        .await;
                    Ok(())
                }
            });
        }

        // Wait until all server hosts AND `"web-client"` have booted and bound their simulated TCP listeners.
        for _ in 0..400 {
            sim.step().map_err(|e| anyhow!("turmoil boot step: {e}"))?;
            shared_elapsed_ms.store(sim.elapsed().as_millis() as u64, Ordering::SeqCst);
            let all_servers_ready = servers
                .values()
                .all(|s| s.server().is_some() && s.server_pubkey().is_some());
            let web_client_ready = web_client_cmd_tx.lock().unwrap().is_some();
            if all_servers_ready && web_client_ready {
                break;
            }
        }
        for (name, h) in &servers {
            if h.server().is_none() || h.server_pubkey().is_none() {
                bail!("Simulated server '{name}' failed to boot within 400 steps");
            }
        }
        if web_client_cmd_tx.lock().unwrap().is_none() {
            bail!("Simulated host '{WEB_CLIENT_HOST}' failed to boot within 400 steps");
        }

        let rng = StdRng::seed_from_u64(config.seed);
        let trace = EventTrace::new(config.seed, config.scenario.clone());
        let desktop_local = config.desktop_local;
        let extra_clients = config.extra_clients.clone();
        let mut world = Self {
            _tempdir: tempdir,
            config,
            rng,
            trace,
            github,
            client_data_dir: client_data_dir.clone(),
            servers,
            clients: BTreeMap::new(),
            sim,
            stepper: SimStepperState::new(shared_elapsed_ms),
            faults: SimFaultState::new(stream_fault_policy),
            telemetry: SimTelemetryState::new(),
            web: SimWebClientState::new(web_client_rt, web_client_cmd_tx, web_http_pool),
            _id_gen_scope: id_gen_scope,
        };

        world.register_client_host(PRIMARY_CLIENT, client_data_dir, desktop_local)?;
        for extra in extra_clients {
            if extra != PRIMARY_CLIENT {
                world.add_client(&extra, false)?;
            }
        }

        world.advance(Duration::from_millis(200))?;
        world.record_state_row("boot");
        Ok(world)
    }

    fn register_client_host(
        &mut self,
        client_name: &str,
        data_dir: PathBuf,
        desktop_local: bool,
    ) -> Result<()> {
        if self.clients.contains_key(client_name) {
            bail!("Simulated client '{client_name}' already exists");
        }
        std::fs::create_dir_all(&data_dir)?;

        let client_key_rng = DeterministicNoiseRng::arc(canban_types::deterministic_id_gen(
            derive_host_seed(self.config.seed, &format!("{client_name}:noise-key"), 0),
        ));
        let client_keypair = Arc::new(load_or_create_client_keypair(
            &data_dir,
            false,
            client_key_rng.as_ref(),
        )?);
        let client_pubkey_b64 = client_keypair.public_b64();
        let auth_label = format!("sim-client-{client_name}");
        if desktop_local
            && let Some(srv) = self.servers.get("local-server").and_then(|s| s.server())
        {
            srv.authorize_device_pubkey(&auth_label, &client_pubkey_b64)?;
        }
        for name in &self.config.remote_hosts {
            if let Some(srv) = self.servers.get(name).and_then(|s| s.server()) {
                srv.authorize_device_pubkey(&auth_label, &client_pubkey_b64)?;
            }
        }

        let client_slot: Arc<Mutex<Option<Arc<MultiHostClient>>>> = Arc::new(Mutex::new(None));
        let rt_handle: Arc<Mutex<Option<tokio::runtime::Handle>>> = Arc::new(Mutex::new(None));
        let cmd_tx_slot: Arc<Mutex<Option<mpsc::UnboundedSender<ClientCommand>>>> =
            Arc::new(Mutex::new(None));
        let local_driver_slot: Arc<Mutex<Option<Arc<SimLocalHostDriver>>>> =
            Arc::new(Mutex::new(None));
        let client_events: Arc<Mutex<VecDeque<ClientEvent>>> =
            Arc::new(Mutex::new(VecDeque::new()));
        let total_events = Arc::new(AtomicU64::new(0));
        let crashed = Arc::new(AtomicBool::new(false));
        let boot_generation = Arc::new(AtomicU64::new(0));
        let client_failpoints = make_observed_failpoints();
        let dial_counts: Arc<Mutex<BTreeMap<String, u64>>> = Arc::new(Mutex::new(BTreeMap::new()));

        let ui_data_dir = data_dir.clone();
        let ui_clock = Arc::new(TurmoilClock::new(self.stepper.shared_elapsed_ms()));
        let ui_client_slot = Arc::clone(&client_slot);
        let ui_rt_handle = Arc::clone(&rt_handle);
        let ui_cmd_tx = Arc::clone(&cmd_tx_slot);
        let ui_local_driver = Arc::clone(&local_driver_slot);
        let ui_events = Arc::clone(&client_events);
        let ui_total_events = Arc::clone(&total_events);
        let ui_boot_gen = Arc::clone(&boot_generation);
        let ui_failpoints = Arc::clone(&client_failpoints);
        let ui_dial_counts = Arc::clone(&dial_counts);
        let ui_seed = self.config.seed;
        let ui_durability = self.config.fs_durability;
        let ui_framed_local = self.config.framed_local_transport;
        let ui_read_cache_budget_bytes = self.config.read_cache_budget_bytes;
        let ui_policy = self.faults.stream_fault_policy().clone();
        let ui_name = client_name.to_owned();
        let ui_wire_dedup = self.telemetry.wire_dedup();
        let ui_server_boot_gens: BTreeMap<String, Arc<AtomicU64>> = self
            .servers
            .iter()
            .map(|(name, handle)| (name.clone(), Arc::clone(&handle.boot_generation)))
            .collect();

        let local_info = if desktop_local {
            self.servers.get("local-server").map(|s| {
                (
                    s.home.clone(),
                    Arc::clone(&s.server_slot),
                    Arc::clone(&s.boot_generation),
                    Arc::clone(&s.server_pubkey),
                )
            })
        } else {
            None
        };
        let initial_remotes: Vec<(String, String)> = self
            .config
            .remote_hosts
            .iter()
            .filter_map(|name| {
                self.servers
                    .get(name)
                    .and_then(|s| s.server_pubkey())
                    .map(|pk| (name.clone(), pk))
            })
            .collect();
        let ui_client_keypair = Arc::clone(&client_keypair);

        self.sim.host(client_name, move || {
            let data_dir = ui_data_dir.clone();
            let clock = ui_clock.clone();
            let client_slot = Arc::clone(&ui_client_slot);
            let rt_slot = Arc::clone(&ui_rt_handle);
            let cmd_tx_holder = Arc::clone(&ui_cmd_tx);
            let local_driver_holder = Arc::clone(&ui_local_driver);
            let events_sink = Arc::clone(&ui_events);
            let total_events_ctr = Arc::clone(&ui_total_events);
            let failpoints = Arc::clone(&ui_failpoints);
            let dial_counts = Arc::clone(&ui_dial_counts);
            let boot_gen = ui_boot_gen.fetch_add(1, Ordering::SeqCst);
            let client_id_gen =
                canban_types::deterministic_id_gen(derive_host_seed(ui_seed, &ui_name, boot_gen));
            let client_noise_rng = DeterministicNoiseRng::arc(canban_types::deterministic_id_gen(
                derive_host_seed(ui_seed, &format!("{ui_name}:noise"), boot_gen),
            ));
            let local_info = local_info.clone();
            let remotes = initial_remotes.clone();
            let policy = ui_policy.clone();
            let client_kp = Arc::clone(&ui_client_keypair);
            let device_label = format!("Sim Client ({ui_name})");
            let ev_wire_dedup = Arc::clone(&ui_wire_dedup);
            let ev_server_boot_gens = ui_server_boot_gens.clone();
            let ev_client_name = ui_name.clone();
            let ev_client_boot_gen = boot_gen + 1;
            async move {
                let (tx, mut rx) = mpsc::unbounded_channel::<ClientCommand>();
                #[allow(clippy::type_complexity)]
                let (concrete_local_driver, local_driver, global_env_provider, capabilities): (
                    Option<Arc<SimLocalHostDriver>>,
                    Option<Arc<dyn LocalHostDriver>>,
                    Option<Arc<dyn canban_client::GlobalEnvSyncProvider>>,
                    ClientCapabilities,
                ) = if desktop_local {
                    let (local_home, srv_slot, srv_boot_gen, pk_slot) =
                        local_info.expect("local server info");
                    let connected_gen = srv_boot_gen.load(Ordering::SeqCst);
                    let local_pk = pk_slot.lock().unwrap().clone().expect("local server pubkey");
                    let transport = connect_local_transport(
                        Arc::clone(&client_kp),
                        local_pk,
                        Arc::clone(&client_noise_rng),
                    )
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                    let framed = ui_framed_local.then(|| Arc::new(FramedLocalState::default()));
                    let concrete_driver = Arc::new(SimLocalHostDriver {
                        home: local_home.clone(),
                        server_slot: srv_slot,
                        server_boot_gen: srv_boot_gen,
                        server_pubkey_slot: pk_slot,
                        client_keypair: Arc::clone(&client_kp),
                        noise_rng: Arc::clone(&client_noise_rng),
                        transport_state: Arc::new(Mutex::new((connected_gen, transport))),
                        reconnecting: Arc::new(AtomicBool::new(false)),
                        framed,
                    });
                    if ui_framed_local {
                        concrete_driver
                            .refresh_framed_cache_async()
                            .await
                            .map_err(|e| format!("initial framed local sync: {e:#}"))?;
                    }
                    *local_driver_holder.lock().unwrap() = Some(Arc::clone(&concrete_driver));
                    let driver: Arc<dyn LocalHostDriver> =
                        Arc::clone(&concrete_driver) as Arc<dyn LocalHostDriver>;
                    let env_provider: Arc<dyn canban_client::GlobalEnvSyncProvider> =
                        Arc::new(DesktopGlobalEnvProvider::new(local_home));
                    (
                        Some(concrete_driver),
                        Some(driver),
                        Some(env_provider),
                        ClientCapabilities::desktop(),
                    )
                } else {
                    (None, None, None, ClientCapabilities::mobile())
                };

                let mut rc_cfg = RemoteClientConfig::new(data_dir.clone());
                rc_cfg.device_name = device_label;
                if let Some(budget) = ui_read_cache_budget_bytes {
                    rc_cfg.read_cache_budget_bytes = budget;
                }
                let host_store = Arc::new(InlineHostsFileStore::new_with_durability(
                    data_dir.join("hosts.json"),
                    ui_durability,
                ));
                let rt_cur = tokio::runtime::Handle::current();
                let connector = Arc::new(CountingHostConnector {
                    inner: FaultyTurmoilConnector::new(policy, client_kp, client_noise_rng),
                    dial_counts,
                });
                let client = MultiHostClient::from_options_with_runtime_id_gen_and_failpoints(
                    MultiHostClientOptions {
                        config: rc_cfg,
                        host_store,
                        connector,
                        capabilities,
                        local_host: local_driver,
                        global_env_provider,
                        min_api_version: Some(canban_app_server::API_VERSION),
                        clock,
                        fs_durability: ui_durability,
                    },
                    rt_cur.clone(),
                    client_id_gen,
                    Some(failpoints),
                )
                .map_err(|e| format!("MultiHostClient init: {e:#}"))?;

                if ui_framed_local && let Some(driver) = concrete_local_driver {
                    let weak_client = Arc::downgrade(&client);
                    tokio::spawn(run_framed_local_watcher(weak_client, driver));
                }

                // On first boot, register initial remote hosts. On subsequent bounces after
                // `crash_client()`, `hosts.json` + `.outbox.json` already exist and were loaded
                // by `MultiHostClient::from_options_with_runtime` (preserving `InFlight -> Queued` recovery!).
                let existing_ids: BTreeSet<String> =
                    client.host_summaries().into_iter().map(|s| s.id).collect();
                for (name, server_pubkey) in remotes {
                    if existing_ids.contains(&name) {
                        continue;
                    }
                    let saved = SavedHost {
                        id: name.clone(),
                        name: name.clone(),
                        transport: HostTransport::Tcp {
                            addr: format!("{name}:{SIM_PORT}"),
                            server_pubkey: Some(server_pubkey),
                            tailscale_auth: false,
                        },
                        ssh_target: None,
                        server_id: None,
                        enabled: true,
                        added_at: 0,
                    };
                    client
                        .add_host_async(saved)
                        .await
                        .map_err(|e| format!("add_host({name}): {e:#}"))?;
                }

                let mut ev_rx = client.subscribe();
                let ev_sink = Arc::clone(&events_sink);
                let ev_total = Arc::clone(&total_events_ctr);
                tokio::spawn(async move {
                    // Pin each host's observed `server_boot_generation` to the client's in-order
                    // connection lifecycle (`topic == "host" | "resync"`). Under high WAN latency
                    // (1–3s), trailing frames from an old TCP connection (`s2`) can arrive after
                    // the server has already bounced to `s3`, before the client's push stream sees
                    // disconnect/reconnect (`connect_host_async` emits `topic: "resync"` on the
                    // new connection). Refreshing on `"host" | "resync"` keeps old-stream frames
                    // attributed to `s2` while preserving strict per-connection monotonic
                    // `frame_seq` enforcement.
                    let mut pinned_srv_gens: BTreeMap<String, u64> = ev_server_boot_gens
                        .iter()
                        .map(|(k, g)| (k.clone(), g.load(Ordering::SeqCst)))
                        .collect();
                    while let Some(ev) = ev_rx.recv().await {
                        match &ev {
                            ClientEvent::Host {
                                host_id,
                                event:
                                    canban_types::AppEvent::Changed {
                                        topic: topic @ ("host" | "hosts" | "resync"),
                                        card_id,
                                    },
                            } => {
                                let srv_key = if host_id == "local" {
                                    "local-server"
                                } else {
                                    host_id.as_str()
                                };
                                let srv_gen = if let Some(g) = ev_server_boot_gens.get(srv_key) {
                                    let latest = g.load(Ordering::SeqCst);
                                    pinned_srv_gens.insert(srv_key.to_owned(), latest);
                                    latest
                                } else {
                                    for (k, g) in &ev_server_boot_gens {
                                        pinned_srv_gens.insert(k.clone(), g.load(Ordering::SeqCst));
                                    }
                                    0
                                };
                                if *topic != "hosts" {
                                    let conn_id = format!(
                                        "{ev_client_name}->{srv_key}#c{ev_client_boot_gen}:s{srv_gen}"
                                    );
                                    ev_wire_dedup.record_state_changed(
                                        WireChannel::NodeSync,
                                        &conn_id,
                                        topic,
                                        card_id.as_deref(),
                                    );
                                }
                            }
                            ClientEvent::ChatDelta {
                                host_id,
                                seq,
                                thread_id,
                                patch,
                                message,
                            } => {
                                let srv_key = if host_id == "local" {
                                    "local-server"
                                } else {
                                    host_id.as_str()
                                };
                                let srv_gen = *pinned_srv_gens
                                    .entry(srv_key.to_owned())
                                    .or_insert_with(|| {
                                        ev_server_boot_gens
                                            .get(srv_key)
                                            .map(|g| g.load(Ordering::SeqCst))
                                            .unwrap_or(0)
                                    });
                                let conn_id = format!(
                                    "{ev_client_name}->{srv_key}#c{ev_client_boot_gen}:s{srv_gen}"
                                );
                                ev_wire_dedup.record_chat_delta_from_wire(
                                    WireChannel::NodeSync,
                                    &conn_id,
                                    (*seq > 0).then_some(*seq),
                                    thread_id,
                                    patch.as_ref(),
                                    message.as_ref(),
                                );
                            }
                            ClientEvent::Host {
                                host_id,
                                event: canban_types::AppEvent::Changed { topic, card_id },
                            } => {
                                let srv_key = if host_id == "local" {
                                    "local-server"
                                } else {
                                    host_id.as_str()
                                };
                                let srv_gen = *pinned_srv_gens
                                    .entry(srv_key.to_owned())
                                    .or_insert_with(|| {
                                        ev_server_boot_gens
                                            .get(srv_key)
                                            .map(|g| g.load(Ordering::SeqCst))
                                            .unwrap_or(0)
                                    });
                                let conn_id = format!(
                                    "{ev_client_name}->{srv_key}#c{ev_client_boot_gen}:s{srv_gen}"
                                );
                                ev_wire_dedup.record_state_changed(
                                    WireChannel::NodeSync,
                                    &conn_id,
                                    topic,
                                    card_id.as_deref(),
                                );
                            }
                            _ => {}
                        }
                        ev_total.fetch_add(1, Ordering::SeqCst);
                        let mut guard = ev_sink.lock().unwrap();
                        if guard.len() >= MAX_BUFFERED_CLIENT_EVENTS {
                            guard.pop_front();
                        }
                        guard.push_back(ev);
                    }
                });

                *rt_slot.lock().unwrap() = Some(rt_cur);
                *cmd_tx_holder.lock().unwrap() = Some(tx);
                *client_slot.lock().unwrap() = Some(Arc::clone(&client));

                while let Some(cmd) = rx.recv().await {
                    let c = Arc::clone(&client);
                    let fut = (cmd.run)(c);
                    tokio::spawn(fut);
                }
                *client_slot.lock().unwrap() = None;
                *cmd_tx_holder.lock().unwrap() = None;
                *local_driver_holder.lock().unwrap() = None;
                *rt_slot.lock().unwrap() = None;
                Ok(())
            }
        });

        self.clients.insert(
            client_name.to_owned(),
            SimClientHandle {
                name: client_name.to_owned(),
                data_dir,
                client_keypair,
                failpoints: client_failpoints,
                dial_counts,
                client_slot,
                rt_handle,
                cmd_tx: cmd_tx_slot,
                local_driver: local_driver_slot,
                events: client_events,
                total_events,
                crashed,
                boot_generation,
            },
        );
        self.note_wire_reset_for_client(client_name);

        for _ in 0..600 {
            self.step_once()?;
            if self.clients[client_name].client().is_some() {
                return Ok(());
            }
        }
        bail!("Simulated client '{client_name}' failed to initialize within 600 steps");
    }

    /// Dynamically spawns an additional [`MultiHostClient`] host (e.g. for multi-client race tests).
    pub fn add_client(&mut self, name: &str, desktop_local: bool) -> Result<()> {
        let dir = self._tempdir.path().join(name);
        self.register_client_host(name, dir, desktop_local)?;
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            name,
            "client.add",
            format!("desktop_local={desktop_local}"),
        );
        self.hit("world.multi_client");
        Ok(())
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.stepper.elapsed_ms()
    }

    pub fn now_ms(&self) -> u64 {
        crate::clock::SIM_EPOCH_BASE_MS.saturating_add(self.elapsed_ms())
    }

    pub fn step_count(&self) -> u64 {
        self.stepper.step_count()
    }

    pub fn fault_count(&self) -> u64 {
        self.faults.fault_count()
    }

    pub fn host_was_faulted(&self, name: &str) -> bool {
        let resolved = self.resolve_server_name(name);
        self.faults.host_was_faulted(resolved)
    }

    /// Live-mutable byte-stream fault policy wired into remote TCP streams.
    pub fn stream_fault_policy(&self) -> &StreamFaultPolicy {
        self.faults.stream_fault_policy()
    }

    /// Creates and returns a writable temporary repository directory inside the simulation tempdir.
    pub fn project_dir(&self, name: &str) -> Result<String> {
        let dir = self._tempdir.path().join("repos").join(name);
        std::fs::create_dir_all(&dir)?;
        // Git reports physical worktree roots even when TMPDIR is a symlink.
        Ok(dir.canonicalize()?.to_string_lossy().into_owned())
    }

    /// Returns an isolated absolute file path inside the simulation tempdir (creating parent dirs).
    pub fn temp_file_path(&self, rel: &str) -> Result<PathBuf> {
        let path = self._tempdir.path().join("scratch").join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(path)
    }

    /// Returns the configured [`SimTailscaleVerifier`] handle for `host`, if any.
    pub fn tailscale_verifier(&self, host: &str) -> Option<SimTailscaleVerifier> {
        self.servers
            .get(host)
            .and_then(|s| s.tailscale_verifier.lock().unwrap().clone())
    }

    /// Installs or clears a live [`SimTailscaleVerifier`] on `host` (persisting across bounces).
    pub fn set_tailscale_verifier(
        &mut self,
        host: &str,
        verifier: Option<SimTailscaleVerifier>,
    ) -> Result<()> {
        let handle = self
            .servers
            .get(host)
            .with_context(|| format!("Unknown server host '{host}'"))?;
        *handle.tailscale_verifier.lock().unwrap() = verifier.clone();
        if let Some(srv) = handle.server() {
            srv.set_tailscale_verifier(
                verifier.map(|v| Arc::new(v) as Arc<dyn TailscalePeerVerifier>),
            );
        }
        Ok(())
    }

    /// Overrides the advertised API version on `host` (for `ApiMismatch` testing; persists across bounces).
    pub fn set_desktop_api_override(&mut self, host: &str, api: Option<u32>) -> Result<()> {
        let handle = self
            .servers
            .get(host)
            .with_context(|| format!("Unknown server host '{host}'"))?;
        *handle.desktop_api_override.lock().unwrap() = api;
        if let Some(srv) = handle.server() {
            srv.set_desktop_api_override(api);
        }
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            host,
            "server.api",
            format!("{api:?}"),
        );
        Ok(())
    }

    /// Controls whether `SimWorld` automatically emits virtual-time Herdr control-plane heartbeats
    /// every 15s (default `false` = heartbeats enabled). Set `true` in heartbeat-timeout tests.
    pub fn set_suppress_herdr_heartbeats(&mut self, suppress: bool) {
        self.stepper.set_suppress_herdr_heartbeats(suppress);
    }

    pub fn step_once(&mut self) -> Result<()> {
        if let Some(tag) = self.trace.take_pending_state_row_tag() {
            self.record_state_row(tag);
        }
        self.sim
            .step()
            .map_err(|e| anyhow!("turmoil step error: {e}"))?;
        let elapsed_ms = self.sim.elapsed().as_millis() as u64;
        if self.stepper.record_step(elapsed_ms) {
            for h in self.servers.values() {
                if !h.crashed.load(Ordering::SeqCst) && h.server().is_some() {
                    let _ = h.herdr.maybe_emit_heartbeat(14_000);
                }
            }
        }
        Ok(())
    }

    pub fn advance(&mut self, duration: Duration) -> Result<()> {
        let target = self.sim.elapsed().saturating_add(duration);
        while self.sim.elapsed() < target {
            self.step_once()?;
        }
        Ok(())
    }

    /// Steps virtual time deterministically until `pred` returns `true` or `timeout_ms` elapses.
    pub fn wait_until<F>(&mut self, timeout_ms: u64, mut pred: F) -> Result<()>
    where
        F: FnMut(&Self) -> Result<bool>,
    {
        let deadline = self
            .sim
            .elapsed()
            .saturating_add(Duration::from_millis(timeout_ms));
        loop {
            if pred(self)? {
                return Ok(());
            }
            if self.sim.elapsed() >= deadline {
                self.record_state_row("timeout");
                bail!(
                    "{}",
                    self.trace.format_failure_with_state(
                        &format!(
                            "SimWorld::wait_until timed out after {timeout_ms}ms virtual time"
                        ),
                        Some(&self.state_summary()),
                    )
                );
            }
            self.step_once()?;
        }
    }

    /// Arms a deterministic slow-disk I/O fault (`StorageFaultKind::SlowIo`) on `host` and
    /// records `fault.storage_slow_io` as armed. When the next SQLite write executes on `host`,
    /// the host's virtual [`TurmoilClock`] advances by `delay_ms` (zero wall-clock sleep) and
    /// `fault.storage_slow_io` is recorded as fired.
    pub fn inject_storage_slow_io(&mut self, host: &str, delay_ms: u64) -> Result<()> {
        let resolved = self.resolve_server_name(host).to_owned();
        let handle = self
            .servers
            .get(&resolved)
            .with_context(|| format!("Unknown server host '{host}'"))?;
        crate::trace::record_fault_armed("fault.storage_slow_io");
        handle
            .storage_faults
            .inject_next(StorageFaultKind::SlowIo { delay_ms });
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &resolved,
            "fault.slow_io",
            format!("delay_ms={delay_ms}"),
        );
        Ok(())
    }

    /// Abruptly crashes `host` (`SIGKILL`) and deterministically injects a trailing uncommitted
    /// SQLite WAL truncation/corruption fault into `canban.sqlite-wal` before reboot, recording
    /// `fault.storage_crash_truncate` armed-vs-fired telemetry.
    pub fn crash_server_with_wal_truncate(
        &mut self,
        host: &str,
        mode: WalTruncateMode,
    ) -> Result<()> {
        use std::io::Write as _;

        let resolved = self.resolve_server_name(host).to_owned();
        let wal_path = self
            .servers
            .get(&resolved)
            .with_context(|| format!("Unknown server host '{host}'"))?
            .home
            .join("canban.sqlite-wal");

        crate::trace::record_fault_armed("fault.storage_crash_truncate");
        self.crash_server(&resolved)?;

        let orig_len = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        match mode {
            WalTruncateMode::AppendTornTail => {
                // Append a 137-byte torn uncommitted tail after any committed WAL frames.
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&wal_path)
                    .with_context(|| format!("open {} for torn WAL tail", wal_path.display()))?;
                let torn: [u8; 137] = std::array::from_fn(|i| (i as u8).wrapping_mul(37) ^ 0xA5);
                f.write_all(&torn)?;
                f.flush()?;
            }
            WalTruncateMode::TruncatePartialFrame => {
                if orig_len == 0 {
                    // SQLite already checkpointed and unlinked the WAL on drop; write a torn
                    // 17-byte partial WAL header (< 32-byte header size) to test reopen recovery.
                    let partial_hdr: [u8; 17] = [
                        0x37, 0x7f, 0x06, 0x82, 0x00, 0x2d, 0xe2, 0x18, 0x00, 0x00, 0x10, 0x00,
                        0x00, 0x00, 0x00, 0x01, 0xde,
                    ];
                    std::fs::write(&wal_path, partial_hdr)?;
                } else {
                    // Append an uncommitted 512-byte partial frame and truncate it mid-write to
                    // 137 bytes beyond the committed WAL end so committed frames stay intact.
                    let mut f = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&wal_path)
                        .with_context(|| format!("open {} for WAL truncate", wal_path.display()))?;
                    use std::io::Seek as _;
                    f.seek(std::io::SeekFrom::End(0))?;
                    f.write_all(&[0x5Au8; 512])?;
                    f.flush()?;
                    f.set_len(orig_len + 137)?;
                }
            }
            WalTruncateMode::CorruptUncommittedFrame => {
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&wal_path)
                    .with_context(|| {
                        format!("open {} for corrupt WAL frame", wal_path.display())
                    })?;
                if orig_len == 0 {
                    // Write a 32-byte WAL header (valid magic + 4096 page size, mismatched checksum)
                    // followed by a 4120-byte corrupted uncommitted frame.
                    let mut hdr = [0u8; 32];
                    hdr[0..4].copy_from_slice(&0x377f_0682u32.to_be_bytes());
                    hdr[4..8].copy_from_slice(&3_007_000u32.to_be_bytes());
                    hdr[8..12].copy_from_slice(&4096u32.to_be_bytes());
                    hdr[24..32].copy_from_slice(&[0xBA, 0xAD, 0xF0, 0x0D, 0xCA, 0xFE, 0xBE, 0xEF]);
                    f.write_all(&hdr)?;
                }
                let corrupt_frame = vec![0xAAu8; 24 + 4096];
                f.write_all(&corrupt_frame)?;
                f.flush()?;
            }
        }
        let final_len = std::fs::metadata(&wal_path)
            .with_context(|| format!("stat {} after WAL fault", wal_path.display()))?
            .len();
        anyhow::ensure!(
            final_len > orig_len,
            "WAL crash-truncate fault on '{resolved}' was vacuous (orig_len={orig_len}, final_len={final_len})"
        );
        crate::trace::record_fault_fired("fault.storage_crash_truncate");
        self.hit("fault.storage_crash_truncate");
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &resolved,
            "fault.wal_truncate",
            format!("{mode:?} orig={orig_len} final={final_len}"),
        );
        Ok(())
    }

    pub fn resolve_server_host_name<'a>(&'a self, name: &'a str) -> &'a str {
        self.resolve_server_name(name)
    }

    pub(super) fn resolve_server_name<'a>(&'a self, name: &'a str) -> &'a str {
        if name == "local"
            && !self.servers.contains_key("local")
            && self.servers.contains_key("local-server")
        {
            "local-server"
        } else {
            name
        }
    }

    /// Maps a server host name (e.g. `"local-server"` or `"remote-a"`) to the `host_id`
    /// expected by `MultiHostClient` (`"local"` when `desktop_local == true`, otherwise unchanged).
    pub fn client_host_id_for_server<'a>(&self, host_name: &'a str) -> &'a str {
        if host_name == "local-server" && self.config.desktop_local {
            "local"
        } else {
            host_name
        }
    }

    /// Samples the current process's open file descriptor count (`/proc/self/fd` on Linux,
    /// `/dev/fd` on macOS). Returns `None` on unsupported platforms.
    pub fn sample_open_fd_count() -> Option<usize> {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_dir("/proc/self/fd")
                .ok()
                .map(|entries| entries.count())
        }
        #[cfg(target_os = "macos")]
        {
            std::fs::read_dir("/dev/fd")
                .ok()
                .map(|entries| entries.count())
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            None
        }
    }

    /// End-of-simulation hard gate asserting that no live `AppServer` retains any lingering
    /// active ACP turn (`Connecting`, `PreparingTurn`, `RunningPrompt`, `SteeringNative`, or
    /// `CancellingPrompt`) at quiescence.
    pub fn assert_zero_active_turns(&self) -> Result<()> {
        for (host_name, handle) in &self.servers {
            let Some(srv) = handle.server() else {
                continue;
            };
            let lingering: Vec<_> = srv
                .live_acp_session_snapshots()
                .into_iter()
                .filter(|(_, _, _, phase)| phase.has_active_turn())
                .collect();
            if !lingering.is_empty() {
                bail!(
                    "[{host_name}] End-of-run active_turns leak: {} lingering active ACP turn(s) at quiescence: {:?}",
                    lingering.len(),
                    lingering
                );
            }
        }
        self.hit("world.leak_gate.zero_active_turns_checked");
        Ok(())
    }
}

impl Drop for SimWorld {
    fn drop(&mut self) {
        self.flush_coverage();
        self.flush_wire_telemetry();
    }
}

/// Runs a simulation closure with a constructed [`SimWorld`], automatically attaching full trace
/// & state diagnostics on error and flushing property coverage on exit.
pub fn run_with_world<T, F>(config: SimWorldConfig, f: F) -> Result<T>
where
    F: FnOnce(&mut SimWorld) -> Result<T>,
{
    let mut world = SimWorld::new(config)?;
    let res = f(&mut world).and_then(|v| {
        world.assert_zero_active_turns()?;
        Ok(v)
    });
    world.flush_coverage();
    world.flush_wire_telemetry();
    match res {
        Ok(v) => Ok(v),
        Err(err) => {
            world.record_state_row("failure");
            Err(world.annotate_err(err))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Instant;

    #[test]
    fn same_seed_produces_identical_server_ids_tokens_and_post_bounce_ids() {
        let mut world_a = SimWorld::new(SimWorldConfig::desktop_default(202_677, "unit_det_ids_a"))
            .expect("world_a init");
        let mut world_b = SimWorld::new(SimWorldConfig::desktop_default(202_677, "unit_det_ids_b"))
            .expect("world_b init");
        let world_diff = SimWorld::new(SimWorldConfig::desktop_default(
            202_678,
            "unit_det_ids_diff",
        ))
        .expect("world_diff init");

        let mut distinct_ids = BTreeSet::new();
        for host in ["local-server", "remote-a", "remote-b"] {
            let srv_a = world_a.server(host).expect("srv_a");
            let srv_b = world_b.server(host).expect("srv_b");
            let srv_diff = world_diff.server(host).expect("srv_diff");

            let state_a = srv_a.call("app.state", json!({})).expect("state_a");
            let state_b = srv_b.call("app.state", json!({})).expect("state_b");
            let state_diff = srv_diff.call("app.state", json!({})).expect("state_diff");
            let inst_a = state_a["revision"][1].as_str().expect("state_instance_a");
            let inst_b = state_b["revision"][1].as_str().expect("state_instance_b");
            let inst_diff = state_diff["revision"][1]
                .as_str()
                .expect("state_instance_diff");

            assert_eq!(
                srv_a.server_id(),
                srv_b.server_id(),
                "[{host}] server_id must be identical for the same seed"
            );
            assert_eq!(
                inst_a, inst_b,
                "[{host}] state_instance must be identical for the same seed"
            );
            assert_ne!(
                inst_a, inst_diff,
                "[{host}] different seeds must produce distinct state_instances"
            );
            assert_eq!(
                world_a.servers[host].server_pubkey(),
                world_b.servers[host].server_pubkey(),
                "[{host}] server Noise pubkey must be identical for the same seed"
            );
            assert_ne!(
                srv_a.server_id(),
                srv_diff.server_id(),
                "[{host}] different seeds must produce distinct server_ids"
            );
            assert!(
                distinct_ids.insert(srv_a.server_id().to_owned()),
                "[{host}] each host in a world must derive a unique server_id"
            );
            assert_eq!(
                world_a.servers[host].boot_generation.load(Ordering::SeqCst),
                1
            );
        }

        // Create a project and card directly on remote-a in both worlds -> identical deterministic IDs
        // generated by the host's injected `DeterministicIdGen`.
        let dir_a = world_a.project_dir("det-repo").expect("dir_a");
        let dir_b = world_b.project_dir("det-repo").expect("dir_b");
        let pa = world_a
            .server_call(
                "remote-a",
                "project.create",
                json!({ "name": "Det", "directory": dir_a }),
            )
            .expect("pa");
        let pb = world_b
            .server_call(
                "remote-a",
                "project.create",
                json!({ "name": "Det", "directory": dir_b }),
            )
            .expect("pb");
        let pid_a = pa["id"].as_str().unwrap().to_owned();
        let pid_b = pb["id"].as_str().unwrap().to_owned();
        assert_eq!(pid_a, pid_b, "project ID must be deterministic");

        let pre_card_a = world_a
            .server_call(
                "remote-a",
                "card.create",
                json!({ "project_id": pid_a, "title": "Pre-bounce" }),
            )
            .expect("pre_card_a")["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let pre_card_b = world_b
            .server_call(
                "remote-a",
                "card.create",
                json!({ "project_id": pid_b, "title": "Pre-bounce" }),
            )
            .expect("pre_card_b")["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(pre_card_a, pre_card_b, "card ID must be deterministic");

        // Bounce remote-a in both worlds: persistent server_id stays the same, boot_generation
        // advances, state_instance & newly created card IDs are non-colliding AND identical across
        // both same-seed worlds!
        let pre_server_id = world_a.server("remote-a").unwrap().server_id().to_owned();
        let pre_state_instance = world_a
            .server("remote-a")
            .unwrap()
            .call("app.state", json!({}))
            .unwrap()["revision"][1]
            .as_str()
            .unwrap()
            .to_owned();

        world_a.bounce_server("remote-a").expect("bounce a");
        world_b.bounce_server("remote-a").expect("bounce b");
        world_a.heal_and_quiesce(15_000).expect("heal a");
        world_b.heal_and_quiesce(15_000).expect("heal b");

        assert_eq!(
            world_a.servers["remote-a"]
                .boot_generation
                .load(Ordering::SeqCst),
            2
        );
        assert_eq!(
            world_a.server("remote-a").unwrap().server_id(),
            pre_server_id,
            "server_id must persist across bounce"
        );
        assert_eq!(
            world_b.server("remote-a").unwrap().server_id(),
            pre_server_id
        );
        let post_state_a = world_a
            .server("remote-a")
            .unwrap()
            .call("app.state", json!({}))
            .unwrap()["revision"][1]
            .as_str()
            .unwrap()
            .to_owned();
        let post_state_b = world_b
            .server("remote-a")
            .unwrap()
            .call("app.state", json!({}))
            .unwrap()["revision"][1]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(
            post_state_a, pre_state_instance,
            "post-bounce boot generation must derive a distinct state_instance"
        );
        assert_eq!(
            post_state_a, post_state_b,
            "post-bounce state_instance must remain deterministic across same-seed runs"
        );

        let post_card_a = world_a
            .server_call(
                "remote-a",
                "card.create",
                json!({ "project_id": pid_a, "title": "Post-bounce" }),
            )
            .expect("post_card_a")["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let post_card_b = world_b
            .server_call(
                "remote-a",
                "card.create",
                json!({ "project_id": pid_b, "title": "Post-bounce" }),
            )
            .expect("post_card_b")["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(
            post_card_a, pre_card_a,
            "post-bounce card ID must not collide with pre-bounce card ID"
        );
        assert_eq!(
            post_card_a, post_card_b,
            "post-bounce card ID must be identical across same-seed runs"
        );
    }

    #[test]
    fn sim_world_boot_and_agent_launch_incur_zero_login_shell_probe() {
        // Drop any cached host login-shell snapshot so any accidental call into
        // `canban_exec::local_shell_env_snapshot()` / `local_search_paths()` would trigger a real
        // interactive login-shell probe (~3s) and inject host env values instead of SimExec's.
        canban_exec::invalidate_local_shell_env_cache();
        let started = Instant::now();

        let mut cfg = SimWorldConfig::desktop_default(202_699, "unit_zero_shell_probe");
        cfg.remote_hosts = vec!["remote-a".into()];
        let mut world = SimWorld::new(cfg).expect("world init");

        // Exercise host-env, catalog, diagnostics, and env preview RPCs on remote-a.
        let srv = world.server("remote-a").expect("remote-a server");
        let refreshed = srv
            .call("host.env.refresh", json!({}))
            .expect("host.env.refresh");
        assert_eq!(
            refreshed["shell"].as_str(),
            Some("/bin/sh"),
            "host.env.refresh must read SimExec::shell_env(), not host login shell"
        );
        assert_eq!(refreshed["var_count"].as_u64(), Some(4));
        let _ = srv.call("agent.catalog", json!({})).expect("agent.catalog");
        let _ = srv
            .call("diagnostics.status", json!({}))
            .expect("diagnostics.status");
        let preview = srv.call("env.preview", json!({})).expect("env.preview");
        let preview_path = preview["rows"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["key"].as_str() == Some("PATH")))
            .and_then(|r| r["display_value"].as_str());
        assert_eq!(
            preview_path,
            Some("/sim/bin:/usr/bin:/bin"),
            "env.preview must resolve PATH from SimExec::shell_env(), not host login shell"
        );

        // Launch a real agent terminal through `terminal.create` (which exercises both
        // `canban_runtimes::executable_with_runner` and
        // `canban_herdr::Client::launch_with_policy_unset_and_size`).
        let dir = world.project_dir("zero-probe-proj").expect("project_dir");
        let proj = world
            .client_call(
                "project.create",
                json!({ "host_id": "remote-a", "name": "ZeroProbe", "directory": dir }),
                None,
            )
            .expect("project.create");
        let pid = proj["id"].as_str().unwrap().to_owned();
        let _ = world
            .client_call(
                "terminal.create",
                json!({
                    "project_id": pid,
                }),
                Some(&pid),
            )
            .expect("terminal.create");

        let herdr = world.herdr("remote-a").expect("remote-a herdr");
        let addrs = herdr.terminal_addresses();
        assert!(
            !addrs.is_empty(),
            "expected terminal.create to launch a simulated terminal in SimHerdr"
        );
        assert!(
            world.servers["remote-a"].exec.blocked_commands().is_empty(),
            "unexpected OS commands blocked during zero-probe test: {:?}",
            world.servers["remote-a"].exec.blocked_commands()
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cold-start SimWorld + terminal launch took {:?} (>= 2s implies a real shell probe leaked!)",
            started.elapsed()
        );
    }

    #[test]
    fn local_server_bounce_refreshes_local_driver_transport() {
        let mut cfg = SimWorldConfig::desktop_default(888_010, "unit_local_bounce_transport");
        cfg.remote_hosts = vec!["remote-a".into()];
        let mut world = SimWorld::new(cfg).expect("world init");

        let driver = world.clients[PRIMARY_CLIENT]
            .local_driver
            .lock()
            .unwrap()
            .clone()
            .expect("desktop client must have SimLocalHostDriver");
        let pre_transport = driver.transport();
        let pre_t = Arc::clone(&pre_transport);
        let pre_ping = world
            .client_exec(10_000, move |_| async move {
                pre_t.call_async("app.ping", &json!({})).await
            })
            .expect("pre-bounce local transport app.ping");
        let pre_srv_id = pre_ping["server_id"].as_str().unwrap().to_owned();

        // Bounce `local-server`: `SimLocalHostDriver::transport()` must swap to a fresh
        // `ClientTransport` connected to the new `local-server` Turmoil listener!
        world
            .bounce_server("local-server")
            .expect("bounce local-server");
        let post_transport = driver.transport();
        assert!(
            !Arc::ptr_eq(&pre_transport, &post_transport),
            "SimLocalHostDriver::transport() must refresh after bounce_server(\"local-server\")"
        );
        let post_t = Arc::clone(&post_transport);
        let post_ping = world
            .client_exec(10_000, move |_| async move {
                post_t.call_async("app.ping", &json!({})).await
            })
            .expect("post-bounce local transport app.ping must succeed on new listener");
        assert_eq!(
            post_ping["server_id"].as_str(),
            Some(pre_srv_id.as_str()),
            "bounced local-server must retain its persistent server_id"
        );

        // Mutations on `local` AND push events from the bounced `local-server` work seamlessly.
        let dir = world.project_dir("post-bounce-local").expect("dir");
        let proj = world
            .client_call(
                "project.create",
                json!({ "host_id": "local", "name": "Post Bounce Local", "directory": dir }),
                None,
            )
            .expect("local project.create after bounce");
        let pid = proj["id"].as_str().unwrap().to_owned();
        let _ = world.drain_client_events();
        let _ = world
            .server_call(
                "local-server",
                "card.create",
                json!({ "project_id": pid, "title": "Server Push After Local Bounce" }),
            )
            .expect("direct local-server card.create");
        world
            .wait_until(10_000, |w| Ok(!w.drain_client_events().is_empty()))
            .expect("local_push_supervisor must receive push events after local-server bounce");
        world.heal_and_quiesce(10_000).expect("heal_and_quiesce");
        crate::oracle::InvariantOracle::default()
            .check_quiescent_invariants(&world)
            .expect("quiescent invariants after local-server bounce");
    }

    #[test]
    fn storage_faults_persist_across_server_bounce_and_clear_on_heal() {
        let cfg = SimWorldConfig::desktop_default(888_020, "unit_storage_faults");
        let mut world = SimWorld::new(cfg).expect("world init");

        for host in ["local-server", "remote-a", "remote-b"] {
            assert!(
                world.storage_faults(host).is_some(),
                "expected storage_faults injector for {host}"
            );
        }
        assert!(world.storage_faults("no-such-host").is_none());

        let pre_ptr = Arc::clone(world.storage_faults("remote-a").unwrap());
        world.bounce_server("remote-a").expect("bounce remote-a");
        let post_ptr = Arc::clone(world.storage_faults("remote-a").unwrap());
        assert!(
            Arc::ptr_eq(&pre_ptr, &post_ptr),
            "per-host StorageFaultInjector must persist across bounce_server"
        );

        let dir = world.project_dir("sf-unit").expect("dir");
        post_ptr.inject_next(StorageFaultKind::Busy);
        let err = world
            .server_call(
                "remote-a",
                "project.create",
                json!({ "name": "SF", "directory": dir }),
            )
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("SQLITE_BUSY"),
            "expected SQLITE_BUSY after bounce, got {err:#}"
        );
        assert_eq!(post_ptr.triggered_count(), 1);

        // Pending storage faults are cleared by heal_and_quiesce().
        post_ptr.inject_next(StorageFaultKind::IoError);
        world.heal_and_quiesce(10_000).expect("heal");
        let ok = world
            .server_call(
                "remote-a",
                "project.create",
                json!({ "name": "SF-Clean", "directory": dir }),
            )
            .expect("write after heal_and_quiesce must succeed");
        assert!(ok["id"].as_str().is_some());
        assert_eq!(post_ptr.triggered_count(), 1);
    }

    #[test]
    fn failpoints_persist_across_bounce_emit_observer_telemetry_and_clear_on_heal() {
        use canban_types::{
            FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB, FP_OUTBOX_MID_WRITE_TRUNCATE, FailpointAction,
        };

        crate::trace::reset_thread_coverage();
        let mut cfg = SimWorldConfig::desktop_default(888_030, "unit_failpoints_wiring");
        cfg.remote_hosts = vec!["remote-a".into()];
        let mut world = SimWorld::new(cfg).expect("world init");

        let host_fp_pre = world.failpoints("remote-a");
        let local_fp = world.failpoints("local");
        assert!(Arc::ptr_eq(&local_fp, &world.failpoints("local-server")));
        let client_fp_pre = world.client_failpoints(PRIMARY_CLIENT);
        assert!(world.try_failpoints("no-such-host").is_none());
        assert!(world.try_client_failpoints("no-such-client").is_none());

        world.bounce_server("remote-a").expect("bounce remote-a");
        world.bounce_client().expect("bounce ui-client");
        assert!(
            Arc::ptr_eq(&host_fp_pre, &world.failpoints("remote-a")),
            "per-host Failpoints must persist across bounce_server"
        );
        assert!(
            Arc::ptr_eq(&client_fp_pre, &world.client_failpoints(PRIMARY_CLIENT)),
            "per-client Failpoints must persist across bounce_client"
        );

        // Arm & fire a server failpoint via terminal.create -> observer mirrors into thread coverage.
        let dir = world.project_dir("fp-wire-dir").expect("dir");
        host_fp_pre.arm(
            FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB,
            FailpointAction::FailOnce("unit-herdr-fp".into()),
        );
        let created = world
            .server_call(
                "remote-a",
                "terminal.create",
                json!({ "cwd": dir, "request_key": "unit-fp-term" }),
            )
            .expect("terminal.create returns unknown entry on failpoint");
        assert_eq!(created["runtime"]["state"], "unknown");
        assert_eq!(
            host_fp_pre
                .stats_for(FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB)
                .fired,
            1
        );

        // Arm an unhit client failpoint and verify heal_and_quiesce disarms it cleanly.
        client_fp_pre.arm(
            FP_OUTBOX_MID_WRITE_TRUNCATE,
            FailpointAction::FailAlways("unit-cleared-on-heal".into()),
        );
        assert!(client_fp_pre.is_armed(FP_OUTBOX_MID_WRITE_TRUNCATE));
        world.heal_and_quiesce(15_000).expect("heal_and_quiesce");
        assert!(
            !client_fp_pre.is_armed(FP_OUTBOX_MID_WRITE_TRUNCATE),
            "heal_and_quiesce must disarm client failpoints"
        );

        let cov = crate::trace::take_thread_coverage();
        assert_eq!(
            cov.fault_armed_count(FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB),
            1
        );
        assert_eq!(
            cov.fault_fired_count(FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB),
            1
        );
        assert_eq!(cov.fault_armed_count(FP_OUTBOX_MID_WRITE_TRUNCATE), 1);
    }

    #[test]
    fn framed_local_transport_routes_over_serve_local_stream_and_recovers_after_bounce() {
        crate::trace::reset_thread_coverage();
        let mut cfg = SimWorldConfig::desktop_default(888_040, "unit_framed_local");
        cfg.remote_hosts = vec!["remote-a".into()];
        cfg.framed_local_transport = true;
        let mut world = SimWorld::new(cfg).expect("world init with framed_local_transport");

        let dir = world.project_dir("framed-local-repo").expect("dir");
        let proj = world
            .client_call(
                "project.create",
                json!({ "host_id": "local", "name": "Framed Local Proj", "directory": dir }),
                None,
            )
            .expect("framed local project.create");
        let pid = proj["id"].as_str().unwrap().to_owned();
        let card = world
            .client_call(
                "card.create",
                json!({ "project_id": pid, "title": "Framed Local Card" }),
                Some(&pid),
            )
            .expect("framed local card.create");
        let cid = card["id"].as_str().unwrap().to_owned();

        // Verify local merged snapshot reflects the framed write immediately.
        let snap = world.client_merged_snapshot().expect("merged snapshot");
        assert!(snap.cards.iter().any(|c| c.id == cid));

        // Bounce `"local"` using the alias -> old framed listener stops, client reconnects to new listener!
        let spawned = world
            .client_spawn(
                "card.update",
                json!({
                    "card_id": cid,
                    "revision": card["revision"],
                    "title": "Mid-Bounce Framed Write",
                    "request_key": "framed-mid-bounce-1",
                }),
                Some(&pid),
            )
            .expect("spawn framed local rpc");
        world.bounce_server("local").expect("bounce_server(local)");
        let _mid_res = world.await_call(spawned, 10_000);

        // Post-bounce framed RPC succeeds cleanly over the restarted local listener.
        let ping = world
            .client_call("app.ping", json!({ "host_id": "local" }), None)
            .expect("post-bounce framed local app.ping");
        assert!(ping["server_id"].as_str().is_some());

        // Direct server mutation converges naturally via framed_local_watcher + quiesce_natural!
        let _ = world
            .server_call(
                "local",
                "card.create",
                json!({ "project_id": pid, "title": "Server Direct Framed Watch" }),
            )
            .expect("server_call local card.create");
        world
            .quiesce_natural(15_000)
            .expect("natural quiesce with framed local transport");
        let post_snap = world.client_merged_snapshot().expect("post merged snap");
        assert!(
            post_snap
                .cards
                .iter()
                .any(|c| c.title == "Server Direct Framed Watch"),
            "framed_local_watcher must converge server-side local writes naturally"
        );
        crate::oracle::InvariantOracle::default()
            .check_quiescent_invariants(&world)
            .expect("quiescent invariants with framed_local_transport");
        world.flush_coverage();
        let cov = crate::trace::take_thread_coverage();
        assert!(
            cov.count("transport.local_framed_rpc") >= 4,
            "expected transport.local_framed_rpc coverage hits, got {}",
            cov.count("transport.local_framed_rpc")
        );
    }
}
