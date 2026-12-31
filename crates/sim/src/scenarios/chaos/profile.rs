//! Deterministic Swarm-Testing profile configuration, typed fault/feature capability sets,
//! materialized [`ChaosStep`]/[`ChaosOp`] generator, and generic deterministic shrinker.

use super::WEB_CHAOS_THEMES;
use crate::prng::{Prng, Ratio};
use std::collections::BTreeMap;

const NUM_CHAOS_OP_KINDS: usize = 52;
/// Op kinds whose base weight is seed-randomized; later kinds are weighted deterministically so
/// adding a kind never shifts the profile RNG stream.
const RANDOMIZED_OP_KINDS: usize = 46;
const HOST_FREEZE_OP_KIND: usize = RANDOMIZED_OP_KINDS;
const PROMPT_SNIPPET_OP_KIND: usize = 47;
const WORKFLOW_QUEUE_TRIGGER_OP_KIND: usize = 48;
const AUTOPILOT_OP_KIND: usize = 49;
const API_OR_SCHEMA_UPGRADE_OP_KIND: usize = 50;
const GREY_FAULT_OP_KIND: usize = 51;

/// exact determinism for `(seed, ops)` replay and `chaos::shrink`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChaosSubProfile {
    DeliveryAndStorage,
    WorkflowAndSchedule,
    AuthMultiClientBlackhole,
    SessionsMentionReclaimClock,
    BundleGitHubPartition,
    FullMix,
    ContinuousSwarm,
}

impl ChaosSubProfile {
    pub const ALL: [ChaosSubProfile; 7] = [
        Self::DeliveryAndStorage,
        Self::WorkflowAndSchedule,
        Self::AuthMultiClientBlackhole,
        Self::SessionsMentionReclaimClock,
        Self::BundleGitHubPartition,
        Self::FullMix,
        Self::ContinuousSwarm,
    ];

    pub fn from_seed(seed: u64) -> Self {
        // 8/14 (~57.1%) ContinuousSwarm share so >= 50% of random seeds explore the full
        // per-seed Swarm distribution space while all 6 focused thematic sub-profiles remain
        // deterministically represented across sequential 12-seed batches (`0..12`) and seeds
        // `0`/`42` stay pinned to `DeliveryAndStorage`.
        match seed % 14 {
            0 => Self::DeliveryAndStorage,
            1 => Self::WorkflowAndSchedule,
            2 => Self::AuthMultiClientBlackhole,
            3 => Self::SessionsMentionReclaimClock,
            4 => Self::BundleGitHubPartition,
            5 => Self::FullMix,
            _ => Self::ContinuousSwarm,
        }
    }

    pub fn snake_name(self) -> &'static str {
        match self {
            Self::DeliveryAndStorage => "delivery_and_storage",
            Self::WorkflowAndSchedule => "workflow_and_schedule",
            Self::AuthMultiClientBlackhole => "auth_multi_client_blackhole",
            Self::SessionsMentionReclaimClock => "sessions_mention_reclaim_clock",
            Self::BundleGitHubPartition => "bundle_github_partition",
            Self::FullMix => "full_mix",
            Self::ContinuousSwarm => "continuous_swarm",
        }
    }
}

/// Client/server topology mode for a chaos seed.
/// Makes the invalid combination (`!desktop_local && framed_local_transport`) unrepresentable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopologyMode {
    DesktopLocal { framed_local_transport: bool },
    MobileRemoteOnly,
}

impl TopologyMode {
    pub fn is_desktop_local(self) -> bool {
        matches!(self, Self::DesktopLocal { .. })
    }

    pub fn uses_framed_local_transport(self) -> bool {
        matches!(
            self,
            Self::DesktopLocal {
                framed_local_transport: true
            }
        )
    }
}

/// Filesystem and SQLite durability mode for a chaos seed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DurabilityMode {
    Standard,
    Full,
}

/// Typed fault-injection capability enabled in a [`ChaosProfile`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum ChaosFault {
    Partitions = 1 << 0,
    Crashes = 1 << 1,
    ClientBounce = 1 << 2,
    Herdr = 1 << 3,
    GitHub = 1 << 4,
    Clock = 1 << 5,
    Stream = 1 << 6,
    HalfOpenBlackhole = 1 << 7,
    Auth = 1 << 8,
    Storage = 1 << 9,
    DualWriteFailpoints = 1 << 10,
}

/// Compact bitset of enabled [`ChaosFault`] injectors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FaultFlags(u32);

impl FaultFlags {
    pub const EMPTY: Self = Self(0);

    pub fn set_if(&mut self, fault: ChaosFault, enabled: bool) {
        if enabled {
            self.0 |= fault as u32;
        }
    }

    pub fn contains(self, fault: ChaosFault) -> bool {
        (self.0 & (fault as u32)) != 0
    }
}

/// Typed domain subsystem capability enabled in a [`ChaosProfile`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum ChaosFeature {
    Workflows = 1 << 0,
    ReclaimJumps = 1 << 1,
    EnvSync = 1 << 2,
    ColocateWorkflowAndGitHub = 1 << 3,
    MultiClient = 1 << 4,
    Schedules = 1 << 5,
    WorktreeDelivery = 1 << 6,
    ProjectArchive = 1 << 7,
    Sessions = 1 << 8,
    WorkflowHotUpdate = 1 << 9,
    ReviewPr = 1 << 10,
    Drafts = 1 << 11,
    Subscriptions = 1 << 12,
    BundleOps = 1 << 13,
}

/// Compact bitset of enabled [`ChaosFeature`] subsystems.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FeatureFlags(u32);

impl FeatureFlags {
    pub const EMPTY: Self = Self(0);

    pub fn set_if(&mut self, feature: ChaosFeature, enabled: bool) {
        if enabled {
            self.0 |= feature as u32;
        }
    }

    pub fn contains(self, feature: ChaosFeature) -> bool {
        (self.0 & (feature as u32)) != 0
    }
}

/// Per-seed Swarm-Testing profile randomizing topology, fault envelopes, and op weights.
#[derive(Clone, Debug)]
pub struct ChaosProfile {
    pub sub_profile: ChaosSubProfile,
    pub topology: TopologyMode,
    pub durability: DurabilityMode,
    pub remote_hosts: Vec<String>,
    pub host_clock_skew_ms: BTreeMap<String, i64>,
    pub min_latency_ms: u64,
    pub max_latency_ms: u64,
    /// Sampled round-trip WAN latency envelope (ms) for remote links in `ContinuousSwarm`.
    pub wan_rtt_min_ms: u64,
    pub wan_rtt_max_ms: u64,
    /// Asymmetric virtual read latency jitter (ms) applied on remote links under WAN envelopes.
    pub wan_asym_read_ms: u64,
    /// Exact rational link packet-loss probability (zero-float source of truth).
    pub base_fail_rate_ratio: Ratio,
    /// Burst/idle cadence transition probabilities (`Prng::chance` with `Ratio`, zero floats).
    pub idle_on_probability: Ratio,
    pub idle_off_probability: Ratio,
    /// Per-seed client `ReadCache` byte budget sampled via zero-float `Prng`.
    pub read_cache_budget_bytes: u64,
    /// Minimum virtual-time window (ms) a partitioned link remains partitioned before healing
    /// (TigerBeetle `vopr.zig`-style partition stability window).
    pub partition_stability_ms: u64,
    /// Minimum virtual-time window (ms) a healed link remains unpartitioned before re-partitioning.
    pub unpartition_stability_ms: u64,
    /// Per-seed `FaultAtlas`-style bounded concurrent fault budget so seeds stress the hardest
    /// survivable zone without staying idle or trivially killing all hosts simultaneously.
    pub max_concurrent_faults: usize,
    pub max_agents: usize,
    pub faults: FaultFlags,
    pub features: FeatureFlags,
    pub weights: [u32; NUM_CHAOS_OP_KINDS],
}

impl ChaosProfile {
    pub fn is_desktop_local(&self) -> bool {
        self.topology.is_desktop_local()
    }

    pub fn uses_framed_local_transport(&self) -> bool {
        self.topology.uses_framed_local_transport()
    }

    pub fn is_full_durability(&self) -> bool {
        self.durability == DurabilityMode::Full
    }

    pub fn has_fault(&self, fault: ChaosFault) -> bool {
        self.faults.contains(fault)
    }

    pub fn has_feature(&self, feature: ChaosFeature) -> bool {
        self.features.contains(feature)
    }

    pub fn has_base_fail_rate(&self) -> bool {
        self.base_fail_rate_ratio.numerator > 0
    }
}

impl ChaosProfile {
    /// Samples per-seed Swarm distribution parameters (`read_cache_budget_bytes`,
    /// `partition_stability_ms`, `unpartition_stability_ms`, `max_concurrent_faults`) using a
    /// dedicated zero-float `Prng` stream so existing profile/op streams remain orthogonal.
    fn sample_swarm_distribution(
        seed: u64,
        sub_profile: ChaosSubProfile,
        remote_count: usize,
    ) -> (u64, u64, u64, usize) {
        let mut prng = Prng::from_seed(seed ^ 0x5BA4_0D15_7B00_2026);
        let read_cache_budget_bytes = match prng.weighted_index(&[40, 35, 25]) {
            // Tight budget (4 KiB..=32 KiB) stresses LRU eviction under live chaos reads.
            0 => prng.range_inclusive(4 * 1024, 32 * 1024),
            // Medium budget (128 KiB..=2 MiB) models mobile/web cache envelopes.
            1 => prng.range_inclusive(128 * 1024, 2 * 1024 * 1024),
            // Generous budget (4 MiB..=20 MiB) models desktop cache envelopes.
            _ => prng.range_inclusive(4 * 1024 * 1024, 20 * 1024 * 1024),
        };
        let (partition_stability_ms, unpartition_stability_ms, max_concurrent_faults) =
            if sub_profile == ChaosSubProfile::ContinuousSwarm {
                let part_stab = prng.range_inclusive(300, 3_500);
                let unpart_stab = prng.range_inclusive(300, 3_000);
                let max_faults = prng.range_inclusive_usize(1, remote_count.clamp(1, 3));
                (part_stab, unpart_stab, max_faults)
            } else {
                let part_stab = prng.range_inclusive(200, 2_000);
                let unpart_stab = prng.range_inclusive(200, 1_800);
                let max_faults =
                    prng.range_inclusive_usize(2, remote_count.saturating_add(1).clamp(2, 4));
                (part_stab, unpart_stab, max_faults)
            };
        (
            read_cache_budget_bytes,
            partition_stability_ms,
            unpartition_stability_ms,
            max_concurrent_faults,
        )
    }

    /// Zero-float `Prng` + `Ratio` Continuous Swarm profile inspired by TigerBeetle's
    /// `options_swarm` + `request_idle_on/off_probability`.
    fn from_seed_continuous_swarm(seed: u64) -> Self {
        let mut prng = Prng::from_seed(seed ^ 0xC047_1400_5BA4_BEEF);

        let desktop_local = prng.chance(Ratio::percent(65));
        let remote_count = prng.range_inclusive_usize(1, 3);
        const ALL_REMOTES: [&str; 3] = ["remote-a", "remote-b", "remote-c"];
        let remote_hosts: Vec<String> = ALL_REMOTES[..remote_count]
            .iter()
            .map(|&h| h.to_owned())
            .collect();

        let mut host_clock_skew_ms = BTreeMap::new();
        for h in &remote_hosts {
            let skew = prng.range_inclusive(0, 30_000) as i64 - 15_000;
            host_clock_skew_ms.insert(h.clone(), skew);
        }

        // Piecewise WAN RTT envelope:
        // - LAN:         1..=50ms RTT
        // - WAN:        80..=2500ms RTT
        // - Extreme WAN: 3000..=15000ms RTT
        let (min_latency_ms, max_latency_ms, wan_rtt_min_ms, wan_rtt_max_ms, wan_asym_read_ms) =
            match prng.weighted_index(&[50, 35, 15]) {
                0 => {
                    let rtt_min = prng.range_inclusive(1, 20);
                    let rtt_max = prng.range_inclusive(rtt_min.max(4), 50);
                    let one_way_min = (rtt_min / 2).max(1);
                    let one_way_max = (rtt_max / 2).max(one_way_min);
                    (one_way_min, one_way_max, rtt_min, rtt_max, 0)
                }
                1 => {
                    let rtt_min = prng.range_inclusive(80, 600);
                    let rtt_max = prng.range_inclusive(rtt_min + 40, 2_500);
                    let asym_read = prng.range_inclusive(10, 45);
                    (2, 20, rtt_min, rtt_max, asym_read)
                }
                _ => {
                    let rtt_min = prng.range_inclusive(3_000, 6_000);
                    let rtt_max = prng.range_inclusive(rtt_min + 500, 15_000);
                    let asym_read = prng.range_inclusive(20, 80);
                    (2, 20, rtt_min, rtt_max, asym_read)
                }
            };

        let base_fail_rate_ratio = if prng.chance(Ratio::new(1, 3)) {
            Ratio::permille(prng.range_inclusive(5, 40))
        } else {
            Ratio::zero()
        };
        let max_agents = prng.range_inclusive_usize(1, 4);
        let full_durability = seed.is_multiple_of(8) || prng.chance(Ratio::percent(20));
        let framed_local_transport = desktop_local && prng.chance(Ratio::percent(50));

        // Independent fault and feature activation via exact `Ratio` probabilities.
        let enable_partitions = prng.chance(Ratio::percent(75));
        let enable_crashes = prng.chance(Ratio::percent(70));
        let enable_client_bounce = prng.chance(Ratio::percent(70));
        let enable_herdr_faults = prng.chance(Ratio::percent(65));
        let enable_github_faults = prng.chance(Ratio::percent(55));
        let enable_clock_faults = prng.chance(Ratio::percent(55));
        let enable_stream_faults = prng.chance(Ratio::percent(65));
        let enable_half_open_blackhole = prng.chance(Ratio::percent(50));
        let enable_auth_faults = prng.chance(Ratio::percent(65));
        let enable_storage_faults = prng.chance(Ratio::percent(75));
        let enable_dual_write_failpoints = prng.chance(Ratio::percent(70));

        let enable_workflows = prng.chance(Ratio::percent(75));
        let enable_reclaim_jumps = prng.chance(Ratio::percent(55));
        let enable_env_sync = desktop_local && prng.chance(Ratio::percent(70));
        let enable_multi_client = prng.chance(Ratio::percent(55));
        let enable_schedules = prng.chance(Ratio::percent(70));
        let enable_worktree_delivery = enable_workflows && prng.chance(Ratio::percent(45));
        let enable_project_archive = prng.chance(Ratio::percent(65));
        let enable_sessions = prng.chance(Ratio::percent(60));
        let enable_workflow_hot_update = enable_workflows && prng.chance(Ratio::percent(50));
        let enable_review_pr = !enable_worktree_delivery && prng.chance(Ratio::percent(55));
        let colocate_workflow_and_github = enable_review_pr || prng.chance(Ratio::percent(50));
        let enable_drafts = prng.chance(Ratio::percent(60));
        let enable_subscriptions = prng.chance(Ratio::percent(55));
        let enable_bundle_ops = prng.chance(Ratio::percent(45));

        // Burst/idle virtual-time cadence probabilities (exact `Ratio`).
        let idle_on_probability = Ratio::percent(prng.range_inclusive(4, 10));
        let idle_off_probability = Ratio::percent(prng.range_inclusive(55, 80));

        let mut weights = [0u32; NUM_CHAOS_OP_KINDS];
        for w in &mut weights[..RANDOMIZED_OP_KINDS] {
            *w = prng.range_inclusive(1, 4) as u32;
        }
        weights[44] = prng.range_inclusive(42, 52) as u32;
        if enable_partitions {
            weights[19] += 5;
        }
        if enable_client_bounce {
            weights[21] += 4;
        }
        if enable_schedules {
            weights[26] += 6;
        }
        if enable_auth_faults {
            weights[28] += 8;
        }
        if enable_project_archive {
            weights[29] += 5;
        }
        if enable_stream_faults {
            weights[24] += 10;
        }
        if enable_half_open_blackhole {
            weights[31] += 4;
        }
        weights[HOST_FREEZE_OP_KIND] = if enable_partitions || enable_crashes {
            prng.range_inclusive(1, 3) as u32
        } else {
            0
        };
        // Deterministic weights for appended capability ops (zero PRNG consumption -> zero RNG shift).
        weights[PROMPT_SNIPPET_OP_KIND] = 4;
        weights[WORKFLOW_QUEUE_TRIGGER_OP_KIND] = if enable_workflows { 4 } else { 0 };
        weights[AUTOPILOT_OP_KIND] = 4;
        weights[API_OR_SCHEMA_UPGRADE_OP_KIND] = 3;
        weights[GREY_FAULT_OP_KIND] = 18;

        if !enable_env_sync {
            weights[10] = 0;
        }
        if !enable_workflows {
            weights[11] = 0;
            weights[12] = 0;
            weights[13] = 0;
            weights[14] = 0;
        }
        if !enable_github_faults {
            weights[17] = 0;
            weights[43] = 0;
        }
        if !enable_herdr_faults {
            weights[18] = 0;
        }
        if !enable_partitions {
            weights[19] = 0;
        }
        if !enable_crashes {
            weights[20] = 0;
        }
        if !enable_client_bounce {
            weights[21] = 0;
        }
        if !enable_clock_faults {
            weights[23] = 0;
        }
        if !enable_stream_faults {
            weights[24] = 0;
        }
        if !enable_multi_client {
            weights[25] = 0;
        }
        if !enable_schedules {
            weights[26] = 0;
        }
        if !enable_worktree_delivery {
            weights[27] = 0;
        }
        if !enable_auth_faults {
            weights[28] = 0;
        }
        if !enable_project_archive {
            weights[29] = 0;
        }
        if !enable_storage_faults {
            weights[30] = 0;
        }
        if !enable_half_open_blackhole {
            weights[31] = 0;
        }
        if !enable_sessions {
            weights[32] = 0;
        }
        if !enable_workflow_hot_update {
            weights[33] = 0;
        }
        if !enable_review_pr {
            weights[34] = 0;
        }
        if !enable_drafts {
            weights[35] = 0;
        }
        if !enable_subscriptions {
            weights[36] = 0;
        }
        if !enable_bundle_ops {
            weights[37] = 0;
        }
        if !enable_dual_write_failpoints {
            weights[38] = 0;
        }

        let topology = if desktop_local {
            TopologyMode::DesktopLocal {
                framed_local_transport,
            }
        } else {
            TopologyMode::MobileRemoteOnly
        };
        let durability = if full_durability {
            DurabilityMode::Full
        } else {
            DurabilityMode::Standard
        };
        let mut faults = FaultFlags::EMPTY;
        faults.set_if(ChaosFault::Partitions, enable_partitions);
        faults.set_if(ChaosFault::Crashes, enable_crashes);
        faults.set_if(ChaosFault::ClientBounce, enable_client_bounce);
        faults.set_if(ChaosFault::Herdr, enable_herdr_faults);
        faults.set_if(ChaosFault::GitHub, enable_github_faults);
        faults.set_if(ChaosFault::Clock, enable_clock_faults);
        faults.set_if(ChaosFault::Stream, enable_stream_faults);
        faults.set_if(ChaosFault::HalfOpenBlackhole, enable_half_open_blackhole);
        faults.set_if(ChaosFault::Auth, enable_auth_faults);
        faults.set_if(ChaosFault::Storage, enable_storage_faults);
        faults.set_if(
            ChaosFault::DualWriteFailpoints,
            enable_dual_write_failpoints,
        );
        let mut features = FeatureFlags::EMPTY;
        features.set_if(ChaosFeature::Workflows, enable_workflows);
        features.set_if(ChaosFeature::ReclaimJumps, enable_reclaim_jumps);
        features.set_if(ChaosFeature::EnvSync, enable_env_sync);
        features.set_if(
            ChaosFeature::ColocateWorkflowAndGitHub,
            colocate_workflow_and_github,
        );
        features.set_if(ChaosFeature::MultiClient, enable_multi_client);
        features.set_if(ChaosFeature::Schedules, enable_schedules);
        features.set_if(ChaosFeature::WorktreeDelivery, enable_worktree_delivery);
        features.set_if(ChaosFeature::ProjectArchive, enable_project_archive);
        features.set_if(ChaosFeature::Sessions, enable_sessions);
        features.set_if(ChaosFeature::WorkflowHotUpdate, enable_workflow_hot_update);
        features.set_if(ChaosFeature::ReviewPr, enable_review_pr);
        features.set_if(ChaosFeature::Drafts, enable_drafts);
        features.set_if(ChaosFeature::Subscriptions, enable_subscriptions);
        features.set_if(ChaosFeature::BundleOps, enable_bundle_ops);

        let (
            read_cache_budget_bytes,
            partition_stability_ms,
            unpartition_stability_ms,
            max_concurrent_faults,
        ) = Self::sample_swarm_distribution(
            seed,
            ChaosSubProfile::ContinuousSwarm,
            remote_hosts.len(),
        );

        Self {
            sub_profile: ChaosSubProfile::ContinuousSwarm,
            topology,
            durability,
            remote_hosts,
            host_clock_skew_ms,
            min_latency_ms,
            max_latency_ms,
            wan_rtt_min_ms,
            wan_rtt_max_ms,
            wan_asym_read_ms,
            base_fail_rate_ratio,
            idle_on_probability,
            idle_off_probability,
            read_cache_budget_bytes,
            partition_stability_ms,
            unpartition_stability_ms,
            max_concurrent_faults,
            max_agents,
            faults,
            features,
            weights,
        }
    }

    pub fn from_seed(seed: u64) -> Self {
        let sub_profile = ChaosSubProfile::from_seed(seed);
        if sub_profile == ChaosSubProfile::ContinuousSwarm {
            return Self::from_seed_continuous_swarm(seed);
        }
        let mut prng = Prng::from_seed(seed ^ 0xA5A5_5A5A_C0DE_CAFE);

        let desktop_local = match sub_profile {
            ChaosSubProfile::AuthMultiClientBlackhole => prng.chance(Ratio::percent(70)),
            ChaosSubProfile::SessionsMentionReclaimClock => prng.chance(Ratio::percent(75)),
            ChaosSubProfile::BundleGitHubPartition => prng.chance(Ratio::percent(75)),
            _ => prng.chance(Ratio::percent(65)),
        };
        let two_remotes = match sub_profile {
            ChaosSubProfile::AuthMultiClientBlackhole | ChaosSubProfile::BundleGitHubPartition => {
                true
            }
            _ => !desktop_local || prng.chance(Ratio::percent(80)),
        };
        let remote_hosts: Vec<String> = if two_remotes {
            vec!["remote-a".into(), "remote-b".into()]
        } else {
            vec!["remote-a".into()]
        };
        let mut host_clock_skew_ms = BTreeMap::new();
        for h in &remote_hosts {
            let skew = prng.range_inclusive(0, 30_000) as i64 - 15_000;
            host_clock_skew_ms.insert(h.clone(), skew);
        }
        let min_latency_ms = prng.range_inclusive(1, 10);
        let max_latency_ms = min_latency_ms + prng.range_inclusive(10, 40);
        let base_fail_rate_ratio = match sub_profile {
            ChaosSubProfile::DeliveryAndStorage => Ratio::zero(),
            _ if prng.chance(Ratio::new(1, 4)) => Ratio::permille(prng.range_inclusive(10, 40)),
            _ => Ratio::zero(),
        };
        let max_agents = match sub_profile {
            ChaosSubProfile::WorkflowAndSchedule => prng.range_inclusive(1, 2) as usize,
            ChaosSubProfile::DeliveryAndStorage => prng.range_inclusive(2, 4) as usize,
            _ => prng.range_inclusive(1, 4) as usize,
        };

        // Deterministic full-durability slice (`FsDurability::Full` + `PRAGMA synchronous = FULL`)
        // on 1/8th of seeds so CI stays fast while verifying real fsync paths under chaos.
        let full_durability = seed.is_multiple_of(8);

        // Exercise framed local transport (`AppServer::serve_local_stream` over `turmoil::net`)
        // deterministically on half of desktop sub-profiles while preserving in-process coverage
        // on the other half.
        let framed_local_transport = desktop_local
            && matches!(
                sub_profile,
                ChaosSubProfile::AuthMultiClientBlackhole
                    | ChaosSubProfile::WorkflowAndSchedule
                    | ChaosSubProfile::FullMix
            );

        // Enable per-instance dual-write crash failpoints on focused fault & full-mix sub-profiles.
        let enable_dual_write_failpoints = matches!(
            sub_profile,
            ChaosSubProfile::DeliveryAndStorage
                | ChaosSubProfile::SessionsMentionReclaimClock
                | ChaosSubProfile::BundleGitHubPartition
                | ChaosSubProfile::AuthMultiClientBlackhole
                | ChaosSubProfile::FullMix
        );

        let (
            enable_partitions,
            enable_crashes,
            enable_client_bounce,
            enable_herdr_faults,
            enable_github_faults,
            enable_workflows,
            enable_reclaim_jumps,
            enable_env_sync,
            enable_clock_faults,
            colocate_workflow_and_github,
            enable_stream_faults,
            enable_half_open_blackhole,
            enable_multi_client,
            enable_schedules,
            enable_worktree_delivery,
            enable_auth_faults,
            enable_project_archive,
            enable_storage_faults,
            enable_sessions,
            enable_workflow_hot_update,
            enable_review_pr,
            enable_drafts,
            enable_subscriptions,
            enable_bundle_ops,
        ) = match sub_profile {
            ChaosSubProfile::DeliveryAndStorage => (
                false,                           // partitions off so delivery batches progress cleanly
                true,                            // server crash/bounce
                prng.chance(Ratio::percent(30)), // occasional client bounce
                prng.chance(Ratio::percent(45)), // herdr faults
                false,                           // github faults off
                true,                            // workflows ON
                false,                           // reclaim jumps off
                desktop_local && prng.chance(Ratio::percent(35)),
                false,                           // clock faults off
                false,                           // colocate off
                false,                           // stream faults off
                false,                           // blackhole off
                false,                           // single client
                false,                           // schedules off
                true,                            // worktree + uses: deliver ON
                false,                           // auth faults off
                prng.chance(Ratio::percent(30)), // archive/restore
                true,                            // storage Busy/IoError ON
                prng.chance(Ratio::percent(30)), // sessions
                prng.chance(Ratio::percent(35)), // workflow hot-update
                false,                           // review/PR off (deliver owns worktree merge)
                prng.chance(Ratio::percent(35)), // drafts
                false,                           // subscriptions off
                false,                           // bundle ops off
            ),
            ChaosSubProfile::WorkflowAndSchedule => (
                prng.chance(Ratio::percent(40)), // light partitions
                true,                            // crashes
                prng.chance(Ratio::percent(35)), // client bounce
                true,                            // herdr faults
                prng.chance(Ratio::percent(35)), // github faults
                true,                            // workflows ON
                true,                            // time jumps for cron ticks
                desktop_local && prng.chance(Ratio::percent(45)),
                prng.chance(Ratio::percent(40)), // clock faults
                prng.chance(Ratio::percent(50)), // colocate
                false,                           // stream faults off
                false,                           // blackhole off
                prng.chance(Ratio::percent(30)), // multi-client
                true,                            // cron schedules ON
                prng.chance(Ratio::percent(50)), // sometimes delivery workflow
                false,                           // auth faults off
                prng.chance(Ratio::percent(30)), // archive
                prng.chance(Ratio::percent(60)), // storage faults
                prng.chance(Ratio::percent(40)), // sessions
                true,                            // workflow.apply hot-updates ON
                false,                           // review/PR off
                prng.chance(Ratio::percent(30)), // drafts
                prng.chance(Ratio::percent(50)), // subscriptions
                false,                           // bundle ops off
            ),
            ChaosSubProfile::AuthMultiClientBlackhole => (
                true,                            // partitions ON
                prng.chance(Ratio::percent(55)), // crashes
                true,                            // client bounce ON
                prng.chance(Ratio::percent(30)), // light herdr faults
                prng.chance(Ratio::percent(35)), // light github
                prng.chance(Ratio::percent(35)), // light workflows
                false,                           // reclaim jumps off
                desktop_local,                   // env sync ON when desktop
                prng.chance(Ratio::percent(40)), // clock faults
                false,                           // colocate
                true,                            // stream faults ON
                true,                            // >keepalive half-open blackhole ON
                true,                            // 2-client concurrent races ON
                false,                           // schedules off
                false,                           // worktree delivery off
                true,                            // device.revoke + re-pair ON
                prng.chance(Ratio::percent(35)), // archive
                prng.chance(Ratio::percent(40)), // storage faults
                false,                           // sessions off
                false,                           // workflow hot-update off
                false,                           // review/PR off
                prng.chance(Ratio::percent(50)), // drafts under multi-client
                false,                           // subscriptions off
                false,                           // bundle ops off
            ),
            ChaosSubProfile::SessionsMentionReclaimClock => (
                prng.chance(Ratio::percent(45)), // partitions
                true,                            // server crash/bounce
                prng.chance(Ratio::percent(45)), // client bounce
                true,                            // herdr faults ON
                prng.chance(Ratio::percent(35)), // github
                prng.chance(Ratio::percent(55)), // workflows
                true,                            // 65..95s reclaim jumps ON
                desktop_local,                   // env sync ON (exercises clock jumps + LWW!)
                true,                            // NTP clock jumps/drift ON
                false,                           // colocate
                prng.chance(Ratio::percent(40)), // stream faults
                false,                           // blackhole off
                prng.chance(Ratio::percent(40)), // multi-client
                false,                           // schedules off
                false,                           // delivery off
                false,                           // auth off
                prng.chance(Ratio::percent(30)), // archive
                prng.chance(Ratio::percent(55)), // storage faults
                true,                            // agent.open/@mention/adopt/reply/interrupt/end ON
                false,                           // workflow hot-update off
                false,                           // review/PR off
                prng.chance(Ratio::percent(40)), // drafts
                prng.chance(Ratio::percent(40)), // subscriptions
                false,                           // bundle ops off
            ),
            ChaosSubProfile::BundleGitHubPartition => (
                true,                            // network partitions ON
                prng.chance(Ratio::percent(55)), // crashes
                prng.chance(Ratio::percent(45)), // client bounce
                prng.chance(Ratio::percent(35)), // light herdr
                true,                            // GitHub sync + faults ON
                false, // avoid conflicting auto-delivery workflow on review cards
                false, // reclaim jumps off
                desktop_local && prng.chance(Ratio::percent(65)),
                prng.chance(Ratio::percent(35)), // clock faults
                true, // co-locate GitHub + SimGitRepo on remote-a for github.pr.*
                prng.chance(Ratio::percent(45)), // stream faults
                false, // blackhole off
                prng.chance(Ratio::percent(45)), // multi-client
                false, // schedules off
                false, // delivery off (review.merge / github.pr.* owns worktrees)
                false, // auth off
                true, // project.archive/restore ON
                prng.chance(Ratio::percent(45)), // storage faults
                false, // sessions off
                false, // hot-update off
                true, // review.* + github.pr.* ON
                true, // draft.* ON
                true, // subscription.* ON
                true, // project.export / project.import ON
            ),
            ChaosSubProfile::FullMix | ChaosSubProfile::ContinuousSwarm => {
                let wf = prng.chance(Ratio::percent(90));
                let deliv = wf && prng.chance(Ratio::percent(60));
                let rev_pr = !deliv && prng.chance(Ratio::percent(75));
                (
                    prng.chance(Ratio::percent(85)), // partitions
                    prng.chance(Ratio::percent(85)), // crashes
                    prng.chance(Ratio::percent(80)), // client bounce
                    prng.chance(Ratio::percent(85)), // herdr faults
                    prng.chance(Ratio::percent(85)), // github faults
                    wf,                              // workflows
                    prng.chance(Ratio::percent(75)), // reclaim jumps
                    desktop_local && prng.chance(Ratio::percent(90)),
                    prng.chance(Ratio::percent(80)), // clock faults
                    rev_pr || prng.chance(Ratio::percent(60)),
                    prng.chance(Ratio::percent(80)), // stream faults
                    prng.chance(Ratio::percent(65)), // half-open blackhole
                    prng.chance(Ratio::percent(65)), // multi-client
                    prng.chance(Ratio::percent(65)), // schedules
                    deliv,                           // worktree delivery
                    prng.chance(Ratio::percent(60)), // auth faults
                    prng.chance(Ratio::percent(65)), // project archive
                    prng.chance(Ratio::percent(85)), // storage faults
                    prng.chance(Ratio::percent(75)), // sessions
                    wf && prng.chance(Ratio::percent(65)),
                    rev_pr,                          // review/PR
                    prng.chance(Ratio::percent(75)), // drafts
                    prng.chance(Ratio::percent(75)), // subscriptions
                    prng.chance(Ratio::percent(65)), // bundle ops
                )
            }
        };

        // Explicit burst/idle virtual-time cadence (`idle_on_probability > 0`) across all sub-profiles.
        let idle_on_probability = Ratio::percent(prng.range_inclusive(2, 5));
        let idle_off_probability = Ratio::percent(prng.range_inclusive(70, 90));

        let mut weights = [0u32; NUM_CHAOS_OP_KINDS];
        for w in &mut weights[..RANDOMIZED_OP_KINDS] {
            *w = prng.range_inclusive(1, 3) as u32;
        }

        // Apply focused sub-profile weight boosts.
        match sub_profile {
            ChaosSubProfile::DeliveryAndStorage => {
                weights[0] += 6; // CreateCard
                weights[1] += 2; // UpdateCard
                weights[11] += 10; // StartWorkflow
                weights[12] += 6; // DecideWorkflow (approve precheck script_gate)
                weights[13] = 1; // StopWorkflow (keep rare so runs reach ship!)
                weights[14] += 12; // ReportExecution (biased completed)
                weights[20] += 8; // CrashAndBounceServer
                weights[45] += 2; // RemoteHostReboot
                weights[22] += 3; // AdvanceTime
                weights[27] += 14; // WorktreeDeliveryOp (deliver + @merger + conflicts)
                weights[30] += 10; // StorageFault (Busy/IoError)
                weights[38] += 4; // DualWriteFailpoint
                weights[39] = 1; // ResolveReopenCard rare in delivery profile
                weights[3] = 1; // ArchiveCard rare
            }
            ChaosSubProfile::WorkflowAndSchedule => {
                weights[0] += 4; // CreateCard
                weights[2] += 6; // MoveCard
                weights[3] += 4; // ArchiveCard
                weights[11] += 8; // StartWorkflow
                weights[12] += 6; // DecideWorkflow
                weights[13] += 4; // StopWorkflow
                weights[14] += 8; // ReportExecution
                weights[18] += 5; // HerdrFault
                weights[20] += 5; // CrashAndBounceServer
                weights[22] += 8; // AdvanceTime (cron boundaries)
                weights[26] += 12; // ScheduleOp
                weights[27] += 6; // WorktreeDeliveryOp (when enabled)
                weights[30] += 4; // StorageFault
                weights[33] += 8; // WorkflowHotUpdate (workflow.apply)
                weights[39] += 2; // ResolveReopenCard
                weights[43] += 5; // GitHubPollingOp (when github faults enabled)
                weights[44] += 10; // BotChaos (Bots/Chat/ACP/MCP/PendingActions)
                weights[45] += 2; // RemoteHostReboot
            }
            ChaosSubProfile::AuthMultiClientBlackhole => {
                weights[0] += 4; // CreateCard
                weights[1] += 4; // UpdateCard
                weights[2] += 3; // MoveCard (ranked + stage)
                weights[4] += 3; // AddComment
                weights[10] += 4; // SaveGlobalEnv
                weights[19] += 8; // NetworkFault (partitions/oneway/hold/loss)
                weights[21] += 6; // BounceClient
                weights[24] += 10; // StreamFault (chunk/rst/eof/stall)
                weights[25] += 10; // MultiClientRace
                weights[28] += 10; // AuthRevokeRecover (invite/pair/revoke/re-pair)
                weights[31] += 8; // HalfOpenBlackhole (>keepalive)
                weights[46] += 6; // HostFreeze (SIGSTOP/SIGCONT)
                weights[38] += 4; // DualWriteFailpoint (FP#1/FP#5)
                weights[39] += 4; // ResolveReopenCard
            }
            ChaosSubProfile::SessionsMentionReclaimClock => {
                weights[0] += 4; // CreateCard
                weights[2] += 3; // MoveCard (ranked + stage)
                weights[4] += 4; // AddComment
                weights[8] += 4; // CreateShellTerminal
                weights[9] += 4; // EndShellTerminal
                weights[10] += 5; // SaveGlobalEnv (tests LWW under NTP jumps!)
                weights[15] += 8; // ViewerPresence
                weights[18] += 10; // HerdrFault (PTY crash/lose/overflow)
                weights[20] += 5; // CrashAndBounceServer
                weights[22] += 8; // AdvanceTime (65..95s reclaim jumps)
                weights[23] += 10; // ClockFault (forward/backward NTP steps & drift)
                weights[30] += 4; // StorageFault
                weights[32] += 14; // AgentSessionOp (agent.open/@mention/reply/interrupt/end/adopt)
                weights[38] += 5; // DualWriteFailpoint (FP#1/FP#2)
                weights[39] += 3; // ResolveReopenCard
                weights[44] += 6; // BotChaos (Bots/Chat/ACP/MCP/PendingActions)
                weights[45] += 2; // RemoteHostReboot
            }
            ChaosSubProfile::BundleGitHubPartition => {
                weights[0] += 4; // CreateCard
                weights[1] += 3; // UpdateCard
                weights[2] += 3; // MoveCard (ranked + stage)
                weights[4] += 4; // AddComment (drives subscription deliveries)
                weights[17] += 10; // GitHubUpsertAndSync
                weights[19] += 8; // NetworkFault (partitions)
                weights[29] += 7; // ProjectArchiveRestore
                weights[34] += 12; // ReviewAndPrOp (review.* + github.pr.*)
                weights[35] += 8; // DraftOp (draft.*)
                weights[36] += 8; // SubscriptionOp (subscription.* + event.list)
                weights[37] += 8; // ProjectBundleOp (project.export / project.import)
                weights[46] += 6; // HostFreeze (SIGSTOP/SIGCONT)
                weights[38] += 4; // DualWriteFailpoint (FP#3/FP#5)
                weights[39] += 3; // ResolveReopenCard
                weights[44] += 2; // BotChaos
                weights[45] += 2; // RemoteHostReboot
                weights[42] += 6; // AppFocus
                weights[43] += 12; // GitHubPollingOp (close unmerged PR / 403 / 429 / PR notif)
            }
            ChaosSubProfile::FullMix | ChaosSubProfile::ContinuousSwarm => {
                weights[0] += 3; // CreateCard
                weights[1] += 3; // UpdateCard
                weights[2] += 3; // MoveCard (ranked + stage)
                weights[3] += 2; // ArchiveCard
                weights[4] += 2; // AddComment
                weights[11] += 3; // StartWorkflow
                weights[14] += 3; // ReportExecution
                weights[17] += 2; // GitHubUpsertAndSync
                weights[19] += 3; // NetworkFault
                weights[20] += 3; // CrashAndBounceServer
                weights[24] += 4; // StreamFault
                weights[25] += 3; // MultiClientRace
                weights[26] += 3; // ScheduleOp
                weights[27] += 4; // WorktreeDeliveryOp
                weights[28] += 3; // AuthRevokeRecover
                weights[29] += 3; // ProjectArchiveRestore
                weights[30] += 3; // StorageFault
                weights[31] += 3; // HalfOpenBlackhole
                weights[46] += 3; // HostFreeze (SIGSTOP/SIGCONT)
                weights[32] += 3; // AgentSessionOp
                weights[33] += 2; // WorkflowHotUpdate
                weights[34] += 3; // ReviewAndPrOp
                weights[35] += 2; // DraftOp
                weights[36] += 2; // SubscriptionOp
                weights[37] += 2; // ProjectBundleOp
                weights[38] += 3; // DualWriteFailpoint
                weights[39] += 3; // ResolveReopenCard
                weights[42] += 3; // AppFocus
                weights[43] += 6; // GitHubPollingOp
                weights[44] += 12; // BotChaos (Bots/Chat/ACP/MCP/PendingActions)
                weights[45] += 2; // RemoteHostReboot
            }
        }

        // Ensure Bots/Chat/ACP/MCP/Channels/Worktree observation are exercised reliably across every swarm profile.
        weights[44] += 18;
        if enable_stream_faults {
            weights[24] += 10;
        }
        if enable_half_open_blackhole {
            weights[31] += 4;
        }

        // Deterministic weights for appended capability ops (zero RNG consumption -> zero RNG shift).
        weights[PROMPT_SNIPPET_OP_KIND] = 4;
        weights[WORKFLOW_QUEUE_TRIGGER_OP_KIND] = if enable_workflows { 4 } else { 0 };
        weights[AUTOPILOT_OP_KIND] = 4;
        weights[API_OR_SCHEMA_UPGRADE_OP_KIND] = 4;
        weights[GREY_FAULT_OP_KIND] = 14;

        // Zero out weights for disabled subsystems so op selection never wastes steps.
        if !enable_env_sync {
            weights[10] = 0;
        }
        if !enable_workflows {
            weights[11] = 0;
            weights[12] = 0;
            weights[13] = 0;
            weights[14] = 0;
        }
        if !enable_github_faults {
            weights[17] = 0;
            weights[43] = 0;
        }
        if !enable_herdr_faults {
            weights[18] = 0;
        }
        if !enable_partitions {
            weights[19] = 0;
            weights[46] = 0;
        }
        if !enable_crashes {
            weights[20] = 0;
        }
        if !enable_client_bounce {
            weights[21] = 0;
        }
        if !enable_clock_faults {
            weights[23] = 0;
        }
        if !enable_stream_faults {
            weights[24] = 0;
        }
        if !enable_multi_client {
            weights[25] = 0;
        }
        if !enable_schedules {
            weights[26] = 0;
        }
        if !enable_worktree_delivery {
            weights[27] = 0;
        }
        if !enable_auth_faults {
            weights[28] = 0;
        }
        if !enable_project_archive {
            weights[29] = 0;
        }
        if !enable_storage_faults {
            weights[30] = 0;
        }
        if !enable_half_open_blackhole {
            weights[31] = 0;
        }
        if !enable_sessions {
            weights[32] = 0;
        }
        if !enable_workflow_hot_update {
            weights[33] = 0;
        }
        if !enable_review_pr {
            weights[34] = 0;
        }
        if !enable_drafts {
            weights[35] = 0;
        }
        if !enable_subscriptions {
            weights[36] = 0;
        }
        if !enable_bundle_ops {
            weights[37] = 0;
        }
        if !enable_dual_write_failpoints {
            weights[38] = 0;
        }

        let topology = if desktop_local {
            TopologyMode::DesktopLocal {
                framed_local_transport,
            }
        } else {
            TopologyMode::MobileRemoteOnly
        };
        let durability = if full_durability {
            DurabilityMode::Full
        } else {
            DurabilityMode::Standard
        };
        let mut faults = FaultFlags::EMPTY;
        faults.set_if(ChaosFault::Partitions, enable_partitions);
        faults.set_if(ChaosFault::Crashes, enable_crashes);
        faults.set_if(ChaosFault::ClientBounce, enable_client_bounce);
        faults.set_if(ChaosFault::Herdr, enable_herdr_faults);
        faults.set_if(ChaosFault::GitHub, enable_github_faults);
        faults.set_if(ChaosFault::Clock, enable_clock_faults);
        faults.set_if(ChaosFault::Stream, enable_stream_faults);
        faults.set_if(ChaosFault::HalfOpenBlackhole, enable_half_open_blackhole);
        faults.set_if(ChaosFault::Auth, enable_auth_faults);
        faults.set_if(ChaosFault::Storage, enable_storage_faults);
        faults.set_if(
            ChaosFault::DualWriteFailpoints,
            enable_dual_write_failpoints,
        );
        let mut features = FeatureFlags::EMPTY;
        features.set_if(ChaosFeature::Workflows, enable_workflows);
        features.set_if(ChaosFeature::ReclaimJumps, enable_reclaim_jumps);
        features.set_if(ChaosFeature::EnvSync, enable_env_sync);
        features.set_if(
            ChaosFeature::ColocateWorkflowAndGitHub,
            colocate_workflow_and_github,
        );
        features.set_if(ChaosFeature::MultiClient, enable_multi_client);
        features.set_if(ChaosFeature::Schedules, enable_schedules);
        features.set_if(ChaosFeature::WorktreeDelivery, enable_worktree_delivery);
        features.set_if(ChaosFeature::ProjectArchive, enable_project_archive);
        features.set_if(ChaosFeature::Sessions, enable_sessions);
        features.set_if(ChaosFeature::WorkflowHotUpdate, enable_workflow_hot_update);
        features.set_if(ChaosFeature::ReviewPr, enable_review_pr);
        features.set_if(ChaosFeature::Drafts, enable_drafts);
        features.set_if(ChaosFeature::Subscriptions, enable_subscriptions);
        features.set_if(ChaosFeature::BundleOps, enable_bundle_ops);

        let (
            read_cache_budget_bytes,
            partition_stability_ms,
            unpartition_stability_ms,
            max_concurrent_faults,
        ) = Self::sample_swarm_distribution(seed, sub_profile, remote_hosts.len());

        Self {
            sub_profile,
            topology,
            durability,
            remote_hosts,
            host_clock_skew_ms,
            min_latency_ms,
            max_latency_ms,
            wan_rtt_min_ms: min_latency_ms.saturating_mul(2),
            wan_rtt_max_ms: max_latency_ms.saturating_mul(2),
            wan_asym_read_ms: 0,
            base_fail_rate_ratio,
            idle_on_probability,
            idle_off_probability,
            read_cache_budget_bytes,
            partition_stability_ms,
            unpartition_stability_ms,
            max_concurrent_faults,
            max_agents,
            faults,
            features,
            weights,
        }
    }

    pub fn hosts(&self) -> Vec<String> {
        let mut hosts = Vec::new();
        if self.is_desktop_local() {
            hosts.push("local".into());
        }
        hosts.extend(self.remote_hosts.iter().cloned());
        hosts
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]

pub struct ChaosStep {
    pub(super) backend: ChaosOp,
    pub(super) editor: Option<EditorInteraction>,
    pub(super) output: Option<(bool, u32)>,
    pub(super) reply: Option<u32>,
    pub(super) web: Option<WebChaosOp>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum EditorInteraction {
    EditAt(u32),
    SwitchWithPendingRead,
    Download(u32),
}

/// Typed Phase 3/7 grey-failure variant exercised during randomized Chaos DST.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GreyFaultKind {
    StorageFsyncError,
    StorageReadError,
    StorageTornWalTail,
    StorageSilentPageBitFlip,
    CellularBandwidthCap,
    TransientPathClog,
    NetCorruptByte,
    NetDuplicateFrame,
}

/// Deterministic materialized operation for Chaos DST replay and shrinking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChaosOp {
    CreateCard {
        host_idx: usize,
        tag: u32,
    },
    UpdateCard {
        card_pick: usize,
        tag: u32,
    },
    MoveCard {
        card_pick: usize,
        stage_idx: usize,
        rank_mode: u8,
        before_pick: usize,
    },
    ArchiveCard {
        card_pick: usize,
    },
    AddComment {
        card_pick: usize,
        tag: u32,
    },
    ListCards {
        host_idx: usize,
    },
    ReadTimeline {
        card_pick: usize,
    },
    OpenAndCheckCard {
        card_pick: usize,
    },
    CreateShellTerminal {
        host_idx: usize,
        tag: u32,
    },
    EndShellTerminal {
        term_pick: usize,
    },
    SaveGlobalEnv {
        tag: u32,
        with_secret: bool,
    },
    StartWorkflow {
        card_pick: usize,
        tag: u32,
    },
    DecideWorkflow {
        run_pick: usize,
        approve: bool,
        tag: u32,
    },
    StopWorkflow {
        run_pick: usize,
    },
    ReportExecution {
        term_pick: usize,
        state_idx: usize,
        tag: u32,
    },
    ViewerPresence {
        card_pick: usize,
        attach: bool,
    },
    NotificationsReadAll,
    GitHubUpsertAndSync {
        issue_num: u64,
        is_pr: bool,
        fault_kind: u8,
    },
    HerdrFault {
        host_idx: usize,
        kind: u8,
        tag: u32,
    },
    NetworkFault {
        remote_idx: usize,
        kind: u8,
        second_client: bool,
    },
    CrashAndBounceServer {
        host_idx: usize,
    },
    BounceClient {
        second_client: bool,
    },
    AdvanceTime {
        secs: u64,
    },
    ClockFault {
        host_idx: usize,
        kind: u8,
        delta_ms: i64,
        drift_ppm: i64,
    },
    /// Byte-stream fault injection via `FaultyStream` (1-byte chunking, read/write RST,
    /// EOF truncation, transient half-open read/write stalls, and explicit recovery).
    StreamFault {
        remote_idx: usize,
        kind: u8,
        byte_limit: u64,
        mutate: bool,
        card_pick: usize,
        tag: u32,
    },
    /// Overlapping 2-client concurrent RPC races (`ui-client` vs `ui-client-2` via `client_spawn_on`).
    MultiClientRace {
        kind: u8,
        remote_idx: usize,
        card_pick: usize,
        stage_idx: usize,
        tag: u32,
    },
    /// Cron schedule operations (`schedule.trigger`, `schedule.toggle`, `schedule.list`, and run completion).
    ScheduleOp {
        kind: u8,
        sched_pick: usize,
        enable: bool,
        tag: u32,
    },
    /// Worktree + `uses: script` / `uses: deliver` + git conflict + `batch.report` operations.
    WorktreeDeliveryOp {
        kind: u8,
        card_pick: usize,
        tag: u32,
    },
    /// Live `device.revoke` + re-pair recovery exercising `HostConnectionState::AuthFailed`.
    AuthRevokeRecover {
        recover: bool,
        tag: u32,
    },
    /// Secondary project `project.archive` / `project.archived.list` / `project.restore` + `note.save`.
    ProjectArchiveRestore {
        archive: bool,
        tag: u32,
    },
    /// SQLite `StorageFaultInjector` (`Busy` / `IoError`) armed immediately before a real write RPC
    /// followed by rollback verification and idempotent retry.
    StorageFault {
        host_idx: usize,
        is_io_error: bool,
        mutate_kind: u8,
        card_pick: usize,
        tag: u32,
    },
    /// Phase 3 grey-failure injection (`SQLITE_IOERR_FSYNC`, `SQLITE_IOERR_READ`,
    /// `FaultyStream` cellular `bandwidth_cap` 32–128 KB/s, and transient `path_clog`).
    GreyFault {
        kind: GreyFaultKind,
        host_idx: usize,
        bandwidth_bps: u64,
        path_clog_ms: u64,
        card_pick: usize,
        tag: u32,
    },
    /// Over-keepalive bidirectional half-open blackhole stall (`half_open_blackhole_for_ms` /
    /// `arm_half_open_blackhole`) advancing virtual time past `app.subscribe` keepalive timeout,
    /// then healing via `heal_host`.
    HalfOpenBlackhole {
        remote_idx: usize,
        duration_ms: u64,
        mutate: bool,
        card_pick: usize,
        tag: u32,
    },
    /// Interactive agent session & mention ops (`agent.open`, `agent.bind`, `@mention` comment,
    /// `agent.reply`, `agent.interrupt`, `agent.end`, `card.adopt`).
    AgentSessionOp {
        kind: u8,
        card_pick: usize,
        tag: u32,
    },
    /// Hot-update workflow YAML on `wf_host` via `workflow.sources` -> `workflow.apply`.
    WorkflowHotUpdate {
        tag: u32,
    },
    /// Review & GitHub PR delivery RPCs (`review.run_agent`, `review.preview`, `review.send_agent`,
    /// `review.merge`, `github.pr.publish`, `github.pr.refresh`, `github.pr.merge`).
    ReviewAndPrOp {
        kind: u8,
        card_pick: usize,
        tag: u32,
    },
    /// Drafts RPCs (`draft.save` create/update/conflict/tombstone + `draft.list`).
    DraftOp {
        kind: u8,
        host_idx: usize,
        draft_pick: usize,
        tag: u32,
    },
    /// Durable event journal & subscriptions (`subscription.save`, `subscription.list`,
    /// `event.list`, `subscription.deliveries`, `subscription.ack`, `subscription.retry`).
    SubscriptionOp {
        kind: u8,
        card_pick: usize,
        tag: u32,
    },
    /// Project bundle roundtrip (`project.export`, secret-leak inspection, `project.import`
    /// cross-host & duplicate rejection).
    ProjectBundleOp {
        kind: u8,
        tag: u32,
    },
    /// Per-instance dual-write crash-window failpoints (`world.failpoints` / `world.client_failpoints`)
    /// armed strictly after preconditions hold and paired immediately with their triggering op so
    /// zero vacuous armed faults occur.
    DualWriteFailpoint {
        kind: u8,
        host_idx: usize,
        card_pick: usize,
        tag: u32,
    },
    /// Card manual resolution & reopening (`card.resolve` / `card.reopen`) exercising UI
    /// CommittedWrites overlay and column resolved-partition ordering.
    ResolveReopenCard {
        card_pick: usize,
        resolve: bool,
        tag: u32,
    },
    /// Assign an agent profile to an active Card (`card.update { assignee }`).
    AssignCard {
        card_pick: usize,
        profile_idx: usize,
    },
    /// Clear the assigned agent profile on an active Card (`card.update { assignee: null }`).
    UnassignCard {
        card_pick: usize,
    },
    /// Switch active project focus (`app.focus`) between focused, unfocused, and idle/none.
    AppFocus {
        project_pick: u8,
        focused: bool,
    },
    /// GitHub Issue #3 polling chaos: close PR without merging, inject primary 403 / secondary 429
    /// rate limits, or push a PR notification on `SimGitHub`.
    GitHubPollingOp {
        kind: u8,
        pr_num: u64,
        tag: u32,
    },
    /// Option C Bot/Chat/ACP/MCP/PendingAction randomized chaos operation.
    BotChaos(crate::chaos_bots::BotChaosOp),
    /// Process-level freeze (`SIGSTOP`/`SIGCONT`) of one remote server host while a read RPC is in
    /// flight toward it; the RPC must stay pending for the whole freeze and complete after resume.
    HostFreeze {
        remote_idx: usize,
        duration_ms: u64,
        tag: u32,
    },
    /// Full remote-host OS reboot (abrupt SIGKILL + TCP/WS drop + Herdr core_id reset + ACP/swarm kill).
    RemoteHostReboot {
        host_idx: usize,
        downtime_ms: u64,
        drop_acp_sessions: bool,
    },
    /// Quiet virtual-time stretch during burst/idle cadence (zero client mutations while timers,
    /// heartbeats, cron schedules, and background sync settle).
    IdleStretch {
        duration_ms: u64,
    },
    /// Prompt Snippets CRUD + pin/unpin + idempotency (`snippet.create`, `snippet.update`,
    /// `snippet.delete`) over real `SimClient`, including global-from-remote-view routing.
    PromptSnippetOp {
        kind: u8,
        host_idx: usize,
        snippet_pick: usize,
        global_scope: bool,
        pinned: bool,
        tag: u32,
    },
    /// Queueable manual workflow trigger & cancel (`workflow.trigger`, `workflow.queue.cancel`)
    /// over real `SimClient` on active cards.
    WorkflowQueueTriggerOp {
        kind: u8,
        card_pick: usize,
        tag: u32,
    },
    /// Bot Autopilot lifecycle (`autopilot.start`, `autopilot.pause`, `autopilot.resume`,
    /// `autopilot.stop`) over real `SimClient`.
    AutopilotOp {
        kind: u8,
        host_idx: usize,
        tag: u32,
    },
    /// Rolling `DESKTOP_API` mismatch/upgrade and/or live Workflow YAML schema migration
    /// (`schema: 1 -> CURRENT`) under concurrent writes and partitions.
    ApiOrSchemaUpgrade {
        kind: u8,
        remote_idx: usize,
        tag: u32,
    },
}

/// Deterministic materialized operation for the full-stack WebUI participant in Chaos DST.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebChaosOp {
    SwitchProject {
        project_pick: usize,
    },
    ThemeConfigure {
        theme_idx: usize,
    },
    SendChat {
        fault_kind: u8,
        tag: u32,
    },
    WsFlapAndStaleClose {
        zombie_ping: bool,
    },
    StorageQuotaAndReload {
        tag: u32,
    },
    SessionRevokeAndRepair {
        use_ws_4401: bool,
        tag: u32,
    },
    SessionSwitchPair {
        tag: u32,
    },
    MobileBackgroundAndReopenThread {
        large_prev_turn: bool,
        wake_transport_fault: bool,
        foreground_in_cooldown: bool,
        tag: u32,
    },
}

/// Result of deterministic shrinking for a failing Chaos seed.
#[derive(Clone, Debug)]
pub struct ShrinkReport {
    pub seed: u64,
    pub original_len: usize,
    pub minimized_len: usize,
    pub attempts: usize,
    pub ops: Vec<ChaosStep>,
    pub error: String,
}

/// Zero-float `Prng`-shuffled deck sampler for [`crate::chaos_bots::BotChaosOp`].
///
/// Uses Fisher-Yates shuffled decks (`Prng::shuffle`) for both op-kind selection and
/// `AcpFaultChaos` sub-faults (`0..12`) so randomized multi-seed sweeps explore all
/// bot/chat/ACP/channel/web chaos variants without coupon-collector starvation.
struct BotChaosDeck {
    prng: Prng,
    kind_deck: [u8; 30],
    kind_cursor: usize,
    acp_deck: [u8; 13],
    acp_cursor: usize,
}

impl BotChaosDeck {
    fn from_seed(seed: u64) -> Self {
        let mut prng = Prng::from_seed(seed ^ 0xB07C_4A05_2026_1337);
        let mut kind_deck: [u8; 30] = std::array::from_fn(|i| i as u8);
        prng.shuffle(&mut kind_deck);
        // Weight arm 7 (`agy_eof_continue_steer`, which requires 2 consecutive online turns)
        // with 2 deck slots so 12-seed batches reliably exercise it even under WAN/partition chaos.
        let mut acp_deck: [u8; 13] = [0, 1, 2, 3, 4, 5, 6, 7, 7, 8, 9, 10, 11];
        prng.shuffle(&mut acp_deck);
        Self {
            prng,
            kind_deck,
            kind_cursor: 0,
            acp_deck,
            acp_cursor: 0,
        }
    }

    fn next_kind(&mut self) -> u8 {
        if self.kind_cursor >= self.kind_deck.len() {
            self.prng.shuffle(&mut self.kind_deck);
            self.kind_cursor = 0;
        }
        let k = self.kind_deck[self.kind_cursor];
        self.kind_cursor += 1;
        k
    }

    fn next_acp_fault(&mut self) -> u8 {
        if self.acp_cursor >= self.acp_deck.len() {
            self.prng.shuffle(&mut self.acp_deck);
            self.acp_cursor = 0;
        }
        let f = self.acp_deck[self.acp_cursor];
        self.acp_cursor += 1;
        f
    }

    fn sample(&mut self, tag: u32) -> crate::chaos_bots::BotChaosOp {
        use crate::chaos_bots::BotChaosOp;
        match self.next_kind() {
            0 => BotChaosOp::ConversationLifecycleOp {
                op_pick: self.prng.index(3) as u8,
                thread_pick: self.prng.index(16),
                project_scoped: self.prng.chance(Ratio::percent(50)),
                tag,
            },
            15 => BotChaosOp::ModelOrchSwitchLifecycle {
                mode_pick: self.prng.index(3) as u8,
                tag,
            },
            1 => BotChaosOp::DispatchCardMcp {
                project_scoped: self.prng.chance(Ratio::percent(50)),
                tag,
            },
            2 | 3 => BotChaosOp::ChatSendIdempotent {
                thread_pick: self.prng.index(16),
                trigger_turn: self.prng.chance(Ratio::percent(55)),
                with_permission: self.prng.chance(Ratio::percent(35)),
                tag,
            },
            5 => {
                if self.prng.chance(Ratio::percent(65)) {
                    BotChaosOp::ChatSteer {
                        thread_pick: self.prng.index(16),
                        with_image: self.prng.chance(Ratio::percent(50)),
                        tag,
                    }
                } else {
                    BotChaosOp::ChatCancelOrNewContext {
                        thread_pick: self.prng.index(16),
                        new_context: self.prng.chance(Ratio::percent(50)),
                    }
                }
            }
            6 => BotChaosOp::McpToolCall {
                untrusted: self.prng.chance(Ratio::percent(45)),
                tool_pick: self.prng.index(4) as u8,
                tag,
            },
            8 => BotChaosOp::ResolveOpenActionCas {
                action_pick: self.prng.index(16),
                approve: self.prng.chance(Ratio::percent(75)),
                tag,
            },
            9 => {
                let pick = self.prng.index(16);
                if tag.is_multiple_of(3) {
                    BotChaosOp::MarkChatRead { thread_pick: pick }
                } else {
                    BotChaosOp::SubagentProtocolChaos {
                        vendor_pick: (pick % 5) as u8,
                        fault_pick: (tag % 4) as u8,
                        tag,
                    }
                }
            }
            10 => BotChaosOp::UpdateBotConfig {
                bot_pick: self.prng.index(16),
                preset_auto: self.prng.chance(Ratio::percent(50)),
                model_pick: self.prng.index(3) as u8,
                mode_pick: self.prng.index(3) as u8,
            },
            17 => BotChaosOp::ProjectBotGitObserve { op_pick: 1, tag },
            11 | 12 => BotChaosOp::BotScheduleOp {
                bot_pick: self.prng.index(16),
                op_pick: self.prng.index(3) as u8,
                tag,
            },
            13 => BotChaosOp::ListBotCommands {
                bot_pick: self.prng.index(16),
            },
            14 => BotChaosOp::WebGatewayOp {
                op_pick: self.prng.index(4) as u8,
                tag,
            },
            16 | 23 => BotChaosOp::WebMobilePayloadProbe {
                host_pick: self.prng.index(8),
                tag,
            },
            4 | 7 => BotChaosOp::ChannelChaosOp {
                op_pick: self.prng.index(2) as u8,
                tag,
            },
            18 | 22 | 24 | 25 | 26 | 28 | 29 => BotChaosOp::AcpFaultChaos {
                thread_pick: self.prng.index(16),
                fault_pick: self.next_acp_fault(),
                tag,
            },
            20 => BotChaosOp::ProjectBotGitObserve { op_pick: 0, tag },
            21 => BotChaosOp::SubagentProtocolChaos {
                vendor_pick: (self.prng.index(16) % 5) as u8,
                fault_pick: (tag % 4) as u8,
                tag,
            },
            19 | 27 => {
                let pick = self.prng.index(6) as u8;
                BotChaosOp::AgySwarmSessionLifecycle {
                    target_kind: pick % 3,
                    followup_flush: pick >= 1,
                    tag,
                }
            }
            _ => BotChaosOp::ProjectBotGitObserve {
                op_pick: self.prng.index(2) as u8,
                tag,
            },
        }
    }
}

/// Generate a deterministic zero-float `(ChaosProfile, Vec<ChaosStep>)` for `(seed, max_ops)`.
pub fn generate_ops(seed: u64, max_ops: usize) -> (ChaosProfile, Vec<ChaosStep>) {
    let profile = ChaosProfile::from_seed(seed);
    let mut prng = Prng::from_seed(seed ^ 0x517C_C1B7_2722_0A95);
    let mut ui_prng = Prng::from_seed(seed ^ 0xED17_0A12);
    let mut web_prng = Prng::from_seed(seed ^ 0x7EB0_C11E_CAFE_1234);
    // `HostFreeze` uses its own independent zero-float `Prng` stream so adding/tuning it
    // does not reshuffle the primary op stream.
    let mut freeze_prng = Prng::from_seed(seed ^ 0xF4EE_2E00_5105_70B1);
    // Appended capability ops (`PromptSnippetOp`, `WorkflowQueueTriggerOp`, `AutopilotOp`) use
    // their own deterministic zero-float `Prng` stream.
    let mut capability_prng = Prng::from_seed(seed ^ 0x541F_C4A0_5000_2026);
    // `ApiOrSchemaUpgrade` uses its own independent zero-float `Prng` stream so adding/tuning it
    // never shifts `prng`, `capability_prng`, `freeze_prng`, or `idle_prng`.
    let mut upgrade_prng = Prng::from_seed(seed ^ 0xA910_5C4E_BA00_2026);
    // Phase 3 grey faults (`FsyncError`, `ReadError`, cellular `bandwidth_cap`, `path_clog`) use
    // their own independent zero-float `Prng` stream + Fisher-Yates deck so existing chaos streams
    // are untouched and all grey-fault variants are explored without coupon-collector starvation.
    let mut grey_fault_prng = Prng::from_seed(seed ^ 0x67E7_FA01_7000_2026);
    let mut grey_deck: [GreyFaultKind; 7] = [
        GreyFaultKind::StorageReadError,
        GreyFaultKind::StorageTornWalTail,
        GreyFaultKind::StorageSilentPageBitFlip,
        GreyFaultKind::CellularBandwidthCap,
        GreyFaultKind::TransientPathClog,
        GreyFaultKind::NetCorruptByte,
        GreyFaultKind::NetDuplicateFrame,
    ];
    grey_fault_prng.shuffle(&mut grey_deck);
    let mut grey_deck_cursor = 0usize;
    // Burst/idle cadence uses its own zero-float `Prng` stream (`idle_on_probability > 0` across
    // all sub-profiles).
    let mut idle_prng = Prng::from_seed(seed ^ 0x1D1E_B057_CA05_2026);
    let mut bot_deck = BotChaosDeck::from_seed(seed);
    let mut in_idle_phase = false;
    let mut emitted_idle_phase = false;
    let freeze_weight = profile.weights[HOST_FREEZE_OP_KIND];
    let upgrade_weight = profile.weights[API_OR_SCHEMA_UPGRADE_OP_KIND];
    let grey_fault_weight = profile.weights[GREY_FAULT_OP_KIND];
    let capability_weights =
        &profile.weights[PROMPT_SNIPPET_OP_KIND..API_OR_SCHEMA_UPGRADE_OP_KIND];
    let capability_weight_total: u32 = capability_weights.iter().sum();
    let total_weight: u32 = profile.weights[..RANDOMIZED_OP_KINDS]
        .iter()
        .sum::<u32>()
        .max(1);
    let mut ops = Vec::with_capacity(max_ops);

    for step in 0..max_ops {
        let tag = step as u32 + 1;
        let mut roll = prng.index(total_weight as usize) as u32;
        let mut kind = 0usize;
        for (idx, &w) in profile.weights[..RANDOMIZED_OP_KINDS].iter().enumerate() {
            if roll < w {
                kind = idx;
                break;
            }
            roll -= w;
        }
        let op = match kind {
            0 => ChaosOp::CreateCard {
                host_idx: prng.index(16),
                tag,
            },
            1 => ChaosOp::UpdateCard {
                card_pick: prng.index(64),
                tag,
            },
            2 => ChaosOp::MoveCard {
                card_pick: prng.index(64),
                stage_idx: prng.index(3),
                rank_mode: prng.index(3) as u8,
                before_pick: prng.index(64),
            },
            3 => ChaosOp::ArchiveCard {
                card_pick: prng.index(64),
            },
            4 => ChaosOp::AddComment {
                card_pick: prng.index(64),
                tag,
            },
            5 => ChaosOp::ListCards {
                host_idx: prng.index(16),
            },
            6 => ChaosOp::ReadTimeline {
                card_pick: prng.index(64),
            },
            7 => ChaosOp::OpenAndCheckCard {
                card_pick: prng.index(64),
            },
            8 => ChaosOp::CreateShellTerminal {
                host_idx: prng.index(16),
                tag,
            },
            9 => ChaosOp::EndShellTerminal {
                term_pick: prng.index(32),
            },
            10 => ChaosOp::SaveGlobalEnv {
                tag,
                with_secret: prng.chance(Ratio::percent(75)),
            },
            11 => ChaosOp::StartWorkflow {
                card_pick: prng.index(64),
                tag,
            },
            12 => ChaosOp::DecideWorkflow {
                run_pick: prng.index(32),
                approve: if profile.sub_profile == ChaosSubProfile::DeliveryAndStorage {
                    prng.chance(Ratio::percent(85))
                } else {
                    prng.chance(Ratio::percent(65))
                },
                tag,
            },
            13 => ChaosOp::StopWorkflow {
                run_pick: prng.index(32),
            },
            14 => {
                let state_idx = if profile.sub_profile == ChaosSubProfile::DeliveryAndStorage {
                    if prng.chance(Ratio::percent(75)) {
                        1 // completed
                    } else {
                        prng.index(3)
                    }
                } else if profile.has_feature(ChaosFeature::WorktreeDelivery)
                    && prng.chance(Ratio::percent(55))
                {
                    1
                } else {
                    prng.index(3)
                };
                ChaosOp::ReportExecution {
                    term_pick: prng.index(32),
                    state_idx,
                    tag,
                }
            }
            15 => ChaosOp::ViewerPresence {
                card_pick: prng.index(64),
                attach: prng.chance(Ratio::percent(60)),
            },
            16 => ChaosOp::NotificationsReadAll,
            17 => ChaosOp::GitHubUpsertAndSync {
                issue_num: prng.range_inclusive(1, 12),
                is_pr: prng.chance(Ratio::percent(35)),
                fault_kind: prng.index(9) as u8,
            },
            18 => ChaosOp::HerdrFault {
                host_idx: prng.index(16),
                kind: prng.index(16) as u8,
                tag,
            },
            19 => ChaosOp::NetworkFault {
                remote_idx: prng.index(16),
                kind: prng.index(5) as u8,
                second_client: profile.has_feature(ChaosFeature::MultiClient)
                    && prng.chance(Ratio::percent(35)),
            },
            20 => ChaosOp::CrashAndBounceServer {
                host_idx: prng.index(16),
            },
            21 => ChaosOp::BounceClient {
                second_client: profile.has_feature(ChaosFeature::MultiClient)
                    && prng.chance(Ratio::percent(40)),
            },
            22 => {
                let jump_ratio = match profile.sub_profile {
                    ChaosSubProfile::SessionsMentionReclaimClock
                    | ChaosSubProfile::WorkflowAndSchedule => Ratio::percent(55),
                    _ => Ratio::percent(35),
                };
                let secs =
                    if profile.has_feature(ChaosFeature::ReclaimJumps) && prng.chance(jump_ratio) {
                        prng.range_inclusive(65, 95)
                    } else {
                        prng.range_inclusive(1, 6)
                    };
                ChaosOp::AdvanceTime { secs }
            }
            23 => ChaosOp::ClockFault {
                host_idx: prng.index(16),
                kind: prng.index(2) as u8,
                delta_ms: prng.range_inclusive(0, 14_000) as i64 - 6_000,
                drift_ppm: prng.range_inclusive(0, 10_000) as i64 - 5_000,
            },
            24 => ChaosOp::StreamFault {
                remote_idx: prng.index(16),
                kind: prng.index(7) as u8,
                // Small byte budgets guarantee RST/EOF fire cleanly on a single RPC frame.
                byte_limit: prng.range_inclusive(8, 36),
                mutate: prng.chance(Ratio::percent(45)),
                card_pick: prng.index(64),
                tag,
            },
            25 => ChaosOp::MultiClientRace {
                kind: prng.index(5) as u8,
                remote_idx: prng.index(16),
                card_pick: prng.index(64),
                stage_idx: prng.index(3),
                tag,
            },
            26 => ChaosOp::ScheduleOp {
                kind: prng.index(4) as u8,
                sched_pick: prng.index(16),
                enable: prng.chance(Ratio::percent(60)),
                tag,
            },
            27 => ChaosOp::WorktreeDeliveryOp {
                kind: prng.index(6) as u8,
                card_pick: prng.index(64),
                tag,
            },
            28 => ChaosOp::AuthRevokeRecover {
                recover: prng.chance(Ratio::percent(55)),
                tag,
            },
            29 => ChaosOp::ProjectArchiveRestore {
                archive: prng.chance(Ratio::percent(55)),
                tag,
            },
            30 => ChaosOp::StorageFault {
                host_idx: prng.index(16),
                is_io_error: prng.chance(Ratio::percent(50)),
                mutate_kind: prng.index(3) as u8,
                card_pick: prng.index(64),
                tag,
            },
            31 => ChaosOp::HalfOpenBlackhole {
                remote_idx: prng.index(16),
                // Exceeds the 45s `app.subscribe` heartbeat timeout (`3 * 15s`) so keepalive
                // timeout + disconnect + reconnect genuinely fires under virtual time!
                duration_ms: prng.range_inclusive(48_000, 55_000),
                mutate: prng.chance(Ratio::percent(40)),
                card_pick: prng.index(64),
                tag,
            },
            32 => ChaosOp::AgentSessionOp {
                kind: prng.index(6) as u8,
                card_pick: prng.index(64),
                tag,
            },
            33 => ChaosOp::WorkflowHotUpdate { tag },
            34 => ChaosOp::ReviewAndPrOp {
                kind: prng.index(6) as u8,
                card_pick: prng.index(64),
                tag,
            },
            35 => ChaosOp::DraftOp {
                kind: prng.index(4) as u8,
                host_idx: prng.index(16),
                draft_pick: prng.index(8),
                tag,
            },
            36 => ChaosOp::SubscriptionOp {
                kind: prng.index(5) as u8,
                card_pick: prng.index(64),
                tag,
            },
            37 => ChaosOp::ProjectBundleOp {
                kind: prng.index(3) as u8,
                tag,
            },
            38 => ChaosOp::DualWriteFailpoint {
                kind: prng.index(5) as u8,
                host_idx: prng.index(16),
                card_pick: prng.index(64),
                tag,
            },
            39 => ChaosOp::ResolveReopenCard {
                card_pick: prng.index(64),
                resolve: prng.chance(Ratio::percent(55)),
                tag,
            },
            40 => ChaosOp::AssignCard {
                card_pick: prng.index(64),
                profile_idx: prng.index(3),
            },
            41 => ChaosOp::UnassignCard {
                card_pick: prng.index(64),
            },
            42 => ChaosOp::AppFocus {
                project_pick: prng.index(4) as u8,
                focused: prng.chance(Ratio::percent(55)),
            },
            43 => ChaosOp::GitHubPollingOp {
                kind: prng.index(4) as u8,
                pr_num: prng.range_inclusive(1, 6),
                tag,
            },
            44 => ChaosOp::BotChaos(bot_deck.sample(tag)),
            _ => ChaosOp::RemoteHostReboot {
                host_idx: prng.index(8),
                downtime_ms: prng.range_inclusive(500, 15_000),
                drop_acp_sessions: prng.chance(Ratio::percent(45)),
            },
        };
        let op = if !matches!(op, ChaosOp::BotChaos(_))
            && capability_weight_total > 0
            && (capability_prng.index(total_weight.saturating_add(capability_weight_total) as usize)
                as u32)
                < capability_weight_total
        {
            let mut cap_roll = capability_prng.index(capability_weight_total as usize) as u32;
            let mut cap_idx = 0usize;
            for (idx, &w) in capability_weights.iter().enumerate() {
                if cap_roll < w {
                    cap_idx = idx;
                    break;
                }
                cap_roll -= w;
            }
            match PROMPT_SNIPPET_OP_KIND + cap_idx {
                PROMPT_SNIPPET_OP_KIND => ChaosOp::PromptSnippetOp {
                    kind: capability_prng.index(4) as u8,
                    host_idx: capability_prng.index(16),
                    snippet_pick: capability_prng.index(32),
                    global_scope: capability_prng.chance(Ratio::percent(45)),
                    pinned: capability_prng.chance(Ratio::percent(55)),
                    tag,
                },
                WORKFLOW_QUEUE_TRIGGER_OP_KIND => ChaosOp::WorkflowQueueTriggerOp {
                    kind: capability_prng.index(3) as u8,
                    card_pick: capability_prng.index(64),
                    tag,
                },
                _ => ChaosOp::AutopilotOp {
                    kind: capability_prng.index(4) as u8,
                    host_idx: capability_prng.index(16),
                    tag,
                },
            }
        } else {
            op
        };
        let op = if !matches!(
            op,
            ChaosOp::BotChaos(_)
                | ChaosOp::HalfOpenBlackhole { .. }
                | ChaosOp::PromptSnippetOp { .. }
                | ChaosOp::WorkflowQueueTriggerOp { .. }
                | ChaosOp::AutopilotOp { .. }
        ) && upgrade_weight > 0
            && (upgrade_prng.index(total_weight.saturating_add(upgrade_weight) as usize) as u32)
                < upgrade_weight
        {
            ChaosOp::ApiOrSchemaUpgrade {
                kind: upgrade_prng.index(3) as u8,
                remote_idx: upgrade_prng.index(16),
                tag,
            }
        } else {
            op
        };
        let op = if !matches!(
            op,
            ChaosOp::BotChaos(_)
                | ChaosOp::HalfOpenBlackhole { .. }
                | ChaosOp::PromptSnippetOp { .. }
                | ChaosOp::WorkflowQueueTriggerOp { .. }
                | ChaosOp::AutopilotOp { .. }
                | ChaosOp::ApiOrSchemaUpgrade { .. }
        ) && grey_fault_weight > 0
            && (grey_fault_prng.index(total_weight.saturating_add(grey_fault_weight) as usize)
                as u32)
                < grey_fault_weight
        {
            // Only select `StorageFsyncError` on full-durability seeds (`PRAGMA synchronous = FULL`)
            // so WAL `xSync` is guaranteed to execute and never produces a vacuous fault.
            let kind = if profile.is_full_durability() && grey_fault_prng.chance(Ratio::new(4, 11))
            {
                GreyFaultKind::StorageFsyncError
            } else {
                if grey_deck_cursor >= grey_deck.len() {
                    grey_fault_prng.shuffle(&mut grey_deck);
                    grey_deck_cursor = 0;
                }
                let k = grey_deck[grey_deck_cursor];
                grey_deck_cursor += 1;
                k
            };
            ChaosOp::GreyFault {
                kind,
                host_idx: grey_fault_prng.index(16),
                bandwidth_bps: grey_fault_prng.range_inclusive(32 * 1024, 128 * 1024),
                path_clog_ms: grey_fault_prng.range_inclusive(200, 800),
                card_pick: grey_fault_prng.index(64),
                tag,
            }
        } else {
            op
        };
        let op = if !matches!(op, ChaosOp::BotChaos(_) | ChaosOp::HalfOpenBlackhole { .. })
            && freeze_weight > 0
            && (freeze_prng.index(total_weight.saturating_add(freeze_weight) as usize) as u32)
                < freeze_weight
        {
            ChaosOp::HostFreeze {
                remote_idx: freeze_prng.index(16),
                duration_ms: freeze_prng.range_inclusive(1_500, 9_000),
                tag,
            }
        } else {
            op
        };
        let op = if !matches!(op, ChaosOp::BotChaos(_) | ChaosOp::HalfOpenBlackhole { .. })
            && profile.idle_on_probability.numerator > 0
        {
            if !in_idle_phase
                && (idle_prng.chance(profile.idle_on_probability)
                    || (!emitted_idle_phase && max_ops >= 8 && step == max_ops / 2))
            {
                in_idle_phase = true;
            }
            if in_idle_phase {
                emitted_idle_phase = true;
                let max_idle_ms = if profile.sub_profile == ChaosSubProfile::ContinuousSwarm {
                    35_000
                } else {
                    15_000
                };
                let duration_ms = idle_prng.range_inclusive(5_000, max_idle_ms);
                if idle_prng.chance(profile.idle_off_probability) {
                    in_idle_phase = false;
                }
                ChaosOp::IdleStretch { duration_ms }
            } else {
                op
            }
        } else {
            op
        };
        let editor = match ui_prng.index(12) {
            0 => Some(EditorInteraction::SwitchWithPendingRead),
            1..=4 => Some(EditorInteraction::EditAt(
                ui_prng.range_inclusive(12, 119) as u32
            )),
            5 => Some(EditorInteraction::Download(tag)),
            _ => None,
        };
        let output = ui_prng.chance(Ratio::percent(30)).then(|| {
            (
                ui_prng.chance(Ratio::percent(50)),
                ui_prng.range_inclusive(1, 6) as u32,
            )
        });
        let reply = ui_prng.chance(Ratio::percent(25)).then_some(tag);
        let web = web_prng
            .chance(Ratio::percent(24))
            .then(|| match web_prng.index(8) {
                0 => WebChaosOp::SwitchProject {
                    project_pick: web_prng.index(16),
                },
                1 => WebChaosOp::ThemeConfigure {
                    theme_idx: web_prng.index(WEB_CHAOS_THEMES.len()),
                },
                2 => WebChaosOp::SendChat {
                    fault_kind: web_prng.index(4) as u8,
                    tag,
                },
                3 => WebChaosOp::WsFlapAndStaleClose {
                    zombie_ping: web_prng.chance(Ratio::percent(55)),
                },
                4 => WebChaosOp::StorageQuotaAndReload { tag },
                5 => WebChaosOp::SessionRevokeAndRepair {
                    use_ws_4401: web_prng.chance(Ratio::percent(50)),
                    tag,
                },
                6 => WebChaosOp::SessionSwitchPair { tag },
                _ => WebChaosOp::MobileBackgroundAndReopenThread {
                    large_prev_turn: web_prng.chance(Ratio::percent(55)),
                    wake_transport_fault: web_prng.chance(Ratio::percent(55)),
                    foreground_in_cooldown: web_prng.chance(Ratio::percent(55)),
                    tag,
                },
            });
        ops.push(ChaosStep {
            backend: op,
            editor,
            output,
            reply,
            web,
        });
    }

    (profile, ops)
}

/// Formats a concise human-readable profile descriptor for a chaos `seed`, combining its
/// deterministic Swarm sub-profile with topology and durability flags.
pub fn profile_name(seed: u64) -> String {
    let profile = ChaosProfile::from_seed(seed);
    let mut tags = vec![if profile.is_desktop_local() {
        "desktop"
    } else {
        "mobile"
    }];
    if profile.uses_framed_local_transport() {
        tags.push("framed_local");
    }
    if profile.is_full_durability() {
        tags.push("full_durability");
    }
    format!("{} ({})", profile.sub_profile.snake_name(), tags.join(", "))
}

/// Extracts a stable error-class fingerprint prefix from a failure message so `shrink_ops`
/// preserves the original failure class instead of drifting onto an unrelated error when deleting
/// ops, while still matching when dynamic IDs, revisions, or counts shift across shrunk traces.
pub fn error_class_fingerprint(err: &str) -> String {
    fn strip_leading_brackets(mut s: &str) -> &str {
        loop {
            let trimmed = s.trim_start();
            if let Some(rest) = trimmed.strip_prefix('[')
                && let Some(end) = rest.find(']')
            {
                s = &rest[end + 1..];
            } else {
                return trimmed;
            }
        }
    }

    fn normalize_segment(seg: &str) -> String {
        let stripped = strip_leading_brackets(seg);
        let before_paren = stripped.split('(').next().unwrap_or(stripped).trim();
        let mut out = Vec::new();
        for tok in before_paren.split_whitespace() {
            if tok.starts_with('\'') && tok.ends_with('\'')
                || tok.starts_with('"') && tok.ends_with('"')
            {
                out.push("_");
            } else if tok.chars().any(|c| c.is_ascii_digit()) {
                out.push("#");
            } else {
                out.push(tok);
            }
        }
        out.join(" ")
    }

    let first_line = err
        .lines()
        .find_map(|line| line.trim().strip_prefix("Reason:").map(str::trim))
        .filter(|line| !line.is_empty())
        .unwrap_or_else(|| err.lines().next().unwrap_or(err).trim());
    let mut parts = first_line.split(": ");
    let first = parts.next().map(normalize_segment).unwrap_or_default();
    if let Some(second_raw) = parts.next() {
        let second = normalize_segment(second_raw);
        if !second.is_empty() {
            return format!("{first}: {second}");
        }
    }
    first
}

/// Generic deterministic shrinker (prefix binary search + bounded ddmin deletion).
/// Pins the original failure's error-class fingerprint so shrinking cannot drift onto a
/// different failure class.
pub fn shrink_ops<T: Clone, F>(
    ops: Vec<T>,
    initial_error: String,
    max_attempts: usize,
    mut reproduces: F,
) -> (Vec<T>, usize, String)
where
    F: FnMut(&[T]) -> Option<String>,
{
    let mut best = ops;
    let mut best_err = initial_error;
    let target_fp = error_class_fingerprint(&best_err);
    let mut attempts = 0usize;

    // 1. Prefix binary search: find shortest failing prefix `best[..hi]` preserving failure class.
    if !best.is_empty() && attempts < max_attempts {
        let mut lo = 0usize;
        let mut hi = best.len();
        while lo < hi && attempts < max_attempts {
            let mid = lo + (hi - lo) / 2;
            attempts += 1;
            if let Some(err) = reproduces(&best[..mid])
                && error_class_fingerprint(&err) == target_fp
            {
                hi = mid;
                best_err = err;
            } else {
                lo = mid + 1;
            }
        }
        best.truncate(hi);
    }

    // 2. Bounded ddmin: remove chunks of size `granularity` from `best`, halving down to 1.
    let mut chunk = (best.len() / 2).max(1);
    while !best.is_empty() && attempts < max_attempts {
        let mut progressed = false;
        let mut start = 0usize;
        while start < best.len() && attempts < max_attempts {
            let end = (start + chunk).min(best.len());
            let mut candidate = Vec::with_capacity(best.len() - (end - start));
            candidate.extend_from_slice(&best[..start]);
            candidate.extend_from_slice(&best[end..]);
            attempts += 1;
            if let Some(err) = reproduces(&candidate)
                && error_class_fingerprint(&err) == target_fp
            {
                best = candidate;
                best_err = err;
                progressed = true;
            } else {
                start = end;
            }
        }
        if chunk == 1 {
            if !progressed {
                break;
            }
        } else {
            chunk = (chunk / 2).max(1);
        }
    }

    (best, attempts, best_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn sub_profiles_cycle_deterministically_and_preserve_shrink_profile() {
        let seen: BTreeSet<&str> = (0..12u64)
            .map(|s| ChaosProfile::from_seed(s).sub_profile.snake_name())
            .collect();
        assert_eq!(seen.len(), ChaosSubProfile::ALL.len());
        let sample_seeds = [0u64, 1, 2, 3, 4, 5, 11];
        for (seed, expected) in sample_seeds.into_iter().zip(ChaosSubProfile::ALL.iter()) {
            let (prof, ops) = generate_ops(seed, 15);
            assert_eq!(prof.sub_profile, *expected);
            assert_eq!(ops.len(), 15);
            // Replay of `generate_ops` yields identical profile and ops.
            let (prof2, ops2) = generate_ops(seed, 15);
            assert_eq!(prof2.sub_profile, prof.sub_profile);
            assert_eq!(ops2, ops);
        }
    }

    #[test]
    fn shrink_ops_pins_error_class_fingerprint_and_prevents_drift() {
        // Ops 0..10 fail with the target error iff op 3 and op 8 are present,
        // while any subset containing op 1 without op 3 fails with a DIFFERENT error class.
        let ops: Vec<usize> = (0..10).collect();
        let initial_err =
            "[primary][remote-a] RYW VIOLATION: Card c99 regressed to rev 2 < 5".to_owned();
        let (minimized, _attempts, final_err) = shrink_ops(ops, initial_err, 64, |cand| {
            if cand.contains(&3) && cand.contains(&8) {
                Some(format!(
                    "[primary][remote-b] RYW VIOLATION: Card c{} regressed to rev 1 < 3",
                    cand.len()
                ))
            } else if cand.contains(&1) {
                Some("[local-server] DURABILITY VIOLATION: committed Card c1 vanished!".into())
            } else {
                None
            }
        });
        assert_eq!(
            minimized,
            vec![3, 8],
            "shrink_ops must not drift onto the shorter unrelated DURABILITY VIOLATION on [1]"
        );
        assert!(
            final_err.contains("RYW VIOLATION"),
            "final error must retain pinned class, got: {final_err}"
        );

        let formatted = "=== CANBAN DST FAILURE ===\nScenario: chaos\nSeed: 42\nDigest: 0x0123456789abcdef\nReason: [primary] RYW VIOLATION: Card c99 regressed to rev 2 < 5\n";
        assert_eq!(
            error_class_fingerprint(formatted),
            "RYW VIOLATION: Card # regressed to rev # < #"
        );
        assert!(profile_name(0).starts_with("delivery_and_storage ("));
    }
}
