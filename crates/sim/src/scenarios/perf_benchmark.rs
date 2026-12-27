//! Deterministic performance & message-amplification benchmark (`canban-sim perf`),
//! inspired by TigerBeetle `vopr --performance`.
//!
//! Runs a fixed deterministic multi-host (`local` + `remote-a` + `remote-b`) + `ui-client`
//! workload over `turmoil` TCP with fixed one-way link latency (`--rtt-ms`) and zero random
//! faults, collecting reproducible virtual-time, RPC, wire-frame/byte, dial-count, and
//! snapshot-size telemetry against explicit amplification budgets.

use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    wire_telemetry::WireChannel,
    world::{PRIMARY_CLIENT, SimWorldConfig, run_with_world},
};
use anyhow::{Context, Result};
use rand::Rng;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};

const PERF_HOSTS: [&str; 3] = ["local", "remote-a", "remote-b"];
const REMOTE_HOSTS: [&str; 2] = ["remote-a", "remote-b"];
const STAGES: [&str; 3] = ["backlog", "develop", "review"];
pub const MAX_SNAPSHOT_BYTES_BUDGET: usize = 512 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerfConfig {
    pub seed: u64,
    pub ops: usize,
    pub rtt_ms: u64,
}

impl Default for PerfConfig {
    fn default() -> Self {
        Self {
            seed: 2026,
            ops: 40,
            rtt_ms: 150,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerfBudgets {
    pub max_app_state_calls_total: u64,
    pub max_dial_count_total: u64,
    pub max_snapshot_bytes: usize,
    pub max_virtual_elapsed_ms: u64,
    pub max_wire_bytes_total: u64,
}

impl PerfBudgets {
    /// Computes deterministic performance and message-amplification budgets scaled to
    /// workload `ops` and fixed one-way link latency `rtt_ms`.
    pub fn for_config(config: &PerfConfig) -> Self {
        let ops = config.ops as u64;
        let rtt = config.rtt_ms.max(1);
        // On a fault-free run, initial sync + event-driven state refreshes should stay bounded
        // well below 2.5x ops across all 3 hosts (catching polling or broadcast amplification).
        let max_app_state_calls_total = 16 + ops.saturating_mul(2);
        // Each of the 2 remote hosts should connect once on a fault-free run (allow <= 4 total
        // dials to tolerate startup races without permitting reconnect storms).
        let max_dial_count_total = 4;
        // Virtual time scales with round trips per op plus startup and quiesce margins.
        let max_virtual_elapsed_ms = 15_000 + ops.saturating_mul(rtt.saturating_mul(6).max(150));
        // Uncompressed Noise_XX + yamux/1 remote wire payload bytes should remain bounded per op.
        let max_wire_bytes_total = 256 * 1024 + ops.saturating_mul(16 * 1024);
        Self {
            max_app_state_calls_total,
            max_dial_count_total,
            max_snapshot_bytes: MAX_SNAPSHOT_BYTES_BUDGET,
            max_virtual_elapsed_ms,
            max_wire_bytes_total,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerfReport {
    pub seed: u64,
    pub ops: usize,
    pub rtt_ms: u64,
    pub digest: String,
    pub virtual_elapsed_ms: u64,
    pub app_state_calls_total: u64,
    pub app_state_calls_by_host: BTreeMap<String, u64>,
    pub wire_frames_total: u64,
    pub wire_bytes_total: u64,
    pub dial_count_total: u64,
    pub dial_count_by_host: BTreeMap<String, u64>,
    pub max_snapshot_bytes: usize,
    pub budgets: PerfBudgets,
    pub budgets_passed: bool,
    pub budget_violations: Vec<String>,
}

impl PerfReport {
    pub fn to_json(&self) -> Value {
        json!({
            "seed": self.seed,
            "ops": self.ops,
            "rtt_ms": self.rtt_ms,
            "digest": self.digest,
            "virtual_elapsed_ms": self.virtual_elapsed_ms,
            "app_state_calls_total": self.app_state_calls_total,
            "app_state_calls_by_host": self.app_state_calls_by_host,
            "wire_frames_total": self.wire_frames_total,
            "wire_bytes_total": self.wire_bytes_total,
            "dial_count_total": self.dial_count_total,
            "dial_count_by_host": self.dial_count_by_host,
            "max_snapshot_bytes": self.max_snapshot_bytes,
            "budgets": {
                "max_app_state_calls_total": self.budgets.max_app_state_calls_total,
                "max_dial_count_total": self.budgets.max_dial_count_total,
                "max_snapshot_bytes": self.budgets.max_snapshot_bytes,
                "max_virtual_elapsed_ms": self.budgets.max_virtual_elapsed_ms,
                "max_wire_bytes_total": self.budgets.max_wire_bytes_total,
            },
            "budgets_passed": self.budgets_passed,
            "budget_violations": self.budget_violations,
        })
    }

    pub fn format_summary(&self) -> String {
        let mut out = String::new();
        out.push_str("=== CANBAN DST PERFORMANCE BENCHMARK ===\n");
        out.push_str(&format!(
            "seed={} ops={} rtt_ms={} digest={}\n",
            self.seed, self.ops, self.rtt_ms, self.digest
        ));
        out.push_str(&format!(
            "virtual_elapsed_ms:    {} (budget <= {})\n",
            self.virtual_elapsed_ms, self.budgets.max_virtual_elapsed_ms
        ));
        out.push_str(&format!(
            "app_state_calls_total: {} (budget <= {}) by_host={:?}\n",
            self.app_state_calls_total,
            self.budgets.max_app_state_calls_total,
            self.app_state_calls_by_host
        ));
        out.push_str(&format!(
            "wire_frames_total:     {} wire_bytes_total={} (budget <= {})\n",
            self.wire_frames_total, self.wire_bytes_total, self.budgets.max_wire_bytes_total,
        ));
        out.push_str(&format!(
            "dial_count_total:      {} (budget <= {}) by_host={:?}\n",
            self.dial_count_total, self.budgets.max_dial_count_total, self.dial_count_by_host
        ));
        out.push_str(&format!(
            "max_snapshot_bytes:    {} (budget <= {})\n",
            self.max_snapshot_bytes, self.budgets.max_snapshot_bytes
        ));
        out.push_str(&format!("budgets_passed:        {}\n", self.budgets_passed));
        if !self.budget_violations.is_empty() {
            out.push_str("budget_violations:\n");
            for v in &self.budget_violations {
                out.push_str(&format!("  - {v}\n"));
            }
        }
        out
    }
}

pub fn run_perf(config: PerfConfig) -> Result<PerfReport> {
    let mut world_cfg = SimWorldConfig::desktop_default(config.seed, "perf_benchmark");
    world_cfg.remote_hosts = REMOTE_HOSTS.iter().map(|h| (*h).to_owned()).collect();
    world_cfg.min_latency_ms = config.rtt_ms;
    world_cfg.max_latency_ms = config.rtt_ms;
    world_cfg.fail_rate = 0.0;
    world_cfg.stream_fault_policy = None;

    run_with_world(world_cfg, |world| {
        let mut oracle = InvariantOracle::default();
        let mut projects: BTreeMap<&'static str, String> = BTreeMap::new();
        let mut cards_by_host: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
        let mut max_snapshot_bytes: usize = 0;

        // Provision one project and one initial card per host (`local`, `remote-a`, `remote-b`).
        for &host in &PERF_HOSTS {
            let dir = world.project_dir(&format!("perf-{host}"))?;
            let proj = world.client_call(
                "project.create",
                json!({
                    "host_id": host,
                    "name": format!("Perf {host}"),
                    "directory": dir,
                }),
                None,
            )?;
            let pid = proj["id"]
                .as_str()
                .context("project.create missing id")?
                .to_owned();
            let card = world.client_call(
                "card.create",
                json!({
                    "project_id": pid,
                    "title": format!("Seed card {host}"),
                    "body": format!("Initial perf workload card on {host}"),
                }),
                Some(&pid),
            )?;
            let cid = card["id"]
                .as_str()
                .context("card.create missing id")?
                .to_owned();
            projects.insert(host, pid);
            cards_by_host.insert(host, vec![cid]);
        }

        world.advance(Duration::from_millis(50))?;

        // Execute deterministic mixed workload across all 3 hosts.
        for step in 0..config.ops {
            let host = PERF_HOSTS[step % PERF_HOSTS.len()];
            let pid = projects[host].clone();
            let op_kind: u8 = world.rng.random_range(0..8);

            match op_kind {
                // Card create (25%)
                0 | 1 => {
                    let created = world.client_call(
                        "card.create",
                        json!({
                            "project_id": pid,
                            "title": format!("Perf card {step}"),
                            "body": format!("Deterministic body seed={} step={step}", config.seed),
                        }),
                        Some(&pid),
                    )?;
                    if let Some(cid) = created["id"].as_str() {
                        cards_by_host.entry(host).or_default().push(cid.to_owned());
                    }
                }
                // Card edit (25%)
                2 | 3 => {
                    let cards = &cards_by_host[host];
                    let card_id = cards[world.rng.random_range(0..cards.len())].clone();
                    let snap = world.client_merged_snapshot()?;
                    let rev = snap
                        .cards
                        .iter()
                        .find(|c| c.id == card_id)
                        .map(|c| c.revision)
                        .unwrap_or(1);
                    let _ = world.client_call(
                        "card.update",
                        json!({
                            "card_id": card_id,
                            "revision": rev,
                            "title": format!("Perf card {step} edited"),
                            "body": format!("Updated body seed={} step={step}", config.seed),
                        }),
                        Some(&pid),
                    )?;
                }
                // Card move (12.5%)
                4 => {
                    let cards = &cards_by_host[host];
                    let card_id = cards[world.rng.random_range(0..cards.len())].clone();
                    let snap = world.client_merged_snapshot()?;
                    let rev = snap
                        .cards
                        .iter()
                        .find(|c| c.id == card_id)
                        .map(|c| c.revision)
                        .unwrap_or(1);
                    let stage = STAGES[step % STAGES.len()];
                    let _ = world.client_call(
                        "card.move",
                        json!({
                            "card_id": card_id,
                            "revision": rev,
                            "stage": stage,
                        }),
                        Some(&pid),
                    )?;
                }
                // Comment add (12.5%)
                5 => {
                    let cards = &cards_by_host[host];
                    let card_id = cards[world.rng.random_range(0..cards.len())].clone();
                    let _ = world.client_call(
                        "comment.add",
                        json!({
                            "card_id": card_id,
                            "body": format!("Perf comment step={step} host={host}"),
                        }),
                        Some(&pid),
                    )?;
                }
                // Note save (12.5%)
                6 => {
                    let _ = world.client_call(
                        "note.save",
                        json!({
                            "project_id": pid,
                            "title": format!("Perf Note {}", step % 4),
                            "body": format!("Deterministic note content seed={} step={step}", config.seed),
                        }),
                        Some(&pid),
                    )?;
                }
                // Snapshot read (12.5%)
                _ => {
                    let snap = world.client_merged_snapshot()?;
                    let snap_bytes = serde_json::to_vec(&snap)
                        .context("serialize merged snapshot")?
                        .len();
                    max_snapshot_bytes = max_snapshot_bytes.max(snap_bytes);
                }
            }

            world.advance(Duration::from_millis(25))?;
        }

        // Wait for natural quiescence and validate full convergence invariants.
        world.quiesce_natural(20_000)?;
        oracle.check_quiescent_invariants(world)?;

        // Measure final merged and per-host snapshot byte sizes.
        let final_merged = world.client_merged_snapshot()?;
        max_snapshot_bytes = max_snapshot_bytes.max(
            serde_json::to_vec(&final_merged)
                .context("serialize final merged snapshot")?
                .len(),
        );
        for &host in &PERF_HOSTS {
            if let Some(srv) = world.server(host) {
                let srv_snap = srv.snapshot()?;
                max_snapshot_bytes = max_snapshot_bytes.max(
                    serde_json::to_vec(&srv_snap)
                        .context("serialize host snapshot")?
                        .len(),
                );
            }
        }

        // Sample Noise_XX + yamux/1 transport wire stats before collecting totals.
        let _ = world.sample_remote_transport_wire_stats();
        let transport_stats = world.wire_transport_totals();
        let node_sync_totals = world.wire_channel_totals(WireChannel::NodeSync);
        max_snapshot_bytes = max_snapshot_bytes.max(node_sync_totals.peak_resp_raw_bytes);

        let mut app_state_calls_by_host = BTreeMap::new();
        let mut app_state_calls_total: u64 = 0;
        for &host in &PERF_HOSTS {
            let count = world
                .server(host)
                .map(|s| s.app_state_call_count())
                .unwrap_or(0);
            app_state_calls_total = app_state_calls_total.saturating_add(count);
            app_state_calls_by_host.insert(host.to_owned(), count);
        }

        let mut dial_count_by_host = BTreeMap::new();
        let mut dial_count_total: u64 = 0;
        for &host in &REMOTE_HOSTS {
            let count = world.client_dial_count(PRIMARY_CLIENT, host);
            dial_count_total = dial_count_total.saturating_add(count);
            dial_count_by_host.insert(host.to_owned(), count);
        }

        let virtual_elapsed_ms = world.elapsed_ms();
        let digest = format!("{:#018x}", finalize_digest(world));
        let budgets = PerfBudgets::for_config(&config);

        let mut budget_violations = Vec::new();
        if app_state_calls_total > budgets.max_app_state_calls_total {
            budget_violations.push(format!(
                "app_state_calls_total {} exceeded budget {} (by_host={:?})",
                app_state_calls_total, budgets.max_app_state_calls_total, app_state_calls_by_host
            ));
        }
        if dial_count_total > budgets.max_dial_count_total {
            budget_violations.push(format!(
                "dial_count_total {} exceeded budget {} (by_host={:?})",
                dial_count_total, budgets.max_dial_count_total, dial_count_by_host
            ));
        }
        if max_snapshot_bytes > budgets.max_snapshot_bytes {
            budget_violations.push(format!(
                "max_snapshot_bytes {} exceeded budget {}",
                max_snapshot_bytes, budgets.max_snapshot_bytes
            ));
        }
        if virtual_elapsed_ms > budgets.max_virtual_elapsed_ms {
            budget_violations.push(format!(
                "virtual_elapsed_ms {} exceeded budget {}",
                virtual_elapsed_ms, budgets.max_virtual_elapsed_ms
            ));
        }
        if transport_stats.raw_bytes > budgets.max_wire_bytes_total {
            budget_violations.push(format!(
                "wire_bytes_total {} exceeded budget {}",
                transport_stats.raw_bytes, budgets.max_wire_bytes_total
            ));
        }

        Ok(PerfReport {
            seed: config.seed,
            ops: config.ops,
            rtt_ms: config.rtt_ms,
            digest,
            virtual_elapsed_ms,
            app_state_calls_total,
            app_state_calls_by_host,
            wire_frames_total: transport_stats.total_frames,
            wire_bytes_total: transport_stats.raw_bytes,
            dial_count_total,
            dial_count_by_host,
            max_snapshot_bytes,
            budgets,
            budgets_passed: budget_violations.is_empty(),
            budget_violations,
        })
    })
}
