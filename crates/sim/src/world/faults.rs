//! Network partition/hold/drop fault injection, server/client crash/bounce/reboot lifecycles,
//! natural quiescence, and heal-and-quiesce recovery on [`SimWorld`].

use super::{
    AcpDiskSessionSurvival, PRIMARY_CLIENT, SimWorld, StorageFaultInjector, StorageFaultKind,
    local_driver::{ClientCommand, SimLocalHostDriver, revision_state_key},
};
use crate::net::{LinkFilter, StreamFaultConfig, StreamFaultPolicy};
use anyhow::{Context, Result, anyhow, bail};
use canban_storage::BackgroundStorageFaultConfig;
use canban_types::SyncItemState;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::sync::mpsc;

type HostPair = (String, String);

/// Private network-fault topology and fault-counter sub-owner on [`SimWorld`].
///
/// Encapsulates active network partitions, holds, link fail rates, byte-stream fault policies,
/// faulted-host tracking, and cumulative fault accounting.
pub(super) struct SimFaultState {
    stream_fault_policy: StreamFaultPolicy,
    partitioned_pairs: BTreeSet<HostPair>,
    held_pairs: BTreeSet<HostPair>,
    link_fail_pairs: BTreeSet<HostPair>,
    faulted_hosts: BTreeSet<String>,
    /// Hosts under a process-level freeze, with the exact link holds created for each.
    frozen_hosts: BTreeMap<String, Vec<HostPair>>,
    global_net_faulted: bool,
    fault_count: u64,
}

impl SimFaultState {
    pub(super) fn new(stream_fault_policy: StreamFaultPolicy) -> Self {
        Self {
            stream_fault_policy,
            partitioned_pairs: BTreeSet::new(),
            held_pairs: BTreeSet::new(),
            link_fail_pairs: BTreeSet::new(),
            faulted_hosts: BTreeSet::new(),
            frozen_hosts: BTreeMap::new(),
            global_net_faulted: false,
            fault_count: 0,
        }
    }

    pub(super) fn stream_fault_policy(&self) -> &StreamFaultPolicy {
        &self.stream_fault_policy
    }

    pub(super) fn fault_count(&self) -> u64 {
        self.fault_count
    }

    pub(super) fn host_was_faulted(&self, resolved_host: &str) -> bool {
        self.faulted_hosts.contains(resolved_host)
    }

    fn is_partitioned(&self, a: &str, b: &str) -> bool {
        self.partitioned_pairs
            .contains(&(a.to_owned(), b.to_owned()))
            || self
                .partitioned_pairs
                .contains(&(b.to_owned(), a.to_owned()))
    }

    fn record_partition(&mut self, a: &str, b: &str) {
        self.held_pairs.remove(&(a.to_owned(), b.to_owned()));
        self.held_pairs.remove(&(b.to_owned(), a.to_owned()));
        self.partitioned_pairs.insert((a.to_owned(), b.to_owned()));
        self.faulted_hosts.insert(a.to_owned());
        self.faulted_hosts.insert(b.to_owned());
        self.fault_count += 1;
    }

    fn record_partition_oneway(&mut self, from: &str, to: &str) {
        self.partitioned_pairs
            .insert((from.to_owned(), to.to_owned()));
        self.faulted_hosts.insert(from.to_owned());
        self.faulted_hosts.insert(to.to_owned());
        self.fault_count += 1;
    }

    fn record_repair(&mut self, a: &str, b: &str) {
        self.partitioned_pairs.remove(&(a.to_owned(), b.to_owned()));
        self.partitioned_pairs.remove(&(b.to_owned(), a.to_owned()));
    }

    fn record_hold(&mut self, a: &str, b: &str) {
        self.partitioned_pairs.remove(&(a.to_owned(), b.to_owned()));
        self.partitioned_pairs.remove(&(b.to_owned(), a.to_owned()));
        self.held_pairs.insert((a.to_owned(), b.to_owned()));
        self.faulted_hosts.insert(a.to_owned());
        self.faulted_hosts.insert(b.to_owned());
        self.fault_count += 1;
    }

    fn record_release(&mut self, a: &str, b: &str) {
        self.held_pairs.remove(&(a.to_owned(), b.to_owned()));
        self.held_pairs.remove(&(b.to_owned(), a.to_owned()));
        self.partitioned_pairs.remove(&(a.to_owned(), b.to_owned()));
        self.partitioned_pairs.remove(&(b.to_owned(), a.to_owned()));
    }

    fn record_global_fail_rate(&mut self, rate: f64) -> bool {
        if rate > 0.0 {
            self.global_net_faulted = true;
            self.fault_count += 1;
            true
        } else {
            false
        }
    }

    fn record_link_fail_rate(&mut self, a: &str, b: &str, rate: f64) -> bool {
        if rate > 0.0 {
            self.link_fail_pairs.insert((a.to_owned(), b.to_owned()));
            self.faulted_hosts.insert(a.to_owned());
            self.faulted_hosts.insert(b.to_owned());
            self.fault_count += 1;
            true
        } else {
            self.link_fail_pairs.remove(&(a.to_owned(), b.to_owned()));
            self.link_fail_pairs.remove(&(b.to_owned(), a.to_owned()));
            false
        }
    }

    fn link_has_active_net_fault(&self, client_name: &str, srv: &str) -> bool {
        let pair_matches = |set: &BTreeSet<(String, String)>| {
            set.iter()
                .any(|(a, b)| (a == client_name && b == srv) || (a == srv && b == client_name))
        };
        pair_matches(&self.link_fail_pairs)
            || pair_matches(&self.partitioned_pairs)
            || pair_matches(&self.held_pairs)
    }

    fn drain_link_fail_pairs(&mut self) -> Vec<HostPair> {
        std::mem::take(&mut self.link_fail_pairs)
            .into_iter()
            .collect()
    }

    fn drain_link_fail_pairs_except(&mut self, excluded: &str) -> Vec<HostPair> {
        let mut drained = Vec::new();
        let mut kept = BTreeSet::new();
        for pair in std::mem::take(&mut self.link_fail_pairs) {
            if pair.0 == excluded || pair.1 == excluded {
                kept.insert(pair);
            } else {
                drained.push(pair);
            }
        }
        self.link_fail_pairs = kept;
        drained
    }

    fn snapshot_partitions_and_holds(&self) -> (Vec<HostPair>, Vec<HostPair>) {
        (
            self.partitioned_pairs.iter().cloned().collect(),
            self.held_pairs.iter().cloned().collect(),
        )
    }

    fn snapshot_partitions_and_holds_except(
        &self,
        excluded: &str,
    ) -> (Vec<HostPair>, Vec<HostPair>) {
        (
            self.partitioned_pairs
                .iter()
                .filter(|(a, b)| a != excluded && b != excluded)
                .cloned()
                .collect(),
            self.held_pairs
                .iter()
                .filter(|(a, b)| a != excluded && b != excluded)
                .cloned()
                .collect(),
        )
    }

    fn clear_frozen_hosts(&mut self) {
        self.frozen_hosts.clear();
    }

    fn clear_frozen_hosts_except(&mut self, excluded: &str) {
        self.frozen_hosts.retain(|host, _| host == excluded);
    }

    fn clear_stream_faults(&self) {
        self.stream_fault_policy.clear_all();
    }

    fn clear_stream_faults_except(&self, excluded: &str, hosts: &[String]) {
        self.stream_fault_policy
            .set_default(StreamFaultConfig::default());
        for host in hosts {
            if host != excluded {
                self.stream_fault_policy.heal_host(host);
            }
        }
    }

    fn format_active_faults(&self) -> String {
        let frozen: Vec<&str> = self.frozen_hosts.keys().map(String::as_str).collect();
        format!(
            "global_net_faulted={} partitions={:?} holds={:?} link_fails={:?} frozen={:?}",
            self.global_net_faulted,
            self.partitioned_pairs,
            self.held_pairs,
            self.link_fail_pairs,
            frozen
        )
    }

    fn mark_host_faulted(&mut self, name: &str) {
        self.faulted_hosts.insert(name.to_owned());
    }

    fn bump_fault_count(&mut self) {
        self.fault_count += 1;
    }

    fn take_faulted_state(&mut self) -> (BTreeSet<String>, bool) {
        (
            std::mem::take(&mut self.faulted_hosts),
            std::mem::replace(&mut self.global_net_faulted, false),
        )
    }

    fn format_summary_fields(&self) -> String {
        format!(
            "faults={} partitions={:?} holds={:?}",
            self.fault_count, self.partitioned_pairs, self.held_pairs
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebootHostOptions {
    /// Virtual downtime window in milliseconds between `reboot_host_begin` and `reboot_host_complete`.
    pub downtime_ms: u64,
    /// When `true` (default), wipes the `herdr` PTY daemon with a fresh `core_id` and 0 surviving PTYs.
    pub reset_herdr: bool,
    /// Controls whether persisted ACP disk sessions survive, are dropped (`-32002`), or reject `session/load` (`-32601`).
    pub acp_disk_sessions: AcpDiskSessionSurvival,
    /// When `true`, arms a torn sidecar read (`torn_read_remaining = 1`) on the first post-boot swarm poll.
    pub tear_swarm_sidecar: bool,
}

impl Default for RebootHostOptions {
    fn default() -> Self {
        Self {
            downtime_ms: 10_000,
            reset_herdr: true,
            acp_disk_sessions: AcpDiskSessionSurvival::Preserve,
            tear_swarm_sidecar: false,
        }
    }
}

impl SimWorld {
    // ---- Network & process fault injection (directly backed by Turmoil) ----

    pub fn is_partitioned(&self, a: &str, b: &str) -> bool {
        self.faults.is_partitioned(a, b)
    }

    pub fn partition(&mut self, a: &str, b: &str) {
        self.sim.partition(a, b);
        self.faults.record_partition(a, b);
        self.hit("fault.partition");
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            "net",
            "fault.part",
            format!("{a} <-> {b}"),
        );
    }

    pub fn partition_oneway(&mut self, from: &str, to: &str) {
        self.sim.partition_oneway(from, to);
        self.faults.record_partition_oneway(from, to);
        self.hit("fault.partition_oneway");
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            "net",
            "fault.1way",
            format!("{from} -/-> {to}"),
        );
    }

    pub fn repair(&mut self, a: &str, b: &str) {
        self.sim.repair(a, b);
        self.faults.record_repair(a, b);
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            "net",
            "fault.heal",
            format!("{a} <-> {b}"),
        );
    }

    pub fn hold(&mut self, a: &str, b: &str) {
        self.sim.hold(a, b);
        self.faults.record_hold(a, b);
        self.hit("fault.hold");
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            "net",
            "fault.hold",
            format!("{a} <-> {b}"),
        );
    }

    pub fn release(&mut self, a: &str, b: &str) {
        self.sim.release(a, b);
        self.faults.record_release(a, b);
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            "net",
            "fault.rel",
            format!("{a} <-> {b}"),
        );
    }

    pub fn set_fail_rate(&mut self, rate: f64) {
        self.sim.set_fail_rate(rate);
        if self.faults.record_global_fail_rate(rate) {
            self.hit("fault.fail_rate");
        }
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            "net",
            "fault.rate",
            format!("fail_rate={rate:.3}"),
        );
    }

    pub fn set_link_latency(&mut self, a: &str, b: &str, latency: Duration) {
        self.sim.set_link_latency(a, b, latency);
        self.hit("fault.link_latency");
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            "net",
            "fault.lat",
            format!("{a} <-> {b} latency={}ms", latency.as_millis()),
        );
    }

    pub fn set_link_max_message_latency(&mut self, a: &str, b: &str, latency: Duration) {
        self.sim.set_link_max_message_latency(a, b, latency);
        self.hit("fault.link_latency");
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            "net",
            "fault.maxlat",
            format!("{a} <-> {b} max_latency={}ms", latency.as_millis()),
        );
    }

    pub fn set_link_fail_rate(&mut self, a: &str, b: &str, rate: f64) {
        self.sim.set_link_fail_rate(a, b, rate);
        if self.faults.record_link_fail_rate(a, b, rate) {
            self.hit("fault.link_fail_rate");
        }
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            "net",
            "fault.lrate",
            format!("{a} <-> {b} fail_rate={rate:.3}"),
        );
    }

    /// Returns `true` when the link between `client_name` and `server_host` currently has an
    /// active packet-loss rate, partition, or hold fault.
    pub fn link_has_active_net_fault(&self, client_name: &str, server_host: &str) -> bool {
        let srv = self.resolve_server_name(server_host);
        self.faults.link_has_active_net_fault(client_name, srv)
    }

    /// Repairs all network partitions, holds, global/link fail rates, and byte-stream faults.
    pub fn repair_all(&mut self) {
        self.sim.set_fail_rate(0.0);
        for (a, b) in self.faults.drain_link_fail_pairs() {
            self.sim.set_link_fail_rate(a.as_str(), b.as_str(), 0.0);
        }
        let (parts, holds) = self.faults.snapshot_partitions_and_holds();
        for (a, b) in parts {
            self.repair(&a, &b);
        }
        for (a, b) in holds {
            self.release(&a, &b);
        }
        self.faults.clear_stream_faults();
        self.faults.clear_frozen_hosts();
    }

    /// Repairs network partitions, holds, global/link fail rates, freezes, and byte-stream faults
    /// for every host EXCEPT `excluded_host`, preserving any active isolation/fault state on
    /// `excluded_host` for dirty-state partial-core liveness verification.
    pub fn repair_all_except(&mut self, excluded_host: &str) {
        let excluded = self.resolve_server_name(excluded_host).to_owned();
        self.sim.set_fail_rate(0.0);
        for (a, b) in self.faults.drain_link_fail_pairs_except(&excluded) {
            self.sim.set_link_fail_rate(a.as_str(), b.as_str(), 0.0);
        }
        let (parts, holds) = self.faults.snapshot_partitions_and_holds_except(&excluded);
        for (a, b) in parts {
            self.repair(&a, &b);
        }
        for (a, b) in holds {
            self.release(&a, &b);
        }
        let all_hosts: Vec<String> = self
            .servers
            .keys()
            .chain(self.config.remote_hosts.iter())
            .cloned()
            .collect();
        self.faults
            .clear_stream_faults_except(&excluded, &all_hosts);
        self.faults.clear_frozen_hosts_except(&excluded);
    }

    fn install_storage_grey_fault_observer(injector: &Arc<StorageFaultInjector>) {
        injector.set_fault_observer(Some(Arc::new(|kind| match kind {
            StorageFaultKind::FsyncError => {
                crate::trace::record_fault_fired("fault.storage_fsync_error");
            }
            StorageFaultKind::ReadError => {
                crate::trace::record_fault_fired("fault.storage_read_error");
            }
            StorageFaultKind::TornWalTail => {
                crate::trace::record_fault_fired("fault.storage_torn_wal_tail");
            }
            StorageFaultKind::SilentPageBitFlip => {
                crate::trace::record_fault_fired("fault.storage_silent_page_bitflip");
            }
            StorageFaultKind::Busy
            | StorageFaultKind::IoError
            | StorageFaultKind::SlowIo { .. } => {}
        })));
    }

    /// Arms a one-shot SQLite WAL `xSync` (`SQLITE_IOERR_FSYNC`) fault on `host` and records
    /// `fault.storage_fsync_error` armed/fired coverage telemetry.
    pub fn inject_storage_fsync_error(&mut self, host: &str) -> Result<()> {
        self.inject_storage_fsync_errors(host, 1)
    }

    /// Arms `count` consecutive SQLite WAL `xSync` (`SQLITE_IOERR_FSYNC`) faults on `host` and
    /// records `fault.storage_fsync_error` armed/fired coverage telemetry.
    pub fn inject_storage_fsync_errors(&mut self, host: &str, count: usize) -> Result<()> {
        let resolved = self.resolve_server_name(host).to_owned();
        if !self.servers.contains_key(&resolved) {
            bail!("Unknown server host '{host}'");
        }
        // Record the trace actor event before arming so any diagnostic snapshot does not
        // interact with the armed fault.
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &resolved,
            "fault.fsync_err",
            format!("count={count}"),
        );
        let handle = self
            .servers
            .get(&resolved)
            .with_context(|| format!("Unknown server host '{host}'"))?;
        Self::install_storage_grey_fault_observer(&handle.storage_faults);
        for _ in 0..count {
            crate::trace::record_fault_armed("fault.storage_fsync_error");
        }
        handle.storage_faults.inject_fsync_errors(count);
        Ok(())
    }

    /// Arms a one-shot SQLite VFS `xRead` (`SQLITE_IOERR_READ`) fault on `host` and records
    /// `fault.storage_read_error` armed/fired coverage telemetry.
    pub fn inject_storage_read_error(&mut self, host: &str) -> Result<()> {
        self.inject_storage_read_errors(host, 1)
    }

    /// Arms `count` consecutive SQLite VFS `xRead` (`SQLITE_IOERR_READ`) faults on `host` and
    /// records `fault.storage_read_error` armed/fired coverage telemetry.
    pub fn inject_storage_read_errors(&mut self, host: &str, count: usize) -> Result<()> {
        let resolved = self.resolve_server_name(host).to_owned();
        if !self.servers.contains_key(&resolved) {
            bail!("Unknown server host '{host}'");
        }
        // Record and flush the diagnostic cluster state row BEFORE arming `ReadError`:
        // `step_once` otherwise flushes `fault.*` tags via `server.snapshot()`, which would
        // consume the armed read fault before the target RPC runs.
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &resolved,
            "fault.read_err",
            format!("count={count}"),
        );
        if let Some(tag) = self.trace.take_pending_state_row_tag() {
            self.record_state_row(tag);
        }
        let handle = self
            .servers
            .get(&resolved)
            .with_context(|| format!("Unknown server host '{host}'"))?;
        Self::install_storage_grey_fault_observer(&handle.storage_faults);
        for _ in 0..count {
            crate::trace::record_fault_armed("fault.storage_read_error");
        }
        handle.storage_faults.inject_read_errors(count);
        Ok(())
    }

    /// Arms a one-shot SQLite WAL torn-tail (`TornWalTail`) fault on `host` and records
    /// `fault.storage_torn_wal_tail` armed/fired coverage telemetry.
    pub fn inject_storage_torn_wal_tail(&mut self, host: &str) -> Result<()> {
        self.inject_storage_torn_wal_tails(host, 1)
    }

    /// Arms `count` consecutive SQLite WAL torn-tail (`TornWalTail`) faults on `host` and
    /// records `fault.storage_torn_wal_tail` armed/fired coverage telemetry.
    pub fn inject_storage_torn_wal_tails(&mut self, host: &str, count: usize) -> Result<()> {
        let resolved = self.resolve_server_name(host).to_owned();
        if !self.servers.contains_key(&resolved) {
            bail!("Unknown server host '{host}'");
        }
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &resolved,
            "fault.torn_wal_tail",
            format!("count={count}"),
        );
        let handle = self
            .servers
            .get(&resolved)
            .with_context(|| format!("Unknown server host '{host}'"))?;
        Self::install_storage_grey_fault_observer(&handle.storage_faults);
        for _ in 0..count {
            crate::trace::record_fault_armed("fault.storage_torn_wal_tail");
        }
        handle.storage_faults.inject_torn_wal_tails(count);
        Ok(())
    }

    /// Arms a one-shot SQLite B-tree page bitflip (`SilentPageBitFlip`) fault on `host` and
    /// records `fault.storage_silent_page_bitflip` armed/fired coverage telemetry.
    pub fn inject_storage_silent_page_bitflip(&mut self, host: &str) -> Result<()> {
        self.inject_storage_silent_page_bitflips(host, 1)
    }

    /// Arms `count` consecutive SQLite B-tree page bitflip (`SilentPageBitFlip`) faults on `host`
    /// and records `fault.storage_silent_page_bitflip` armed/fired coverage telemetry.
    pub fn inject_storage_silent_page_bitflips(&mut self, host: &str, count: usize) -> Result<()> {
        let resolved = self.resolve_server_name(host).to_owned();
        if !self.servers.contains_key(&resolved) {
            bail!("Unknown server host '{host}'");
        }
        // Record and flush any diagnostic state row BEFORE arming `SilentPageBitFlip` so
        // `step_once` does not consume the armed bitflip via `server.snapshot()`.
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &resolved,
            "fault.silent_bitflip",
            format!("count={count}"),
        );
        if let Some(tag) = self.trace.take_pending_state_row_tag() {
            self.record_state_row(tag);
        }
        let handle = self
            .servers
            .get(&resolved)
            .with_context(|| format!("Unknown server host '{host}'"))?;
        Self::install_storage_grey_fault_observer(&handle.storage_faults);
        for _ in 0..count {
            crate::trace::record_fault_armed("fault.storage_silent_page_bitflip");
        }
        handle.storage_faults.inject_silent_page_bitflips(count);
        Ok(())
    }

    /// Arms a message-type-selective [`LinkFilter`] on `host` (e.g. dropping or stalling
    /// `app.subscribe` push notifications while letting other RPCs flow normally).
    pub fn arm_link_filter(&mut self, host: &str, filter: LinkFilter) {
        let target = host.to_owned();
        self.faults
            .stream_fault_policy()
            .arm_link_filter(target.clone(), filter.clone());
        self.faults.mark_host_faulted(&target);
        self.faults.bump_fault_count();
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &target,
            "fault.link_filter",
            format!("{filter:?}"),
        );
    }

    /// Arms a bounded in-flight byte capacity (`path_maximum_capacity`) on `host`.
    pub fn arm_path_capacity(&mut self, host: &str, max_bytes: u64) {
        let target = host.to_owned();
        self.faults
            .stream_fault_policy()
            .arm_path_capacity(target.clone(), max_bytes);
        self.faults.mark_host_faulted(&target);
        self.faults.bump_fault_count();
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &target,
            "fault.path_capacity",
            format!("max_bytes={max_bytes}"),
        );
    }

    /// Arms bounded deterministic probabilistic continuous background storage grey-faults
    /// (`SlowIo` / `Busy` / `FsyncError`) on `host` so concurrent ACP/scheduler/sync/client
    /// writes experience realistic background storage degradation without starving liveness.
    pub fn arm_background_storage_faults(
        &mut self,
        host: &str,
        cfg: BackgroundStorageFaultConfig,
    ) -> Result<()> {
        let resolved = self.resolve_server_name(host).to_owned();
        let handle = self
            .servers
            .get(&resolved)
            .with_context(|| format!("Unknown server host '{host}'"))?;
        Self::install_storage_grey_fault_observer(&handle.storage_faults);
        handle
            .storage_faults
            .set_background_fault_observer(Some(Arc::new(|_kind| {
                crate::trace::record_coverage_hit("fault.storage_background_grey_fired");
                crate::trace::record_fault_fired("fault.storage_background_grey");
            })));
        let total_weight = cfg
            .weight_slow_io
            .saturating_add(cfg.weight_busy)
            .saturating_add(cfg.weight_fsync_error);
        if cfg.rate_ppm > 0 && cfg.max_fires > 0 && total_weight > 0 {
            crate::trace::record_fault_armed("fault.storage_background_grey");
        }
        handle.storage_faults.arm_background_faults(cfg);
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &resolved,
            "fault.bg_storage",
            format!(
                "rate_ppm={} max_fires={} weights=({},{},{})",
                cfg.rate_ppm,
                cfg.max_fires,
                cfg.weight_slow_io,
                cfg.weight_busy,
                cfg.weight_fsync_error
            ),
        );
        Ok(())
    }

    /// Disarms continuous background storage grey-faults on `host`.
    pub fn clear_background_storage_faults(&mut self, host: &str) {
        let resolved = self.resolve_server_name(host).to_owned();
        if let Some(handle) = self.servers.get(&resolved) {
            handle.storage_faults.clear_background_faults();
        }
    }

    /// Clears all pending storage faults across every simulated server host.
    pub fn clear_storage_faults(&mut self) {
        for handle in self.servers.values() {
            handle.storage_faults.clear();
        }
    }

    /// Returns `true` while `name` is under a process-level freeze.
    pub fn is_host_frozen(&self, name: &str) -> bool {
        self.faults
            .frozen_hosts
            .contains_key(self.resolve_server_name(name))
    }

    /// Process-level freeze of a server host (`SIGSTOP` semantics): every link between the host and
    /// every other simulated host (servers and clients) is held, so packets queue in flight with
    /// no EOF/RST and no drops, the host emits no heartbeats or replies, and virtual time keeps
    /// advancing. Unlike `crash_server` the server, its SQLite state and its sockets survive, and
    /// unlike `partition` peers never observe a connection error while frozen.
    pub fn freeze_host(&mut self, name: &str) -> Result<()> {
        let name = self.resolve_server_name(name).to_owned();
        if !self.servers.contains_key(&name) {
            bail!("Unknown server host '{name}'");
        }
        if self.faults.frozen_hosts.contains_key(&name) {
            return Ok(());
        }
        let peers: Vec<String> = self
            .servers
            .keys()
            .chain(self.clients.keys())
            .filter(|peer| **peer != name)
            .cloned()
            .collect();
        let mut pairs = Vec::with_capacity(peers.len());
        for peer in peers {
            self.sim.hold(name.as_str(), peer.as_str());
            self.faults.record_hold(&name, &peer);
            pairs.push((name.clone(), peer));
        }
        self.faults.frozen_hosts.insert(name.clone(), pairs);
        self.hit("fault.host_freeze_applied");
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &name,
            "fault.freeze",
            "SIGSTOP",
        );
        Ok(())
    }

    /// Resumes a frozen host (`SIGCONT`): releases exactly the link holds created by
    /// [`SimWorld::freeze_host`], delivering all queued packets in order with no state loss.
    pub fn unfreeze_host(&mut self, name: &str) {
        let name = self.resolve_server_name(name).to_owned();
        let Some(pairs) = self.faults.frozen_hosts.remove(&name) else {
            return;
        };
        for (a, b) in pairs {
            self.release(&a, &b);
        }
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &name,
            "fault.unfreeze",
            "SIGCONT",
        );
    }

    /// Abruptly crashes an `AppServer` host (`SIGKILL` semantics: sets `SimRunning::set_abrupt_crash(true)`
    /// to skip graceful `finish_agent_work()`, drops its Tokio runtime & sockets, and preserves SQLite).
    pub fn crash_server(&mut self, name: &str) -> Result<()> {
        let name = self.resolve_server_name(name).to_owned();
        let Some(handle) = self.servers.get(&name) else {
            bail!("Unknown server host '{name}'");
        };
        if let Some(flag) = handle.abrupt_crash.lock().unwrap().as_ref() {
            flag.store(true, Ordering::SeqCst);
        }
        if let Some(srv) = handle.server_slot.lock().unwrap().take() {
            srv.set_abrupt_crash(true);
            drop(srv);
        }
        handle.acp.mark_live_sessions_tainted();
        handle.crashed.store(true, Ordering::SeqCst);
        self.web.clear_host_pool(&name);
        self.note_wire_reset_for_server(&name);
        self.faults.mark_host_faulted(&name);
        self.sim.crash(name.as_str());
        self.faults.bump_fault_count();
        self.hit("fault.server_crash_abrupt");
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &name,
            "fault.crash",
            "abrupt SIGKILL",
        );
        self.step_once()?;
        Ok(())
    }

    /// Gracefully stops an `AppServer` host (runs `SimRunning` graceful teardown including `finish_agent_work()`).
    pub fn stop_server_graceful(&mut self, name: &str) -> Result<()> {
        let name = self.resolve_server_name(name).to_owned();
        let Some(handle) = self.servers.get(&name) else {
            bail!("Unknown server host '{name}'");
        };
        if let Some(flag) = handle.abrupt_crash.lock().unwrap().as_ref() {
            flag.store(false, Ordering::SeqCst);
        }
        if let Some(srv) = handle.server_slot.lock().unwrap().take() {
            srv.set_abrupt_crash(false);
            drop(srv);
        }
        handle.acp.mark_live_sessions_tainted();
        handle.crashed.store(true, Ordering::SeqCst);
        self.web.clear_host_pool(&name);
        self.note_wire_reset_for_server(&name);
        self.sim.crash(name.as_str());
        self.hit("fault.server_stop_graceful");
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &name,
            "fault.stop",
            "graceful",
        );
        self.step_once()?;
        Ok(())
    }

    /// Restarts a crashed (or running) `AppServer` host on the same SQLite directory.
    /// Accepts `"local"` as an alias for `"local-server"`.
    pub fn bounce_server(&mut self, name: &str) -> Result<()> {
        let name = self.resolve_server_name(name).to_owned();
        let Some(handle) = self.servers.get(&name) else {
            bail!("Unknown server host '{name}'");
        };
        if let Some(flag) = handle.abrupt_crash.lock().unwrap().as_ref() {
            flag.store(true, Ordering::SeqCst);
        }
        if let Some(srv) = handle.server_slot.lock().unwrap().take() {
            srv.set_abrupt_crash(true);
            drop(srv);
        }
        handle.crashed.store(false, Ordering::SeqCst);
        handle.ever_bounced.store(true, Ordering::SeqCst);
        self.web.clear_host_pool(&name);
        self.note_wire_reset_for_server(&name);
        self.faults.mark_host_faulted(&name);
        self.sim.bounce(name.as_str());
        self.hit("fault.server_bounce");
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &name,
            "fault.bounce",
            "restart",
        );
        for _ in 0..400 {
            self.step_once()?;
            if self.servers[&name].server().is_some() {
                if name == "local-server" {
                    let local_drivers: Vec<(String, Arc<SimLocalHostDriver>)> = self
                        .clients
                        .iter()
                        .filter(|(_, h)| !h.crashed.load(Ordering::SeqCst) && h.client().is_some())
                        .filter_map(|(cname, h)| {
                            h.local_driver
                                .lock()
                                .unwrap()
                                .clone()
                                .map(|d| (cname.clone(), d))
                        })
                        .collect();
                    for (cname, driver) in local_drivers {
                        let _ = self.client_exec_on(&cname, 10_000, move |_| async move {
                            driver.refresh_transport().await?;
                            if driver.is_framed() {
                                driver.reconnect_framed_async().await?;
                            }
                            Ok(Value::Null)
                        });
                    }
                }
                return Ok(());
            }
        }
        bail!("Server '{name}' did not finish booting after bounce");
    }

    /// Begins a full simulated OS reboot of `name`: abruptly kills `AppServer` (`SIGKILL`),
    /// drops all TCP/Noise/WebUI listeners (`sim.crash`), clears WebUI HTTP pools & marks wire
    /// transport reconnect, optionally wipes the `herdr` PTY daemon with a fresh `core_id` and 0
    /// surviving PTYs, kills all live ACP child processes (`handle.acp.on_host_reboot`), and
    /// marks swarm workers dead (`handle.swarm_source.on_host_reboot`), while preserving SQLite
    /// and git worktrees on disk.
    pub fn reboot_host_begin(&mut self, name: &str, opts: &RebootHostOptions) -> Result<()> {
        let name = self.resolve_server_name(name).to_owned();
        let Some(handle) = self.servers.get(&name) else {
            bail!("Unknown server host '{name}'");
        };
        if let Some(flag) = handle.abrupt_crash.lock().unwrap().as_ref() {
            flag.store(true, Ordering::SeqCst);
        }
        if let Some(srv) = handle.server_slot.lock().unwrap().take() {
            srv.set_abrupt_crash(true);
            drop(srv);
        }
        handle.acp.mark_live_sessions_tainted();
        handle.crashed.store(true, Ordering::SeqCst);
        let next_boot_gen = handle.boot_generation.load(Ordering::SeqCst) + 1;
        if opts.reset_herdr {
            handle.herdr.set_offline(true);
            handle
                .herdr
                .restart_core(format!("core-{name}-boot-{next_boot_gen}"));
        }
        handle.acp.on_host_reboot(opts.acp_disk_sessions);
        handle.swarm_source.on_host_reboot(opts.tear_swarm_sidecar);
        self.web.clear_host_pool(&name);
        self.note_wire_transport_reconnect_for_server(&name);
        self.faults.mark_host_faulted(&name);
        self.sim.crash(name.as_str());
        self.hit("fault.remote_host_reboot");
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            &name,
            "fault.host_reboot_down",
            format!(
                "boot={next_boot_gen} reset_herdr={} acp={:?} tear_swarm={}",
                opts.reset_herdr, opts.acp_disk_sessions, opts.tear_swarm_sidecar
            ),
        );
        self.step_once()?;
        Ok(())
    }

    /// Completes a full simulated OS reboot of `name`: brings `herdr` back online, boots the
    /// `AppServer` host via `sim.bounce(name)`, waits until `server().is_some()`, records
    /// `fault.host_reboot_up`, and bumps `fault_count`.
    pub fn reboot_host_complete(&mut self, name: &str) -> Result<()> {
        let name = self.resolve_server_name(name).to_owned();
        let Some(handle) = self.servers.get(&name) else {
            bail!("Unknown server host '{name}'");
        };
        handle.herdr.set_offline(false);
        handle.crashed.store(false, Ordering::SeqCst);
        handle.ever_bounced.store(true, Ordering::SeqCst);
        self.web.clear_host_pool(&name);
        self.note_wire_transport_reconnect_for_server(&name);
        self.sim.bounce(name.as_str());
        for _ in 0..400 {
            self.step_once()?;
            if self.servers[&name].server().is_some() {
                if name == "local-server" {
                    let local_drivers: Vec<(String, Arc<SimLocalHostDriver>)> = self
                        .clients
                        .iter()
                        .filter(|(_, h)| !h.crashed.load(Ordering::SeqCst) && h.client().is_some())
                        .filter_map(|(cname, h)| {
                            h.local_driver
                                .lock()
                                .unwrap()
                                .clone()
                                .map(|d| (cname.clone(), d))
                        })
                        .collect();
                    for (cname, driver) in local_drivers {
                        let _ = self.client_exec_on(&cname, 10_000, move |_| async move {
                            driver.refresh_transport().await?;
                            if driver.is_framed() {
                                driver.reconnect_framed_async().await?;
                            }
                            Ok(Value::Null)
                        });
                    }
                }
                self.faults.bump_fault_count();
                self.trace.record_actor(
                    self.step_count(),
                    self.elapsed_ms(),
                    &name,
                    "fault.host_reboot_up",
                    "booted",
                );
                return Ok(());
            }
        }
        bail!("Server '{name}' did not finish booting after full host reboot");
    }

    /// Runs a complete full-host OS reboot (`reboot_host_begin` -> `advance(downtime_ms)` ->
    /// `reboot_host_complete`).
    pub fn reboot_host(&mut self, name: &str, opts: RebootHostOptions) -> Result<()> {
        self.reboot_host_begin(name, &opts)?;
        if opts.downtime_ms > 0 {
            self.advance(Duration::from_millis(opts.downtime_ms))?;
        }
        self.reboot_host_complete(name)
    }

    /// Abruptly crashes `"ui-client"` while preserving `client_data_dir` (including `.outbox.json`).
    pub fn crash_client(&mut self) -> Result<()> {
        self.crash_client_named(PRIMARY_CLIENT)
    }

    /// Abruptly crashes a named simulated client host while preserving its on-disk `data_dir`.
    pub fn crash_client_named(&mut self, client_name: &str) -> Result<()> {
        let Some(handle) = self.clients.get(client_name) else {
            bail!("Unknown client host '{client_name}'");
        };
        handle.cmd_tx.lock().unwrap().take();
        handle.local_driver.lock().unwrap().take();
        handle.rt_handle.lock().unwrap().take();
        if let Some(c) = handle.client_slot.lock().unwrap().take() {
            drop(c);
        }
        handle.crashed.store(true, Ordering::SeqCst);
        self.note_wire_reset_for_client(client_name);
        self.sim.crash(client_name);
        self.faults.bump_fault_count();
        self.hit("fault.client_crash");
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            client_name,
            "fault.ccrash",
            "abrupt client crash",
        );
        self.step_once()?;
        Ok(())
    }

    /// Restarts `"ui-client"` on the same `client_data_dir` (recovering persisted `.outbox.json` items).
    pub fn bounce_client(&mut self) -> Result<()> {
        self.bounce_client_named(PRIMARY_CLIENT)
    }

    /// Restarts a named simulated client host on its persisted `data_dir`.
    pub fn bounce_client_named(&mut self, client_name: &str) -> Result<()> {
        let Some(handle) = self.clients.get(client_name) else {
            bail!("Unknown client host '{client_name}'");
        };
        handle.cmd_tx.lock().unwrap().take();
        handle.local_driver.lock().unwrap().take();
        handle.rt_handle.lock().unwrap().take();
        if let Some(c) = handle.client_slot.lock().unwrap().take() {
            drop(c);
        }
        handle.crashed.store(false, Ordering::SeqCst);
        self.note_wire_reset_for_client(client_name);
        self.sim.bounce(client_name);
        self.hit("fault.client_bounce");
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            client_name,
            "fault.cbounce",
            "client restart",
        );
        for _ in 0..600 {
            self.step_once()?;
            if self.clients[client_name].client().is_some() {
                return Ok(());
            }
        }
        bail!("Client '{client_name}' did not finish booting after bounce");
    }

    fn all_clients_quiesced(&self) -> bool {
        for (client_name, handle) in &self.clients {
            if handle.crashed.load(Ordering::SeqCst) || handle.client().is_none() {
                return false;
            }
            let summaries = self.client_host_summaries_on(client_name);
            let all_connected = self.config.remote_hosts.iter().all(|name| {
                summaries
                    .iter()
                    .find(|s| s.id == *name)
                    .is_some_and(|s| s.is_connected())
            });
            if !all_connected {
                return false;
            }
            let items = self.client_sync_items_on(client_name);
            fn raw_card(id: &str) -> &str {
                canban_types::split_qualified_host_id(id)
                    .map(|(_, raw)| raw)
                    .unwrap_or(id)
            }
            // Per-card FIFO outbox items queued behind a `Conflict` or `Failed` item on the same
            // `(host_id, card_id)` cannot drain until the head item is resolved/discarded.
            let blocked_cards: BTreeSet<(&str, &str)> = items
                .iter()
                .filter(|it| matches!(it.state, SyncItemState::Conflict | SyncItemState::Failed))
                .map(|it| (it.host_id.as_str(), raw_card(&it.card_id)))
                .collect();
            let pending_active = items.iter().any(|it| match it.state {
                SyncItemState::InFlight => true,
                SyncItemState::Queued => {
                    !blocked_cards.contains(&(it.host_id.as_str(), raw_card(&it.card_id)))
                }
                SyncItemState::Conflict | SyncItemState::Failed => false,
            });
            if pending_active {
                return false;
            }
            let env_status = self.client_global_env_status_on(client_name);
            if !env_status.queued_hosts.is_empty() || !env_status.syncing_hosts.is_empty() {
                return false;
            }
        }
        true
    }

    fn all_servers_herdr_observed(&self) -> bool {
        self.servers.values().all(|h| {
            !h.crashed.load(Ordering::SeqCst)
                && h.server().is_some()
                && h.herdr.subscriber_count() > 0
        })
    }

    /// Returns `true` when every server in `hosts` is up and actively observed by Herdr.
    pub fn hosts_herdr_observed(&self, hosts: &[String]) -> bool {
        hosts.iter().all(|host| {
            let resolved = self.resolve_server_name(host);
            self.servers.get(resolved).is_some_and(|h| {
                !h.crashed.load(Ordering::SeqCst)
                    && h.server().is_some()
                    && h.herdr.subscriber_count() > 0
            })
        })
    }

    /// Returns `true` when framed local caches are converged (or `"local"` is not in `hosts`).
    pub fn framed_local_caches_converged_for(&self, hosts: &[String]) -> bool {
        if !hosts.iter().any(|h| h == "local" || h == "local-server") {
            return true;
        }
        self.all_framed_local_caches_converged()
    }

    fn all_framed_local_caches_converged(&self) -> bool {
        if !self.config.framed_local_transport {
            return true;
        }
        let Some(local_srv) = self.server("local-server") else {
            return false;
        };
        // Uncounted probe: harness observation must not consume the `app.state` poll budget.
        let revision = local_srv.state_revision_for_sim();
        let Some(expected_key) = revision_state_key(&revision) else {
            return false;
        };
        for handle in self.clients.values() {
            if let Some(driver) = handle.local_driver.lock().unwrap().clone()
                && driver.is_framed()
            {
                let cached = driver.framed_cached_revision();
                if cached.as_ref().and_then(revision_state_key) != Some(expected_key) {
                    return false;
                }
            }
        }
        true
    }

    /// Waits for natural unassisted reconnect, outbox drain, framed local watcher convergence,
    /// Herdr observation, and global env sync WITHOUT forcefully kicking `reconnect`,
    /// `clear_retry_backoff`, or `poll_remotes_once_async`.
    /// Returns `Err(...)` with full diagnostic state if convergence does not complete in time.
    pub fn quiesce_natural(&mut self, max_virtual_ms: u64) -> Result<()> {
        self.quiesce_natural_with(max_virtual_ms, |_| Ok(()))
    }

    /// Waits for an additional read-only convergence assertion without nudging any workers.
    pub fn quiesce_natural_with(
        &mut self,
        max_virtual_ms: u64,
        mut check: impl FnMut(&Self) -> Result<()>,
    ) -> Result<()> {
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            "world",
            "quiesce.nat",
            format!("max_ms={max_virtual_ms}"),
        );
        let deadline = self
            .sim
            .elapsed()
            .saturating_add(Duration::from_millis(max_virtual_ms));
        let mut stable_checks = 0u32;
        let mut iter = 0u32;
        let mut converged = false;
        let mut last_mismatch = None;
        while self.sim.elapsed() < deadline {
            self.step_once()?;
            iter += 1;
            if !iter.is_multiple_of(5) {
                continue;
            }
            if self.all_clients_quiesced()
                && self.all_servers_herdr_observed()
                && self.all_framed_local_caches_converged()
            {
                if let Err(err) = check(self) {
                    last_mismatch = Some(err);
                    stable_checks = 0;
                    continue;
                }
                stable_checks += 1;
                if stable_checks >= 5 {
                    converged = true;
                    break;
                }
            } else {
                stable_checks = 0;
            }
        }
        if !converged {
            let detail = last_mismatch
                .map(|err| format!(": {err:#}"))
                .unwrap_or_else(|| {
                    let cq = self.all_clients_quiesced();
                    let ho = self.all_servers_herdr_observed();
                    let fl = self.all_framed_local_caches_converged();
                    let fl_detail = if !fl {
                        let srv_rev = self
                            .server("local-server")
                            .and_then(|s| s.call("app.state", json!({})).ok())
                            .map(|v| v["revision"].clone());
                        let cli_revs: Vec<Option<Value>> = self
                            .clients
                            .values()
                            .filter_map(|h| h.local_driver.lock().unwrap().clone())
                            .filter(|d| d.is_framed())
                            .map(|d| d.framed_cached_revision())
                            .collect();
                        format!(", srv_rev={srv_rev:?}, cli_revs={cli_revs:?}")
                    } else {
                        String::new()
                    };
                    format!(
                        " (clients_quiesced={cq}, herdr_observed={ho}, framed_local_converged={fl}{fl_detail})"
                    )
                });
            bail!(
                "{}",
                self.trace.format_failure_with_state(
                    &format!(
                        "SimWorld::quiesce_natural timed out after {max_virtual_ms}ms virtual time without unassisted convergence{detail}"
                    ),
                    Some(&self.state_summary()),
                )
            );
        }
        self.hit("world.quiesce_natural");
        Ok(())
    }

    /// Heals all temporary network/GitHub/Herdr/stream/clock/failpoint faults and restarts any crashed
    /// servers or clients, wakes client reconnect loops inside their Turmoil runtimes, and
    /// advances virtual time until all enabled remote hosts reconnect, drain pending outbox
    /// items, and converge.
    ///
    /// Returns `Err(...)` with a full diagnostic dump if convergence does not complete in time.
    pub fn heal_and_quiesce(&mut self, max_virtual_ms: u64) -> Result<()> {
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            "world",
            "world.heal",
            format!("max_ms={max_virtual_ms}"),
        );
        self.repair_all();
        self.github.clear_injected_faults();
        for h in self.servers.values() {
            h.storage_faults.clear();
            h.failpoints.clear();
        }
        for c in self.clients.values() {
            c.failpoints.clear();
        }

        let crashed_servers: Vec<String> = self
            .servers
            .iter()
            .filter(|(_, h)| h.crashed.load(Ordering::SeqCst))
            .map(|(n, _)| n.clone())
            .collect();
        for name in crashed_servers {
            self.bounce_server(&name)?;
        }
        for h in self.servers.values() {
            h.clock.reset_adjustments();
            h.herdr.clear_injected_faults();
            h.herdr.set_offline(false);
        }

        let crashed_clients: Vec<String> = self
            .clients
            .iter()
            .filter(|(_, h)| h.crashed.load(Ordering::SeqCst))
            .map(|(n, _)| n.clone())
            .collect();
        for name in crashed_clients {
            self.bounce_client_named(&name)?;
        }

        // Wake client hosts INSIDE their own Turmoil Tokio runtimes (never evaluating Instant::now
        // on the driver thread). Only force `reconnect(Some(name))` for hosts that experienced
        // network/process faults or are currently disconnected; healthy untouched hosts are merely
        // woken without tearing down their active sessions.
        let (faulted_hosts, global_faulted) = self.faults.take_faulted_state();
        let client_names: Vec<String> = self.clients.keys().cloned().collect();
        let remotes = self.config.remote_hosts.clone();
        let mut had_reconnect = false;
        for cname in &client_names {
            let summaries = self.client_host_summaries_on(cname);
            let reconnect_targets: Vec<String> = remotes
                .iter()
                .filter(|name| {
                    let disconnected = !summaries
                        .iter()
                        .find(|s| s.id == **name)
                        .is_some_and(|s| s.is_connected());
                    global_faulted || faulted_hosts.contains(*name) || disconnected
                })
                .cloned()
                .collect();
            if !reconnect_targets.is_empty() {
                had_reconnect = true;
                for name in &reconnect_targets {
                    self.telemetry
                        .wire_dedup()
                        .note_transport_reconnect(cname, name);
                }
            }
            let remotes_c = remotes.clone();
            self.client_exec_on(cname, 30_000, move |c| async move {
                c.on_foreground();
                for name in &reconnect_targets {
                    c.reconnect(Some(name));
                }
                for name in &remotes_c {
                    c.clear_retry_backoff(name);
                }
                c.wake_all();
                Ok(Value::Null)
            })?;
        }

        // A supervisor parked on a half-open Turmoil stream may wait up to one heartbeat interval
        // (~30s virtual time) before observing teardown and redialing; similarly a Herdr observer
        // waking from reconnect backoff or a 45s silent-core heartbeat timeout may need up to
        // ~60s virtual time. Ensure sufficient virtual budget while still failing loudly if
        // convergence stalls.
        let needs_herdr_reconnect = !self.all_servers_herdr_observed();
        let budget_ms = if had_reconnect {
            max_virtual_ms.max(120_000)
        } else if needs_herdr_reconnect {
            max_virtual_ms.max(60_000)
        } else {
            max_virtual_ms.max(1)
        };
        let deadline = self
            .sim
            .elapsed()
            .saturating_add(Duration::from_millis(budget_ms));
        let mut stable_checks = 0u32;
        let mut iter = 0u32;
        let mut converged = false;
        while self.sim.elapsed() < deadline {
            self.step_once()?;
            iter += 1;
            if !iter.is_multiple_of(5) {
                continue;
            }
            if self.all_clients_quiesced() && self.all_servers_herdr_observed() {
                stable_checks += 1;
                if stable_checks >= 5 {
                    converged = true;
                    break;
                }
            } else {
                stable_checks = 0;
            }
        }
        if !converged {
            bail!(
                "{}",
                self.trace.format_failure_with_state(
                    &format!(
                        "SimWorld::heal_and_quiesce timed out after {budget_ms}ms virtual time without convergence"
                    ),
                    Some(&self.state_summary()),
                )
            );
        }

        // Let any just-emitted Herdr/server events settle before the final synchronous client poll,
        // and do NOT advance virtual time afterward so no background timer mutates server state
        // between the final poll and subsequent quiescent oracle assertions.
        self.advance(Duration::from_millis(200))?;
        if client_names.len() <= 1 {
            for cname in &client_names {
                let local_driver_opt = self
                    .clients
                    .get(cname)
                    .and_then(|h| h.local_driver.lock().unwrap().clone())
                    .filter(|d| d.is_framed());
                self.client_exec_on(cname, 15_000, move |c| async move {
                    c.poll_remotes_once_async().await;
                    if let Some(driver) = local_driver_opt {
                        driver.refresh_framed_cache_async().await?;
                    }
                    Ok(json!({}))
                })?;
            }
        } else {
            // Multi-client worlds: dispatch the final poll to ALL clients in the exact same
            // virtual tick and verify server revisions stayed stable across the poll so a periodic
            // background tick (e.g. `github_sync_loop`) firing mid-poll cannot leave one client
            // 1 RTT behind another.
            let capture_server_revs = |w: &SimWorld| -> BTreeMap<String, Value> {
                let mut revs = BTreeMap::new();
                for (host, h) in &w.servers {
                    if let Some(srv) = h.server()
                        && let Ok(st) = srv.call("app.state", json!({}))
                    {
                        revs.insert(host.clone(), st["revision"].clone());
                    }
                }
                revs
            };
            for attempt in 0..3 {
                let revs_before = capture_server_revs(self);
                let mut pending = Vec::with_capacity(client_names.len());
                for cname in &client_names {
                    let Some(handle) = self.clients.get(cname) else {
                        continue;
                    };
                    let Some(tx) = handle.cmd_tx.lock().unwrap().clone() else {
                        continue;
                    };
                    let local_driver_opt = handle
                        .local_driver
                        .lock()
                        .unwrap()
                        .clone()
                        .filter(|d| d.is_framed());
                    let (resp_tx, resp_rx) = mpsc::unbounded_channel();
                    tx.send(ClientCommand {
                        run: Box::new(move |client| {
                            Box::pin(async move {
                                client.poll_remotes_once_async().await;
                                let res = if let Some(driver) = local_driver_opt {
                                    driver
                                        .refresh_framed_cache_async()
                                        .await
                                        .map(|()| json!({}))
                                } else {
                                    Ok(json!({}))
                                };
                                let _ = resp_tx.send(res);
                            })
                        }),
                    })
                    .map_err(|_| anyhow!("Client '{cname}' command channel closed"))?;
                    pending.push((cname.clone(), resp_rx));
                }
                let poll_deadline = self
                    .sim
                    .elapsed()
                    .saturating_add(Duration::from_millis(15_000));
                while !pending.is_empty() && self.sim.elapsed() < poll_deadline {
                    self.step_once()?;
                    let mut i = 0;
                    while i < pending.len() {
                        match pending[i].1.try_recv() {
                            Ok(Ok(_)) => {
                                pending.remove(i);
                            }
                            Ok(Err(e)) => return Err(e),
                            Err(mpsc::error::TryRecvError::Empty) => {
                                i += 1;
                            }
                            Err(mpsc::error::TryRecvError::Disconnected) => {
                                bail!(
                                    "Client '{}' dropped final heal_and_quiesce poll channel",
                                    pending[i].0
                                );
                            }
                        }
                    }
                }
                if !pending.is_empty() {
                    bail!(
                        "Final multi-client heal_and_quiesce poll timed out after 15000ms (attempt {})",
                        attempt + 1
                    );
                }
                if capture_server_revs(self) == revs_before {
                    break;
                }
            }
        }
        self.hit("world.heal_and_quiesce");
        Ok(())
    }

    /// Produces structured `cluster_recoverable` diagnostics for partial-core and full-core
    /// liveness failures: healthy vs permanently faulted hosts, per-host pending outbox counts,
    /// active network/process faults, and elapsed virtual time.
    pub fn cluster_recoverable_diagnostics(
        &self,
        healthy_hosts: &[String],
        faulted_hosts: &[String],
        phase_start_ms: u64,
    ) -> String {
        let total_ms = self.elapsed_ms();
        let phase_ms = total_ms.saturating_sub(phase_start_ms);
        let mut out = format!(
            "cluster_recoverable: phase_elapsed_virtual_ms={phase_ms} total_elapsed_virtual_ms={total_ms} healthy_hosts={healthy_hosts:?} permanently_faulted_hosts={faulted_hosts:?} active_faults=({})\n",
            self.faults.format_active_faults(),
        );
        for (name, h) in &self.servers {
            let crashed = h.crashed.load(Ordering::SeqCst);
            let frozen = self.is_host_frozen(name);
            let status = if h.server().is_some() { "UP" } else { "DOWN" };
            let role = if faulted_hosts
                .iter()
                .any(|fh| self.resolve_server_name(fh) == name)
            {
                "faulted"
            } else {
                "healthy"
            };
            out.push_str(&format!(
                "  server[{name}]({role}): {status} crashed={crashed} frozen={frozen} herdr_subs={}\n",
                h.herdr.subscriber_count(),
            ));
        }
        for (cname, h) in &self.clients {
            let crashed = h.crashed.load(Ordering::SeqCst);
            if h.client().is_none() {
                out.push_str(&format!("  client[{cname}]: DOWN crashed={crashed}\n"));
                continue;
            }
            let summaries = self.client_host_summaries_on(cname);
            let items = self.client_sync_items_on(cname);
            let env_st = self.client_global_env_status_on(cname);
            let mut per_host_outbox: BTreeMap<String, (usize, usize, usize, usize)> =
                BTreeMap::new();
            for it in &items {
                let entry = per_host_outbox.entry(it.host_id.clone()).or_default();
                match it.state {
                    SyncItemState::Queued => entry.0 += 1,
                    SyncItemState::InFlight => entry.1 += 1,
                    SyncItemState::Conflict => entry.2 += 1,
                    SyncItemState::Failed => entry.3 += 1,
                }
            }
            let outbox_summary: Vec<String> = per_host_outbox
                .iter()
                .map(|(host, (q, f, c, err))| {
                    format!("{host}(queued={q},in_flight={f},conflict={c},failed={err})")
                })
                .collect();
            out.push_str(&format!(
                "  client[{cname}]: UP hosts={:?} pending_outbox={:?} env_queued={:?} env_syncing={:?} env_failed={:?}\n",
                summaries
                    .iter()
                    .map(|s| format!("{}:{:?}", s.id, s.connection))
                    .collect::<Vec<_>>(),
                outbox_summary,
                env_st.queued_hosts,
                env_st.syncing_hosts,
                env_st.failed_hosts,
            ));
        }
        out
    }

    /// Produces a compact diagnostic summary of servers, clients, host connections, and outboxes.
    pub fn state_summary(&self) -> String {
        let mut out = format!(
            "elapsed={}ms steps={} {}\n",
            self.elapsed_ms(),
            self.step_count(),
            self.faults.format_summary_fields()
        );
        for (name, h) in &self.servers {
            let crashed = h.crashed.load(Ordering::SeqCst);
            if let Some(srv) = h.server() {
                match srv.snapshot() {
                    Ok(snap) => out.push_str(&format!(
                        "  server[{name}]: UP projects={} cards={} wf_runs={} terminals={} notices={} reminders={} herdr_subs={} exec_cmds={}\n",
                        snap.projects.len(),
                        snap.cards.len(),
                        snap.workflow_runs.len(),
                        snap.terminals.len(),
                        snap.notices.len(),
                        snap.reminders.len(),
                        h.herdr.subscriber_count(),
                        h.exec.command_count(),
                    )),
                    Err(e) => out.push_str(&format!("  server[{name}]: UP (snapshot err: {e})\n")),
                }
            } else {
                out.push_str(&format!("  server[{name}]: DOWN (crashed={crashed})\n"));
            }
        }
        for (cname, h) in &self.clients {
            let crashed = h.crashed.load(Ordering::SeqCst);
            if h.client().is_none() {
                out.push_str(&format!("  client[{cname}]: DOWN (crashed={crashed})\n"));
                continue;
            }
            let summaries = self.client_host_summaries_on(cname);
            let items = self.client_sync_items_on(cname);
            let env_st = self.client_global_env_status_on(cname);
            out.push_str(&format!(
                "  client[{cname}]: UP hosts={:?} sync_items={} env_queued={:?} env_syncing={:?} env_failed={:?}\n",
                summaries
                    .iter()
                    .map(|s| format!("{}:{:?}", s.id, s.connection))
                    .collect::<Vec<_>>(),
                items.len(),
                env_st.queued_hosts,
                env_st.syncing_hosts,
                env_st.failed_hosts,
            ));
            for it in items.iter().take(10) {
                out.push_str(&format!(
                    "    outbox[{}:{}] kind={} card={} state={:?} msg={:?}\n",
                    it.host_id, it.mutation_id, it.kind, it.card_id, it.state, it.message
                ));
            }
        }
        out
    }

    /// Enriches an error with structured replay info, state summary, and recent trace events.
    pub fn annotate_err(&self, err: anyhow::Error) -> anyhow::Error {
        let msg = format!("{err:#}");
        if msg.contains("=== CANBAN DST FAILURE ===") {
            return err;
        }
        anyhow!(
            "{}",
            self.trace
                .format_failure_with_state(&msg, Some(&self.state_summary()))
        )
    }
}
