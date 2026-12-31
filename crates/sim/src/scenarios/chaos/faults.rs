//! Fault injection, auth session lifecycle, secondary archive project, and cross-host bundle
//! transfer state and operations for Chaos DST.
//!
//! Encapsulates [`FaultState`] with explicit state enums ([`AuthSessionState`] and
//! [`ArchiveProjectState`]) so invalid boolean/option combinations are unrepresentable.

use super::{
    ChaosActiveFaults, ChaosErrCheck, ChaosFault, ChaosFeature, ChaosOp, ChaosOpDomain,
    ChaosProfile, ChaosRunner, ChaosWebClient, GH_REPO, GreyFaultKind, RPC_READ_TIMEOUT_MS,
    SECONDARY_CLIENT, TrackedCard, archived_edit_race, host_is_connected, is_offline_queued,
    server_key, strip_host_id,
};
use crate::{
    fault_scope::FaultScope,
    herdr::RunFault,
    net::{LinkFilter, StreamFaultConfig},
    oracle::InvariantOracle,
    world::{PRIMARY_CLIENT, SIM_PORT, SimWorld, StorageFaultKind, WalTruncateMode},
};
use anyhow::{Context, Result, ensure};
use canban_pty::PtyBackend as _;
use canban_storage::BackgroundStorageFaultConfig;
use canban_types::{
    FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE, FP_GITHUB_AFTER_PR_WRITE_BEFORE_DB,
    FP_HERDR_AFTER_SEND_BEFORE_DB, FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB,
    FP_OUTBOX_MID_WRITE_TRUNCATE, FailpointAction, HostConnectionState, HostTransport, SavedHost,
};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Explicit lifecycle state of the revocable paired device token on the auth target host.
/// Eliminates loose `(Option<device_id>, auth_revoked: bool)` combinations.
#[derive(Clone, Debug)]
pub(super) enum AuthSessionState {
    Disabled,
    Paired { host: String, device_id: String },
    RevokeAttempted,
    Revoked { host: String },
}

impl AuthSessionState {
    pub(super) fn is_revoked(&self) -> bool {
        matches!(self, Self::Revoked { .. })
    }

    pub(super) fn revoked_host(&self) -> Option<&str> {
        match self {
            Self::Revoked { host } => Some(host.as_str()),
            _ => None,
        }
    }

    pub(super) fn is_host_revoked(&self, host: &str) -> bool {
        self.revoked_host() == Some(host)
    }
}

/// Metadata for the dedicated secondary project exercised by `project.archive` / `project.restore`.
#[derive(Clone, Debug)]
pub(super) struct ArchiveProjectInfo {
    pub(super) host: String,
    pub(super) qualified_pid: String,
    pub(super) raw_pid: String,
    pub(super) raw_card_id: String,
    pub(super) raw_note_id: Option<String>,
}

/// Explicit lifecycle state of the secondary archive/restore project.
/// Eliminates loose `(Option<tuple>, archive_proj_archived: bool)` combinations.
#[derive(Clone, Debug)]
pub(super) enum ArchiveProjectState {
    Disabled,
    Active(ArchiveProjectInfo),
    Archived(ArchiveProjectInfo),
}

/// State for cross-host `project.export` -> `project.import` bundle roundtrips.
#[derive(Clone, Debug)]
pub(super) struct BundleTransferState {
    pub(super) src_host: String,
    pub(super) dst_host: Option<String>,
    pub(super) src_pid: Option<String>,
    pub(super) exported_path: Option<String>,
    pub(super) imported_hosts: BTreeSet<String>,
}

/// Cohesive domain owner for chaos fault injection, auth revocation, project archival, and bundles.
pub(super) struct FaultState {
    pub(super) partitioned_remotes: BTreeSet<String>,
    pub(super) offline_herdr_hosts: BTreeSet<String>,
    pub(super) auth: AuthSessionState,
    pub(super) archive: ArchiveProjectState,
    pub(super) bundle: BundleTransferState,
    /// Virtual time of the most recent connectivity-affecting op (start and end).
    pub(super) last_conn_fault_ms: Option<u64>,
}

impl FaultState {
    pub(super) fn setup(
        world: &mut SimWorld,
        oracle: &mut InvariantOracle,
        profile: &ChaosProfile,
        seed: u64,
        all_hosts: &[String],
        remotes: &[String],
    ) -> Result<Self> {
        let auth_host = remotes
            .last()
            .cloned()
            .unwrap_or_else(|| "remote-a".to_owned());
        let auth = if profile.has_fault(ChaosFault::Auth) && !remotes.is_empty() {
            let device_id = pair_host_on_primary_client(world, &auth_host)?;
            AuthSessionState::Paired {
                host: auth_host,
                device_id,
            }
        } else {
            AuthSessionState::Disabled
        };

        let archive_host = if remotes.len() >= 2 {
            "remote-b".to_owned()
        } else if profile.is_desktop_local() {
            "local".to_owned()
        } else {
            "remote-a".to_owned()
        };
        let archive = if profile.has_feature(ChaosFeature::ProjectArchive) {
            let arch_dir = world.project_dir("chaos-archive-secondary")?;
            let ap = world.client_call(
                "project.create",
                json!({
                    "host_id": archive_host,
                    "name": format!("Chaos Secondary {seed}"),
                    "directory": arch_dir,
                }),
                None,
            )?;
            let arch_pid = ap["id"].as_str().unwrap().to_owned();
            let arch_raw_pid = strip_host_id(&arch_pid);
            let arch_card = world.client_call(
                "card.create",
                json!({
                    "project_id": arch_pid,
                    "title": format!("Secondary Archive Card {seed}"),
                    "body": "must survive archive/restore",
                }),
                Some(&arch_pid),
            )?;
            let arch_cid = arch_card["id"].as_str().unwrap().to_owned();
            let arch_raw_cid = strip_host_id(&arch_cid);
            oracle.record_committed_card(
                server_key(&archive_host),
                &arch_raw_cid,
                &arch_raw_pid,
                arch_card["revision"].as_u64().unwrap_or(1),
            );
            let arch_note = world.client_call(
                "note.save",
                json!({
                    "project_id": arch_pid,
                    "title": "Chaos Archive Note",
                    "body": format!("seed-{seed}-initial-note"),
                }),
                Some(&arch_pid),
            )?;
            let arch_raw_nid = arch_note["id"].as_str().map(strip_host_id);
            if let Some(ref nid) = arch_raw_nid {
                oracle.record_committed_note(
                    server_key(&archive_host),
                    nid,
                    &arch_raw_pid,
                    arch_note["revision"].as_u64().unwrap_or(1),
                );
            }
            ArchiveProjectState::Active(ArchiveProjectInfo {
                host: archive_host,
                qualified_pid: arch_pid,
                raw_pid: arch_raw_pid,
                raw_card_id: arch_raw_cid,
                raw_note_id: arch_raw_nid,
            })
        } else {
            ArchiveProjectState::Disabled
        };

        let bundle_src_host = if profile.is_desktop_local() {
            "local".to_owned()
        } else {
            "remote-a".to_owned()
        };
        let bundle_dst_host: Option<String> =
            all_hosts.iter().find(|h| *h != &bundle_src_host).cloned();
        let mut bundle_src_pid: Option<String> = None;
        if profile.has_feature(ChaosFeature::BundleOps) && bundle_dst_host.is_some() {
            let b_dir = world.project_dir("chaos-bundle-src")?;
            let bp = world.client_call(
                "project.create",
                json!({
                    "host_id": bundle_src_host,
                    "name": format!("Chaos Bundle Src {seed}"),
                    "directory": b_dir,
                }),
                None,
            )?;
            let b_pid = bp["id"].as_str().unwrap().to_owned();
            let bc = world.client_call(
                "card.create",
                json!({
                    "project_id": b_pid,
                    "title": format!("Bundle Card {seed}"),
                    "body": "exported across hosts",
                }),
                Some(&b_pid),
            )?;
            let b_cid = bc["id"].as_str().unwrap().to_owned();
            oracle.record_committed_card(
                server_key(&bundle_src_host),
                &b_cid,
                &b_pid,
                bc["revision"].as_u64().unwrap_or(1),
            );
            let _ = world.client_call(
                "note.save",
                json!({
                    "project_id": b_pid,
                    "title": "Bundle Note",
                    "body": format!("bundle-note-{seed}"),
                }),
                Some(&b_pid),
            )?;
            bundle_src_pid = Some(b_pid);
        }

        Ok(Self {
            partitioned_remotes: BTreeSet::new(),
            offline_herdr_hosts: BTreeSet::new(),
            auth,
            archive,
            bundle: BundleTransferState {
                src_host: bundle_src_host,
                dst_host: bundle_dst_host,
                src_pid: bundle_src_pid,
                exported_path: None,
                imported_hosts: BTreeSet::new(),
            },
            last_conn_fault_ms: None,
        })
    }
}

impl ChaosRunner<'_> {
    pub(super) fn exec_fault_op(&mut self, world: &mut SimWorld, op: &ChaosOp) -> Result<()> {
        let seed = self.seed;
        let gh_repo = GH_REPO;
        match op {
            ChaosOp::HerdrFault {
                host_idx,
                kind,
                tag,
            } => {
                let host = self.core.all_hosts[*host_idx % self.core.all_hosts.len()].clone();
                let srv_name = server_key(&host).to_owned();
                let host_pid = self
                    .core
                    .host_projects
                    .iter()
                    .find(|(h, _)| h == &host)
                    .map(|(_, p)| p.clone())
                    .unwrap();
                if world.server(&srv_name).is_some()
                    && let Some(herdr) = world.herdr(&srv_name)
                {
                    let addrs = herdr.terminal_addresses();
                    let live_addr = addrs
                        .iter()
                        .find(|a| {
                            herdr
                                .terminal_record(a)
                                .is_some_and(|r| r["state"].as_str() == Some("live"))
                        })
                        .cloned();
                    match kind {
                        0..=3 => {
                            if let Some(addr) = live_addr
                                .as_deref()
                                .or_else(|| addrs.first().map(String::as_str))
                            {
                                let st = match kind {
                                    0 => "working",
                                    1 => "idle",
                                    2 => "done",
                                    _ => "blocked",
                                };
                                herdr.set_status(addr, st, Some(u64::from(*tag)));
                            }
                        }
                        4 => {
                            if let Some(addr) = addrs.first() {
                                let stale = herdr.seq().saturating_sub(2).max(1);
                                herdr.inject_stale_event(addr, stale, "error");
                            }
                        }
                        5 => herdr.emit_missed_snapshot(),
                        6 => herdr.drop_subscribers(),
                        7 => {
                            let now_off = !self.faults.offline_herdr_hosts.contains(&host);
                            if now_off {
                                self.faults.offline_herdr_hosts.insert(host.clone());
                                crate::trace::record_fault_armed("herdr.offline");
                                herdr.set_offline(true);
                                // Trigger a real Herdr-dependent RPC over `MultiHostClient` so offline error fires.
                                let r = if world.client_named(PRIMARY_CLIENT).is_some() {
                                    self.check_chaos_err(
                                        world.client_call(
                                            "terminal.create",
                                            json!({
                                                "host_id": host,
                                                "project_id": host_pid,
                                                "name": format!("Offline Probe {tag}"),
                                            }),
                                            Some(&host_pid),
                                        ),
                                        world,
                                        ChaosErrCheck {
                                            op: "terminal.create(herdr_offline)",
                                            domain: ChaosOpDomain::Terminal,
                                            client_id: Some(PRIMARY_CLIENT),
                                            target_host: Some(&host),
                                            extra: ChaosActiveFaults::herdr(),
                                        },
                                    )?
                                } else {
                                    None
                                };
                                world.advance(Duration::from_millis(120))?;
                                if r.is_none() || herdr.subscriber_count() == 0 {
                                    crate::trace::record_fault_fired("herdr.offline");
                                    world.hit("chaos.herdr_offline_toggle");
                                }
                            } else {
                                self.faults.offline_herdr_hosts.remove(&host);
                                herdr.set_offline(false);
                                world.hit("chaos.herdr_offline_toggle");
                            }
                        }
                        8 => {
                            if !self.faults.offline_herdr_hosts.contains(&host)
                                && herdr.subscriber_count() > 0
                            {
                                let prev_core = herdr.core_id();
                                let new_core = format!("chaos-core-{host}-{seed}-{tag}");
                                crate::trace::record_fault_armed("herdr.restart_core");
                                if tag % 3 == 0 {
                                    herdr.restart_core_silent(&new_core);
                                    world.advance(Duration::from_millis(250))?;
                                    if herdr.core_id() != prev_core {
                                        crate::trace::record_fault_fired("herdr.restart_core");
                                        world.hit("chaos.herdr_restart_core");
                                    }
                                } else {
                                    herdr.restart_core(&new_core);
                                    let evicted = herdr.core_id() != prev_core
                                        && herdr.subscriber_count() == 0;
                                    world.advance(Duration::from_millis(250))?;
                                    if evicted {
                                        crate::trace::record_fault_fired("herdr.restart_core");
                                        world.hit("chaos.herdr_restart_core");
                                    }
                                }
                            }
                        }
                        9 => {
                            let host_reachable = world.client_named(PRIMARY_CLIENT).is_some()
                                && (host == "local"
                                    || (!self.faults.partitioned_remotes.contains(&host)
                                        && !self.faults.auth.is_host_revoked(&host)
                                        && host_is_connected(world, PRIMARY_CLIENT, &host)));
                            if !self.faults.offline_herdr_hosts.contains(&host) && host_reachable {
                                let fault = match tag % 3 {
                                    0 => RunFault::FailBeforeCreate(
                                        "simulated herdr run failure".into(),
                                    ),
                                    1 => RunFault::OrphanAfterCreate(
                                        "simulated herdr orphan timeout".into(),
                                    ),
                                    _ => RunFault::FirstMessageUnsent,
                                };
                                let terms_before = herdr.terminal_addresses().len();
                                crate::trace::record_fault_armed("herdr.run_fault");
                                herdr.inject_next_run_fault(fault.clone());
                                // Immediately launch a shell terminal over `MultiHostClient` so
                                // `terminal.run` executes and consumes the armed RunFault!
                                let res = self.check_chaos_err(
                                    world.client_call(
                                        "terminal.create",
                                        json!({
                                            "host_id": host,
                                            "project_id": host_pid,
                                            "name": format!("RunFault Probe {tag}"),
                                        }),
                                        Some(&host_pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "terminal.create(run_fault)",
                                        domain: ChaosOpDomain::Terminal,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&host),
                                        extra: ChaosActiveFaults::herdr(),
                                    },
                                )?;
                                world.advance(Duration::from_millis(200))?;
                                let terms_after = herdr.terminal_addresses().len();
                                let fired = match fault {
                                    RunFault::FailBeforeCreate(_) => {
                                        res.is_none() || terms_after == terms_before
                                    }
                                    RunFault::OrphanAfterCreate(_)
                                    | RunFault::FirstMessageUnsent => {
                                        res.is_none() || terms_after > terms_before
                                    }
                                };
                                if fired {
                                    crate::trace::record_fault_fired("herdr.run_fault");
                                    world.hit("chaos.herdr_run_fault");
                                }
                                herdr.clear_injected_faults();
                            }
                        }
                        10 => {
                            if !self.faults.offline_herdr_hosts.contains(&host)
                                && herdr.subscriber_count() > 0
                                && let Some(addr) = live_addr.as_deref()
                            {
                                crate::trace::record_fault_armed("herdr.event_drop");
                                herdr.drop_next_events(1);
                                // Emit a real event immediately so the drop fires now!
                                herdr.set_status(addr, "working", Some(u64::from(*tag)));
                                crate::trace::record_fault_fired("herdr.event_drop");
                                world.hit("chaos.herdr_drop_events");
                            }
                        }
                        11 => {
                            if !self.faults.offline_herdr_hosts.contains(&host)
                                && herdr.subscriber_count() > 0
                                && let Some(addr) = live_addr.as_deref()
                            {
                                crate::trace::record_fault_armed("herdr.event_dup");
                                herdr.duplicate_next_events(1);
                                // Emit a real event immediately so duplication fires now!
                                herdr.set_status(addr, "idle", Some(u64::from(*tag)));
                                crate::trace::record_fault_fired("herdr.event_dup");
                                world.hit("chaos.herdr_dup_events");
                            }
                        }
                        12 => {
                            if !self.faults.offline_herdr_hosts.contains(&host)
                                && herdr.subscriber_count() > 0
                                && let Some(addr) = live_addr.as_deref()
                            {
                                crate::trace::record_fault_armed("herdr.event_reorder");
                                herdr.buffer_next_events_for_reorder(2);
                                herdr.set_status(addr, "working", Some(u64::from(*tag)));
                                herdr.set_status(addr, "idle", Some(u64::from(*tag) + 1));
                                herdr.flush_reordered_events();
                                crate::trace::record_fault_fired("herdr.event_reorder");
                                world.hit("chaos.herdr_reorder_events");
                            }
                        }
                        13 => {
                            if !self.faults.offline_herdr_hosts.contains(&host)
                                && herdr.subscriber_count() > 0
                                && let Some(addr) = live_addr.as_deref()
                            {
                                let drops_before = herdr.overflow_drop_count();
                                crate::trace::record_fault_armed("herdr.sub_overflow");
                                herdr.simulate_subscriber_overflow(addr);
                                if herdr.overflow_drop_count() > drops_before {
                                    crate::trace::record_fault_fired("herdr.sub_overflow");
                                    world.hit("chaos.herdr_sub_overflow");
                                }
                            }
                        }
                        14 => {
                            // Only arm `hang_kill` when we have an owned shell terminal on
                            // this host whose live Herdr address we immediately invoke
                            // `terminal.end` on so `terminal.kill` genuinely fires!
                            let host_reachable = world.client_named(PRIMARY_CLIENT).is_some()
                                && (host == "local"
                                    || (!self.faults.partitioned_remotes.contains(&host)
                                        && !self.faults.auth.is_host_revoked(&host)
                                        && !world
                                            .link_has_active_net_fault(PRIMARY_CLIENT, &srv_name)
                                        && host_is_connected(world, PRIMARY_CLIENT, &host)));
                            if !self.faults.offline_herdr_hosts.contains(&host)
                                && host_reachable
                                && let Some(pos) = self
                                    .core
                                    .shell_terms
                                    .iter()
                                    .position(|(h, _, _)| h == &host)
                            {
                                let (_, pid, q_tid) = self.core.shell_terms[pos].clone();
                                let raw_tid = strip_host_id(&q_tid);
                                let target_addr = world
                                    .server(&srv_name)
                                    .and_then(|s| s.snapshot().ok())
                                    .and_then(|snap| {
                                        snap.terminals
                                            .into_iter()
                                            .find(|t| t.id == raw_tid)
                                            .and_then(|t| t.runtime)
                                            .and_then(|r| r.terminal)
                                    })
                                    .filter(|addr| {
                                        herdr
                                            .terminal_record(addr)
                                            .is_some_and(|r| !r["pid"].is_null())
                                    });
                                if let Some(addr) = target_addr {
                                    let kills_before = herdr.killed_terminals().len();
                                    crate::trace::record_fault_armed("herdr.hang_kill");
                                    herdr.set_hang_kill(&addr, true);
                                    let _ = self.check_chaos_err(
                                        world.client_call(
                                            "terminal.end",
                                            json!({
                                                "host_id": host,
                                                "terminal_id": q_tid,
                                            }),
                                            Some(&pid),
                                        ),
                                        world,
                                        ChaosErrCheck {
                                            op: "terminal.end(hang_kill)",
                                            domain: ChaosOpDomain::Terminal,
                                            client_id: Some(PRIMARY_CLIENT),
                                            target_host: Some(&host),
                                            extra: ChaosActiveFaults::herdr(),
                                        },
                                    )?;
                                    world.advance(Duration::from_millis(120))?;
                                    herdr.set_hang_kill(&addr, false);
                                    if herdr.killed_terminals().len() > kills_before {
                                        crate::trace::record_fault_fired("herdr.hang_kill");
                                        world.hit("chaos.herdr_hang_kill");
                                        self.core.shell_terms.remove(pos);
                                    }
                                }
                            }
                        }
                        _ => {
                            if !self.faults.offline_herdr_hosts.contains(&host)
                                && let Some(addr) = live_addr.as_deref()
                                && herdr
                                    .terminal_record(addr)
                                    .is_some_and(|r| !r["pid"].is_null())
                            {
                                herdr.clear_injected_faults();
                                crate::trace::record_fault_armed("herdr.lose_terminal");
                                herdr.lose_terminal(addr, "simulated_pty_lost");
                                world.advance(Duration::from_millis(200))?;
                                if herdr.terminal_record(addr).is_none_or(|r| {
                                    r["state"].as_str() != Some("live")
                                        || r["pid"].is_null()
                                        || r["reason"].as_str() == Some("simulated_pty_lost")
                                }) {
                                    crate::trace::record_fault_fired("herdr.lose_terminal");
                                    world.hit("chaos.herdr_lose_terminal");
                                }
                            }
                        }
                    }
                }
            }
            ChaosOp::NetworkFault {
                remote_idx,
                kind,
                second_client,
            } => {
                if !self.core.remotes.is_empty() {
                    let target = &self.core.remotes[*remote_idx % self.core.remotes.len()];
                    let client_name =
                        if *second_client && self.profile.has_feature(ChaosFeature::MultiClient) {
                            SECONDARY_CLIENT
                        } else {
                            PRIMARY_CLIENT
                        };
                    match kind {
                        0 => {
                            world.partition(client_name, target);
                            if client_name == PRIMARY_CLIENT {
                                self.faults.partitioned_remotes.insert(target.clone());
                            }
                            world.hit("chaos.net_partition");
                        }
                        1 => {
                            world.partition_oneway(target, client_name);
                            if client_name == PRIMARY_CLIENT {
                                self.faults.partitioned_remotes.insert(target.clone());
                            }
                            world.hit("chaos.net_oneway");
                        }
                        2 => {
                            world.repair(client_name, target);
                            if client_name == PRIMARY_CLIENT {
                                self.faults.partitioned_remotes.remove(target);
                            }
                        }
                        3 => {
                            world.hold(client_name, target);
                            world.advance(Duration::from_millis(60))?;
                            world.release(client_name, target);
                            if client_name == PRIMARY_CLIENT {
                                // Turmoil's `hold` + `release` resets both link directions to
                                // `State::Healthy`, clearing any prior partition.
                                self.faults.partitioned_remotes.remove(target);
                            }
                        }
                        _ => {
                            world.set_link_fail_rate(client_name, target, 0.05);
                            world.advance(Duration::from_millis(80))?;
                            world.set_link_fail_rate(
                                client_name,
                                target,
                                super::ratio_to_turmoil_rate(self.profile.base_fail_rate_ratio),
                            );
                        }
                    }
                }
            }
            ChaosOp::CrashAndBounceServer { host_idx } => {
                let target = &self.core.all_hosts[*host_idx % self.core.all_hosts.len()];
                let srv_name = server_key(target);
                if world.server(srv_name).is_some() {
                    if *host_idx % 2 == 1 {
                        let mode = match (*host_idx / 2) % 3 {
                            0 => WalTruncateMode::AppendTornTail,
                            1 => WalTruncateMode::TruncatePartialFrame,
                            _ => WalTruncateMode::CorruptUncommittedFrame,
                        };
                        world.crash_server_with_wal_truncate(srv_name, mode)?;
                    } else {
                        world.crash_server(srv_name)?;
                    }
                    world.advance(Duration::from_millis(120))?;
                    world.bounce_server(srv_name)?;
                    world.hit("chaos.server_crash_bounce");
                    if target == "local" {
                        world.hit("chaos.local_server_bounce");
                    }
                }
            }
            ChaosOp::RemoteHostReboot {
                host_idx,
                downtime_ms,
                drop_acp_sessions,
            } => {
                let target = if !self.profile.remote_hosts.is_empty() {
                    &self.profile.remote_hosts[*host_idx % self.profile.remote_hosts.len()]
                } else {
                    &self.core.all_hosts[*host_idx % self.core.all_hosts.len()]
                };
                let srv_name = server_key(target);
                if world.server(srv_name).is_some() {
                    world.reboot_host(
                        srv_name,
                        crate::world::RebootHostOptions {
                            downtime_ms: *downtime_ms,
                            reset_herdr: true,
                            acp_disk_sessions: if *drop_acp_sessions {
                                crate::world::AcpDiskSessionSurvival::DropSessions
                            } else {
                                crate::world::AcpDiskSessionSurvival::Preserve
                            },
                            tear_swarm_sidecar: *drop_acp_sessions,
                        },
                    )?;
                    world.hit("chaos.remote_host_reboot");
                    if *drop_acp_sessions {
                        world.hit("chaos.remote_host_reboot_drop_acp");
                    }
                }
            }
            ChaosOp::BounceClient { second_client } => {
                if *second_client && self.profile.has_feature(ChaosFeature::MultiClient) {
                    world.crash_client_named(SECONDARY_CLIENT)?;
                    self.oracle.reset_ui_shadow_client(SECONDARY_CLIENT);
                    world.advance(Duration::from_millis(120))?;
                    world.bounce_client_named(SECONDARY_CLIENT)?;
                } else {
                    world.crash_client()?;
                    self.oracle.reset_ui_shadow_client(PRIMARY_CLIENT);
                    world.advance(Duration::from_millis(120))?;
                    world.bounce_client()?;
                    if let Some(revoked_host) = self.faults.auth.revoked_host() {
                        self.oracle
                            .clear_auth_failed_baseline(PRIMARY_CLIENT, revoked_host);
                    }
                }
                world.hit("chaos.client_bounce");
            }
            ChaosOp::AdvanceTime { secs } => {
                if *secs >= 60 {
                    let mut remaining = *secs;
                    while remaining > 0 {
                        let chunk = remaining.min(15);
                        world.advance(Duration::from_secs(chunk))?;
                        remaining -= chunk;
                    }
                    world.hit("chaos.reclaim_time_jump");
                } else {
                    world.advance(Duration::from_secs(*secs))?;
                }
            }
            ChaosOp::ClockFault {
                host_idx,
                kind,
                delta_ms,
                drift_ppm,
            } => {
                let host = &self.core.all_hosts[*host_idx % self.core.all_hosts.len()];
                let srv_name = server_key(host);
                if let Some(handle) = world.servers.get(srv_name) {
                    if *kind == 0 {
                        handle.clock.jump_ms(*delta_ms);
                        world.hit("chaos.clock_jump");
                    } else {
                        handle.clock.set_drift_ppm(*drift_ppm);
                        world.hit("chaos.clock_drift");
                    }
                }
            }
            ChaosOp::StreamFault {
                remote_idx,
                kind,
                byte_limit,
                mutate,
                card_pick,
                tag,
            } => {
                if self.profile.has_fault(ChaosFault::Stream) && !self.core.remotes.is_empty() {
                    let start = *remote_idx % self.core.remotes.len();
                    let live_target = (0..self.core.remotes.len()).find_map(|offset| {
                        let cand = &self.core.remotes[(start + offset) % self.core.remotes.len()];
                        let ok = !self.faults.partitioned_remotes.contains(cand)
                            && !self.faults.auth.is_host_revoked(cand)
                            && world.server(cand).is_some()
                            && host_is_connected(world, PRIMARY_CLIENT, cand);
                        ok.then(|| cand.clone())
                    });
                    let target = live_target
                        .clone()
                        .unwrap_or_else(|| self.core.remotes[start].clone());
                    let target_pid = self
                        .core
                        .host_projects
                        .iter()
                        .find(|(h, _)| h == &target)
                        .map(|(_, p)| p.clone())
                        .unwrap();
                    let blocked_cards_on_target: BTreeSet<String> = world
                        .client_sync_items()
                        .into_iter()
                        .filter(|item| item.host_id == target)
                        .map(|item| strip_host_id(&item.card_id))
                        .collect();
                    let unblocked_cards: Vec<_> = self
                        .core
                        .cards
                        .iter()
                        .filter(|c| {
                            c.shared
                                && c.host == target
                                && !self.core.archived_cards.contains(&c.cid)
                                && !blocked_cards_on_target.contains(&strip_host_id(&c.cid))
                        })
                        .collect();
                    let target_card = (!unblocked_cards.is_empty()).then(|| {
                        unblocked_cards[*card_pick % unblocked_cards.len()]
                            .cid
                            .clone()
                    });
                    // Strictly gate stream faults & coverage hits on a live connected stream!
                    let can_drive_live = live_target.is_some();

                    let spawn_probe = |w: &mut SimWorld| -> Result<crate::world::ClientCallHandle> {
                        if *mutate && let Some(ref cid) = target_card {
                            w.client_spawn(
                                "comment.add",
                                json!({
                                    "card_id": cid,
                                    "body": format!("stream-fault-comment-{tag}"),
                                }),
                                Some(&target_pid),
                            )
                        } else {
                            w.client_spawn(
                                "card.list",
                                json!({ "project_id": target_pid, "limit": 5 }),
                                Some(&target_pid),
                            )
                        }
                    };

                    if can_drive_live {
                        match kind % 7 {
                            0 => {
                                // Verify the remote yamux stream is genuinely live before arming
                                // 1-byte framing chunking so we never arm on a stale half-open link.
                                let stream_live = world
                                    .client_call(
                                        "card.list",
                                        json!({ "project_id": target_pid, "limit": 1 }),
                                        Some(&target_pid),
                                    )
                                    .is_ok();
                                if stream_live {
                                    // 1-byte framing chunking across live yamux + JSON-RPC frames.
                                    crate::trace::record_fault_armed("net.stream_chunk");
                                    let before =
                                        crate::trace::coverage_hit_count("net.fault.read_chunk");
                                    world.stream_fault_policy().set_for_host(
                                        target.clone(),
                                        StreamFaultConfig {
                                            max_read_chunk: Some(1),
                                            ..StreamFaultConfig::default()
                                        },
                                    );
                                    let h = spawn_probe(world)?;
                                    self.check_chaos_err(
                                        world.await_call(h, 60_000),
                                        world,
                                        ChaosErrCheck {
                                            op: "stream_fault.chunk",
                                            domain: ChaosOpDomain::StreamProbe,
                                            client_id: Some(PRIMARY_CLIENT),
                                            target_host: Some(&target),
                                            extra: ChaosActiveFaults::transport(),
                                        },
                                    )?;
                                    if crate::trace::coverage_hit_count("net.fault.read_chunk")
                                        == before
                                    {
                                        world.advance(Duration::from_millis(200))?;
                                        let fallback = world.client_spawn(
                                            "card.list",
                                            json!({ "project_id": target_pid, "limit": 5 }),
                                            Some(&target_pid),
                                        )?;
                                        self.check_chaos_err(
                                            world.await_call(fallback, 60_000),
                                            world,
                                            ChaosErrCheck {
                                                op: "stream_fault.chunk.read_fallback",
                                                domain: ChaosOpDomain::StreamProbe,
                                                client_id: Some(PRIMARY_CLIENT),
                                                target_host: Some(&target),
                                                extra: ChaosActiveFaults::transport(),
                                            },
                                        )?;
                                    }
                                    world.stream_fault_policy().clear_for_host(&target);
                                    if crate::trace::coverage_hit_count("net.fault.read_chunk")
                                        > before
                                    {
                                        crate::trace::record_fault_fired("net.stream_chunk");
                                        world.hit("chaos.faulty_stream_chunk");
                                    }
                                }
                            }
                            6 => {
                                // Message-type-selective `LinkFilter` (drop `app.subscribe` push
                                // frames while RPCs succeed) OR bounded `path_maximum_capacity`
                                // overflow drop under burst payload.
                                let stream_live = world
                                    .client_call(
                                        "card.list",
                                        json!({ "project_id": target_pid, "limit": 1 }),
                                        Some(&target_pid),
                                    )
                                    .is_ok();
                                if stream_live {
                                    let run_link_filter = crate::trace::coverage_hit_count(
                                        "fault.link_filter_applied",
                                    ) == 0
                                        || (*tag % 2 == 0
                                            && crate::trace::coverage_hit_count(
                                                "fault.path_capacity_drop",
                                            ) > 0);
                                    if run_link_filter {
                                        let before =
                                            world.stream_fault_policy().link_filter_events();
                                        world.arm_link_filter(
                                            &target,
                                            LinkFilter::DropSubscribePush {
                                                drop_heartbeats: false,
                                                max_drops: Some(2),
                                                per_connection_once: false,
                                            },
                                        );
                                        if let Some(srv) = world.server(&target) {
                                            srv.emit_state_push_for_sim("application", false);
                                        }
                                        // Normal RPC on a separate yamux stream flows normally.
                                        let _ = self.check_chaos_err(
                                            world.client_call(
                                                "card.list",
                                                json!({ "project_id": target_pid, "limit": 3 }),
                                                Some(&target_pid),
                                            ),
                                            world,
                                            ChaosErrCheck {
                                                op: "stream_fault.link_filter_rpc",
                                                domain: ChaosOpDomain::StreamProbe,
                                                client_id: Some(PRIMARY_CLIENT),
                                                target_host: Some(&target),
                                                extra: ChaosActiveFaults::transport(),
                                            },
                                        )?;
                                        world.advance(Duration::from_millis(150))?;
                                        world.stream_fault_policy().clear_for_host(&target);
                                        if world.stream_fault_policy().link_filter_events() > before
                                        {
                                            world.hit("chaos.link_filter_applied");
                                        }
                                    } else {
                                        let before =
                                            world.stream_fault_policy().path_capacity_drop_events();
                                        world.arm_path_capacity(&target, 512);
                                        let mut burst = String::with_capacity(2048);
                                        for i in 0u64..32 {
                                            let mix = seed
                                                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                                                .wrapping_add(u64::from(*tag))
                                                .wrapping_add(
                                                    i.wrapping_mul(0xBF58_476D_1CE4_E5B9),
                                                );
                                            burst.push_str(&format!(
                                                "cap-{tag:04}-{i:02}-{mix:016x}-{:016x}\n",
                                                mix.rotate_left(19)
                                            ));
                                        }
                                        let draft_id = format!("new-card:chaos-cap-{seed}-{tag}");
                                        let _ = self.check_chaos_err(
                                            world.client_call(
                                                "draft.save",
                                                json!({
                                                    "host_id": target,
                                                    "id": draft_id,
                                                    "revision": 0,
                                                    "data": { "body": burst },
                                                }),
                                                Some(&target_pid),
                                            ),
                                            world,
                                            ChaosErrCheck {
                                                op: "stream_fault.path_capacity",
                                                domain: ChaosOpDomain::StreamProbe,
                                                client_id: Some(PRIMARY_CLIENT),
                                                target_host: Some(&target),
                                                extra: ChaosActiveFaults::transport(),
                                            },
                                        )?;
                                        world.stream_fault_policy().clear_for_host(&target);
                                        if world.stream_fault_policy().path_capacity_drop_events()
                                            > before
                                        {
                                            world.hit("chaos.path_capacity_drop");
                                        }
                                    }
                                }
                            }
                            1 => {
                                // Mid-stream TCP RST during write.
                                crate::trace::record_fault_armed("net.stream_write_rst");
                                let before =
                                    crate::trace::coverage_hit_count("net.fault.write_rst");
                                world.stream_fault_policy().set_for_host(
                                    target.clone(),
                                    StreamFaultConfig {
                                        rst_after_write_bytes: Some(*byte_limit),
                                        ..StreamFaultConfig::default()
                                    },
                                );
                                let h = spawn_probe(world)?;
                                self.check_chaos_err(
                                    world.await_call(h, 15_000),
                                    world,
                                    ChaosErrCheck {
                                        op: "stream_fault.write_rst",
                                        domain: ChaosOpDomain::StreamProbe,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&target),
                                        extra: ChaosActiveFaults::transport(),
                                    },
                                )?;
                                world.stream_fault_policy().clear_for_host(&target);
                                if crate::trace::coverage_hit_count("net.fault.write_rst") > before
                                {
                                    crate::trace::record_fault_fired("net.stream_write_rst");
                                    world.hit("chaos.faulty_stream_rst");
                                    world.hit("chaos.faulty_stream_rst_or_eof");
                                }
                            }
                            2 => {
                                // Mid-stream TCP RST during read.
                                crate::trace::record_fault_armed("net.stream_read_rst");
                                let before = crate::trace::coverage_hit_count("net.fault.read_rst");
                                world.stream_fault_policy().set_for_host(
                                    target.clone(),
                                    StreamFaultConfig {
                                        rst_after_read_bytes: Some(*byte_limit),
                                        ..StreamFaultConfig::default()
                                    },
                                );
                                let h = spawn_probe(world)?;
                                self.check_chaos_err(
                                    world.await_call(h, 15_000),
                                    world,
                                    ChaosErrCheck {
                                        op: "stream_fault.read_rst",
                                        domain: ChaosOpDomain::StreamProbe,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&target),
                                        extra: ChaosActiveFaults::transport(),
                                    },
                                )?;
                                world.stream_fault_policy().clear_for_host(&target);
                                if crate::trace::coverage_hit_count("net.fault.read_rst") > before {
                                    crate::trace::record_fault_fired("net.stream_read_rst");
                                    world.hit("chaos.faulty_stream_rst");
                                    world.hit("chaos.faulty_stream_rst_or_eof");
                                }
                            }
                            3 => {
                                // Mid-stream clean 0-byte EOF truncation.
                                crate::trace::record_fault_armed("net.stream_read_eof");
                                let before = crate::trace::coverage_hit_count("net.fault.read_eof");
                                world.stream_fault_policy().set_for_host(
                                    target.clone(),
                                    StreamFaultConfig {
                                        eof_after_read_bytes: Some(*byte_limit),
                                        ..StreamFaultConfig::default()
                                    },
                                );
                                let h = spawn_probe(world)?;
                                self.check_chaos_err(
                                    world.await_call(h, 15_000),
                                    world,
                                    ChaosErrCheck {
                                        op: "stream_fault.read_eof",
                                        domain: ChaosOpDomain::StreamProbe,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&target),
                                        extra: ChaosActiveFaults::transport(),
                                    },
                                )?;
                                world.stream_fault_policy().clear_for_host(&target);
                                if crate::trace::coverage_hit_count("net.fault.read_eof") > before {
                                    crate::trace::record_fault_fired("net.stream_read_eof");
                                    world.hit("chaos.faulty_stream_eof");
                                    world.hit("chaos.faulty_stream_rst_or_eof");
                                }
                            }
                            4 => {
                                // Transient half-open read blackhole stall -> clear to resume.
                                crate::trace::record_fault_armed("net.stream_stall_reads");
                                let before =
                                    crate::trace::coverage_hit_count("net.fault.read_blackhole");
                                world.stream_fault_policy().set_for_host(
                                    target.clone(),
                                    StreamFaultConfig {
                                        stall_reads: true,
                                        ..StreamFaultConfig::default()
                                    },
                                );
                                let h = spawn_probe(world)?;
                                // Wait until the probe's inbound read actually hits the
                                // blackhole (covering variable RTT or packet-loss retransmits),
                                // then hold the stall for 240ms before clearing to resume.
                                let _ = world.wait_until(5_000, |_| {
                                    Ok(crate::trace::coverage_hit_count("net.fault.read_blackhole")
                                        > before)
                                });
                                world.advance(Duration::from_millis(240))?;
                                world.stream_fault_policy().clear_for_host(&target);
                                self.check_chaos_err(
                                    world.await_call(h, 60_000),
                                    world,
                                    ChaosErrCheck {
                                        op: "stream_fault.stall_reads",
                                        domain: ChaosOpDomain::StreamProbe,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&target),
                                        extra: ChaosActiveFaults::transport(),
                                    },
                                )?;
                                if crate::trace::coverage_hit_count("net.fault.read_blackhole")
                                    > before
                                {
                                    crate::trace::record_fault_fired("net.stream_stall_reads");
                                    world.hit("chaos.faulty_stream_stall");
                                }
                            }
                            5 => {
                                // Transient half-open write blackhole stall -> clear to resume.
                                crate::trace::record_fault_armed("net.stream_stall_writes");
                                let before =
                                    crate::trace::coverage_hit_count("net.fault.write_blackhole");
                                world.stream_fault_policy().set_for_host(
                                    target.clone(),
                                    StreamFaultConfig {
                                        stall_writes: true,
                                        ..StreamFaultConfig::default()
                                    },
                                );
                                let h = spawn_probe(world)?;
                                let _ = world.wait_until(5_000, |_| {
                                    Ok(crate::trace::coverage_hit_count(
                                        "net.fault.write_blackhole",
                                    ) > before)
                                });
                                world.advance(Duration::from_millis(240))?;
                                world.stream_fault_policy().clear_for_host(&target);
                                self.check_chaos_err(
                                    world.await_call(h, 60_000),
                                    world,
                                    ChaosErrCheck {
                                        op: "stream_fault.stall_writes",
                                        domain: ChaosOpDomain::StreamProbe,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&target),
                                        extra: ChaosActiveFaults::transport(),
                                    },
                                )?;
                                if crate::trace::coverage_hit_count("net.fault.write_blackhole")
                                    > before
                                {
                                    crate::trace::record_fault_fired("net.stream_stall_writes");
                                    world.hit("chaos.faulty_stream_stall");
                                }
                            }
                            _ => unreachable!(),
                        }
                    } else if kind % 7 == 6 {
                        world.stream_fault_policy().clear_for_host(&target);
                    }
                }
            }

            ChaosOp::GreyFault {
                kind,
                host_idx,
                bandwidth_bps,
                path_clog_ms,
                card_pick,
                tag,
            } => {
                self.exec_grey_fault_op(
                    world,
                    *kind,
                    *host_idx,
                    *bandwidth_bps,
                    *path_clog_ms,
                    *card_pick,
                    *tag,
                )?;
            }

            ChaosOp::StorageFault {
                host_idx,
                is_io_error,
                mutate_kind,
                card_pick,
                tag,
            } => {
                if self.profile.has_fault(ChaosFault::Storage)
                    && world.client_named(PRIMARY_CLIENT).is_some()
                {
                    // Select a live host currently reachable over `MultiHostClient` so the
                    // user write RPC routes through real Noise_XX+zstd+yamux / framed local
                    // transport with zero `server_call` bypasses.
                    let picked = (0..self.core.host_projects.len()).find_map(|offset| {
                        let (h, p) = &self.core.host_projects
                            [(*host_idx + offset) % self.core.host_projects.len()];
                        let sn = server_key(h);
                        let reachable = world.server(sn).is_some()
                            && (h == "local"
                                || (!self.faults.partitioned_remotes.contains(h)
                                    && !self.faults.auth.is_host_revoked(h)
                                    && host_is_connected(world, PRIMARY_CLIENT, h)));
                        reachable.then(|| (h.clone(), p.clone()))
                    });
                    if let Some((host, pid)) = picked
                        && let srv_name = server_key(&host).to_owned()
                        && let Some(faults) = world.storage_faults(&srv_name).map(Arc::clone)
                    {
                        let fault_kind = if *is_io_error {
                            StorageFaultKind::IoError
                        } else {
                            StorageFaultKind::Busy
                        };
                        let fault_name = if *is_io_error {
                            "storage.io_error"
                        } else {
                            "storage.busy"
                        };
                        let req_key = format!("chaos-sf-{seed}-{tag}");

                        // Pick a concrete write RPC (card.create, comment.add, or draft.save)
                        // that executes immediately via `MultiHostClient` while the storage fault is armed!
                        let host_card = self
                            .core
                            .cards
                            .iter()
                            .filter(|c| {
                                c.shared
                                    && c.host == host
                                    && !self.core.archived_cards.contains(&c.cid)
                            })
                            .nth(
                                *card_pick
                                    % self
                                        .core
                                        .cards
                                        .iter()
                                        .filter(|c| {
                                            c.shared
                                                && c.host == host
                                                && !self.core.archived_cards.contains(&c.cid)
                                        })
                                        .count()
                                        .max(1),
                            )
                            .map(|c| c.cid.clone());

                        let before_triggers = faults.triggered_count();
                        faults.inject_next(fault_kind);
                        crate::trace::record_fault_armed(fault_name);

                        let sf_card_title = format!("SF Card #{tag}");
                        let (method, client_params, comment_meta) = match mutate_kind % 3 {
                            1 if host_card.is_some() => {
                                let q_cid = host_card.unwrap();
                                let raw_cid = strip_host_id(&q_cid);
                                let body = format!("sf-comment-{seed}-{tag}");
                                (
                                    "comment.add",
                                    canban_ui::with_ui_projection(
                                        "comment.add",
                                        json!({
                                            "card_id": q_cid,
                                            "body": body,
                                            "request_key": req_key,
                                        }),
                                    ),
                                    Some((raw_cid, body)),
                                )
                            }
                            2 => {
                                let draft_id = format!("new-card:chaos-sf-{seed}-{tag}");
                                let data = json!({ "body": format!("sf-draft-{tag}") });
                                (
                                    "draft.save",
                                    json!({
                                        "host_id": host,
                                        "id": draft_id,
                                        "revision": 0,
                                        "data": data,
                                    }),
                                    None,
                                )
                            }
                            _ => (
                                "card.create",
                                canban_ui::with_ui_projection(
                                    "card.create",
                                    json!({
                                        "project_id": pid,
                                        "title": sf_card_title,
                                        "body": format!("sf-rollback-{seed}-{tag}"),
                                        "request_key": req_key,
                                    }),
                                ),
                                None,
                            ),
                        };

                        let first_res = self.check_chaos_err(
                            world.client_call(method, client_params.clone(), Some(&pid)),
                            world,
                            ChaosErrCheck {
                                op: "storage_fault.write",
                                domain: ChaosOpDomain::StorageProbe,
                                client_id: Some(PRIMARY_CLIENT),
                                target_host: Some(&host),
                                extra: ChaosActiveFaults::storage(),
                            },
                        )?;
                        faults.clear();

                        let fired = faults.triggered_count() > before_triggers;
                        if fired {
                            crate::trace::record_fault_fired(fault_name);
                            world.hit(if *is_io_error {
                                "chaos.storage_fault_io_error"
                            } else {
                                "chaos.storage_fault_busy"
                            });
                            // Idempotent retry after clean SQLite rollback!
                            if method == "card.create" {
                                self.oracle.record_request_key_attempt_with_marker(
                                    &srv_name,
                                    &req_key,
                                    "card.create",
                                    first_res.as_ref().is_some_and(|v| !is_offline_queued(v)),
                                    sf_card_title.clone(),
                                );
                            } else if method == "comment.add"
                                && let Some((_, ref body)) = comment_meta
                            {
                                self.oracle.record_request_key_attempt_with_marker(
                                    &srv_name,
                                    &req_key,
                                    "comment.add",
                                    first_res.as_ref().is_some_and(|v| !is_offline_queued(v)),
                                    body.clone(),
                                );
                            }
                            if first_res.is_none() {
                                let retry_res = self.check_chaos_err(
                                    world.client_call(method, client_params, Some(&pid)),
                                    world,
                                    ChaosErrCheck {
                                        op: "storage_fault.retry",
                                        domain: ChaosOpDomain::StorageProbe,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )?;
                                if let Some(val) = retry_res {
                                    let acked = !is_offline_queued(&val);
                                    if method == "card.create"
                                        && let Some(cid) = val["id"].as_str()
                                    {
                                        if acked {
                                            self.oracle.observe_write_receipt(
                                                PRIMARY_CLIENT,
                                                &host,
                                                &val,
                                            )?;
                                            self.oracle.record_ui_write_receipt(
                                                PRIMARY_CLIENT,
                                                "card.create",
                                                &host,
                                                &val,
                                            );
                                        }
                                        self.oracle.record_request_key_attempt_with_marker(
                                            &srv_name,
                                            &req_key,
                                            "card.create",
                                            acked,
                                            sf_card_title.clone(),
                                        );
                                        let raw_cid = strip_host_id(cid);
                                        if let Some(srv_card) = world
                                            .server(&srv_name)
                                            .and_then(|s| s.snapshot().ok())
                                            .and_then(|snap| {
                                                snap.cards.into_iter().find(|c| c.id == raw_cid)
                                            })
                                        {
                                            self.oracle.record_committed_card(
                                                &srv_name,
                                                &srv_card.id,
                                                &srv_card.project_id,
                                                srv_card.revision,
                                            );
                                            let q_cid = if host == "local" {
                                                srv_card.id
                                            } else {
                                                canban_types::qualify_host_id(&host, &srv_card.id)
                                            };
                                            self.core.cards.push(TrackedCard {
                                                host: host.clone(),
                                                pid: pid.clone(),
                                                cid: q_cid,
                                                creator: PRIMARY_CLIENT,
                                                shared: true,
                                            });
                                        }
                                    } else if method == "comment.add"
                                        && let Some((raw_cid, body)) = comment_meta
                                    {
                                        if acked {
                                            self.oracle.record_ui_write_receipt(
                                                PRIMARY_CLIENT,
                                                "comment.add",
                                                &host,
                                                &val,
                                            );
                                        }
                                        self.oracle.record_request_key_attempt_with_marker(
                                            &srv_name,
                                            &req_key,
                                            "comment.add",
                                            acked,
                                            body.clone(),
                                        );
                                        if world
                                            .server(&srv_name)
                                            .and_then(|s| s.events().ok())
                                            .is_some_and(|evs| {
                                                evs.iter().any(|e| {
                                                    e.card_id == raw_cid
                                                        && e.kind == "comment.created"
                                                        && (e.data["body"].as_str()
                                                            == Some(body.as_str())
                                                            || e.message == body)
                                                })
                                            })
                                        {
                                            self.oracle.record_committed_comment(
                                                &srv_name, &raw_cid, body,
                                            );
                                        }
                                    }
                                }
                            }
                        }

                        // Arm bounded deterministic probabilistic continuous background storage
                        // grey-faults on `srv_name` so subsequent concurrent ACP/scheduler/sync/
                        // client writes experience asynchronous background degradation without
                        // starving liveness.
                        if *tag % 3 == 0 {
                            let _ = world.arm_background_storage_faults(
                                &srv_name,
                                BackgroundStorageFaultConfig {
                                    seed: seed
                                        ^ u64::from(*tag).wrapping_mul(0xBF58_476D_1CE4_E5B9),
                                    rate_ppm: 1_000_000,
                                    max_fires: 1,
                                    slow_io_delay_ms: 15,
                                    weight_slow_io: 30,
                                    weight_busy: 45,
                                    weight_fsync_error: 25,
                                },
                            );
                            let bg_draft_id = format!("new-card:chaos-bg-sf-{seed}-{tag}");
                            let _ = self.check_chaos_err(
                                world.client_call(
                                    "draft.save",
                                    json!({
                                        "host_id": host,
                                        "id": bg_draft_id,
                                        "revision": 0,
                                        "data": { "body": format!("bg-sf-{tag}") },
                                    }),
                                    Some(&pid),
                                ),
                                world,
                                ChaosErrCheck {
                                    op: "storage_fault.bg_probe",
                                    domain: ChaosOpDomain::StorageProbe,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&host),
                                    extra: ChaosActiveFaults::storage(),
                                },
                            )?;
                            world.clear_background_storage_faults(&srv_name);
                        }
                        let _ = world.arm_background_storage_faults(
                            &srv_name,
                            BackgroundStorageFaultConfig {
                                seed: seed ^ u64::from(*tag).wrapping_mul(0x9E37_79B9_7F4A_7C15),
                                rate_ppm: 350_000,
                                max_fires: 4,
                                slow_io_delay_ms: 15,
                                weight_slow_io: 100,
                                weight_busy: 0,
                                weight_fsync_error: 0,
                            },
                        );
                    }
                }
            }
            ChaosOp::HalfOpenBlackhole {
                remote_idx,
                duration_ms,
                mutate,
                card_pick,
                tag,
            } => {
                if self.profile.has_fault(ChaosFault::HalfOpenBlackhole)
                    && !self.core.remotes.is_empty()
                {
                    let start = *remote_idx % self.core.remotes.len();
                    let live_target = (0..self.core.remotes.len()).find_map(|offset| {
                        let cand = &self.core.remotes[(start + offset) % self.core.remotes.len()];
                        let ok = !self.faults.partitioned_remotes.contains(cand)
                            && !self.faults.auth.is_host_revoked(cand)
                            && world.server(cand).is_some()
                            && host_is_connected(world, PRIMARY_CLIENT, cand);
                        ok.then(|| cand.clone())
                    });
                    if let Some(target) = live_target {
                        let target_pid = self
                            .core
                            .host_projects
                            .iter()
                            .find(|(h, _)| h == &target)
                            .map(|(_, p)| p.clone())
                            .unwrap();
                        let target_card = self
                            .core
                            .cards
                            .iter()
                            .filter(|c| {
                                c.shared
                                    && c.host == target
                                    && !self.core.archived_cards.contains(&c.cid)
                            })
                            .nth(
                                *card_pick
                                    % self
                                        .core
                                        .cards
                                        .iter()
                                        .filter(|c| {
                                            c.shared
                                                && c.host == target
                                                && !self.core.archived_cards.contains(&c.cid)
                                        })
                                        .count()
                                        .max(1),
                            )
                            .map(|c| c.cid.clone());

                        crate::trace::record_fault_armed("net.half_open_blackhole");
                        world
                            .stream_fault_policy()
                            .arm_half_open_blackhole(&target, Some(*duration_ms));

                        let client = world.client_named(PRIMARY_CLIENT).unwrap();
                        let before_timeout = client.heartbeat_timeouts(&target);
                        let blackhole_hits = || {
                            crate::trace::coverage_hit_count("net.fault.read_blackhole")
                                + crate::trace::coverage_hit_count("net.fault.write_blackhole")
                        };
                        let before_blackhole = blackhole_hits();

                        // Leave the subscription in charge of detecting this fault. A routed
                        // RPC has its own deadline and can disconnect the transport earlier.
                        let start_ms = world.elapsed_ms();
                        while world.elapsed_ms() - start_ms < 48_000
                            && client.heartbeat_timeouts(&target) == before_timeout
                        {
                            world.advance(Duration::from_millis(500))?;
                        }
                        let saw_keepalive_timeout =
                            client.heartbeat_timeouts(&target) > before_timeout;
                        let blackhole_fired = blackhole_hits() > before_blackhole;
                        world.stream_fault_policy().heal_host(&target);
                        let h = if *mutate && let Some(ref cid) = target_card {
                            world.client_spawn(
                                "comment.add",
                                json!({
                                    "card_id": cid,
                                    "body": format!("blackhole-comment-{tag}"),
                                }),
                                Some(&target_pid),
                            )?
                        } else {
                            world.client_spawn(
                                "card.list",
                                json!({ "project_id": target_pid, "limit": 5 }),
                                Some(&target_pid),
                            )?
                        };

                        // Other active faults can still affect this host. The end-of-run
                        // natural gate checks recovery once all faults have been repaired.
                        self.check_chaos_err(
                            world.await_call(h, 60_000),
                            world,
                            ChaosErrCheck {
                                op: "half_open_blackhole.probe",
                                domain: ChaosOpDomain::StreamProbe,
                                client_id: Some(PRIMARY_CLIENT),
                                target_host: Some(&target),
                                extra: ChaosActiveFaults::transport(),
                            },
                        )?;
                        if blackhole_fired {
                            crate::trace::record_fault_fired("net.half_open_blackhole");
                            world.hit("chaos.half_open_blackhole");
                            world.hit("chaos.faulty_stream_stall");
                        }
                        if saw_keepalive_timeout {
                            world.hit("chaos.keepalive_timeout_fired");
                        }
                    }
                }
            }

            ChaosOp::HostFreeze {
                remote_idx,
                duration_ms,
                tag: _,
            } => {
                if self.profile.has_fault(ChaosFault::Partitions) && !self.core.remotes.is_empty() {
                    let start = *remote_idx % self.core.remotes.len();
                    let live_target = (0..self.core.remotes.len()).find_map(|offset| {
                        let cand = &self.core.remotes[(start + offset) % self.core.remotes.len()];
                        let ok = !self.faults.partitioned_remotes.contains(cand)
                            && !self.faults.auth.is_host_revoked(cand)
                            && world.server(cand).is_some()
                            && !world.is_host_frozen(cand)
                            && !world.link_has_active_net_fault(PRIMARY_CLIENT, cand)
                            && host_is_connected(world, PRIMARY_CLIENT, cand);
                        ok.then(|| cand.clone())
                    });
                    if let Some(target) = live_target {
                        let target_pid = self
                            .core
                            .host_projects
                            .iter()
                            .find(|(h, _)| h == &target)
                            .map(|(_, p)| p.clone())
                            .unwrap();
                        crate::trace::record_fault_armed("fault.host_freeze");
                        world.freeze_host(&target)?;
                        let mut probe = world.client_spawn(
                            "card.list",
                            json!({ "project_id": target_pid, "limit": 5 }),
                            Some(&target_pid),
                        )?;
                        // The frozen host must make zero progress: the in-flight RPC stays pending
                        // for the whole freeze (no reply, no EOF/RST), while virtual time advances.
                        let start_ms = world.elapsed_ms();
                        let mut early = None;
                        while world.elapsed_ms() - start_ms < *duration_ms {
                            world.advance(Duration::from_millis(250))?;
                            if let Some(res) = probe.try_recv() {
                                early = Some(res);
                                break;
                            }
                        }
                        let delayed = early.is_none();
                        world.unfreeze_host(&target);
                        let res = match early {
                            Some(res) => res,
                            None => {
                                let mut out = None;
                                let resume_ms = world.elapsed_ms();
                                while world.elapsed_ms() - resume_ms < 60_000 {
                                    world.advance(Duration::from_millis(250))?;
                                    if let Some(res) = probe.try_recv() {
                                        out = Some(res);
                                        break;
                                    }
                                }
                                out.unwrap_or_else(|| {
                                    Err(anyhow::anyhow!(
                                        "host_freeze.probe: card.list stayed pending 60s after unfreeze of `{target}`"
                                    ))
                                })
                            }
                        };
                        self.check_chaos_err(
                            res,
                            world,
                            ChaosErrCheck {
                                op: "host_freeze.probe",
                                domain: ChaosOpDomain::StreamProbe,
                                client_id: Some(PRIMARY_CLIENT),
                                target_host: Some(&target),
                                extra: ChaosActiveFaults::transport(),
                            },
                        )?;
                        if delayed {
                            crate::trace::record_fault_fired("fault.host_freeze");
                            world.hit("chaos.host_freeze_delayed_rpc");
                        }
                    }
                }
            }

            ChaosOp::ProjectBundleOp { kind, tag } => {
                if self.profile.has_feature(ChaosFeature::BundleOps)
                    && let Some(ref b_pid) = self.faults.bundle.src_pid
                    && let Some(ref dst_host) = self.faults.bundle.dst_host
                {
                    match kind % 3 {
                        0 => {
                            // `project.export` + verify bundle exists & zero leaked secrets.
                            let path = world.temp_file_path(&format!(
                                "chaos-bundle-{seed}-{tag}.canban.tar.zst"
                            ))?;
                            let path_str = path.to_string_lossy().into_owned();
                            if let Some(exp) = self.check_chaos_err(
                                world.client_call(
                                    "project.export",
                                    json!({
                                        "project_id": b_pid,
                                        "output": path_str,
                                        "include_archived": true,
                                        "overwrite": true,
                                    }),
                                    Some(b_pid),
                                ),
                                world,
                                ChaosErrCheck {
                                    op: "project.export",
                                    domain: ChaosOpDomain::ProjectBundle,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&self.faults.bundle.src_host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )? && exp["exported"].as_bool() == Some(true)
                                && path.exists()
                            {
                                let raw_bytes = std::fs::read(&path)?;
                                for secret in self.oracle.tracked_secrets() {
                                    ensure!(
                                        !raw_bytes
                                            .windows(secret.len())
                                            .any(|w| w == secret.as_bytes()),
                                        "SECURITY VIOLATION: tracked secret leaked into exported chaos bundle!"
                                    );
                                }
                                self.faults.bundle.exported_path = Some(path_str);
                                world.hit("chaos.bundle_export");
                            }
                        }
                        1 => {
                            // `project.import` onto distinct destination host (with `pause_github: true`).
                            if let Some(ref b_path) = self.faults.bundle.exported_path
                                && !self.faults.bundle.imported_hosts.contains(dst_host)
                            {
                                let imp_dir =
                                    world.project_dir(&format!("chaos-bundle-imp-{tag}"))?;
                                if let Some(imp) = self.check_chaos_err(
                                    world.client_call(
                                        "project.import",
                                        json!({
                                            "host_id": dst_host,
                                            "file": b_path,
                                            "directory": imp_dir,
                                            "name": format!("Chaos Imported {seed}-{tag}"),
                                            "pause_github": true,
                                        }),
                                        None,
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "project.import",
                                        domain: ChaosOpDomain::ProjectBundle,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(dst_host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )? && imp["imported"].as_bool() == Some(true)
                                {
                                    self.faults.bundle.imported_hosts.insert(dst_host.clone());
                                    world.hit("chaos.bundle_import");
                                }
                            } else if self.faults.bundle.exported_path.is_none() {
                                // Export first if not yet exported.
                                let path = world.temp_file_path(&format!(
                                    "chaos-bundle-init-{seed}-{tag}.canban.tar.zst"
                                ))?;
                                let path_str = path.to_string_lossy().into_owned();
                                if let Some(exp) = self.check_chaos_err(
                                    world.client_call(
                                        "project.export",
                                        json!({
                                            "project_id": b_pid,
                                            "output": path_str,
                                            "include_archived": true,
                                            "overwrite": true,
                                        }),
                                        Some(b_pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "project.export(auto)",
                                        domain: ChaosOpDomain::ProjectBundle,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&self.faults.bundle.src_host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )? && exp["exported"].as_bool() == Some(true)
                                {
                                    self.faults.bundle.exported_path = Some(path_str);
                                    world.hit("chaos.bundle_export");
                                }
                            }
                        }
                        _ => {
                            // Test duplicate-import rejection onto `self.faults.bundle.src_host`!
                            if let Some(ref b_path) = self.faults.bundle.exported_path {
                                let dup_dir =
                                    world.project_dir(&format!("chaos-bundle-dup-{tag}"))?;
                                let _ = self.check_chaos_err(
                                    world.client_call(
                                        "project.import",
                                        json!({
                                            "host_id": self.faults.bundle.src_host,
                                            "file": b_path,
                                            "directory": dup_dir,
                                            "name": format!("Dup {tag}"),
                                            "pause_github": true,
                                        }),
                                        None,
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "project.import(duplicate)",
                                        domain: ChaosOpDomain::ProjectBundle,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&self.faults.bundle.src_host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )?;
                                world.hit("chaos.bundle_ops");
                            }
                        }
                    }
                }
            }
            ChaosOp::DualWriteFailpoint {
                kind,
                host_idx,
                card_pick,
                tag,
            } => {
                if self.profile.has_fault(ChaosFault::DualWriteFailpoints) {
                    match kind % 5 {
                        0 => {
                            // FP #1: `FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB`
                            let picked = world.client_named(PRIMARY_CLIENT).and_then(|_| {
                                (0..self.core.host_projects.len()).find_map(|offset| {
                                    let (h, p) = &self.core.host_projects
                                        [(*host_idx + offset) % self.core.host_projects.len()];
                                    let sn = server_key(h);
                                    let reachable = world.server(sn).is_some()
                                        && !self.faults.offline_herdr_hosts.contains(h)
                                        && (h == "local"
                                            || (!self.faults.partitioned_remotes.contains(h)
                                                && !self.faults.auth.is_host_revoked(h)
                                                && host_is_connected(world, PRIMARY_CLIENT, h)));
                                    reachable.then(|| (h.clone(), p.clone()))
                                })
                            });
                            if let Some((host, pid)) = picked {
                                let srv_name = server_key(&host);
                                let fp1 = FaultScope::arm(
                                    world.failpoints(srv_name),
                                    FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB,
                                    FailpointAction::FailOnce(format!("chaos-fp1-{seed}-{tag}")),
                                );
                                let res = self.check_chaos_err(
                                    world.client_call(
                                        "terminal.create",
                                        json!({
                                            "host_id": host,
                                            "project_id": pid,
                                            "name": format!("Chaos FP1 Shell {tag}"),
                                            "request_key": format!("chaos-fp1-term-{seed}-{tag}"),
                                        }),
                                        Some(&pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "fp1.terminal.create",
                                        domain: ChaosOpDomain::Terminal,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&host),
                                        extra: ChaosActiveFaults::failpoint(),
                                    },
                                )?;
                                let fp1_fired = fp1.finish();
                                if let Some(val) = res
                                    && !is_offline_queued(&val)
                                    && let Some(tid) = val["id"].as_str()
                                {
                                    let _ = self.check_chaos_err(
    world.client_call(
                                            "terminal.close",
                                            json!({
                                                "host_id": host,
                                                "terminal_id": tid,
                                                "request_key": format!("chaos-fp1-close-{seed}-{tag}"),
                                            }),
                                            Some(&pid),
                                        ),
    world,
    ChaosErrCheck {
        op: "fp1.terminal.close",
        domain: ChaosOpDomain::Terminal,
        client_id: Some(PRIMARY_CLIENT),
        target_host: Some(&host),
        extra: ChaosActiveFaults::default(),
    },
)?;
                                }
                                if fp1_fired {
                                    world.hit("chaos.failpoint_herdr_terminal_run");
                                }
                            }
                        }
                        1 => {
                            // FP #2: `FP_HERDR_AFTER_SEND_BEFORE_DB`
                            let wf_reachable = world.client_named(PRIMARY_CLIENT).is_some()
                                && (self.wf.wf_host == "local"
                                    || (!self
                                        .faults
                                        .partitioned_remotes
                                        .contains(&self.wf.wf_host)
                                        && !self.faults.auth.is_host_revoked(&self.wf.wf_host)
                                        && host_is_connected(
                                            world,
                                            PRIMARY_CLIENT,
                                            &self.wf.wf_host,
                                        )));
                            if wf_reachable
                                && world.server(&self.wf.wf_host).is_some()
                                && !self.faults.offline_herdr_hosts.contains(&self.wf.wf_host)
                                && let Some(herdr) = world.herdr(&self.wf.wf_host)
                            {
                                let cur_core_id = herdr.core_id();
                                let target = world
                                    .server(&self.wf.wf_host)
                                    .and_then(|s| s.snapshot().ok())
                                    .and_then(|snap| {
                                        snap.terminals.into_iter().find_map(|t| {
                                            let a = t.agent?;
                                            if a.state != "running"
                                                || a.connection_state != "connected"
                                                || a.core_id.as_deref()
                                                    != Some(cur_core_id.as_str())
                                            {
                                                return None;
                                            }
                                            let addr = a.terminal?;
                                            let live = herdr
                                                .call("terminal.get", json!({ "terminal": addr }))
                                                .ok()
                                                .is_some_and(|v| v["state"] == "live");
                                            if !live {
                                                return None;
                                            }
                                            let card_active = snap
                                                .cards
                                                .iter()
                                                .any(|c| c.id == a.card_id && c.active());
                                            let has_open_q = snap.questions.iter().any(|q| {
                                                q.card_id == a.card_id
                                                    && q.profile_id == a.profile.id
                                                    && matches!(
                                                        q.state.as_str(),
                                                        "pending" | "delivering"
                                                    )
                                            });
                                            if card_active && !has_open_q {
                                                Some((a.card_id, a.profile.id))
                                            } else {
                                                None
                                            }
                                        })
                                    });
                                if let Some((raw_cid, prof_id)) = target {
                                    let fp2_key = format!("chaos-fp2-mention-{seed}-{tag}");
                                    let body = format!("@{prof_id} chaos fp2 mention #{tag}");
                                    let q_cid = if self.wf.wf_host == "local" {
                                        raw_cid.clone()
                                    } else {
                                        canban_types::qualify_host_id(&self.wf.wf_host, &raw_cid)
                                    };
                                    let fp2 = FaultScope::arm(
                                        world.failpoints(&self.wf.wf_host),
                                        FP_HERDR_AFTER_SEND_BEFORE_DB,
                                        FailpointAction::FailOnce(format!(
                                            "chaos-fp2-{seed}-{tag}"
                                        )),
                                    );
                                    let res = self.check_chaos_err(
                                        world.client_call(
                                            "comment.add",
                                            json!({
                                                "host_id": self.wf.wf_host,
                                                "card_id": q_cid,
                                                "body": body,
                                                "mentions": [prof_id],
                                                "request_key": fp2_key,
                                            }),
                                            Some(&self.wf.wf_pid),
                                        ),
                                        world,
                                        ChaosErrCheck {
                                            op: "fp2.comment.add",
                                            domain: ChaosOpDomain::Comment,
                                            client_id: Some(PRIMARY_CLIENT),
                                            target_host: Some(&self.wf.wf_host),
                                            extra: ChaosActiveFaults::failpoint(),
                                        },
                                    )?;
                                    let _ = world.wait_until(3_000, |_| Ok(fp2.fired()));
                                    let fp2_fired = fp2.finish();
                                    if res.as_ref().is_some_and(|v| !is_offline_queued(v)) {
                                        self.oracle.record_request_key_attempt_with_marker(
                                            &self.wf.wf_host,
                                            &fp2_key,
                                            "comment.add",
                                            true,
                                            body.clone(),
                                        );
                                        self.oracle.record_committed_comment(
                                            &self.wf.wf_host,
                                            &raw_cid,
                                            body,
                                        );
                                    }
                                    if fp2_fired {
                                        world.hit("chaos.failpoint_herdr_send");
                                    }
                                }
                            }
                        }
                        2 => {
                            // FP #3: `FP_GITHUB_AFTER_PR_WRITE_BEFORE_DB`
                            let wf_stream_cfg = world
                                .stream_fault_policy()
                                .effective_config(Some(&self.wf.wf_host));
                            let wf_reachable = world.client_named(PRIMARY_CLIENT).is_some()
                                && (self.wf.wf_host == "local"
                                    || (!self
                                        .faults
                                        .partitioned_remotes
                                        .contains(&self.wf.wf_host)
                                        && !world.link_has_active_net_fault(
                                            PRIMARY_CLIENT,
                                            &self.wf.wf_host,
                                        )
                                        && !wf_stream_cfg.is_half_open_blackhole()
                                        && !self.faults.auth.is_host_revoked(&self.wf.wf_host)
                                        && host_is_connected(
                                            world,
                                            PRIMARY_CLIENT,
                                            &self.wf.wf_host,
                                        )));
                            let gh_not_rate_limited =
                                world.server(&self.wf.wf_host).is_some_and(|s| {
                                    s.github_rate_limit_blocked_until(s.now_ms()).is_none()
                                });
                            if self.profile.has_feature(ChaosFeature::ReviewPr)
                                && wf_reachable
                                && self.wf.gh_host == self.wf.wf_host
                                && gh_not_rate_limited
                            {
                                let raw_wf_pid = strip_host_id(&self.wf.wf_pid);
                                let candidate = world
                                    .server(&self.wf.wf_host)
                                    .and_then(|s| s.snapshot().ok())
                                    .and_then(|snap| {
                                        let gh_ready = snap
                                            .projects
                                            .iter()
                                            .find(|p| p.id == raw_wf_pid)
                                            .and_then(|p| p.github.as_ref())
                                            .and_then(|g| g.synced_at)
                                            .is_some();
                                        if !gh_ready {
                                            return None;
                                        }
                                        let eligible: Vec<_> = snap
                                            .cards
                                            .iter()
                                            .filter(|c| {
                                                let has_live_agent =
                                                    snap.terminals.iter().any(|t| {
                                                        t.agent.as_ref().is_some_and(|a| {
                                                            a.card_id == c.id && !a.finished()
                                                        })
                                                    });
                                                c.active()
                                                    && !has_live_agent
                                                    && c.pull_request.is_none()
                                                    && c.worktree
                                                        .as_deref()
                                                        .is_some_and(|w| Path::new(w).is_dir())
                                                    && c.branch.as_deref().is_some_and(|b| {
                                                        !self.wf.published_pr_branches.contains(b)
                                                    })
                                            })
                                            .collect();
                                        if eligible.is_empty() {
                                            return None;
                                        }
                                        let c = eligible[*card_pick % eligible.len()];
                                        Some((
                                            c.id.clone(),
                                            c.revision,
                                            c.worktree.clone().unwrap(),
                                            c.branch.clone().unwrap(),
                                        ))
                                    });
                                if let Some((raw_cid, _rev, wt_path, branch)) = candidate
                                    && let Some(exec) = world.exec_runner(&self.wf.wf_host)
                                {
                                    let q_cid = if self.wf.wf_host == "local" {
                                        raw_cid.clone()
                                    } else {
                                        canban_types::qualify_host_id(&self.wf.wf_host, &raw_cid)
                                    };
                                    world.github.clear_injected_faults();
                                    if let Ok(head) = exec.commit_in_worktree(
                                        &wt_path,
                                        &format!("feat(fp3): chaos pr {tag}"),
                                    ) {
                                        world.github.set_branch_head(gh_repo, &branch, &head);
                                        if let Some(prev) = self.check_chaos_err(
                                            world.client_call(
                                                "review.preview",
                                                json!({
                                                    "host_id": self.wf.wf_host,
                                                    "card_id": q_cid,
                                                }),
                                                Some(&self.wf.wf_pid),
                                            ),
                                            world,
                                            ChaosErrCheck {
                                                op: "fp3.review.preview",
                                                domain: ChaosOpDomain::ReviewPr,
                                                client_id: Some(PRIMARY_CLIENT),
                                                target_host: Some(&self.wf.wf_host),
                                                extra: ChaosActiveFaults::default(),
                                            },
                                        )? && prev["merge_allowed"] == true
                                            && let Some(token) = prev["token"].as_str()
                                            && (self.wf.wf_host == "local"
                                                || host_is_connected(
                                                    world,
                                                    PRIMARY_CLIENT,
                                                    &self.wf.wf_host,
                                                ))
                                            && let Some(fresh_rev) = world
                                                .server(&self.wf.wf_host)
                                                .filter(|s| {
                                                    s.github_rate_limit_blocked_until(s.now_ms())
                                                        .is_none()
                                                })
                                                .and_then(|s| s.snapshot().ok())
                                                .and_then(|snap| {
                                                    snap.cards
                                                        .into_iter()
                                                        .find(|c| c.id == raw_cid)
                                                        .map(|c| c.revision)
                                                })
                                        {
                                            let fp3 = FaultScope::arm(
                                                world.failpoints(&self.wf.wf_host),
                                                FP_GITHUB_AFTER_PR_WRITE_BEFORE_DB,
                                                FailpointAction::FailOnce(format!(
                                                    "chaos-fp3-{seed}-{tag}"
                                                )),
                                            );
                                            let pub_res = self.check_chaos_err(
    world.client_call(
                                                    "github.pr.publish",
                                                    json!({
                                                        "host_id": self.wf.wf_host,
                                                        "card_id": q_cid,
                                                        "revision": fresh_rev,
                                                        "token": token,
                                                        "request_key": format!("chaos-fp3-pr-{seed}-{tag}"),
                                                    }),
                                                    Some(&self.wf.wf_pid),
                                                ),
    world,
    ChaosErrCheck {
        op: "fp3.github.pr.publish",
        domain: ChaosOpDomain::ReviewPr,
        client_id: Some(PRIMARY_CLIENT),
        target_host: Some(&self.wf.wf_host),
        extra: ChaosActiveFaults::failpoint(),
    },
)?;
                                            let fp3_fired = fp3.finish();
                                            if pub_res.is_some() {
                                                self.wf.published_pr_branches.insert(branch);
                                                let _ = self.check_chaos_err(
                                                    world.client_call(
                                                        "github.pr.refresh",
                                                        json!({
                                                            "host_id": self.wf.wf_host,
                                                            "card_id": q_cid,
                                                        }),
                                                        Some(&self.wf.wf_pid),
                                                    ),
                                                    world,
                                                    ChaosErrCheck {
                                                        op: "fp3.github.pr.refresh",
                                                        domain: ChaosOpDomain::ReviewPr,
                                                        client_id: Some(PRIMARY_CLIENT),
                                                        target_host: Some(&self.wf.wf_host),
                                                        extra: ChaosActiveFaults::default(),
                                                    },
                                                )?;
                                            }
                                            if fp3_fired {
                                                world.hit("chaos.failpoint_github_pr_write");
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        3 => {
                            // FP #4: `FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE`
                            if self.profile.has_feature(ChaosFeature::WorktreeDelivery)
                                && let Some(srv) = world.server(&self.wf.wf_host)
                                && let Some(exec) = world.exec_runner(&self.wf.wf_host)
                            {
                                let snap = srv.snapshot()?;
                                let batch = snap.merge_batches.into_iter().find(|b| {
                                    b.state == "running"
                                        && b.sync_upstream
                                        && Path::new(&b.worktree).is_dir()
                                });
                                if let Some(batch) = batch
                                    && self.wf.can_arm_git_after_push_fp(&exec, &batch)
                                {
                                    self.oracle.record_committed_merge_batch(
                                        &self.wf.wf_host,
                                        &batch.id,
                                        &batch.project_id,
                                    );
                                    let _ = exec.resolve_worktree_and_commit(&batch.worktree);
                                    let rkey = format!("chaos-fp4-batch-{seed}-{tag}");
                                    let params = json!({
                                        "batch_id": batch.id,
                                        "state": "completed",
                                        "message": format!("chaos fp4 resolve {tag}"),
                                        "request_key": rkey,
                                    });
                                    let fp4 = FaultScope::arm(
                                        world.failpoints(&self.wf.wf_host),
                                        FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE,
                                        FailpointAction::FailOnce(format!(
                                            "chaos-fp4-{seed}-{tag}"
                                        )),
                                    );
                                    // [B-WORKER] Local @merger worker reports merge batch completion to its host AppServer.
                                    let first = self.check_chaos_err(
                                        world.server_call(
                                            &self.wf.wf_host,
                                            "batch.report",
                                            params.clone(),
                                        ),
                                        world,
                                        ChaosErrCheck {
                                            op: "fp4.batch.report",
                                            domain: ChaosOpDomain::DeliveryWorktree,
                                            client_id: None,
                                            target_host: Some(&self.wf.wf_host),
                                            extra: ChaosActiveFaults::failpoint(),
                                        },
                                    )?;
                                    let fp4_fired = fp4.finish();
                                    self.oracle.record_request_key_attempt(
                                        &self.wf.wf_host,
                                        &rkey,
                                        "batch.report",
                                        first.is_some(),
                                    );
                                    if first.is_none() {
                                        // [B-WORKER] Local @merger worker idempotent retry of batch.report.
                                        let retry = self.check_chaos_err(
                                            world.server_call(
                                                &self.wf.wf_host,
                                                "batch.report",
                                                params,
                                            ),
                                            world,
                                            ChaosErrCheck {
                                                op: "fp4.batch.report.retry",
                                                domain: ChaosOpDomain::DeliveryWorktree,
                                                client_id: None,
                                                target_host: Some(&self.wf.wf_host),
                                                extra: ChaosActiveFaults::default(),
                                            },
                                        )?;
                                        self.oracle.record_request_key_attempt(
                                            &self.wf.wf_host,
                                            &rkey,
                                            "batch.report",
                                            retry.is_some(),
                                        );
                                    }
                                    if fp4_fired {
                                        world.hit("chaos.failpoint_git_after_push");
                                    }
                                }
                            }
                        }
                        _ => {
                            // FP #5: `FP_OUTBOX_MID_WRITE_TRUNCATE`
                            // Only arm against an empty outbox. Host summaries count the
                            // internal Global Env sync pointers that the sync list hides.
                            // A torn production temp file preserves the previous outbox.
                            let outbox_is_empty = |world: &SimWorld, host: &str| {
                                world.client_host_summaries().iter().any(|summary| {
                                    summary.id == host && summary.pending_mutations == 0
                                })
                            };
                            if !self.core.remotes.is_empty() {
                                let candidate = self
                                    .core
                                    .remotes
                                    .iter()
                                    .rev()
                                    .find(|r| {
                                        !self.faults.auth.is_host_revoked(r)
                                            && outbox_is_empty(world, r)
                                            && ((self.faults.partitioned_remotes.contains(*r)
                                                && !host_is_connected(world, PRIMARY_CLIENT, r))
                                                || (self.profile.has_fault(ChaosFault::Partitions)
                                                    && world.server(r).is_some()))
                                    })
                                    .cloned();
                                if let Some(target) = candidate
                                    && let Some((_, target_pid)) = self
                                        .core
                                        .host_projects
                                        .iter()
                                        .find(|(h, _)| h == &target)
                                        .cloned()
                                {
                                    let was_partitioned =
                                        self.faults.partitioned_remotes.contains(&target);
                                    let mut crashed_for_fp5 = false;
                                    if !was_partitioned {
                                        world.crash_server(&target)?;
                                        crashed_for_fp5 = true;
                                        world.partition(PRIMARY_CLIENT, &target);
                                        let _ = world.wait_until(8_000, |w| {
                                            Ok(!host_is_connected(w, PRIMARY_CLIENT, &target))
                                        });
                                    }
                                    let still_disconnected =
                                        !host_is_connected(world, PRIMARY_CLIENT, &target)
                                            && !world
                                                .client_host_summaries_on(PRIMARY_CLIENT)
                                                .iter()
                                                .any(|s| {
                                                    s.id == target
                                                        && matches!(
                                                            s.connection,
                                                            HostConnectionState::AuthFailed { .. }
                                                        )
                                                });
                                    if still_disconnected && outbox_is_empty(world, &target) {
                                        let fp5 = FaultScope::arm(
                                            world.client_failpoints(PRIMARY_CLIENT),
                                            FP_OUTBOX_MID_WRITE_TRUNCATE,
                                            FailpointAction::FailOnce(format!(
                                                "chaos-fp5-{seed}-{tag}"
                                            )),
                                        );
                                        let _ = self.check_chaos_err(
    world.client_call(
                                                "card.create",
                                                json!({
                                                    "project_id": target_pid,
                                                    "title": format!("Chaos FP5 Torn {tag}"),
                                                    "request_key": format!("chaos-fp5-{seed}-{tag}"),
                                                }),
                                                Some(&target_pid),
                                            ),
    world,
    ChaosErrCheck {
        op: "fp5.outbox.card.create",
        domain: ChaosOpDomain::Card,
        client_id: Some(PRIMARY_CLIENT),
        target_host: Some(&target),
        extra: ChaosActiveFaults::failpoint()
                                                .union(ChaosActiveFaults::transport()),
    },
)?;
                                        let fp5_fired = fp5.finish();
                                        // Bounce primary client to quarantine torn `.outbox.json`.
                                        self.oracle.reset_ui_shadow_client(PRIMARY_CLIENT);
                                        world.bounce_client()?;
                                        if let Some(revoked_host) = self.faults.auth.revoked_host()
                                        {
                                            self.oracle.clear_auth_failed_baseline(
                                                PRIMARY_CLIENT,
                                                revoked_host,
                                            );
                                        }
                                        if fp5_fired {
                                            world.hit("chaos.failpoint_outbox_truncate");
                                        }
                                    }
                                    if !was_partitioned {
                                        world.repair(PRIMARY_CLIENT, &target);
                                    }
                                    if crashed_for_fp5 {
                                        world.bounce_server(&target)?;
                                    }
                                }
                            }
                        }
                    }
                }
            }

            ChaosOp::AuthRevokeRecover { recover, tag: _ } => {
                self.exec_auth_revoke_recover(world, *recover)?;
            }
            ChaosOp::ProjectArchiveRestore { archive, tag } => {
                self.exec_project_archive_restore(world, *archive, *tag)?;
            }
            _ => unreachable!("non-fault ChaosOp routed to exec_fault_op"),
        }
        Ok(())
    }

    fn exec_auth_revoke_recover(&mut self, world: &mut SimWorld, recover: bool) -> Result<()> {
        if !self.profile.has_fault(ChaosFault::Auth) {
            return Ok(());
        }
        match &self.faults.auth {
            AuthSessionState::Paired { host, device_id } => {
                let auth_host = host.clone();
                let dev_id = device_id.clone();
                if world.server(&auth_host).is_none() {
                    return Ok(());
                }
                // [B-ADMIN] Server-side host revocation of paired desktop device.
                let res =
                    world.server_call(&auth_host, "device.revoke", json!({ "device_id": dev_id }));
                if self
                    .check_chaos_err(
                        res,
                        world,
                        ChaosErrCheck {
                            op: "device.revoke",
                            domain: ChaosOpDomain::AuthAndWeb,
                            client_id: None,
                            target_host: Some(&auth_host),
                            extra: ChaosActiveFaults::auth(),
                        },
                    )?
                    .is_some()
                {
                    self.faults.auth = AuthSessionState::Revoked {
                        host: auth_host.clone(),
                    };
                    world.advance(Duration::from_millis(200))?;
                    if !self.faults.partitioned_remotes.contains(&auth_host) {
                        let _ = world.wait_until(5_000, |w| {
                            Ok(w.client_host_summaries_on(PRIMARY_CLIENT).iter().any(|s| {
                                s.id == auth_host
                                    && matches!(
                                        s.connection,
                                        HostConnectionState::AuthFailed { .. }
                                    )
                            }))
                        });
                    }
                    self.oracle.check_auth_failed_zero_dials(world)?;
                    let _ = self.check_chaos_err(
                        world.client_call("project.list", json!({ "host_id": auth_host }), None),
                        world,
                        ChaosErrCheck {
                            op: "project.list(revoked)",
                            domain: ChaosOpDomain::ProjectBundle,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&auth_host),
                            extra: ChaosActiveFaults::auth(),
                        },
                    )?;
                    self.oracle.check_auth_failed_zero_dials(world)?;
                } else {
                    self.faults.auth = AuthSessionState::RevokeAttempted;
                }
            }
            AuthSessionState::Revoked { host } => {
                let auth_host = host.clone();
                if world.server(&auth_host).is_none()
                    || !recover
                    || self.faults.partitioned_remotes.contains(&auth_host)
                {
                    return Ok(());
                }
                self.oracle.check_auth_failed_zero_dials(world)?;
                world.stream_fault_policy().clear_for_host(&auth_host);
                let repair_res = pair_host_on_primary_client(world, &auth_host)
                    .map(|dev_id| json!({ "device_id": dev_id }));
                if let Some(val) = self.check_chaos_err(
                    repair_res,
                    world,
                    ChaosErrCheck {
                        op: "auth.re_pair",
                        domain: ChaosOpDomain::AuthAndWeb,
                        client_id: Some(PRIMARY_CLIENT),
                        target_host: Some(&auth_host),
                        extra: ChaosActiveFaults::auth().union(ChaosActiveFaults::transport()),
                    },
                )? && let Some(new_dev_id) = val["device_id"].as_str()
                {
                    self.faults.auth = AuthSessionState::Paired {
                        host: auth_host,
                        device_id: new_dev_id.to_owned(),
                    };
                    self.oracle.check_auth_failed_zero_dials(world)?;
                    world.hit("chaos.auth_revoke_recover");
                } else {
                    // Explicit user re-pair attempt may dial once before failing under
                    // transient packet loss; refresh the AuthFailed baseline so future
                    // steps strictly verify zero *background* dials.
                    self.oracle
                        .clear_auth_failed_baseline(PRIMARY_CLIENT, &auth_host);
                    self.oracle.check_auth_failed_zero_dials(world)?;
                }
            }
            AuthSessionState::Disabled | AuthSessionState::RevokeAttempted => {}
        }
        Ok(())
    }

    fn exec_project_archive_restore(
        &mut self,
        world: &mut SimWorld,
        archive: bool,
        tag: u32,
    ) -> Result<()> {
        let seed = self.seed;
        let state = std::mem::replace(&mut self.faults.archive, ArchiveProjectState::Disabled);
        self.faults.archive = match state {
            ArchiveProjectState::Disabled => ArchiveProjectState::Disabled,
            ArchiveProjectState::Active(mut info) => {
                let srv_name = server_key(&info.host);
                if archive {
                    let arch_ok = self
                        .check_chaos_err(
                            world.client_call(
                                "project.archive",
                                json!({ "project_id": info.qualified_pid }),
                                Some(&info.qualified_pid),
                            ),
                            world,
                            ChaosErrCheck {
                                op: "project.archive",
                                domain: ChaosOpDomain::ProjectBundle,
                                client_id: Some(PRIMARY_CLIENT),
                                target_host: Some(&info.host),
                                extra: ChaosActiveFaults::default(),
                            },
                        )?
                        .is_some();
                    let gone_on_srv = world
                        .server(srv_name)
                        .and_then(|s| s.snapshot().ok())
                        .is_some_and(|snap| !snap.projects.iter().any(|p| p.id == info.raw_pid));
                    if arch_ok || gone_on_srv {
                        self.oracle.clear_committed_project(srv_name, &info.raw_pid);
                        let _ = self.check_chaos_err(
                            world.client_call(
                                "project.archived.list",
                                json!({ "host_id": info.host }),
                                None,
                            ),
                            world,
                            ChaosErrCheck {
                                op: "project.archived.list",
                                domain: ChaosOpDomain::ProjectBundle,
                                client_id: Some(PRIMARY_CLIENT),
                                target_host: Some(&info.host),
                                extra: ChaosActiveFaults::default(),
                            },
                        )?;
                        ArchiveProjectState::Archived(info)
                    } else {
                        ArchiveProjectState::Active(info)
                    }
                } else {
                    if let Some(res) = self.check_chaos_err(
                        world.client_call(
                            "note.save",
                            json!({
                                "project_id": info.qualified_pid,
                                "title": "Chaos Archive Note",
                                "body": format!("seed-{seed}-note-{tag}"),
                            }),
                            Some(&info.qualified_pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "note.save",
                            domain: ChaosOpDomain::ProjectBundle,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&info.host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )? && let Some(nid) = res["id"].as_str()
                    {
                        let raw_nid = strip_host_id(nid);
                        info.raw_note_id = Some(raw_nid.clone());
                        if let Some(n) = world
                            .server(srv_name)
                            .and_then(|s| s.snapshot().ok())
                            .and_then(|snap| snap.notes.into_iter().find(|n| n.id == raw_nid))
                        {
                            self.oracle.record_committed_note(
                                srv_name,
                                &n.id,
                                &n.project_id,
                                n.revision,
                            );
                        }
                    }
                    ArchiveProjectState::Active(info)
                }
            }
            ArchiveProjectState::Archived(info) => {
                let srv_name = server_key(&info.host);
                let rest_ok = self
                    .check_chaos_err(
                        world.client_call(
                            "project.restore",
                            json!({ "host_id": info.host, "project_id": info.raw_pid }),
                            None,
                        ),
                        world,
                        ChaosErrCheck {
                            op: "project.restore",
                            domain: ChaosOpDomain::ProjectBundle,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&info.host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )?
                    .is_some();
                let back_on_srv = world
                    .server(srv_name)
                    .and_then(|s| s.snapshot().ok())
                    .is_some_and(|snap| snap.projects.iter().any(|p| p.id == info.raw_pid));
                if rest_ok || back_on_srv {
                    self.oracle.mark_project_restored(srv_name, &info.raw_pid);
                    if let Some(snap) = world.server(srv_name).and_then(|s| s.snapshot().ok()) {
                        ensure!(
                            snap.cards.iter().any(|c| c.id == info.raw_card_id),
                            "[{srv_name}] Secondary archive card {} vanished across project.archive -> project.restore!",
                            info.raw_card_id
                        );
                        if let Some(c) = snap.cards.iter().find(|c| c.id == info.raw_card_id) {
                            self.oracle.record_committed_card(
                                srv_name,
                                &c.id,
                                &c.project_id,
                                c.revision,
                            );
                        }
                        if let Some(nid) = info.raw_note_id.as_deref() {
                            ensure!(
                                snap.notes.iter().any(|n| n.id == nid),
                                "[{srv_name}] Secondary archive note {nid} vanished across project.archive -> project.restore!"
                            );
                            if let Some(n) = snap.notes.iter().find(|n| n.id == nid) {
                                self.oracle.record_committed_note(
                                    srv_name,
                                    &n.id,
                                    &n.project_id,
                                    n.revision,
                                );
                            }
                        }
                    }
                    world.hit("chaos.project_archive_restore");
                    ArchiveProjectState::Active(info)
                } else {
                    ArchiveProjectState::Archived(info)
                }
            }
        };
        Ok(())
    }

    /// Explicit **Dirty-State Safety -> Random-Core Liveness** transition (TigerBeetle
    /// `transition_to_liveness_mode` analogue):
    ///
    /// 1. **Dirty-State Partial-Core Liveness (Phase A)**: directly after the main Safety Chaos
    ///    loop finishes — WITHOUT pre-healing all hosts first — deterministically selects ONE
    ///    remote host (`dead`) to remain permanently faulted (`partition`, `crash`, or `freeze`),
    ///    heals ONLY the remaining healthy core (`local` + surviving remotes + healthy links/auth),
    ///    and verifies that all healthy hosts + clients + WebUI naturally reconnect, drain outboxes,
    ///    converge, sustain concurrent healthy reads/writes with zero head-of-line blocking, and
    ///    pass safety invariants while `dead` remains permanently down.
    /// 2. **Full-Heal Liveness-Core (Phase B)**: repairs/restarts `dead`, recovers its auth if
    ///    revoked, verifies it reconnects and serves live RPCs within budget, and asserts full
    ///    cluster convergence across all hosts.
    pub(super) fn run_safety_extreme_to_liveness_core(
        &mut self,
        world: &mut SimWorld,
        web_client: &mut ChaosWebClient,
        web_server_key: &str,
        op_count: usize,
    ) -> Result<()> {
        use crate::prng::Prng;
        const HEALTHY_RPC_BUDGET_MS: u64 = 10_000;
        if self.core.remotes.len() < 2 || op_count < 15 {
            return Ok(());
        }
        let mut prng = Prng::from_seed(self.seed ^ 0x9A27_C0DE_11FE_55AA);
        let dead_idx = prng.index(self.core.remotes.len());
        let mode = prng.int_inclusive(2) as u8;
        let dead = self.core.remotes[dead_idx].clone();
        let healthy: Vec<String> = self
            .core
            .remotes
            .iter()
            .filter(|r| **r != dead)
            .cloned()
            .collect();
        let healthy_hosts: Vec<String> = healthy
            .iter()
            .cloned()
            .chain(self.profile.is_desktop_local().then(|| "local".to_owned()))
            .collect();
        let faulted_hosts = vec![dead.clone()];
        let host_projects = self.core.host_projects.clone();
        let pid_of = move |host: &str| -> String {
            host_projects
                .iter()
                .find(|(h, _)| h == host)
                .map(|(_, p)| p.clone())
                .unwrap()
        };
        let dead_pid = pid_of(&dead);
        let healthy_host = healthy[0].clone();
        let healthy_pid = pid_of(&healthy_host);
        let phase_a_start = world.elapsed_ms();

        // =====================================================================
        // Phase A: True Dirty-State Partial-Core Liveness (enforce permanent
        //          fault on `dead` directly from dirty chaos state, heal ONLY
        //          the surviving healthy core, verify natural drain/convergence
        //          + zero HOL blocking + safety oracle while `dead` stays down)
        // =====================================================================
        let mut freeze_fired = false;
        let mode_name = match mode {
            0 => {
                for cname in world.client_names() {
                    world.partition(&cname, &dead);
                }
                self.faults.partitioned_remotes.insert(dead.clone());
                "partition"
            }
            1 => {
                world.crash_server(&dead)?;
                "crash"
            }
            _ => {
                if world.server(&dead).is_none() {
                    // Preserve `dead`'s dirty already-crashed state without vacuously arming freeze.
                    "crash"
                } else if world.is_partitioned(PRIMARY_CLIENT, &dead)
                    || !host_is_connected(world, PRIMARY_CLIENT, &dead)
                {
                    // Preserve `dead`'s dirty disconnected state via partition without vacuously
                    // arming `fault.host_freeze` on an already-disconnected link.
                    for cname in world.client_names() {
                        world.partition(&cname, &dead);
                    }
                    self.faults.partitioned_remotes.insert(dead.clone());
                    "partition"
                } else {
                    // Clear any stale stream fault on `dead` in the freeze branch so a prior
                    // write-reset/disconnect policy cannot preempt the SIGSTOP link hold.
                    world.stream_fault_policy().heal_host(&dead);
                    world.freeze_host(&dead)?;
                    // Probe immediately over the live held link so SIGSTOP delay is observed
                    // before Phase A1's virtual-time drain triggers transport heartbeat teardown.
                    let mut freeze_probe = world.client_spawn(
                        "card.list",
                        json!({ "project_id": dead_pid, "limit": 5 }),
                        Some(&dead_pid),
                    )?;
                    world.advance(Duration::from_millis(50))?;
                    if freeze_probe.try_recv().is_none() {
                        crate::trace::record_fault_armed("fault.host_freeze");
                        crate::trace::record_fault_fired("fault.host_freeze");
                        world.hit("chaos.host_freeze_delayed_rpc");
                        freeze_fired = true;
                    }
                    "freeze"
                }
            }
        };
        self.faults.last_conn_fault_ms = Some(world.now_ms());
        world.trace.record_actor(
            world.step_count(),
            world.elapsed_ms(),
            "chaos",
            "dirty_partial_liveness",
            format!("dead={dead} mode={mode_name} healthy={healthy_hosts:?}"),
        );
        world.hit("chaos.phase.safety_extreme_entered");
        world.hit(&format!("chaos.phase.safety_extreme_{mode_name}"));
        world.hit("liveness.dirty_dead_host_isolated");
        world.hit(&format!("liveness.dirty_dead_host_isolated_{mode_name}"));

        // Heal ONLY the surviving healthy core (leaving `dead` permanently faulted).
        self.repair_healthy_core_except(world, &dead)?;
        // Settle harness-driven external actors (cardless scheduled runs, autopilots, and open
        // human permission prompts) ONLY on healthy hosts so they cannot hold `max_agents` slots
        // indefinitely while `dead` stays untouched.
        self.cleanup_healthy_schedules_and_autopilots(world, &dead)?;
        self.resolve_open_permissions_excluding(world, Some(&dead))?;

        // 1. Verify natural dirty-state drain & convergence across all healthy hosts + clients
        //    WITHOUT pre-healing `dead` or forcing reconnects.
        let check_global_env =
            self.profile.is_desktop_local() && self.core.env_secret_saved_count > 0;
        self.wait_for_hosts_converged(
            world,
            &healthy_hosts,
            &faulted_hosts,
            phase_a_start,
            3 * RPC_READ_TIMEOUT_MS,
            check_global_env,
            &format!(
                "DIRTY PARTIAL-CORE LIVENESS VIOLATION: healthy core {healthy_hosts:?} failed to naturally drain/converge from dirty chaos state while `{dead}` is permanently {mode_name}"
            ),
        )?;
        if web_server_key != dead {
            web_client.verify_quiescence(world).with_context(|| {
                format!(
                    "DIRTY PARTIAL-CORE LIVENESS VIOLATION: WebUI on healthy host `{web_server_key}` failed to converge while `{dead}` is permanently {mode_name}\n{}",
                    world.cluster_recoverable_diagnostics(
                        &healthy_hosts,
                        &faulted_hosts,
                        phase_a_start
                    )
                )
            })?;
        }

        // Ensure every surviving healthy remote completes a live RPC roundtrip within Phase A1's
        // dirty-state recovery budget before enforcing Phase A2's strict 10s HOL-blocking budget:
        // a Turmoil `fail_rate` drop during dirty chaos can leave a half-open client->server TCP
        // socket whose protocol teardown (`HeartbeatTimeout` / `DEFAULT_RPC_READ_TIMEOUT`) exceeds
        // 10s while in-memory `is_connected()` still looks healthy.
        for probe_host in &healthy {
            let probe_pid = pid_of(probe_host);
            let probe_start = world.elapsed_ms();
            let live_res = loop {
                let res = world.client_call(
                    "card.list",
                    json!({ "project_id": probe_pid, "limit": 1 }),
                    Some(&probe_pid),
                );
                if res.is_ok()
                    || world.elapsed_ms().saturating_sub(probe_start) >= 3 * RPC_READ_TIMEOUT_MS
                {
                    break res;
                }
                world.advance(Duration::from_millis(500))?;
            };
            live_res.with_context(|| {
                format!(
                    "DIRTY PARTIAL-CORE LIVENESS VIOLATION: healthy host `{probe_host}` failed live RPC readiness probe while `{dead}` is permanently {mode_name}\n{}",
                    world.cluster_recoverable_diagnostics(
                        &healthy_hosts,
                        &faulted_hosts,
                        phase_a_start
                    )
                )
            })?;
        }

        // 2. Sustain concurrent healthy-host reads and writes while `dead` remains permanently
        //    faulted and an in-flight probe toward `dead` is pending (zero HOL blocking).
        let mut dead_probe = world.client_spawn(
            "card.list",
            json!({ "project_id": dead_pid, "limit": 5 }),
            Some(&dead_pid),
        )?;
        // Probe every surviving healthy remote within `HEALTHY_RPC_BUDGET_MS`: verifies zero HOL
        // blocking across the entire healthy core and absorbs any stale half-open socket left
        // over from dirty chaos before asserting zero offline-queuing on concurrent writes.
        for probe_host in &healthy {
            let probe_pid = pid_of(probe_host);
            let t0 = world.elapsed_ms();
            let healthy_res = loop {
                let res = world.client_call(
                    "card.list",
                    json!({ "project_id": probe_pid, "limit": 5 }),
                    Some(&probe_pid),
                );
                if res.is_ok() || world.elapsed_ms() - t0 >= HEALTHY_RPC_BUDGET_MS {
                    break res;
                }
                world.advance(Duration::from_millis(500))?;
            };
            let healthy_ms = world.elapsed_ms() - t0;
            healthy_res.with_context(|| {
                format!(
                    "SAFETY-EXTREME HOL-BLOCKING VIOLATION: card.list on healthy host `{probe_host}` failed for {healthy_ms}ms while `{dead}` is {mode_name}\n{}",
                    world.cluster_recoverable_diagnostics(
                        &healthy_hosts,
                        &faulted_hosts,
                        phase_a_start
                    )
                )
            })?;
            ensure!(
                healthy_ms <= HEALTHY_RPC_BUDGET_MS,
                "SAFETY-EXTREME HOL-BLOCKING VIOLATION: card.list on healthy host `{probe_host}` took {healthy_ms}ms (> {HEALTHY_RPC_BUDGET_MS}ms) while `{dead}` is {mode_name}\n{}",
                world.cluster_recoverable_diagnostics(
                    &healthy_hosts,
                    &faulted_hosts,
                    phase_a_start
                )
            );
        }

        // Sustain concurrent healthy-host writes while `dead` remains permanently faulted and
        // `dead_probe` is in flight: spawn 3 concurrent write RPCs and require all to commit
        // directly (zero HOL blocking, zero spurious offline queuing) within budget.
        let secondary_write_target: Option<(String, String)> = if healthy.len() > 1 {
            let h = healthy[1].clone();
            Some((h.clone(), pid_of(&h)))
        } else if self.profile.is_desktop_local() {
            Some(("local".to_owned(), pid_of("local")))
        } else {
            None
        };
        let write_start = world.elapsed_ms();
        let mut w1 = world.client_spawn(
            "card.create",
            json!({
                "project_id": healthy_pid,
                "title": format!("Safety-Extreme Card {}-1", self.seed),
                "body": format!("concurrent healthy write 1 while {dead} is {mode_name}"),
            }),
            Some(&healthy_pid),
        )?;
        let mut w2 = world.client_spawn(
            "card.create",
            json!({
                "project_id": healthy_pid,
                "title": format!("Safety-Extreme Card {}-2", self.seed),
                "body": format!("concurrent healthy write 2 while {dead} is {mode_name}"),
            }),
            Some(&healthy_pid),
        )?;
        let mut w3 = if let Some((_, ref sec_pid)) = secondary_write_target {
            world.client_spawn(
                "card.create",
                json!({
                    "project_id": sec_pid,
                    "title": format!("Safety-Extreme Card {}-3", self.seed),
                    "body": format!("concurrent cross-host healthy write while {dead} is {mode_name}"),
                }),
                Some(sec_pid),
            )?
        } else {
            world.client_spawn(
                "note.save",
                json!({
                    "project_id": healthy_pid,
                    "title": format!("Safety-Extreme Note {}", self.seed),
                    "body": format!("concurrent healthy note while {dead} is {mode_name}"),
                }),
                Some(&healthy_pid),
            )?
        };
        let (mut r1, mut r2, mut r3) = (None, None, None);
        while r1.is_none() || r2.is_none() || r3.is_none() {
            if r1.is_none() {
                r1 = w1.try_recv();
            }
            if r2.is_none() {
                r2 = w2.try_recv();
            }
            if r3.is_none() {
                r3 = w3.try_recv();
            }
            if r1.is_some() && r2.is_some() && r3.is_some() {
                break;
            }
            let elapsed = world.elapsed_ms() - write_start;
            ensure!(
                elapsed <= HEALTHY_RPC_BUDGET_MS,
                "SAFETY-EXTREME HOL-BLOCKING VIOLATION: concurrent healthy writes stalled for {elapsed}ms (> {HEALTHY_RPC_BUDGET_MS}ms) while `{dead}` is {mode_name} (r1={}, r2={}, r3={})\n{}",
                r1.is_some(),
                r2.is_some(),
                r3.is_some(),
                world.cluster_recoverable_diagnostics(
                    &healthy_hosts,
                    &faulted_hosts,
                    phase_a_start
                )
            );
            world.advance(Duration::from_millis(50))?;
        }
        let write_ms = world.elapsed_ms() - write_start;
        ensure!(
            write_ms <= HEALTHY_RPC_BUDGET_MS,
            "SAFETY-EXTREME HOL-BLOCKING VIOLATION: concurrent healthy writes took {write_ms}ms (> {HEALTHY_RPC_BUDGET_MS}ms) while `{dead}` is {mode_name}"
        );
        let v1 = r1.unwrap().with_context(|| {
            format!(
                "SAFETY-EXTREME WRITE VIOLATION: card.create #1 on healthy host `{healthy_host}` failed while `{dead}` is {mode_name}"
            )
        })?;
        let v2 = r2.unwrap().with_context(|| {
            format!(
                "SAFETY-EXTREME WRITE VIOLATION: card.create #2 on healthy host `{healthy_host}` failed while `{dead}` is {mode_name}"
            )
        })?;
        let v3 = r3.unwrap().with_context(|| {
            format!(
                "SAFETY-EXTREME WRITE VIOLATION: concurrent healthy write #3 failed while `{dead}` is {mode_name}"
            )
        })?;

        let mut se_cards: Vec<(String, String, String, u64)> = Vec::new();
        for (idx, (host, pid, val)) in [
            (healthy_host.clone(), healthy_pid.clone(), v1),
            (healthy_host.clone(), healthy_pid.clone(), v2),
        ]
        .into_iter()
        .enumerate()
        {
            ensure!(
                !is_offline_queued(&val),
                "SAFETY-EXTREME HOL-BLOCKING VIOLATION: healthy card.create #{} on `{host}` was offline-queued while `{dead}` is {mode_name}",
                idx + 1
            );
            let cid = val["id"]
                .as_str()
                .context("safety_extreme card.create missing id")?
                .to_owned();
            let rev = val["revision"].as_u64().unwrap_or(1);
            let raw_cid = strip_host_id(&cid);
            let raw_pid = strip_host_id(&pid);
            self.oracle
                .record_committed_card(server_key(&host), &raw_cid, &raw_pid, rev);
            self.core.cards.push(TrackedCard {
                host: host.clone(),
                pid: pid.clone(),
                cid: cid.clone(),
                creator: PRIMARY_CLIENT,
                shared: true,
            });
            se_cards.push((host, cid, raw_cid, rev));
        }
        if let Some((sec_host, sec_pid)) = secondary_write_target {
            ensure!(
                !is_offline_queued(&v3),
                "SAFETY-EXTREME HOL-BLOCKING VIOLATION: healthy card.create #3 on `{sec_host}` was offline-queued while `{dead}` is {mode_name}"
            );
            let cid = v3["id"]
                .as_str()
                .context("safety_extreme secondary card.create missing id")?
                .to_owned();
            let rev = v3["revision"].as_u64().unwrap_or(1);
            let raw_cid = strip_host_id(&cid);
            let raw_pid = strip_host_id(&sec_pid);
            self.oracle
                .record_committed_card(server_key(&sec_host), &raw_cid, &raw_pid, rev);
            self.core.cards.push(TrackedCard {
                host: sec_host.clone(),
                pid: sec_pid,
                cid: cid.clone(),
                creator: PRIMARY_CLIENT,
                shared: true,
            });
            se_cards.push((sec_host, cid, raw_cid, rev));
        } else {
            ensure!(
                !is_offline_queued(&v3),
                "SAFETY-EXTREME HOL-BLOCKING VIOLATION: healthy note.save on `{healthy_host}` was offline-queued while `{dead}` is {mode_name}"
            );
            if let Some(nid) = v3["id"].as_str().map(strip_host_id) {
                let raw_pid = strip_host_id(&healthy_pid);
                self.oracle.record_committed_note(
                    server_key(&healthy_host),
                    &nid,
                    &raw_pid,
                    v3["revision"].as_u64().unwrap_or(1),
                );
            }
        }

        // Follow up with a concurrent card.update + comment.add on the first Safety-Extreme card
        // to exercise RYW revision progression on the healthy host while `dead` is still dead.
        let (first_host, first_cid, first_raw_cid, first_rev) = se_cards[0].clone();
        let first_pid = pid_of(&first_host);
        let followup_start = world.elapsed_ms();
        let mut upd_handle = world.client_spawn(
            "card.update",
            json!({
                "card_id": first_cid,
                "revision": first_rev,
                "title": format!("Safety-Extreme Card {}-1 updated", self.seed),
            }),
            Some(&first_pid),
        )?;
        let mut cmt_handle = world.client_spawn(
            "comment.add",
            json!({
                "card_id": first_cid,
                "body": format!("safety-extreme-comment-{}", self.seed),
            }),
            Some(&first_pid),
        )?;
        let (mut upd_res, mut cmt_res) = (None, None);
        while upd_res.is_none() || cmt_res.is_none() {
            if upd_res.is_none() {
                upd_res = upd_handle.try_recv();
            }
            if cmt_res.is_none() {
                cmt_res = cmt_handle.try_recv();
            }
            if upd_res.is_some() && cmt_res.is_some() {
                break;
            }
            let elapsed = world.elapsed_ms() - followup_start;
            ensure!(
                elapsed <= HEALTHY_RPC_BUDGET_MS,
                "SAFETY-EXTREME HOL-BLOCKING VIOLATION: followup card.update/comment.add on `{first_host}` stalled for {elapsed}ms (> {HEALTHY_RPC_BUDGET_MS}ms) while `{dead}` is {mode_name}\n{}",
                world.cluster_recoverable_diagnostics(
                    &healthy_hosts,
                    &faulted_hosts,
                    phase_a_start
                )
            );
            world.advance(Duration::from_millis(50))?;
        }
        let upd_val = upd_res.unwrap().with_context(|| {
            format!(
                "SAFETY-EXTREME WRITE VIOLATION: card.update on `{first_host}` failed while `{dead}` is {mode_name}"
            )
        })?;
        let cmt_val = cmt_res.unwrap().with_context(|| {
            format!(
                "SAFETY-EXTREME WRITE VIOLATION: comment.add on `{first_host}` failed while `{dead}` is {mode_name}"
            )
        })?;
        ensure!(
            !is_offline_queued(&upd_val) && !is_offline_queued(&cmt_val),
            "SAFETY-EXTREME HOL-BLOCKING VIOLATION: followup writes on `{first_host}` were offline-queued while `{dead}` is {mode_name}"
        );
        let new_rev = upd_val["revision"].as_u64().unwrap_or(first_rev + 1);
        let first_raw_pid = strip_host_id(&first_pid);
        self.oracle.record_committed_card(
            server_key(&first_host),
            &first_raw_cid,
            &first_raw_pid,
            new_rev,
        );
        se_cards[0].3 = new_rev;

        world.hit("chaos.phase.safety_extreme_healthy_writes_ok");
        world.hit("chaos.phase.safety_extreme_zero_hol_blocking");

        // Now resolve the dead-host probe: it must either fail cleanly or complete within bounded
        // timeout, without ever having blocked the healthy-host writes above.
        let dead_pending_after_healthy = dead_probe.try_recv();
        let dead_delayed = dead_pending_after_healthy.is_none();
        let dead_res = match dead_pending_after_healthy {
            Some(res) => res,
            None => {
                let wait_start = world.elapsed_ms();
                let mut out = None;
                while world.elapsed_ms() - wait_start <= 2 * RPC_READ_TIMEOUT_MS + 5_000 {
                    world.advance(Duration::from_millis(250))?;
                    if let Some(res) = dead_probe.try_recv() {
                        out = Some(res);
                        break;
                    }
                }
                out.unwrap_or_else(|| {
                    Err(anyhow::anyhow!(
                        "PARTIAL-CORE LIVENESS VIOLATION: card.list on dead host `{dead}` ({mode_name}) neither completed nor failed within {}ms\n{}",
                        2 * RPC_READ_TIMEOUT_MS + 5_000,
                        world.cluster_recoverable_diagnostics(
                            &healthy_hosts,
                            &faulted_hosts,
                            phase_a_start
                        )
                    ))
                })
            }
        };
        if let Err(err) = &dead_res
            && format!("{err:#}").contains("PARTIAL-CORE LIVENESS VIOLATION")
        {
            return dead_res.map(|_| ());
        }
        self.check_chaos_err(
            dead_res,
            world,
            ChaosErrCheck {
                op: "safety_extreme.dead_probe",
                domain: ChaosOpDomain::StreamProbe,
                client_id: Some(PRIMARY_CLIENT),
                target_host: Some(&dead),
                extra: ChaosActiveFaults::transport(),
            },
        )?;
        if mode_name == "freeze" && dead_delayed && !freeze_fired {
            crate::trace::record_fault_armed("fault.host_freeze");
            crate::trace::record_fault_fired("fault.host_freeze");
            world.hit("chaos.host_freeze_delayed_rpc");
        }

        // Assert safety invariants while `dead` is STILL permanently faulted!
        self.oracle.check_step_invariants(world)?;

        // Healthy-core convergence: only hosts other than `dead` are held to the oracle during
        // Safety-Extreme, and every Safety-Extreme write must be durable & visible in both server
        // and client snapshots.
        self.wait_for_hosts_converged(
            world,
            &healthy_hosts,
            &faulted_hosts,
            phase_a_start,
            2 * RPC_READ_TIMEOUT_MS,
            check_global_env,
            &format!("PARTIAL-CORE LIVENESS VIOLATION: healthy core {healthy_hosts:?} did not converge while `{dead}` is {mode_name}"),
        )?;
        let merged = world.client_merged_snapshot()?;
        for (host, q_cid, raw_cid, min_rev) in &se_cards {
            let srv = world.server(server_key(host)).with_context(|| {
                format!("SAFETY-EXTREME INVARIANT VIOLATION: healthy server `{host}` missing")
            })?;
            let srv_snap = srv.snapshot()?;
            let srv_card = srv_snap.cards.iter().find(|c| c.id == *raw_cid);
            ensure!(
                srv_card.is_some_and(|c| c.revision >= *min_rev),
                "SAFETY-EXTREME INVARIANT VIOLATION: healthy card `{raw_cid}` missing or regressed on server `{host}` (expected rev >= {min_rev})"
            );
            let cli_card = merged.cards.iter().find(|c| c.id == *q_cid);
            ensure!(
                cli_card.is_some_and(|c| c.revision >= *min_rev),
                "SAFETY-EXTREME INVARIANT VIOLATION: healthy card `{q_cid}` missing or regressed in client snapshot (expected rev >= {min_rev})"
            );
        }
        world.hit("chaos.phase.safety_extreme_invariants_verified");
        world.hit("liveness.partial_core_converged");
        world.hit(&format!("liveness.partial_core_{mode_name}"));
        world.hit("liveness.dirty_partial_core_converged");
        world.hit(&format!("liveness.dirty_partial_core_{mode_name}"));

        // =====================================================================
        // Phase B: Liveness-Core (repair/restart `dead` and assert full cluster
        //          reconnection + convergence)
        // =====================================================================
        let phase_b_start = world.elapsed_ms();
        world.trace.record_actor(
            world.step_count(),
            world.elapsed_ms(),
            "chaos",
            "liveness_core",
            format!("recovering dead={dead} mode={mode_name}"),
        );
        world.hit("chaos.phase.liveness_core_entered");

        self.repair_all_and_recover_auth(world)?;
        let all_remotes = self.core.remotes.clone();
        let all_hosts = self.core.all_hosts.clone();
        world
            .wait_until(2 * RPC_READ_TIMEOUT_MS, |w| {
                for cname in w.client_names() {
                    if !all_remotes.iter().all(|r| host_is_connected(w, &cname, r)) {
                        return Ok(false);
                    }
                }
                Ok(true)
            })
            .map_err(|timeout| {
                anyhow::anyhow!(
                    "LIVENESS-CORE VIOLATION: recovered host `{dead}` ({mode_name}) failed to reconnect across all clients: {timeout:#}\n{}",
                    world.cluster_recoverable_diagnostics(&all_hosts, &[], phase_b_start)
                )
            })?;

        // Verify the recovered host serves a live RPC within budget after healing.
        let t_rec = world.elapsed_ms();
        let rec_res = loop {
            let res = world.client_call(
                "card.list",
                json!({ "project_id": dead_pid, "limit": 5 }),
                Some(&dead_pid),
            );
            if res.is_ok() || world.elapsed_ms() - t_rec >= HEALTHY_RPC_BUDGET_MS {
                break res;
            }
            world.advance(Duration::from_millis(250))?;
        };
        rec_res.with_context(|| {
            format!(
                "LIVENESS-CORE VIOLATION: recovered host `{dead}` ({mode_name}) failed live card.list after repair\n{}",
                world.cluster_recoverable_diagnostics(&all_hosts, &[], phase_b_start)
            )
        })?;

        // Settle harness-driven external actors (cardless scheduled runs, autopilots, and open
        // permission prompts) on the now-recovered host too so a 1/1 `max_agents` cardless cron
        // run cannot hold the sole agent slot indefinitely during Phase B outbox drain.
        self.cleanup_healthy_schedules_and_autopilots(world, "")?;
        self.resolve_open_permissions_excluding(world, None)?;

        self.wait_for_hosts_converged(
            world,
            &all_hosts,
            &[],
            phase_b_start,
            2 * RPC_READ_TIMEOUT_MS,
            check_global_env,
            &format!("LIVENESS-CORE VIOLATION: full cluster {all_hosts:?} did not converge after recovering `{dead}` ({mode_name})"),
        )?;
        self.oracle.check_step_invariants(world)?;
        world.hit("chaos.phase.liveness_core_converged");
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn wait_for_hosts_converged(
        &self,
        world: &mut SimWorld,
        hosts: &[String],
        faulted_hosts: &[String],
        phase_start_ms: u64,
        budget_ms: u64,
        check_global_env: bool,
        err_prefix: &str,
    ) -> Result<()> {
        let hosts_owned = hosts.to_vec();
        let mut iter = 0u32;
        let mut stable = 0u32;
        let mut last_mismatch: Option<anyhow::Error> = None;
        world
            .wait_until(budget_ms, |w| {
                iter += 1;
                // Mirror `SimWorld::quiesce_natural_with`: sample every 5 ticks (100ms virtual)
                // so convergence polling does not hammer SQLite/snapshot cloning on every 20ms step.
                if iter > 1 && !iter.is_multiple_of(5) {
                    return Ok(false);
                }
                let verdict = (|| -> Result<()> {
                    // Stage 1: cheap in-memory readiness checks BEFORE any SQLite snapshot reads.
                    ensure!(
                        w.hosts_herdr_observed(&hosts_owned),
                        "healthy hosts {hosts_owned:?} Herdr observer not attached"
                    );
                    ensure!(
                        w.framed_local_caches_converged_for(&hosts_owned),
                        "framed local cache not converged for {hosts_owned:?}"
                    );
                    let client_names = w.client_names();
                    let mut per_client_conflicts: Vec<(String, BTreeSet<(String, String)>)> =
                        Vec::with_capacity(client_names.len());
                    let mut failed_items_to_verify: Vec<(String, canban_types::SyncItemView)> =
                        Vec::new();
                    for cname in &client_names {
                        let summaries = w.client_host_summaries_on(cname);
                        let items = w.client_sync_items_on(cname);
                        let env_st = w.client_global_env_status_on(cname);
                        let mut conflict_cards = BTreeSet::new();
                        for item in &items {
                            match item.state {
                                canban_types::SyncItemState::Conflict => {
                                    conflict_cards.insert((
                                        item.host_id.clone(),
                                        canban_types::unqualified_entity_id(&item.card_id)
                                            .to_owned(),
                                    ));
                                }
                                canban_types::SyncItemState::Failed => {
                                    if hosts_owned.iter().any(|h| h == &item.host_id) {
                                        failed_items_to_verify.push((cname.clone(), item.clone()));
                                    }
                                    conflict_cards.insert((
                                        item.host_id.clone(),
                                        canban_types::unqualified_entity_id(&item.card_id)
                                            .to_owned(),
                                    ));
                                }
                                _ => {}
                            }
                        }
                        for host in &hosts_owned {
                            if host == "local"
                                && (w.server("local-server").is_none()
                                    || !w
                                        .client_named(cname)
                                        .is_some_and(|c| c.capabilities().local_host))
                            {
                                continue;
                            }
                            if host != "local" {
                                ensure!(
                                    summaries
                                        .iter()
                                        .find(|s| s.id == *host)
                                        .is_some_and(|s| s.is_connected()),
                                    "[{cname}][{host}] host not Connected"
                                );
                                ensure!(
                                    !env_st.queued_hosts.iter().any(|h| h == host)
                                        && !env_st.syncing_hosts.iter().any(|h| h == host),
                                    "[{cname}][{host}] global_env sync still pending"
                                );
                            }
                            // Mirror `SimWorld::all_clients_quiesced`: per-card FIFO outbox items
                            // queued behind a `Conflict` or `Failed` head on the same `(host, card)`
                            // cannot drain until end-of-chaos conflict resolution runs. Non-conflicted
                            // `Queued` items and any `InFlight` item must still drain completely.
                            let queued = items.iter().any(|i| {
                                if i.host_id != *host {
                                    return false;
                                }
                                match i.state {
                                    canban_types::SyncItemState::InFlight => true,
                                    canban_types::SyncItemState::Queued => {
                                        let raw_card =
                                            canban_types::unqualified_entity_id(&i.card_id)
                                                .to_owned();
                                        !conflict_cards.contains(&(i.host_id.clone(), raw_card))
                                    }
                                    canban_types::SyncItemState::Conflict
                                    | canban_types::SyncItemState::Failed => false,
                                }
                            });
                            ensure!(!queued, "[{cname}][{host}] outbox not drained");
                        }
                        per_client_conflicts.push((cname.clone(), conflict_cards));
                    }

                    // Stage 2: all hosts are connected, Herdr-observed, and outboxes are drained.
                    // Capture each live server snapshot ONCE and reuse it across all clients and
                    // global_env checks.
                    for (cname, item) in &failed_items_to_verify {
                        ensure!(
                            archived_edit_race(w, item),
                            "[{cname}][{}] unexpected Failed sync item `{}` ({}): {}",
                            item.host_id,
                            item.mutation_id,
                            item.kind,
                            item.message
                        );
                    }
                    let mut srv_snaps: std::collections::BTreeMap<
                        &str,
                        canban_types::Snapshot,
                    > = std::collections::BTreeMap::new();
                    for host in &hosts_owned {
                        let srv_name = if host == "local" {
                            "local-server"
                        } else {
                            host.as_str()
                        };
                        let Some(srv) = w.server(srv_name) else {
                            anyhow::bail!("host `{host}` has no live server");
                        };
                        srv_snaps.insert(host.as_str(), srv.snapshot()?);
                    }
                    for (cname, conflict_cards) in &per_client_conflicts {
                        let Ok(merged) = w.client_merged_snapshot_on(cname) else {
                            anyhow::bail!("[{cname}] merged snapshot unavailable");
                        };
                        for host in &hosts_owned {
                            if host == "local"
                                && !w
                                    .client_named(cname)
                                    .is_some_and(|c| c.capabilities().local_host)
                            {
                                continue;
                            }
                            let srv_snap = &srv_snaps[host.as_str()];
                            crate::oracle::assert_host_converged(
                                host,
                                srv_snap,
                                &merged,
                                conflict_cards,
                            )?;
                        }
                    }
                    if check_global_env
                        && let Some(local_snap) = srv_snaps.get("local")
                    {
                        for host in &hosts_owned {
                            if host == "local" {
                                continue;
                            }
                            if let Some(remote_snap) = srv_snaps.get(host.as_str()) {
                                ensure!(
                                    remote_snap.global_env == local_snap.global_env,
                                    "healthy remote `{host}` global_env diverged during convergence"
                                );
                            }
                        }
                    }
                    Ok(())
                })();
                match verdict {
                    Ok(()) => {
                        stable += 1;
                        Ok(stable >= 3)
                    }
                    Err(err) => {
                        stable = 0;
                        last_mismatch = Some(err);
                        Ok(false)
                    }
                }
            })
            .map_err(|timeout| {
                anyhow::anyhow!(
                    "{err_prefix} within {budget_ms}ms: last_mismatch={last_mismatch:?}: {timeout:#}\n{}",
                    world.cluster_recoverable_diagnostics(
                        &hosts_owned,
                        faulted_hosts,
                        phase_start_ms
                    )
                )
            })
    }

    fn repair_healthy_core_except(
        &mut self,
        world: &mut SimWorld,
        excluded_host: &str,
    ) -> Result<()> {
        world.repair_all_except(excluded_host);
        for r in &self.core.remotes {
            if r != excluded_host {
                let _ = world.set_desktop_api_override(r, None);
            }
        }
        world.github.clear_injected_faults();
        for (name, h) in &world.servers {
            if name == excluded_host {
                continue;
            }
            h.storage_faults.clear();
            h.failpoints.clear();
            h.clock.reset_adjustments();
            h.herdr.clear_injected_faults();
            h.herdr.set_offline(false);
        }
        for c in world.clients.values() {
            c.failpoints.clear();
        }
        let crashed_healthy_servers: Vec<String> = world
            .servers
            .iter()
            .filter(|(n, h)| n.as_str() != excluded_host && h.server().is_none())
            .map(|(n, _)| n.clone())
            .collect();
        for name in crashed_healthy_servers {
            world.bounce_server(&name)?;
        }
        let crashed_clients: Vec<String> = world
            .clients
            .iter()
            .filter(|(_, h)| h.client().is_none())
            .map(|(n, _)| n.clone())
            .collect();
        for name in crashed_clients {
            world.bounce_client_named(&name)?;
        }
        if let Some(auth_host) = self.faults.auth.revoked_host().map(str::to_owned)
            && auth_host != excluded_host
        {
            self.oracle.check_auth_failed_zero_dials(world)?;
            let new_dev_id = pair_host_on_primary_client(world, &auth_host)?;
            self.faults.auth = AuthSessionState::Paired {
                host: auth_host,
                device_id: new_dev_id,
            };
            self.oracle.check_auth_failed_zero_dials(world)?;
            world.hit("chaos.auth_revoke_recover");
        }
        self.faults
            .partitioned_remotes
            .retain(|h| h == excluded_host);
        Ok(())
    }

    fn cleanup_healthy_schedules_and_autopilots(
        &mut self,
        world: &mut SimWorld,
        excluded_host: &str,
    ) -> Result<()> {
        let seed = self.seed;
        if self.wf.wf_host != excluded_host {
            let wf_host = self.wf.wf_host.clone();
            let wf_pid = self.wf.wf_pid.clone();
            for (sid, _) in &self.wf.schedule_entries {
                let toggle_params = json!({
                    "host_id": wf_host,
                    "schedule_id": sid,
                    "enabled": false,
                });
                let mut last_err = None;
                for attempt in 0..4usize {
                    match world.client_call("schedule.toggle", toggle_params.clone(), Some(&wf_pid))
                    {
                        Ok(_) => {
                            last_err = None;
                            break;
                        }
                        Err(err) => {
                            last_err = Some(err);
                            if attempt + 1 < 4 && wf_host != "local" {
                                let _ = world.wait_until(RPC_READ_TIMEOUT_MS, |w| {
                                    Ok(host_is_connected(w, PRIMARY_CLIENT, &wf_host))
                                });
                            }
                        }
                    }
                }
                if let Some(err) = last_err {
                    return Err(err);
                }
            }
            if self.profile.has_feature(ChaosFeature::Schedules)
                && let Some(srv) = world.server(server_key(&wf_host))
                && let Ok(snap) = srv.snapshot()
            {
                let mut pending_cardless: Vec<_> = snap
                    .scheduled_runs
                    .into_iter()
                    .filter(|r| !r.creates_card && r.active())
                    .collect();
                pending_cardless.sort_by(|a, b| {
                    (a.state != "queued", a.scheduled_at, a.number, a.id.as_str()).cmp(&(
                        b.state != "queued",
                        b.scheduled_at,
                        b.number,
                        b.id.as_str(),
                    ))
                });
                for (idx, sr) in pending_cardless.into_iter().enumerate() {
                    self.oracle.record_committed_scheduled_run(
                        server_key(&wf_host),
                        &sr.id,
                        &sr.project_id,
                        &sr.rule_id,
                    );
                    // [B-WORKER] Local agent worker reports cardless schedule completion on healthy host.
                    let _ = world.server_call(
                        server_key(&wf_host),
                        "execution.report",
                        json!({
                            "schedule_run_id": sr.id,
                            "state": "completed",
                            "message": format!("chaos dirty-liveness schedule finish {idx}"),
                            "request_key": format!("chaos-dirty-srep-{seed}-{idx}"),
                        }),
                    );
                }
            }
        }
        let healthy_autopilots: Vec<(String, String)> = self
            .core
            .tracked_autopilot_projects
            .iter()
            .filter(|(host, _)| host != excluded_host)
            .cloned()
            .collect();
        for (ap_host, ap_pid) in healthy_autopilots {
            let stop_params = json!({ "project_id": ap_pid });
            if world
                .client_call("autopilot.stop", stop_params.clone(), Some(&ap_pid))
                .is_err()
                && ap_host != "local"
            {
                let _ = world.wait_until(RPC_READ_TIMEOUT_MS, |w| {
                    Ok(host_is_connected(w, PRIMARY_CLIENT, &ap_host))
                });
                let _ = world.client_call("autopilot.stop", stop_params, Some(&ap_pid));
            }
            self.core
                .tracked_autopilot_projects
                .remove(&(ap_host, ap_pid));
        }
        Ok(())
    }

    /// Defensively clears all active grey-failure injectors (storage faults and stream
    /// `bandwidth_cap` / `path_clog` policies) across all hosts.
    pub(super) fn clear_grey_faults(&self, world: &mut SimWorld) {
        world.clear_storage_faults();
        for r in &self.core.remotes {
            world.stream_fault_policy().heal_host(r);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_grey_fault_op(
        &mut self,
        world: &mut SimWorld,
        kind: GreyFaultKind,
        host_idx: usize,
        bandwidth_bps: u64,
        path_clog_ms: u64,
        card_pick: usize,
        tag: u32,
    ) -> Result<()> {
        if world.client_named(PRIMARY_CLIENT).is_none() {
            return Ok(());
        }
        let seed = self.seed;
        match kind {
            GreyFaultKind::StorageFsyncError => {
                // WAL `xSync` only runs when `PRAGMA synchronous != OFF`; never arm vacuously.
                if world.config.sqlite_synchronous_off {
                    return Ok(());
                }
                let picked = (0..self.core.host_projects.len()).find_map(|offset| {
                    let (h, p) = &self.core.host_projects
                        [(host_idx + offset) % self.core.host_projects.len()];
                    let sn = server_key(h);
                    let reachable = world.server(sn).is_some()
                        && (h == "local"
                            || (!self.faults.partitioned_remotes.contains(h)
                                && !self.faults.auth.is_host_revoked(h)
                                && host_is_connected(world, PRIMARY_CLIENT, h)));
                    reachable.then(|| (h.clone(), p.clone()))
                });
                let Some((host, pid)) = picked else {
                    return Ok(());
                };
                // Verify the transport path is live right now so `FsyncError` is never armed
                // on a stale/half-open link and left vacuous.
                if world
                    .client_call(
                        "card.list",
                        json!({ "project_id": pid, "limit": 1 }),
                        Some(&pid),
                    )
                    .is_err()
                {
                    return Ok(());
                }
                let srv_name = server_key(&host).to_owned();
                let Some(faults) = world.storage_faults(&srv_name).map(Arc::clone) else {
                    return Ok(());
                };

                // Retry up to 2 times in case a concurrent background server write consumes the
                // 1-shot `FsyncError` before our `card.create` RPC acquires the store lock.
                let mut surfaced_err = false;
                let mut fired_any = false;
                let mut last_req_key = String::new();
                let mut last_title = String::new();
                let mut last_params = json!({});
                for attempt in 0..2u32 {
                    let pre_fired = faults.fsync_fired_count();
                    let req_key = format!("chaos-gf-fsync-{seed}-{tag}-{attempt}");
                    let title = format!("GF Fsync Card #{tag}-{attempt}");
                    let params = canban_ui::with_ui_projection(
                        "card.create",
                        json!({
                            "project_id": pid,
                            "title": title,
                            "body": format!("gf-fsync-{seed}-{tag}-{attempt}"),
                            "request_key": req_key,
                        }),
                    );

                    world.inject_storage_fsync_error(&host)?;
                    let mut res = world.client_call("card.create", params.clone(), Some(&pid));
                    if faults.fsync_fired_count() == pre_fired && res.is_err() {
                        world.advance(Duration::from_millis(100))?;
                        res = world.client_call("card.create", params.clone(), Some(&pid));
                    }
                    faults.clear();

                    if faults.fsync_fired_count() > pre_fired {
                        fired_any = true;
                        match res {
                            Ok(val) => {
                                // Record any legitimately committed card if a background write
                                // stole the 1-shot fault on attempt 0; fail if it happens twice.
                                let acked = !is_offline_queued(&val);
                                if attempt == 0
                                    && acked
                                    && let Some(cid) = val["id"].as_str()
                                {
                                    self.oracle.observe_write_receipt(
                                        PRIMARY_CLIENT,
                                        &host,
                                        &val,
                                    )?;
                                    self.oracle.record_ui_write_receipt(
                                        PRIMARY_CLIENT,
                                        "card.create",
                                        &host,
                                        &val,
                                    );
                                    self.oracle.record_request_key_attempt_with_marker(
                                        &srv_name,
                                        &req_key,
                                        "card.create",
                                        true,
                                        title.clone(),
                                    );
                                    let raw_cid = strip_host_id(cid);
                                    if let Some(srv_card) = world
                                        .server(&srv_name)
                                        .and_then(|s| s.snapshot().ok())
                                        .and_then(|snap| {
                                            snap.cards.into_iter().find(|c| c.id == raw_cid)
                                        })
                                    {
                                        self.oracle.record_committed_card(
                                            &srv_name,
                                            &srv_card.id,
                                            &srv_card.project_id,
                                            srv_card.revision,
                                        );
                                        let q_cid = if host == "local" {
                                            srv_card.id
                                        } else {
                                            canban_types::qualify_host_id(&host, &srv_card.id)
                                        };
                                        self.core.cards.push(TrackedCard {
                                            host: host.clone(),
                                            pid: pid.clone(),
                                            cid: q_cid,
                                            creator: PRIMARY_CLIENT,
                                            shared: true,
                                        });
                                    }
                                    continue;
                                }
                                anyhow::bail!(
                                    "GREY-FAULT VIOLATION: SQLITE_IOERR_FSYNC fired on `{host}` but card.create returned Ok({val})"
                                );
                            }
                            Err(err) => {
                                let msg = format!("{err:#}").to_ascii_lowercase();
                                ensure!(
                                    msg.contains("sqlite_ioerr_fsync")
                                        || msg.contains("sqlite_ioerr")
                                        || msg.contains("disk i/o error"),
                                    "GREY-FAULT VIOLATION: SQLITE_IOERR_FSYNC fired on `{host}` but error did not surface storage I/O failure: {err:#}"
                                );
                                surfaced_err = true;
                                last_req_key = req_key;
                                last_title = title;
                                last_params = params;
                                break;
                            }
                        }
                    } else {
                        let _ = self.check_chaos_err(
                            res,
                            world,
                            ChaosErrCheck {
                                op: "grey_fault.fsync_write",
                                domain: ChaosOpDomain::StorageProbe,
                                client_id: Some(PRIMARY_CLIENT),
                                target_host: Some(&host),
                                extra: ChaosActiveFaults::storage(),
                            },
                        )?;
                        break;
                    }
                }

                if fired_any && surfaced_err {
                    // Verify clean rollback: uncommitted card must not exist on server.
                    if let Some(srv) = world.server(&srv_name)
                        && let Ok(snap) = srv.snapshot()
                    {
                        ensure!(
                            !snap.cards.iter().any(|c| c.title == last_title),
                            "GREY-FAULT VIOLATION: SQLITE_IOERR_FSYNC on `{host}` left uncommitted card `{last_title}` persisted"
                        );
                    }
                    InvariantOracle::check_sqlite_integrity(world)?;
                    world.hit("chaos.grey_fault.fsync_error");

                    // Record failed attempt and verify idempotent retry succeeds cleanly.
                    self.oracle.record_request_key_attempt_with_marker(
                        &srv_name,
                        &last_req_key,
                        "card.create",
                        false,
                        last_title.clone(),
                    );
                    let retry_res = self.check_chaos_err(
                        world.client_call("card.create", last_params, Some(&pid)),
                        world,
                        ChaosErrCheck {
                            op: "grey_fault.fsync_retry",
                            domain: ChaosOpDomain::StorageProbe,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )?;
                    if let Some(val) = retry_res {
                        let acked = !is_offline_queued(&val);
                        if let Some(cid) = val["id"].as_str() {
                            if acked {
                                self.oracle
                                    .observe_write_receipt(PRIMARY_CLIENT, &host, &val)?;
                                self.oracle.record_ui_write_receipt(
                                    PRIMARY_CLIENT,
                                    "card.create",
                                    &host,
                                    &val,
                                );
                            }
                            self.oracle.record_request_key_attempt_with_marker(
                                &srv_name,
                                &last_req_key,
                                "card.create",
                                acked,
                                last_title,
                            );
                            let raw_cid = strip_host_id(cid);
                            if let Some(srv_card) = world
                                .server(&srv_name)
                                .and_then(|s| s.snapshot().ok())
                                .and_then(|snap| snap.cards.into_iter().find(|c| c.id == raw_cid))
                            {
                                self.oracle.record_committed_card(
                                    &srv_name,
                                    &srv_card.id,
                                    &srv_card.project_id,
                                    srv_card.revision,
                                );
                                let q_cid = if host == "local" {
                                    srv_card.id
                                } else {
                                    canban_types::qualify_host_id(&host, &srv_card.id)
                                };
                                self.core.cards.push(TrackedCard {
                                    host: host.clone(),
                                    pid: pid.clone(),
                                    cid: q_cid,
                                    creator: PRIMARY_CLIENT,
                                    shared: true,
                                });
                            }
                        }
                    }
                }
            }

            GreyFaultKind::StorageReadError => {
                let picked = (0..self.core.host_projects.len()).find_map(|offset| {
                    let (h, p) = &self.core.host_projects
                        [(host_idx + offset) % self.core.host_projects.len()];
                    let sn = server_key(h);
                    let reachable = world.server(sn).is_some()
                        && (h == "local"
                            || (!self.faults.partitioned_remotes.contains(h)
                                && !self.faults.auth.is_host_revoked(h)
                                && host_is_connected(world, PRIMARY_CLIENT, h)));
                    reachable.then(|| (h.clone(), p.clone()))
                });
                let Some((host, pid)) = picked else {
                    return Ok(());
                };
                if world
                    .client_call(
                        "card.list",
                        json!({ "project_id": pid, "limit": 1 }),
                        Some(&pid),
                    )
                    .is_err()
                {
                    return Ok(());
                }
                let srv_name = server_key(&host).to_owned();
                let Some(faults) = world.storage_faults(&srv_name).map(Arc::clone) else {
                    return Ok(());
                };
                let host_cards: Vec<&TrackedCard> = self
                    .core
                    .cards
                    .iter()
                    .filter(|c| {
                        c.shared && c.host == host && !self.core.archived_cards.contains(&c.cid)
                    })
                    .collect();
                let (method, params) = if tag.is_multiple_of(2) && !host_cards.is_empty() {
                    let cid = host_cards[card_pick % host_cards.len()].cid.clone();
                    ("card.get", json!({ "card_id": cid }))
                } else {
                    ("project.list", json!({}))
                };

                // Retry up to 3 times in case a concurrent background server read (e.g. websocket,
                // outbox retry, or scheduler tick during high-latency WAN transit) consumes the
                // 1-shot `ReadError` before our RPC arrives. Keep `count = 1` on every attempt so
                // concurrent outbox writes never steal a multi-shot fault; on the final fallback
                // attempt execute `server_call` (zero WAN transit window) so `method` itself hits
                // the real SQLite VFS `xRead` hook and must surface `SQLITE_IOERR_READ`.
                let mut surfaced_err = false;
                for attempt in 0..3u32 {
                    let pre_fired = faults.read_fired_count();
                    world.inject_storage_read_error(&host)?;
                    let mut res = if attempt < 2 {
                        world.client_call(method, params.clone(), Some(&pid))
                    } else {
                        let srv_params = if method == "card.get" {
                            let raw_cid = params["card_id"]
                                .as_str()
                                .map(strip_host_id)
                                .unwrap_or_default();
                            json!({ "card_id": raw_cid })
                        } else {
                            params.clone()
                        };
                        world.server_call(&srv_name, method, srv_params)
                    };
                    if attempt < 2 && faults.read_fired_count() == pre_fired && res.is_err() {
                        world.advance(Duration::from_millis(100))?;
                        res = world.client_call(method, params.clone(), Some(&pid));
                    }
                    faults.clear();

                    if faults.read_fired_count() > pre_fired {
                        match res {
                            Ok(val) => {
                                if attempt < 2 {
                                    continue;
                                }
                                anyhow::bail!(
                                    "GREY-FAULT VIOLATION: SQLITE_IOERR_READ fired on `{host}` during `{method}` across 3 attempts but RPC returned Ok({val})"
                                );
                            }
                            Err(err) => {
                                let msg = format!("{err:#}").to_ascii_lowercase();
                                ensure!(
                                    msg.contains("sqlite_ioerr_read")
                                        || msg.contains("sqlite_ioerr")
                                        || msg.contains("disk i/o error")
                                        || msg.contains("diskioerror"),
                                    "GREY-FAULT VIOLATION: SQLITE_IOERR_READ fired on `{host}` during `{method}` but error did not surface storage read failure: {err:#}"
                                );
                                surfaced_err = true;
                                break;
                            }
                        }
                    } else {
                        let _ = self.check_chaos_err(
                            res,
                            world,
                            ChaosErrCheck {
                                op: "grey_fault.read_probe",
                                domain: ChaosOpDomain::StorageProbe,
                                client_id: Some(PRIMARY_CLIENT),
                                target_host: Some(&host),
                                extra: ChaosActiveFaults::storage(),
                            },
                        )?;
                        break;
                    }
                }

                if surfaced_err {
                    InvariantOracle::check_sqlite_integrity(world)?;
                    world.hit("chaos.grey_fault.read_error");

                    // Verify clean read recovery once the fault is cleared.
                    let _ = self.check_chaos_err(
                        world.client_call(method, params, Some(&pid)),
                        world,
                        ChaosErrCheck {
                            op: "grey_fault.read_recovery",
                            domain: ChaosOpDomain::StorageProbe,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )?;
                }
            }

            GreyFaultKind::StorageTornWalTail => {
                let picked = (0..self.core.host_projects.len()).find_map(|offset| {
                    let (h, p) = &self.core.host_projects
                        [(host_idx + offset) % self.core.host_projects.len()];
                    let sn = server_key(h);
                    let reachable = world.server(sn).is_some()
                        && (h == "local"
                            || (!self.faults.partitioned_remotes.contains(h)
                                && !self.faults.auth.is_host_revoked(h)
                                && host_is_connected(world, PRIMARY_CLIENT, h)));
                    reachable.then(|| (h.clone(), p.clone()))
                });
                let Some((host, pid)) = picked else {
                    return Ok(());
                };
                if world
                    .client_call(
                        "card.list",
                        json!({ "project_id": pid, "limit": 1 }),
                        Some(&pid),
                    )
                    .is_err()
                {
                    return Ok(());
                }
                let srv_name = server_key(&host).to_owned();
                let Some(faults) = world.storage_faults(&srv_name).map(Arc::clone) else {
                    return Ok(());
                };

                let mut surfaced_err = false;
                let mut fired_any = false;
                let mut last_req_key = String::new();
                let mut last_title = String::new();
                let mut last_params = json!({});
                for attempt in 0..2u32 {
                    let pre_fired = faults.torn_wal_tail_fired_count();
                    let req_key = format!("chaos-gf-torn-wal-{seed}-{tag}-{attempt}");
                    let title = format!("GF TornWal Card #{tag}-{attempt}");
                    let params = canban_ui::with_ui_projection(
                        "card.create",
                        json!({
                            "project_id": pid,
                            "title": title,
                            "body": format!("gf-torn-wal-{seed}-{tag}-{attempt}"),
                            "request_key": req_key,
                        }),
                    );

                    world.inject_storage_torn_wal_tail(&host)?;
                    let mut res = world.client_call("card.create", params.clone(), Some(&pid));
                    if faults.torn_wal_tail_fired_count() == pre_fired && res.is_err() {
                        world.advance(Duration::from_millis(100))?;
                        res = world.client_call("card.create", params.clone(), Some(&pid));
                    }
                    faults.clear();

                    if faults.torn_wal_tail_fired_count() > pre_fired {
                        fired_any = true;
                        match res {
                            Ok(val) => {
                                let acked = !is_offline_queued(&val);
                                if attempt == 0
                                    && acked
                                    && let Some(cid) = val["id"].as_str()
                                {
                                    self.oracle.observe_write_receipt(
                                        PRIMARY_CLIENT,
                                        &host,
                                        &val,
                                    )?;
                                    self.oracle.record_ui_write_receipt(
                                        PRIMARY_CLIENT,
                                        "card.create",
                                        &host,
                                        &val,
                                    );
                                    self.oracle.record_request_key_attempt_with_marker(
                                        &srv_name,
                                        &req_key,
                                        "card.create",
                                        true,
                                        title.clone(),
                                    );
                                    let raw_cid = strip_host_id(cid);
                                    if let Some(srv_card) = world
                                        .server(&srv_name)
                                        .and_then(|s| s.snapshot().ok())
                                        .and_then(|snap| {
                                            snap.cards.into_iter().find(|c| c.id == raw_cid)
                                        })
                                    {
                                        self.oracle.record_committed_card(
                                            &srv_name,
                                            &srv_card.id,
                                            &srv_card.project_id,
                                            srv_card.revision,
                                        );
                                        let q_cid = if host == "local" {
                                            srv_card.id
                                        } else {
                                            canban_types::qualify_host_id(&host, &srv_card.id)
                                        };
                                        self.core.cards.push(TrackedCard {
                                            host: host.clone(),
                                            pid: pid.clone(),
                                            cid: q_cid,
                                            creator: PRIMARY_CLIENT,
                                            shared: true,
                                        });
                                    }
                                    continue;
                                }
                                anyhow::bail!(
                                    "GREY-FAULT VIOLATION: TornWalTail fired on `{host}` but card.create returned Ok({val})"
                                );
                            }
                            Err(err) => {
                                let msg = format!("{err:#}").to_ascii_lowercase();
                                ensure!(
                                    msg.contains("sqlite_ioerr_write")
                                        || msg.contains("torn sqlite wal tail")
                                        || msg.contains("disk i/o error"),
                                    "GREY-FAULT VIOLATION: TornWalTail fired on `{host}` but error did not surface WAL write failure: {err:#}"
                                );
                                surfaced_err = true;
                                last_req_key = req_key;
                                last_title = title;
                                last_params = params;
                                break;
                            }
                        }
                    } else {
                        let _ = self.check_chaos_err(
                            res,
                            world,
                            ChaosErrCheck {
                                op: "grey_fault.torn_wal_write",
                                domain: ChaosOpDomain::StorageProbe,
                                client_id: Some(PRIMARY_CLIENT),
                                target_host: Some(&host),
                                extra: ChaosActiveFaults::storage(),
                            },
                        )?;
                        break;
                    }
                }

                if fired_any && surfaced_err {
                    // Crash and reopen the host directly on top of the torn `-wal` tail so
                    // SQLite's WAL recovery executes and rolls back the uncommitted tail.
                    world.crash_server(&srv_name)?;
                    world.advance(Duration::from_millis(120))?;
                    world.bounce_server(&srv_name)?;
                    if let Some(srv) = world.server(&srv_name)
                        && let Ok(snap) = srv.snapshot()
                    {
                        ensure!(
                            !snap.cards.iter().any(|c| c.title == last_title),
                            "GREY-FAULT VIOLATION: TornWalTail recovery on `{host}` left uncommitted card `{last_title}` persisted"
                        );
                    }
                    InvariantOracle::check_sqlite_integrity(world)?;
                    world.hit("chaos.grey_fault.torn_wal_tail");

                    self.oracle.record_request_key_attempt_with_marker(
                        &srv_name,
                        &last_req_key,
                        "card.create",
                        false,
                        last_title.clone(),
                    );
                    let retry_res = self.check_chaos_err(
                        world.client_call("card.create", last_params, Some(&pid)),
                        world,
                        ChaosErrCheck {
                            op: "grey_fault.torn_wal_retry",
                            domain: ChaosOpDomain::StorageProbe,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )?;
                    if let Some(val) = retry_res {
                        let acked = !is_offline_queued(&val);
                        if let Some(cid) = val["id"].as_str() {
                            if acked {
                                self.oracle
                                    .observe_write_receipt(PRIMARY_CLIENT, &host, &val)?;
                                self.oracle.record_ui_write_receipt(
                                    PRIMARY_CLIENT,
                                    "card.create",
                                    &host,
                                    &val,
                                );
                            }
                            self.oracle.record_request_key_attempt_with_marker(
                                &srv_name,
                                &last_req_key,
                                "card.create",
                                acked,
                                last_title,
                            );
                            let raw_cid = strip_host_id(cid);
                            if let Some(srv_card) = world
                                .server(&srv_name)
                                .and_then(|s| s.snapshot().ok())
                                .and_then(|snap| snap.cards.into_iter().find(|c| c.id == raw_cid))
                            {
                                self.oracle.record_committed_card(
                                    &srv_name,
                                    &srv_card.id,
                                    &srv_card.project_id,
                                    srv_card.revision,
                                );
                                let q_cid = if host == "local" {
                                    srv_card.id
                                } else {
                                    canban_types::qualify_host_id(&host, &srv_card.id)
                                };
                                self.core.cards.push(TrackedCard {
                                    host: host.clone(),
                                    pid: pid.clone(),
                                    cid: q_cid,
                                    creator: PRIMARY_CLIENT,
                                    shared: true,
                                });
                            }
                        }
                    }
                }
            }

            GreyFaultKind::StorageSilentPageBitFlip => {
                let picked = (0..self.core.host_projects.len()).find_map(|offset| {
                    let (h, p) = &self.core.host_projects
                        [(host_idx + offset) % self.core.host_projects.len()];
                    let sn = server_key(h);
                    let reachable = world.server(sn).is_some()
                        && (h == "local"
                            || (!self.faults.partitioned_remotes.contains(h)
                                && !self.faults.auth.is_host_revoked(h)
                                && host_is_connected(world, PRIMARY_CLIENT, h)));
                    reachable.then(|| (h.clone(), p.clone()))
                });
                let Some((host, pid)) = picked else {
                    return Ok(());
                };
                if world
                    .client_call(
                        "card.list",
                        json!({ "project_id": pid, "limit": 1 }),
                        Some(&pid),
                    )
                    .is_err()
                {
                    return Ok(());
                }
                let srv_name = server_key(&host).to_owned();
                let Some(faults) = world.storage_faults(&srv_name).map(Arc::clone) else {
                    return Ok(());
                };
                let host_cards: Vec<&TrackedCard> = self
                    .core
                    .cards
                    .iter()
                    .filter(|c| {
                        c.shared && c.host == host && !self.core.archived_cards.contains(&c.cid)
                    })
                    .collect();
                let (method, params) = if tag.is_multiple_of(2) && !host_cards.is_empty() {
                    let cid = host_cards[card_pick % host_cards.len()].cid.clone();
                    ("card.get", json!({ "card_id": cid }))
                } else {
                    ("project.list", json!({}))
                };

                // Retry up to 3 times in case a concurrent background server read (e.g. scheduler,
                // outbox retry, or subscription tick during high-latency WAN transit) consumes the
                // 1-shot `SilentPageBitFlip` before our RPC arrives. Keep `count = 1` on every
                // attempt so concurrent outbox writes never steal a multi-shot fault and fail
                // with `SQLITE_CORRUPT`; on the final fallback attempt execute `server_call` (zero
                // WAN transit window) so `method` itself hits the real SQLite VFS bitflip hook and
                // must surface `SQLITE_CORRUPT`.
                let mut surfaced_err = false;
                for attempt in 0..3u32 {
                    let pre_fired = faults.bitflip_fired_count();
                    world.inject_storage_silent_page_bitflip(&host)?;
                    let mut res = if attempt < 2 {
                        world.client_call(method, params.clone(), Some(&pid))
                    } else {
                        let srv_params = if method == "card.get" {
                            let raw_cid = params["card_id"]
                                .as_str()
                                .map(strip_host_id)
                                .unwrap_or_default();
                            json!({ "card_id": raw_cid })
                        } else {
                            params.clone()
                        };
                        world.server_call(&srv_name, method, srv_params)
                    };
                    if attempt < 2 && faults.bitflip_fired_count() == pre_fired && res.is_err() {
                        world.advance(Duration::from_millis(100))?;
                        res = world.client_call(method, params.clone(), Some(&pid));
                    }
                    faults.clear();

                    if faults.bitflip_fired_count() > pre_fired {
                        match res {
                            Ok(val) => {
                                if attempt < 2 {
                                    continue;
                                }
                                anyhow::bail!(
                                    "GREY-FAULT VIOLATION: SilentPageBitFlip fired on `{host}` during `{method}` across 3 attempts but RPC returned Ok({val})"
                                );
                            }
                            Err(err) => {
                                let msg = format!("{err:#}").to_ascii_lowercase();
                                ensure!(
                                    msg.contains("malformed")
                                        || msg.contains("corrupt")
                                        || msg.contains("databasecorrupt")
                                        || msg.contains("sqlite_corrupt"),
                                    "GREY-FAULT VIOLATION: SilentPageBitFlip fired on `{host}` during `{method}` but error did not surface SQLITE_CORRUPT: {err:#}"
                                );
                                surfaced_err = true;
                                break;
                            }
                        }
                    } else {
                        let _ = self.check_chaos_err(
                            res,
                            world,
                            ChaosErrCheck {
                                op: "grey_fault.bitflip_probe",
                                domain: ChaosOpDomain::StorageProbe,
                                client_id: Some(PRIMARY_CLIENT),
                                target_host: Some(&host),
                                extra: ChaosActiveFaults::storage(),
                            },
                        )?;
                        break;
                    }
                }

                if surfaced_err {
                    InvariantOracle::check_sqlite_integrity(world)?;
                    world.hit("chaos.grey_fault.silent_page_bitflip");

                    // Verify clean read recovery once the fault is cleared and page cache flushed.
                    let _ = self.check_chaos_err(
                        world.client_call(method, params, Some(&pid)),
                        world,
                        ChaosErrCheck {
                            op: "grey_fault.bitflip_recovery",
                            domain: ChaosOpDomain::StorageProbe,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )?;
                }
            }

            GreyFaultKind::CellularBandwidthCap => {
                if self.core.remotes.is_empty() {
                    return Ok(());
                }
                let start = host_idx % self.core.remotes.len();
                let Some(target) = (0..self.core.remotes.len()).find_map(|offset| {
                    let cand = &self.core.remotes[(start + offset) % self.core.remotes.len()];
                    let ok = !self.faults.partitioned_remotes.contains(cand)
                        && !self.faults.auth.is_host_revoked(cand)
                        && world.server(cand).is_some()
                        && host_is_connected(world, PRIMARY_CLIENT, cand);
                    ok.then(|| cand.clone())
                }) else {
                    return Ok(());
                };
                let target_pid = self
                    .core
                    .host_projects
                    .iter()
                    .find(|(h, _)| h == &target)
                    .map(|(_, p)| p.clone())
                    .unwrap();
                if world
                    .client_call(
                        "card.list",
                        json!({ "project_id": target_pid, "limit": 1 }),
                        Some(&target_pid),
                    )
                    .is_err()
                {
                    return Ok(());
                }

                // Construct a deterministic varied payload (~3 KiB) that resists zstd collapse
                // so a 256-byte token-bucket burst always triggers `net.bandwidth_cap`.
                let mut body = String::with_capacity(3072);
                for line_idx in 0u64..48 {
                    let mix = seed
                        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                        .wrapping_add(u64::from(tag).wrapping_mul(0xBF58_476D_1CE4_E5B9))
                        .wrapping_add(line_idx.wrapping_mul(0x94D0_49BB_1331_11EB));
                    body.push_str(&format!(
                        "bw-{tag:04}-{line_idx:02}-{mix:016x}-{:016x}\n",
                        mix.rotate_left(23) ^ (line_idx << 7)
                    ));
                }

                let before_bw = crate::trace::coverage_hit_count("net.fault.bandwidth_cap");
                world.stream_fault_policy().arm_bandwidth_cap(
                    target.clone(),
                    bandwidth_bps,
                    Some(256),
                    None,
                );
                let req_key = format!("chaos-gf-bw-{seed}-{tag}");
                let title = format!("GF Bandwidth Card #{tag}");
                let res = self.check_chaos_err(
                    world.client_call(
                        "card.create",
                        canban_ui::with_ui_projection(
                            "card.create",
                            json!({
                                "project_id": target_pid,
                                "title": title,
                                "body": body,
                                "request_key": req_key,
                            }),
                        ),
                        Some(&target_pid),
                    ),
                    world,
                    ChaosErrCheck {
                        op: "grey_fault.bandwidth_cap",
                        domain: ChaosOpDomain::StreamProbe,
                        client_id: Some(PRIMARY_CLIENT),
                        target_host: Some(&target),
                        extra: ChaosActiveFaults::transport(),
                    },
                )?;
                if crate::trace::coverage_hit_count("net.fault.bandwidth_cap") == before_bw {
                    let _ = self.check_chaos_err(
                        world.client_call(
                            "card.list",
                            json!({ "project_id": target_pid, "limit": 20 }),
                            Some(&target_pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "grey_fault.bandwidth_cap.fallback",
                            domain: ChaosOpDomain::StreamProbe,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&target),
                            extra: ChaosActiveFaults::transport(),
                        },
                    )?;
                }
                world.stream_fault_policy().heal_host(&target);

                if let Some(val) = res {
                    let acked = !is_offline_queued(&val);
                    let srv_name = server_key(&target).to_owned();
                    if let Some(cid) = val["id"].as_str() {
                        if acked {
                            self.oracle
                                .observe_write_receipt(PRIMARY_CLIENT, &target, &val)?;
                            self.oracle.record_ui_write_receipt(
                                PRIMARY_CLIENT,
                                "card.create",
                                &target,
                                &val,
                            );
                        }
                        self.oracle.record_request_key_attempt_with_marker(
                            &srv_name,
                            &req_key,
                            "card.create",
                            acked,
                            title,
                        );
                        let raw_cid = strip_host_id(cid);
                        if let Some(srv_card) = world
                            .server(&srv_name)
                            .and_then(|s| s.snapshot().ok())
                            .and_then(|snap| snap.cards.into_iter().find(|c| c.id == raw_cid))
                        {
                            self.oracle.record_committed_card(
                                &srv_name,
                                &srv_card.id,
                                &srv_card.project_id,
                                srv_card.revision,
                            );
                            let q_cid = canban_types::qualify_host_id(&target, &srv_card.id);
                            self.core.cards.push(TrackedCard {
                                host: target.clone(),
                                pid: target_pid.clone(),
                                cid: q_cid,
                                creator: PRIMARY_CLIENT,
                                shared: true,
                            });
                        }
                    }
                }
                if crate::trace::coverage_hit_count("net.fault.bandwidth_cap") > before_bw {
                    world.hit("chaos.grey_fault.bandwidth_cap");
                }
            }

            GreyFaultKind::TransientPathClog => {
                if self.core.remotes.is_empty() {
                    return Ok(());
                }
                let start = host_idx % self.core.remotes.len();
                let Some(target) = (0..self.core.remotes.len()).find_map(|offset| {
                    let cand = &self.core.remotes[(start + offset) % self.core.remotes.len()];
                    let ok = !self.faults.partitioned_remotes.contains(cand)
                        && !self.faults.auth.is_host_revoked(cand)
                        && world.server(cand).is_some()
                        && host_is_connected(world, PRIMARY_CLIENT, cand);
                    ok.then(|| cand.clone())
                }) else {
                    return Ok(());
                };
                let target_pid = self
                    .core
                    .host_projects
                    .iter()
                    .find(|(h, _)| h == &target)
                    .map(|(_, p)| p.clone())
                    .unwrap();
                if world
                    .client_call(
                        "card.list",
                        json!({ "project_id": target_pid, "limit": 1 }),
                        Some(&target_pid),
                    )
                    .is_err()
                {
                    return Ok(());
                }

                let clog_before = world.stream_fault_policy().path_clog_events();
                let cov_before = crate::trace::coverage_hit_count("net.fault.path_clog");
                world
                    .stream_fault_policy()
                    .arm_path_clog(target.clone(), path_clog_ms);
                let h = world.client_spawn(
                    "card.list",
                    json!({ "project_id": target_pid, "limit": 5 }),
                    Some(&target_pid),
                )?;
                let _ = self.check_chaos_err(
                    world.await_call(h, 30_000),
                    world,
                    ChaosErrCheck {
                        op: "grey_fault.path_clog",
                        domain: ChaosOpDomain::StreamProbe,
                        client_id: Some(PRIMARY_CLIENT),
                        target_host: Some(&target),
                        extra: ChaosActiveFaults::transport(),
                    },
                )?;
                world.stream_fault_policy().heal_host(&target);

                if world.stream_fault_policy().path_clog_events() > clog_before
                    || crate::trace::coverage_hit_count("net.fault.path_clog") > cov_before
                {
                    world.hit("chaos.grey_fault.path_clog");
                }
            }

            GreyFaultKind::NetCorruptByte => {
                if self.core.remotes.is_empty() {
                    return Ok(());
                }
                let start = host_idx % self.core.remotes.len();
                let Some(target) = (0..self.core.remotes.len()).find_map(|offset| {
                    let cand = &self.core.remotes[(start + offset) % self.core.remotes.len()];
                    let ok = !self.faults.partitioned_remotes.contains(cand)
                        && !self.faults.auth.is_host_revoked(cand)
                        && world.server(cand).is_some()
                        && host_is_connected(world, PRIMARY_CLIENT, cand);
                    ok.then(|| cand.clone())
                }) else {
                    return Ok(());
                };
                let target_pid = self
                    .core
                    .host_projects
                    .iter()
                    .find(|(h, _)| h == &target)
                    .map(|(_, p)| p.clone())
                    .unwrap();
                // Pre-flight probe ensures the stream is live and healthy before arming so
                // `net.corrupt_byte` never arms vacuously.
                if world
                    .client_call(
                        "card.list",
                        json!({ "project_id": target_pid, "limit": 1 }),
                        Some(&target_pid),
                    )
                    .is_err()
                {
                    return Ok(());
                }

                self.faults.last_conn_fault_ms = Some(world.now_ms());
                let events_before = world.stream_fault_policy().corrupt_byte_events();
                let cov_before = crate::trace::coverage_hit_count("net.fault.corrupt_byte");
                let offset = 6 + (u64::from(tag) % 10);
                world
                    .stream_fault_policy()
                    .arm_corrupt_byte(target.clone(), offset);
                let _ = self.check_chaos_err(
                    world.client_call(
                        "card.list",
                        json!({ "project_id": target_pid, "limit": 5 }),
                        Some(&target_pid),
                    ),
                    world,
                    ChaosErrCheck {
                        op: "grey_fault.corrupt_byte",
                        domain: ChaosOpDomain::StreamProbe,
                        client_id: Some(PRIMARY_CLIENT),
                        target_host: Some(&target),
                        extra: ChaosActiveFaults::transport(),
                    },
                )?;
                if world.stream_fault_policy().corrupt_byte_events() == events_before {
                    let _ = self.check_chaos_err(
                        world.client_call(
                            "card.list",
                            json!({ "project_id": target_pid, "limit": 5 }),
                            Some(&target_pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "grey_fault.corrupt_byte.fallback",
                            domain: ChaosOpDomain::StreamProbe,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&target),
                            extra: ChaosActiveFaults::transport(),
                        },
                    )?;
                }
                world.stream_fault_policy().heal_host(&target);
                self.faults.last_conn_fault_ms = Some(world.now_ms());

                if world.stream_fault_policy().corrupt_byte_events() > events_before
                    || crate::trace::coverage_hit_count("net.fault.corrupt_byte") > cov_before
                {
                    world.hit("chaos.grey_fault.corrupt_byte");
                }
            }

            GreyFaultKind::NetDuplicateFrame => {
                if self.core.remotes.is_empty() {
                    return Ok(());
                }
                let start = host_idx % self.core.remotes.len();
                let Some(target) = (0..self.core.remotes.len()).find_map(|offset| {
                    let cand = &self.core.remotes[(start + offset) % self.core.remotes.len()];
                    let ok = !self.faults.partitioned_remotes.contains(cand)
                        && !self.faults.auth.is_host_revoked(cand)
                        && world.server(cand).is_some()
                        && host_is_connected(world, PRIMARY_CLIENT, cand);
                    ok.then(|| cand.clone())
                }) else {
                    return Ok(());
                };
                let target_pid = self
                    .core
                    .host_projects
                    .iter()
                    .find(|(h, _)| h == &target)
                    .map(|(_, p)| p.clone())
                    .unwrap();
                // Pre-flight probe ensures the stream is live and healthy before arming so
                // `net.duplicate_frame` never arms vacuously.
                if world
                    .client_call(
                        "card.list",
                        json!({ "project_id": target_pid, "limit": 1 }),
                        Some(&target_pid),
                    )
                    .is_err()
                {
                    return Ok(());
                }

                self.faults.last_conn_fault_ms = Some(world.now_ms());
                let events_before = world.stream_fault_policy().duplicate_frame_events();
                let cov_before = crate::trace::coverage_hit_count("net.fault.duplicate_frame");
                world
                    .stream_fault_policy()
                    .arm_duplicate_frame(target.clone());
                let _ = self.check_chaos_err(
                    world.client_call(
                        "card.list",
                        json!({ "project_id": target_pid, "limit": 5 }),
                        Some(&target_pid),
                    ),
                    world,
                    ChaosErrCheck {
                        op: "grey_fault.duplicate_frame",
                        domain: ChaosOpDomain::StreamProbe,
                        client_id: Some(PRIMARY_CLIENT),
                        target_host: Some(&target),
                        extra: ChaosActiveFaults::transport(),
                    },
                )?;
                if world.stream_fault_policy().duplicate_frame_events() == events_before {
                    let _ = self.check_chaos_err(
                        world.client_call(
                            "card.list",
                            json!({ "project_id": target_pid, "limit": 5 }),
                            Some(&target_pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "grey_fault.duplicate_frame.fallback",
                            domain: ChaosOpDomain::StreamProbe,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&target),
                            extra: ChaosActiveFaults::transport(),
                        },
                    )?;
                }
                world.advance(Duration::from_millis(120))?;
                world.stream_fault_policy().heal_host(&target);
                self.faults.last_conn_fault_ms = Some(world.now_ms());

                if world.stream_fault_policy().duplicate_frame_events() > events_before
                    || crate::trace::coverage_hit_count("net.fault.duplicate_frame") > cov_before
                {
                    world.hit("chaos.grey_fault.duplicate_frame");
                }
            }
        }
        Ok(())
    }

    pub(super) fn repair_all_and_recover_auth(&mut self, world: &mut SimWorld) -> Result<()> {
        // 1. Repair links/stream/storage/failpoints/GitHub/Herdr/clock faults and ensure all
        //    servers/clients are running WITHOUT manually calling `reconnect` or
        //    `poll_remotes_once_async` yet!
        world.repair_all();
        for r in &self.core.remotes {
            let _ = world.set_desktop_api_override(r, None);
        }
        self.clear_grey_faults(world);
        self.faults.partitioned_remotes.clear();
        world.github.clear_injected_faults();
        for h in world.servers.values() {
            h.storage_faults.clear();
            h.failpoints.clear();
            h.clock.reset_adjustments();
            h.herdr.clear_injected_faults();
            h.herdr.set_offline(false);
        }
        for c in world.clients.values() {
            c.failpoints.clear();
        }
        let crashed_servers: Vec<String> = world
            .servers
            .iter()
            .filter(|(_, h)| h.server().is_none())
            .map(|(n, _)| n.clone())
            .collect();
        for name in crashed_servers {
            world.bounce_server(&name)?;
        }
        let crashed_clients: Vec<String> = world
            .clients
            .iter()
            .filter(|(_, h)| h.client().is_none())
            .map(|(n, _)| n.clone())
            .collect();
        for name in crashed_clients {
            world.bounce_client_named(&name)?;
        }

        // 2. Re-pair `auth_host` if still revoked so strict `Connected` + convergence checks run,
        //    and let `PRIMARY_CLIENT` naturally reconnect to healed remotes before sending final
        //    user-facing cleanup RPCs over real `MultiHostClient` (zero `server_call` bypasses).
        if let Some(auth_host) = self.faults.auth.revoked_host().map(str::to_owned) {
            self.oracle.check_auth_failed_zero_dials(world)?;
            let new_dev_id = pair_host_on_primary_client(world, &auth_host)?;
            self.faults.auth = AuthSessionState::Paired {
                host: auth_host,
                device_id: new_dev_id,
            };
            self.oracle.check_auth_failed_zero_dials(world)?;
            world.hit("chaos.auth_revoke_recover");
        }
        if !self.core.remotes.is_empty() {
            let remotes = &self.core.remotes;
            let _ = world.wait_until(2 * RPC_READ_TIMEOUT_MS, |w| {
                Ok(remotes
                    .iter()
                    .all(|r| host_is_connected(w, PRIMARY_CLIENT, r)))
            });
        }
        Ok(())
    }

    pub(super) fn restore_archived_project_before_quiesce(
        &mut self,
        world: &mut SimWorld,
    ) -> Result<()> {
        let ArchiveProjectState::Archived(ref info) = self.faults.archive else {
            return Ok(());
        };
        let srv_name = server_key(&info.host);
        let restore_params = json!({
            "host_id": info.host,
            "project_id": info.qualified_pid,
        });
        if world
            .client_call(
                "project.restore",
                restore_params.clone(),
                Some(&info.qualified_pid),
            )
            .is_err()
        {
            let arch_host = info.host.clone();
            let _ = world.wait_until(2 * RPC_READ_TIMEOUT_MS, |w| {
                Ok(host_is_connected(w, PRIMARY_CLIENT, &arch_host))
            });
            let _ =
                world.client_call("project.restore", restore_params, Some(&info.qualified_pid))?;
        }
        self.oracle.mark_project_restored(srv_name, &info.raw_pid);
        let snap = world.server(srv_name).unwrap().snapshot()?;
        ensure!(
            snap.cards.iter().any(|c| c.id == info.raw_card_id),
            "[{srv_name}] Secondary archive card {} vanished after pre-quiescence restore!",
            info.raw_card_id
        );
        if let Some(c) = snap.cards.iter().find(|c| c.id == info.raw_card_id) {
            self.oracle
                .record_committed_card(srv_name, &c.id, &c.project_id, c.revision);
        }
        if let Some(nid) = info.raw_note_id.as_deref() {
            ensure!(
                snap.notes.iter().any(|n| n.id == nid),
                "[{srv_name}] Secondary archive note {nid} vanished after pre-quiescence restore!"
            );
            if let Some(n) = snap.notes.iter().find(|n| n.id == nid) {
                self.oracle
                    .record_committed_note(srv_name, &n.id, &n.project_id, n.revision);
            }
        }
        world.hit("chaos.project_archive_restore");
        Ok(())
    }
}

fn pair_host_on_primary_client(world: &mut SimWorld, remote_host: &str) -> Result<String> {
    let client_fp = world.client_keypair(PRIMARY_CLIENT)?.fingerprint();

    // [B-ADMIN] Server-side host pairing invite creation.
    let invite = world.server_call(
        remote_host,
        "device.invite.create",
        json!({ "ttl_secs": 300 }),
    )?;
    let code = invite["code"]
        .as_str()
        .context("device.invite.create missing code")?
        .to_owned();
    let server_pubkey = invite["server_pubkey"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| world.servers[remote_host].server_pubkey());
    let host_owned = remote_host.to_owned();
    let addr = format!("{remote_host}:{SIM_PORT}");
    let _summary = world.client_run_on(PRIMARY_CLIENT, 30_000, move |client| async move {
        client
            .add_host_with_pairing_code_async(
                SavedHost {
                    id: host_owned.clone(),
                    name: host_owned,
                    transport: HostTransport::Tcp {
                        addr,
                        server_pubkey,
                        tailscale_auth: false,
                    },
                    ssh_target: None,
                    server_id: None,
                    enabled: true,
                    added_at: 0,
                },
                Some(code),
            )
            .await
    })?;

    // [B-ADMIN] Server-side host device list verification for paired fingerprint.
    let after = world.server_call(remote_host, "device.list", json!({}))?;
    let dev_id = after["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["pubkey_fingerprint"].as_str() == Some(client_fp.as_str()))
        .and_then(|d| d["id"].as_str().map(str::to_owned))
        .with_context(|| {
            format!(
                "No paired device matching client fingerprint {client_fp} found on {remote_host}"
            )
        })?;
    Ok(dev_id)
}
