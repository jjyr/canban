//! Client/server RPC execution, telemetry & coverage accounting, wire-dedup tracking, and
//! `MultiHostClient` merged-state / transport accessors on [`SimWorld`].

use super::{
    PRIMARY_CLIENT, SimWorld, WEB_CLIENT_HOST, derive_host_seed,
    local_driver::{
        ClientCallHandle, ClientCommand, SimClientLocalDispatcher, is_live_wire_rpc_response,
        is_wire_dedup_audited_rpc,
    },
};
use crate::{
    acp_fake::SimAcpTransport,
    channel_fake::SimChannelTransport,
    exec::SimExec,
    github::SimGitHubHost,
    herdr::SimHerdr,
    trace::CoverageTracker,
    web_push_fake::SimWebPushTransport,
    wire_telemetry::{
        ChannelPayloadTotals, RpcPayloadSample, WireChannel, WireDedupAudit, WirePayloadTracker,
    },
};
use anyhow::{Context, Result, anyhow, bail};
use canban_app_server::AppServer;
use canban_client::{ClientEvent, MultiHostClient, RemoteTransportWireSnapshot};
use canban_storage::StorageFaultInjector;
use canban_transport::{
    ClientTransport, DeterministicNoiseRng, NoiseKeypair, NoiseRngFactory, TcpAuthMode,
    TransportWireStats,
};
use canban_types::{
    Failpoints, GlobalEnvSyncStatus, HostConnectionState, HostSummary, RuntimeState, Snapshot,
    SyncAction, SyncItemView,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    future::Future,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;

/// Private coverage, wire payload telemetry, and wire-dedup sub-owner on [`SimWorld`].
///
/// Encapsulates per-world property coverage, incremental wire-byte watermarks across
/// Noise/ACP/Channel boundaries, and the shared [`WireDedupAudit`] oracle.
pub(super) struct SimTelemetryState {
    coverage: Mutex<CoverageTracker>,
    wire_telemetry: Mutex<WirePayloadTracker>,
    wire_dedup: Arc<WireDedupAudit>,
    transport_wire_watermarks: Mutex<BTreeMap<(String, u64, String, u64), TransportWireStats>>,
    acp_telemetry_watermarks: Mutex<BTreeMap<String, usize>>,
}

impl SimTelemetryState {
    pub(super) fn new() -> Self {
        Self {
            coverage: Mutex::new(CoverageTracker::new()),
            wire_telemetry: Mutex::new(WirePayloadTracker::new()),
            wire_dedup: Arc::new(WireDedupAudit::new()),
            transport_wire_watermarks: Mutex::new(BTreeMap::new()),
            acp_telemetry_watermarks: Mutex::new(BTreeMap::new()),
        }
    }

    pub(super) fn hit(&self, property: &str) {
        self.coverage.lock().unwrap().hit(property);
    }

    pub(super) fn coverage_counts(&self) -> BTreeMap<String, u64> {
        self.coverage.lock().unwrap().counts().clone()
    }

    pub(super) fn flush_coverage(&self) {
        let mut cov = self.coverage.lock().unwrap();
        if !cov.is_empty() {
            let drained = std::mem::take(&mut *cov);
            crate::trace::merge_into_thread_coverage(&drained);
        }
    }

    pub(super) fn wire_dedup(&self) -> Arc<WireDedupAudit> {
        Arc::clone(&self.wire_dedup)
    }

    pub(super) fn record_wire_rpc(
        &self,
        channel: WireChannel,
        method: &str,
        req: &Value,
        resp: &Value,
    ) -> RpcPayloadSample {
        self.wire_telemetry
            .lock()
            .unwrap()
            .record_rpc(channel, method, req, resp)
    }

    pub(super) fn sample_remote_transport_wire_stats(
        &self,
        clients: &BTreeMap<String, super::SimClientHandle>,
    ) -> Vec<(String, RemoteTransportWireSnapshot)> {
        let mut snapshots = Vec::new();
        let mut watermarks = self.transport_wire_watermarks.lock().unwrap();
        let mut tracker = self.wire_telemetry.lock().unwrap();
        for (client_name, handle) in clients {
            let Some(client) = handle.client() else {
                continue;
            };
            let boot_gen = handle.boot_generation.load(Ordering::SeqCst);
            for snap in client.remote_transport_wire_stats() {
                let key = (
                    client_name.clone(),
                    boot_gen,
                    snap.host_id.clone(),
                    snap.conn_gen,
                );
                let prev = watermarks.get(&key).copied().unwrap_or_default();
                let delta = TransportWireStats {
                    raw_bytes: snap.stats.raw_bytes.saturating_sub(prev.raw_bytes),
                    wire_bytes: snap.stats.wire_bytes.saturating_sub(prev.wire_bytes),
                    compressed_frames: snap
                        .stats
                        .compressed_frames
                        .saturating_sub(prev.compressed_frames),
                    total_frames: snap.stats.total_frames.saturating_sub(prev.total_frames),
                };
                if delta.total_frames > 0 || delta.raw_bytes > 0 {
                    tracker.record_transport_wire_stats(delta);
                }
                watermarks.insert(key, snap.stats);
                snapshots.push((client_name.clone(), snap));
            }
        }
        snapshots
    }

    pub(super) fn wire_telemetry_report(&self) -> String {
        self.wire_telemetry.lock().unwrap().format_report()
    }

    pub(super) fn wire_channel_totals(&self, channel: WireChannel) -> ChannelPayloadTotals {
        self.wire_telemetry.lock().unwrap().channel_totals(channel)
    }

    pub(super) fn wire_transport_totals(&self) -> canban_transport::TransportWireStats {
        self.wire_telemetry.lock().unwrap().transport_wire_stats()
    }

    pub(super) fn sample_acp_prompt_telemetry(
        &self,
        servers: &BTreeMap<String, super::SimServerHandle>,
    ) {
        let mut tracker = self.wire_telemetry.lock().unwrap();
        let mut watermarks = self.acp_telemetry_watermarks.lock().unwrap();
        for (host_name, handle) in servers {
            let records = handle.acp.prompt_telemetry();
            let prev = watermarks.get(host_name).copied().unwrap_or(0);
            if records.len() > prev {
                for rec in &records[prev..] {
                    tracker.record_acp_prompt_telemetry(rec);
                }
                watermarks.insert(host_name.clone(), records.len());
            }
        }
    }

    pub(super) fn sample_channel_outbound_telemetry(
        &self,
        servers: &BTreeMap<String, super::SimServerHandle>,
    ) {
        let mut tracker = self.wire_telemetry.lock().unwrap();
        for handle in servers.values() {
            let delta = handle.channel_transport.take_outbound_telemetry_delta();
            if delta.total_ops > 0 {
                tracker.record_channel_outbound_summary(&delta);
            }
        }
    }

    pub(super) fn flush_wire_telemetry(&self, servers: &BTreeMap<String, super::SimServerHandle>) {
        self.sample_acp_prompt_telemetry(servers);
        self.sample_channel_outbound_telemetry(servers);
        let mut wt = self.wire_telemetry.lock().unwrap();
        if !wt.is_empty() {
            let drained = std::mem::take(&mut *wt);
            crate::wire_telemetry::merge_into_thread_wire_telemetry(&drained);
        }
    }
}

impl SimWorld {
    pub fn hit(&self, property: &str) {
        self.telemetry.hit(property);
    }

    /// Returns a snapshot of property-coverage counts recorded on this world so far.
    pub fn coverage_counts(&self) -> BTreeMap<String, u64> {
        self.telemetry.coverage_counts()
    }

    /// Flushes this world's recorded coverage counts into the thread-local coverage collector.
    pub fn flush_coverage(&self) {
        self.telemetry.flush_coverage();
    }

    /// Records an RPC request/response wire payload sample on this world's per-world tracker.
    pub fn record_wire_rpc(
        &self,
        channel: WireChannel,
        method: &str,
        req: &Value,
        resp: &Value,
    ) -> RpcPayloadSample {
        self.telemetry.record_wire_rpc(channel, method, req, resp)
    }

    /// Samples real `Noise_XX + yamux/1` transport wire stats from all live simulated clients'
    /// connected remote hosts, recording any incremental delta since the previous sample into this
    /// world's [`WirePayloadTracker`], and returns the current live snapshots.
    pub fn sample_remote_transport_wire_stats(&self) -> Vec<(String, RemoteTransportWireSnapshot)> {
        self.telemetry
            .sample_remote_transport_wire_stats(&self.clients)
    }

    /// Returns a formatted ASCII report of this world's recorded wire payload telemetry.
    pub fn wire_telemetry_report(&self) -> String {
        self.telemetry.wire_telemetry_report()
    }

    pub fn wire_channel_totals(&self, channel: WireChannel) -> ChannelPayloadTotals {
        self.telemetry.wire_channel_totals(channel)
    }

    pub fn wire_transport_totals(&self) -> canban_transport::TransportWireStats {
        self.telemetry.wire_transport_totals()
    }

    /// Samples newly recorded ACP wire prompt telemetry from every host's [`SimAcpTransport`]
    /// into this world's [`WirePayloadTracker`] without double-counting.
    pub fn sample_acp_prompt_telemetry(&self) {
        self.telemetry.sample_acp_prompt_telemetry(&self.servers);
    }

    /// Samples newly recorded channel outbound telemetry from every host's
    /// [`SimChannelTransport`] into this world's [`WirePayloadTracker`] without double-counting.
    pub fn sample_channel_outbound_telemetry(&self) {
        self.telemetry
            .sample_channel_outbound_telemetry(&self.servers);
    }

    /// Flushes this world's wire payload telemetry into the worker-thread-local accumulator.
    pub fn flush_wire_telemetry(&self) {
        self.telemetry.flush_wire_telemetry(&self.servers);
    }

    /// Returns this world's universal [`WireDedupAudit`] oracle shared across all
    /// `MultiHostClient` and WebUI wire streams.
    pub fn wire_dedup_audit(&self) -> Arc<WireDedupAudit> {
        self.telemetry.wire_dedup()
    }

    /// Returns the deterministic `WireDedupAudit` connection ID for `(client_id, host_id)`
    /// matching the current `(client_boot_gen, server_boot_gen)` pair.
    pub fn wire_connection_id(&self, client_id: &str, host_id: &str) -> String {
        let srv_key = self.resolve_server_name(host_id);
        let srv_gen = self
            .servers
            .get(srv_key)
            .map(|s| s.boot_generation.load(Ordering::SeqCst))
            .unwrap_or(0);
        let cli_gen = self
            .clients
            .get(client_id)
            .map(|c| c.boot_generation.load(Ordering::SeqCst))
            .unwrap_or(0);
        format!("{client_id}->{srv_key}#c{cli_gen}:s{srv_gen}")
    }

    pub(super) fn note_wire_reset_for_server(&self, server_name: &str) {
        let resolved = self.resolve_server_name(server_name);
        let client_host_id = self.client_host_id_for_server(resolved);
        for cname in self.clients.keys() {
            self.telemetry.wire_dedup.note_client_reset(cname, resolved);
            if client_host_id != resolved {
                self.telemetry
                    .wire_dedup
                    .note_client_reset(cname, client_host_id);
            }
        }
        self.telemetry
            .wire_dedup
            .note_client_reset(WEB_CLIENT_HOST, resolved);
    }

    pub(super) fn note_wire_transport_reconnect_for_server(&self, server_name: &str) {
        let resolved = self.resolve_server_name(server_name);
        let client_host_id = self.client_host_id_for_server(resolved);
        for cname in self.clients.keys() {
            self.telemetry
                .wire_dedup
                .note_transport_reconnect(cname, resolved);
            if client_host_id != resolved {
                self.telemetry
                    .wire_dedup
                    .note_transport_reconnect(cname, client_host_id);
            }
        }
        self.telemetry
            .wire_dedup
            .note_transport_reconnect(WEB_CLIENT_HOST, resolved);
    }

    pub(super) fn note_wire_reset_for_client(&self, client_name: &str) {
        for host_name in self.servers.keys() {
            let client_host_id = self.client_host_id_for_server(host_name);
            self.telemetry
                .wire_dedup
                .note_client_reset(client_name, host_name);
            if client_host_id != host_name {
                self.telemetry
                    .wire_dedup
                    .note_client_reset(client_name, client_host_id);
            }
        }
    }

    pub(super) fn note_wire_transport_reconnect_for_client(&self, client_name: &str) {
        for host_name in self.servers.keys() {
            let client_host_id = self.client_host_id_for_server(host_name);
            self.telemetry
                .wire_dedup
                .note_transport_reconnect(client_name, host_name);
            if client_host_id != host_name {
                self.telemetry
                    .wire_dedup
                    .note_transport_reconnect(client_name, client_host_id);
            }
        }
    }

    pub fn client_local_dispatcher(&self, client_id: &str) -> Option<SimClientLocalDispatcher> {
        let handle = self.clients.get(client_id)?;
        Some(SimClientLocalDispatcher {
            cmd_tx: Arc::clone(&handle.cmd_tx),
            local_driver: Arc::clone(&handle.local_driver),
        })
    }

    pub fn server(&self, name: &str) -> Option<Arc<AppServer>> {
        let key = self.resolve_server_name(name);
        self.servers.get(key).and_then(|s| s.server())
    }

    pub fn server_rt_handle(&self, name: &str) -> Option<tokio::runtime::Handle> {
        let key = self.resolve_server_name(name);
        self.servers
            .get(key)
            .and_then(|s| s.rt_handle.lock().unwrap().clone())
    }

    pub fn shared_elapsed_ms(&self) -> Arc<AtomicU64> {
        self.stepper.shared_elapsed_ms()
    }

    pub fn herdr(&self, name: &str) -> Option<Arc<SimHerdr>> {
        let key = self.resolve_server_name(name);
        self.servers.get(key).map(|s| Arc::clone(&s.herdr))
    }

    pub fn acp(&self, name: &str) -> Option<Arc<SimAcpTransport>> {
        let key = self.resolve_server_name(name);
        self.servers.get(key).map(|s| Arc::clone(&s.acp))
    }

    pub fn swarm_source(&self, name: &str) -> Option<Arc<crate::swarm_fake::SimSwarmSource>> {
        let key = self.resolve_server_name(name);
        self.servers.get(key).map(|s| Arc::clone(&s.swarm_source))
    }

    pub fn channel_transport(&self, name: &str) -> Option<Arc<SimChannelTransport>> {
        let key = self.resolve_server_name(name);
        self.servers
            .get(key)
            .map(|s| Arc::clone(&s.channel_transport))
    }

    pub fn web_push(&self, name: &str) -> Option<Arc<SimWebPushTransport>> {
        let key = self.resolve_server_name(name);
        self.servers.get(key).map(|s| Arc::clone(&s.web_push))
    }

    pub fn github_host(&self, name: &str) -> Option<Arc<SimGitHubHost>> {
        let key = self.resolve_server_name(name);
        self.servers.get(key).map(|s| Arc::clone(&s.github))
    }

    pub fn exec_runner(&self, name: &str) -> Option<Arc<SimExec>> {
        let key = self.resolve_server_name(name);
        self.servers.get(key).map(|s| Arc::clone(&s.exec))
    }

    /// Returns the per-host [`StorageFaultInjector`] attached to `host_name` (persists across
    /// `bounce_server` on the same host and is cleared by `heal_and_quiesce`).
    pub fn storage_faults(&self, host_name: &str) -> Option<&Arc<StorageFaultInjector>> {
        let key = self.resolve_server_name(host_name);
        self.servers.get(key).map(|s| &s.storage_faults)
    }

    /// Returns the per-host [`Failpoints`] registry attached to `host` (persists across
    /// `bounce_server` on the same host, mirrors arm/fire events into coverage telemetry,
    /// and is cleared by `heal_and_quiesce`). Panics if `host` is not a registered server host.
    pub fn failpoints(&self, host: &str) -> Arc<Failpoints> {
        self.try_failpoints(host)
            .unwrap_or_else(|| panic!("Unknown simulated server host '{host}'"))
    }

    /// Non-panicking lookup for the per-host [`Failpoints`] registry attached to `host`.
    pub fn try_failpoints(&self, host: &str) -> Option<Arc<Failpoints>> {
        let key = self.resolve_server_name(host);
        self.servers.get(key).map(|s| Arc::clone(&s.failpoints))
    }

    /// Returns the per-client [`Failpoints`] registry attached to `client` (persists across
    /// `bounce_client`, mirrors arm/fire events into coverage telemetry, and is cleared by
    /// `heal_and_quiesce`). Panics if `client` is not a registered simulated client.
    pub fn client_failpoints(&self, client: &str) -> Arc<Failpoints> {
        self.try_client_failpoints(client)
            .unwrap_or_else(|| panic!("Unknown simulated client host '{client}'"))
    }

    /// Non-panicking lookup for the per-client [`Failpoints`] registry attached to `client`.
    pub fn try_client_failpoints(&self, client: &str) -> Option<Arc<Failpoints>> {
        self.clients.get(client).map(|c| Arc::clone(&c.failpoints))
    }

    /// Returns the total number of remote connector dial attempts initiated by `client_id`
    /// toward `host_id` across the lifetime of this simulation world.
    pub fn client_dial_count(&self, client_id: &str, host_id: &str) -> u64 {
        self.clients
            .get(client_id)
            .and_then(|c| c.dial_counts.lock().unwrap().get(host_id).copied())
            .unwrap_or(0)
    }

    /// Traced direct RPC against a server host (`AppServer::call`), recording the actor in `trace`.
    pub fn server_call(&mut self, host: &str, method: &str, params: Value) -> Result<Value> {
        let key = self.resolve_server_name(host).to_owned();
        let srv = self
            .server(&key)
            .with_context(|| format!("Server host '{host}' is not running"))?;
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &key,
            "server.rpc",
            method,
        );
        srv.call(method, params)
    }

    pub fn client(&self) -> Arc<MultiHostClient> {
        self.client_named(PRIMARY_CLIENT)
            .expect("ui-client initialized")
    }

    pub fn client_named(&self, client_id: &str) -> Option<Arc<MultiHostClient>> {
        self.clients.get(client_id).and_then(|c| c.client())
    }

    /// Returns the names of all live (non-crashed, initialized) simulated clients in deterministic order.
    pub fn client_names(&self) -> Vec<String> {
        self.clients
            .iter()
            .filter(|(_, h)| !h.crashed.load(Ordering::SeqCst) && h.client().is_some())
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub fn client_data_dir_named(&self, client_id: &str) -> Option<&Path> {
        self.clients.get(client_id).map(|c| c.data_dir.as_path())
    }

    pub fn drain_client_events(&self) -> Vec<ClientEvent> {
        self.drain_client_events_named(PRIMARY_CLIENT)
    }

    pub fn drain_client_events_named(&self, client_id: &str) -> Vec<ClientEvent> {
        let Some(handle) = self.clients.get(client_id) else {
            return Vec::new();
        };
        handle.events.lock().unwrap().drain(..).collect()
    }

    /// Executes an arbitrary typed async operation inside `client_id`'s Turmoil Tokio runtime,
    /// pumping `sim.step()` deterministically until the future resolves (or `timeout_ms` elapse).
    pub fn client_run_on<T, F, Fut>(&mut self, client_id: &str, timeout_ms: u64, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<MultiHostClient>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let tx_sender = self
            .clients
            .get(client_id)
            .and_then(|c| c.cmd_tx.lock().unwrap().clone())
            .with_context(|| {
                format!("Simulated client '{client_id}' is crashed or uninitialized")
            })?;
        let (tx, mut rx) = mpsc::unbounded_channel::<Result<T>>();
        tx_sender
            .send(ClientCommand {
                run: Box::new(move |c| {
                    Box::pin(async move {
                        let _ = tx.send(f(c).await);
                    })
                }),
            })
            .map_err(|_| anyhow!("'{client_id}' command channel closed"))?;
        let deadline = self
            .sim
            .elapsed()
            .saturating_add(Duration::from_millis(timeout_ms));
        loop {
            if let Ok(res) = rx.try_recv() {
                return res;
            }
            if self.sim.elapsed() >= deadline {
                self.record_state_row("timeout");
                bail!(
                    "{}",
                    self.trace.format_failure_with_state(
                        &format!(
                            "SimWorld::client_run_on({client_id}) timed out after {timeout_ms}ms virtual time"
                        ),
                        Some(&self.state_summary()),
                    )
                );
            }
            self.step_once()?;
        }
    }

    /// Executes an async `Result<Value>` operation inside `client_id`'s Turmoil Tokio runtime.
    pub fn client_exec_on<F, Fut>(
        &mut self,
        client_id: &str,
        timeout_ms: u64,
        f: F,
    ) -> Result<Value>
    where
        F: FnOnce(Arc<MultiHostClient>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Value>> + Send + 'static,
    {
        self.client_run_on(client_id, timeout_ms, f)
    }

    /// Returns the static Noise X25519 keypair of simulated client `client_id`.
    pub fn client_keypair(&self, client_id: &str) -> Result<Arc<NoiseKeypair>> {
        self.clients
            .get(client_id)
            .map(|c| Arc::clone(&c.client_keypair))
            .with_context(|| format!("Simulated client '{client_id}' not found"))
    }

    /// Creates a deterministic Noise RNG factory derived from `(world.seed, label)`.
    pub fn noise_rng(&self, label: &str) -> Arc<dyn NoiseRngFactory> {
        DeterministicNoiseRng::arc(canban_types::deterministic_id_gen(derive_host_seed(
            self.config.seed,
            label,
            0,
        )))
    }

    /// Generates a fresh deterministic Noise keypair derived from `(world.seed, label)`.
    pub fn ephemeral_keypair(&self, label: &str) -> Result<Arc<NoiseKeypair>> {
        let rng = self.noise_rng(label);
        Ok(Arc::new(NoiseKeypair::generate_with_rng(rng.as_ref())?))
    }

    /// Opens a raw Noise-encrypted `yamux/1` [`ClientTransport`] over `turmoil::net::TcpStream`
    /// from inside `client_id`'s Turmoil host (for `transport_auth` pairing, revocation, and
    /// Tailscale WhoIs testing).
    pub fn connect_raw_transport_on(
        &mut self,
        client_id: &str,
        addr: &str,
        client_keypair: Arc<NoiseKeypair>,
        server_pubkey: Option<String>,
        auth: TcpAuthMode,
        device_name: &str,
    ) -> Result<Arc<ClientTransport>> {
        let addr_owned = canban_types::normalize_daemon_addr(addr);
        let dev_owned = device_name.to_owned();
        let noise_rng = self.noise_rng(&format!(
            "raw:{client_id}:{addr_owned}:{}",
            self.step_count()
        ));
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            client_id,
            "net.connect",
            format!("{addr_owned} dev={dev_owned}"),
        );
        self.client_run_on(client_id, 30_000, move |_| async move {
            let stream = turmoil::net::TcpStream::connect(addr_owned.as_str())
                .await
                .with_context(|| format!("turmoil connect {addr_owned}"))?;
            let transport = ClientTransport::connect_stream_async(
                stream,
                addr_owned,
                server_pubkey,
                auth,
                dev_owned,
                client_keypair.as_ref(),
                noise_rng.as_ref(),
            )
            .await?;
            Ok(Arc::new(transport))
        })
    }

    /// Opens a raw Noise-encrypted `yamux/1` [`ClientTransport`] from `"ui-client"`'s Turmoil host.
    pub fn connect_raw_transport(
        &mut self,
        addr: &str,
        client_keypair: Arc<NoiseKeypair>,
        server_pubkey: Option<String>,
        auth: TcpAuthMode,
        device_name: &str,
    ) -> Result<Arc<ClientTransport>> {
        self.connect_raw_transport_on(
            PRIMARY_CLIENT,
            addr,
            client_keypair,
            server_pubkey,
            auth,
            device_name,
        )
    }

    /// Executes an async operation inside `"ui-client"`'s Turmoil Tokio runtime.
    pub fn client_exec<F, Fut>(&mut self, timeout_ms: u64, f: F) -> Result<Value>
    where
        F: FnOnce(Arc<MultiHostClient>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Value>> + Send + 'static,
    {
        self.client_exec_on(PRIMARY_CLIENT, timeout_ms, f)
    }

    /// Spawns a non-blocking routed RPC on `client_id` without waiting for completion, returning
    /// a [`ClientCallHandle`] that can be awaited later (allowing concurrent in-flight RPC races).
    pub fn client_spawn_on(
        &mut self,
        client_id: &str,
        method: &str,
        params: Value,
        active_project_id: Option<&str>,
    ) -> Result<ClientCallHandle> {
        let tx_sender = self
            .clients
            .get(client_id)
            .and_then(|c| c.cmd_tx.lock().unwrap().clone())
            .with_context(|| {
                format!("Simulated client '{client_id}' is crashed or uninitialized")
            })?;
        let local_driver_opt = self
            .clients
            .get(client_id)
            .and_then(|c| c.local_driver.lock().unwrap().clone())
            .filter(|d| d.is_framed());
        let m = method.to_owned();
        let active = active_project_id.map(str::to_owned);
        let audit_params = is_wire_dedup_audited_rpc(method).then(|| params.clone());
        let wire_dedup = self.telemetry.wire_dedup();
        let client_label = client_id.to_owned();
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            client_id,
            "client.spawn",
            format!("{m} has_active={}", active.is_some()),
        );
        self.hit("client.concurrent_spawn");
        let (tx, rx) = mpsc::unbounded_channel();
        let m_run = m.clone();
        tx_sender
            .send(ClientCommand {
                run: Box::new(move |c| {
                    Box::pin(async move {
                        let resolved_host =
                            c.resolve_target_host(&m_run, &params, active.as_deref());
                        let res = if let Some(driver) = local_driver_opt
                            && resolved_host == "local"
                        {
                            driver.execute_framed_local_rpc(&c, &m_run, params).await
                        } else {
                            c.call_routed_async(&m_run, params, active.as_deref()).await
                        };
                        if let (Ok(val), Some(req_params)) = (&res, audit_params.as_ref())
                            && is_live_wire_rpc_response(&c, &resolved_host, val)
                        {
                            wire_dedup.record_rpc_response(
                                WireChannel::NodeSync,
                                &client_label,
                                &resolved_host,
                                &m_run,
                                req_params,
                                val,
                            );
                        }
                        let _ = tx.send(res);
                    })
                }),
            })
            .map_err(|_| anyhow!("'{client_id}' command channel closed"))?;
        Ok(ClientCallHandle {
            client_id: client_id.to_owned(),
            method: m,
            rx,
        })
    }

    /// Spawns a non-blocking routed RPC on `"ui-client"`.
    pub fn client_spawn(
        &mut self,
        method: &str,
        params: Value,
        active_project_id: Option<&str>,
    ) -> Result<ClientCallHandle> {
        self.client_spawn_on(PRIMARY_CLIENT, method, params, active_project_id)
    }

    /// Pumps virtual time until a spawned [`ClientCallHandle`] completes or `timeout_ms` elapses.
    pub fn await_call(&mut self, mut handle: ClientCallHandle, timeout_ms: u64) -> Result<Value> {
        let deadline = self
            .sim
            .elapsed()
            .saturating_add(Duration::from_millis(timeout_ms));
        loop {
            if let Some(res) = handle.try_recv() {
                return res;
            }
            if self.sim.elapsed() >= deadline {
                self.record_state_row("timeout");
                bail!(
                    "{}",
                    self.trace.format_failure_with_state(
                        &format!(
                            "SimWorld::await_call({} on {}) timed out after {timeout_ms}ms virtual time",
                            handle.method, handle.client_id
                        ),
                        Some(&self.state_summary()),
                    )
                );
            }
            self.step_once()?;
        }
    }

    pub fn client_call_on(
        &mut self,
        client_id: &str,
        method: &str,
        params: Value,
        active_project_id: Option<&str>,
    ) -> Result<Value> {
        let m = method.to_owned();
        let active = active_project_id.map(str::to_owned);
        let audit_params = is_wire_dedup_audited_rpc(method).then(|| params.clone());
        let wire_dedup = self.telemetry.wire_dedup();
        let client_label = client_id.to_owned();
        let local_driver_opt = self
            .clients
            .get(client_id)
            .and_then(|c| c.local_driver.lock().unwrap().clone())
            .filter(|d| d.is_framed());
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            client_id,
            "client.rpc",
            format!("{m} has_active={}", active.is_some()),
        );
        self.client_exec_on(client_id, 120_000, move |c| async move {
            let resolved_host = c.resolve_target_host(&m, &params, active.as_deref());
            let val = if let Some(driver) = local_driver_opt
                && resolved_host == "local"
            {
                driver.execute_framed_local_rpc(&c, &m, params).await?
            } else {
                c.call_routed_async(&m, params, active.as_deref()).await?
            };
            if let Some(req_params) = audit_params.as_ref()
                && is_live_wire_rpc_response(&c, &resolved_host, &val)
            {
                wire_dedup.record_rpc_response(
                    WireChannel::NodeSync,
                    &client_label,
                    &resolved_host,
                    &m,
                    req_params,
                    &val,
                );
            }
            Ok(val)
        })
    }

    pub fn client_call(
        &mut self,
        method: &str,
        params: Value,
        active_project_id: Option<&str>,
    ) -> Result<Value> {
        self.client_call_on(PRIMARY_CLIENT, method, params, active_project_id)
    }

    pub fn client_call_all(&mut self, method: &str, params: Value) -> Result<Value> {
        let m = method.to_owned();
        let audit_params = is_wire_dedup_audited_rpc(method).then(|| params.clone());
        let wire_dedup = self.telemetry.wire_dedup();
        let local_driver_opt = self
            .clients
            .get(PRIMARY_CLIENT)
            .and_then(|c| c.local_driver.lock().unwrap().clone())
            .filter(|d| d.is_framed());
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            PRIMARY_CLIENT,
            "client.all",
            m.clone(),
        );
        self.client_exec(120_000, move |c| async move {
            let results = if let Some(driver) = local_driver_opt {
                driver.execute_framed_call_all_hosts(&c, &m, params).await
            } else {
                c.call_all_hosts_async(&m, params).await
            };
            let mut map = serde_json::Map::new();
            for (hid, res) in results {
                match res {
                    Ok(v) => {
                        if let Some(req_params) = audit_params.as_ref()
                            && is_live_wire_rpc_response(&c, &hid, &v)
                        {
                            wire_dedup.record_rpc_response(
                                WireChannel::NodeSync,
                                PRIMARY_CLIENT,
                                &hid,
                                &m,
                                req_params,
                                &v,
                            );
                        }
                        map.insert(hid, json!({ "ok": v }));
                    }
                    Err(e) => {
                        map.insert(hid, json!({ "err": format!("{e:#}") }));
                    }
                }
            }
            Ok(Value::Object(map))
        })
    }

    pub fn client_drain_outbox(&mut self, host_id: &str) -> Result<Value> {
        let hid = host_id.to_owned();
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            PRIMARY_CLIENT,
            "client.drain",
            hid.clone(),
        );
        self.client_exec(120_000, move |c| async move {
            let report = c.drain_outbox_async(&hid).await?;
            Ok(json!({
                "applied": report.applied,
                "conflicts": report.conflicts,
                "failed": report.failed,
            }))
        })
    }

    /// Reads `"ui-client"`'s merged snapshot inside `"ui-client"`'s Turmoil runtime context.
    pub fn client_merged_snapshot(&self) -> Result<Snapshot> {
        self.client_merged_snapshot_on(PRIMARY_CLIENT)
    }

    pub fn client_merged_snapshot_on(&self, client_id: &str) -> Result<Snapshot> {
        let handle = self
            .clients
            .get(client_id)
            .with_context(|| format!("Unknown client '{client_id}'"))?;
        handle.with_runtime(MultiHostClient::merged_snapshot)?
    }

    /// Reads `"ui-client"`'s merged snapshot via an async round-trip inside `"ui-client"`'s Turmoil task.
    pub fn client_merged_snapshot_exec(&mut self) -> Result<Snapshot> {
        let local_driver_opt = self
            .clients
            .get(PRIMARY_CLIENT)
            .and_then(|c| c.local_driver.lock().unwrap().clone())
            .filter(|d| d.is_framed());
        let val = self.client_exec(30_000, move |c| async move {
            if let Some(driver) = local_driver_opt {
                driver.refresh_framed_cache_async().await?;
            }
            let snap = c.merged_snapshot()?;
            Ok(serde_json::to_value(snap)?)
        })?;
        Ok(serde_json::from_value(val)?)
    }

    pub fn client_merged_runtime(&self) -> Result<RuntimeState> {
        self.client_merged_runtime_on(PRIMARY_CLIENT)
    }

    pub fn client_merged_runtime_on(&self, client_id: &str) -> Result<RuntimeState> {
        let handle = self
            .clients
            .get(client_id)
            .with_context(|| format!("Unknown client '{client_id}'"))?;
        handle.with_runtime(MultiHostClient::merged_runtime_state)?
    }

    pub fn client_host_summaries(&self) -> Vec<HostSummary> {
        self.client_host_summaries_on(PRIMARY_CLIENT)
    }

    pub fn client_host_summaries_on(&self, client_id: &str) -> Vec<HostSummary> {
        self.clients
            .get(client_id)
            .and_then(|h| h.with_runtime(MultiHostClient::host_summaries).ok())
            .unwrap_or_default()
    }

    pub fn client_sync_items(&self) -> Vec<SyncItemView> {
        self.client_sync_items_on(PRIMARY_CLIENT)
    }

    pub fn client_sync_items_on(&self, client_id: &str) -> Vec<SyncItemView> {
        self.clients
            .get(client_id)
            .and_then(|h| h.with_runtime(MultiHostClient::sync_items).ok())
            .unwrap_or_default()
    }

    /// Read-only per-host resource snapshot (outbox states, read cache, drain flag) for the
    /// quiescence leak gate; empty when the client is crashed.
    pub fn client_leak_probe_on(&self, client_id: &str) -> Vec<canban_client::HostLeakProbe> {
        self.clients
            .get(client_id)
            .and_then(|h| h.with_runtime(MultiHostClient::leak_probe).ok())
            .unwrap_or_default()
    }

    /// Executes `MultiHostClient::sync_action` inside `"ui-client"`'s Turmoil runtime.
    pub fn client_sync_action(
        &mut self,
        host_id: &str,
        mutation_id: &str,
        action: SyncAction,
    ) -> Result<()> {
        self.client_sync_action_on(PRIMARY_CLIENT, host_id, mutation_id, action)
    }

    pub fn client_sync_action_on(
        &mut self,
        client_id: &str,
        host_id: &str,
        mutation_id: &str,
        action: SyncAction,
    ) -> Result<()> {
        let hid = host_id.to_owned();
        let mid = mutation_id.to_owned();
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            client_id,
            "sync.action",
            format!("{hid} {action:?}"),
        );
        self.hit("client.sync_action");
        self.client_exec_on(client_id, 30_000, move |c| async move {
            c.sync_action(&hid, &mid, action)?;
            Ok(Value::Null)
        })?;
        Ok(())
    }

    /// Triggers `MultiHostClient::sync_global_env_now` inside `"ui-client"`'s Turmoil runtime.
    pub fn client_sync_global_env_now(&mut self) -> Result<()> {
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            PRIMARY_CLIENT,
            "env.sync",
            "trigger global env sync",
        );
        self.hit("env.sync_triggered");
        self.client_exec(30_000, |c| async move {
            c.sync_global_env_now();
            Ok(Value::Null)
        })?;
        Ok(())
    }

    /// Triggers `MultiHostClient::reconnect` inside `"ui-client"`'s Turmoil runtime.
    pub fn client_reconnect(&mut self, host_id: Option<&str>) -> Result<()> {
        if let Some(hid) = host_id {
            let resolved = self.resolve_server_name(hid);
            self.telemetry
                .wire_dedup
                .note_transport_reconnect(PRIMARY_CLIENT, hid);
            if resolved != hid {
                self.telemetry
                    .wire_dedup
                    .note_transport_reconnect(PRIMARY_CLIENT, resolved);
            }
        } else {
            self.note_wire_transport_reconnect_for_client(PRIMARY_CLIENT);
        }
        let hid = host_id.map(str::to_owned);
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            PRIMARY_CLIENT,
            "client.reconn",
            format!("{hid:?}"),
        );
        self.client_exec(30_000, move |c| async move {
            c.reconnect(hid.as_deref());
            Ok(Value::Null)
        })?;
        Ok(())
    }

    /// Clears retry backoff for `host_id` inside `"ui-client"`'s Turmoil runtime.
    pub fn client_clear_retry_backoff(&mut self, host_id: &str) -> Result<()> {
        let hid = host_id.to_owned();
        self.client_exec(30_000, move |c| async move {
            c.clear_retry_backoff(&hid);
            Ok(Value::Null)
        })?;
        Ok(())
    }

    pub fn client_global_env_status(&self) -> GlobalEnvSyncStatus {
        self.client_global_env_status_on(PRIMARY_CLIENT)
    }

    pub fn client_global_env_status_on(&self, client_id: &str) -> GlobalEnvSyncStatus {
        self.clients
            .get(client_id)
            .and_then(|h| h.with_runtime(MultiHostClient::global_env_sync_status).ok())
            .unwrap_or_default()
    }

    /// Formats a dense single-line VOPR-style cluster state matrix capturing every server host's
    /// availability/partition state, card count, and cumulative card revision alongside each
    /// client's connection status and outbox depth.
    pub fn compact_state_row(&self) -> String {
        let mut cols = Vec::with_capacity(1 + self.servers.len() + self.clients.len());
        cols.push(format!("[t={:07}ms]", self.elapsed_ms()));

        for (name, h) in &self.servers {
            let alias = if name == "local-server" {
                "local".to_owned()
            } else if let Some(suffix) = name.strip_prefix("remote-") {
                format!("rem-{suffix}")
            } else {
                name.clone()
            };
            let crashed = h.crashed.load(Ordering::SeqCst);
            let Some(srv) = h.server().filter(|_| !crashed) else {
                let boot_gen = h.boot_generation.load(Ordering::SeqCst);
                cols.push(format!("{alias}:DOWN(g={boot_gen})"));
                continue;
            };
            let status = if self
                .clients
                .keys()
                .any(|cname| self.is_partitioned(cname, name))
            {
                "PART"
            } else if self
                .clients
                .keys()
                .any(|cname| self.link_has_active_net_fault(cname, name))
            {
                "FLT"
            } else {
                "UP"
            };
            match srv.snapshot() {
                Ok(snap) => {
                    let rev_sum: u64 = snap.cards.iter().map(|c| c.revision).sum();
                    cols.push(format!(
                        "{alias}:{status}(c={},r={rev_sum})",
                        snap.cards.len()
                    ));
                }
                Err(_) => {
                    cols.push(format!("{alias}:{status}(err)"));
                }
            }
        }

        for (cname, h) in &self.clients {
            let alias = if cname == PRIMARY_CLIENT {
                "ui".to_owned()
            } else if let Some(suffix) = cname.strip_prefix("ui-client-") {
                format!("ui-{suffix}")
            } else {
                cname.clone()
            };
            let crashed = h.crashed.load(Ordering::SeqCst);
            if crashed || h.client().is_none() {
                cols.push(format!("{alias}:DOWN"));
                continue;
            }
            let summaries = self.client_host_summaries_on(cname);
            let items = self.client_sync_items_on(cname);
            let connected = summaries
                .iter()
                .filter(|s| matches!(s.connection, HostConnectionState::Connected { .. }))
                .count();
            let total = summaries.len();
            if total == 0 {
                cols.push(format!("{alias}:IDLE(ob={})", items.len()));
            } else if connected == total {
                cols.push(format!("{alias}:CONN(ob={})", items.len()));
            } else if connected == 0 {
                cols.push(format!("{alias}:DISC(0/{total},ob={})", items.len()));
            } else {
                cols.push(format!(
                    "{alias}:DEG({connected}/{total},ob={})",
                    items.len()
                ));
            }
        }

        cols.join(" ")
    }

    /// Captures and appends the current compact VOPR-style cluster state matrix row to `self.trace`.
    pub fn record_state_row(&mut self, tag: &str) {
        let row = self.compact_state_row();
        self.trace
            .record_state_row(self.step_count(), self.elapsed_ms(), tag, row);
    }
}
