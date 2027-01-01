//! Deterministic Simulation Testing CLI runner (`canban-sim`).
use anyhow::{Context, Result, anyhow, bail};
use canban_sim::{
    scenarios::{self, Scenario},
    trace::{self, CoverageTracker},
    wire_telemetry::{self, WirePayloadTracker},
};
use clap::{Parser, Subcommand};
use rand::{Rng, SeedableRng, rngs::StdRng};
use std::{
    any::Any,
    collections::{BTreeMap, BTreeSet},
    fs::OpenOptions,
    io::{self, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

static FAILED_SEEDS_LOCK: Mutex<()> = Mutex::new(());
const DEFAULT_CORPUS_FILE: &str = "crates/sim/corpus/regressions.txt";
const AUTO_SHRINK_MAX_ATTEMPTS: usize = 32;
const AUTO_SHRINK_TIME_BUDGET: Duration = Duration::from_secs(30);
const COLD_PROPERTIES_TOP_N: usize = 10;
const NEVER_COVERAGE_PROPERTIES: &[&str] = &["exec.blocked_command"];
/// Production `canban_types::dst_mark!` probes observed around every simulated seed and
/// bridged into `CoverageTracker` under `"dst_mark.<name>"`.
const TRACKED_DST_MARKS: &[&str] = &[
    "channel.inbound_dedup_skipped",
    "acp.live_session_evicted",
    "push_supervisor.retry_scheduled",
    "web_engine.ws_connecting_offline_close",
    // Transport Noise_XX & framed mux client marks
    "noise.client_handshake_start",
    "noise.client_handshake_complete",
    "noise.host_key_mismatch",
    "noise.server_legacy_plaintext_rejected",
    "noise.invalid_frame_len_rejected",
    "noise.aead_decrypt_failed",
    "transport.mux_connect_complete",
    "transport.mux_rpc_roundtrip",
    "transport.mux_rpc_eof",
    "transport.rpc_error_decoded",
    "transport.unix_pool_retry_on_eof",
    // Workflow engine runtime & migration marks
    "workflow.run_started",
    "workflow.step_advanced",
    "workflow.conflict_rework_dispatched",
    "workflow.delivery_held",
    "workflow.run_stopped",
    "workflow.migration_already_current",
    "workflow.migration_step_applied",
    "workflow.migration_invalid_schema_rejected",
    // Multi-host client routing, failover, ownership & push marks
    "multi_host.route_resolved",
    "multi_host.slot_disconnected",
    "multi_host.push_lag_resync",
    "multi_host.entity_claimed",
    "multi_host.rpc_connection_dropped",
    // Storage VFS & WAL fault marks
    "storage.vfs_read_error",
    "storage.vfs_silent_page_bitflip",
    "storage.vfs_fsync_error",
    "storage.vfs_torn_wal_tail",
    "storage.wal_vfs_read_hook_armed",
    "storage.wal_vfs_write_error_fired",
    "storage.wal_vfs_fsync_error_fired",
    "storage.wal_vfs_torn_tail_fired",
    // Sync outbox & replay marks
    "outbox.idempotent_retry_reuses_key",
    "outbox.blocked_card_skipped_fifo",
    "outbox.conflict_blocks_card_fifo",
    "outbox.retry_transient_connection_error",
    "outbox.crash_recovery_requeues_inflight",
    "outbox.coalesce_update_into_create",
    "outbox.queue_cap_enforced",
    "outbox.discard_unblocks_card_fifo",
    // WebEngine WS lifecycle & snapshot hydrate marks
    "web_engine.ws_connect_spawned",
    "web_engine.ws_reconnect_scheduled",
    "web_engine.ws_reconnect_resync",
    "web_engine.ws_ping_timeout_zombie_close",
    "web_engine.snapshot_hydrated",
];
/// Worker thread stack size for parallel simulation runners (`--jobs > 1`).
/// Rust defaults worker threads to 2 MiB (versus 8 MiB on the main thread),
/// which debug-mode async futures in deep multi-host/workspace scenarios can
/// overflow; 16 MiB keeps `--jobs 4` behavior identical to `--jobs 1`.
const SIM_WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;

#[derive(Parser)]
#[command(
    name = "canban-sim",
    about = "Deterministic Simulation Testing (DST) runner for Canban"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

/// Configuration arguments for `canban-sim run`.
#[derive(clap::Args, Clone, Debug)]
struct RunArgs {
    /// Optional scenario name (e.g. `remote_faults`, `transport_auth`, `workspaces_delivery`, `project_import_export`, `sessions_and_adoption`, `review_and_events`, `scheduler_cross_contention`, `ui_hover_stability`, `chaos`).
    /// Omit to run one complete round (all 18 scripted scenarios + chaos).
    #[arg(long)]
    scenario: Option<String>,
    /// Deterministic seed (default: 2026). Pass a failing seed to replay it exactly.
    #[arg(long, default_value_t = 2026)]
    seed: u64,
    /// Number of consecutive seeds per scenario (default: 1).
    #[arg(long, default_value_t = 1)]
    seeds: u64,
    /// Parallel worker threads (default: 1; e.g. `--jobs 4`).
    #[arg(long, default_value_t = 1, overrides_with = "jobs")]
    jobs: usize,
    /// Operations per chaos run.
    #[arg(long, default_value_t = 40)]
    ops: usize,
    /// When a `chaos` seed fails, automatically run deterministic prefix+ddmin shrinking.
    #[arg(long)]
    shrink: bool,
    /// Optional file of previously recorded failing seeds (e.g. `failed-seeds.txt`) to replay.
    #[arg(long)]
    replay_file: Option<PathBuf>,
    /// Keep running remaining seeds after a failure instead of stopping immediately.
    #[arg(long)]
    continue_on_error: bool,
    /// Optional per-seed wall-clock watchdog timeout in seconds (aborts & logs hung seeds).
    #[arg(long)]
    seed_timeout: Option<u64>,
    /// Print aggregated property coverage and assert required properties were hit.
    #[arg(long)]
    assert_coverage: bool,
    /// Additional required coverage property names to verify (repeatable).
    #[arg(long)]
    require_coverage: Vec<String>,
    /// Directory where failure logs and `failed-seeds.txt` are persisted.
    #[arg(long, default_value = ".local/sim-failures")]
    trace_dir: PathBuf,
    /// Optional path to write a structured JSON summary report (written on both pass and fail).
    #[arg(long)]
    report_json: Option<PathBuf>,
    /// Optional peak RSS ceiling in MiB; fails the run if process peak RSS exceeds this limit.
    #[arg(long)]
    max_rss_mib: Option<u64>,
    /// Optional virtual address space ceiling in MiB (`RLIMIT_AS` on Linux) for nightly soak.
    #[arg(long)]
    max_as_mib: Option<u64>,
}

impl Default for RunArgs {
    fn default() -> Self {
        Self {
            scenario: None,
            seed: 2026,
            seeds: 1,
            jobs: 1,
            ops: 40,
            shrink: false,
            replay_file: None,
            continue_on_error: false,
            seed_timeout: None,
            assert_coverage: false,
            require_coverage: Vec::new(),
            trace_dir: PathBuf::from(".local/sim-failures"),
            report_json: None,
            max_rss_mib: None,
            max_as_mib: None,
        }
    }
}

/// Configuration arguments for `canban-sim random`.
#[derive(clap::Args, Clone, Debug)]
struct RandomArgs {
    /// Stop immediately on the first failing seed instead of continuing until Ctrl-C.
    #[arg(long, short = 'x')]
    fail_fast: bool,
    /// Target scenario: `chaos` (default), `all` (random mix of all 18 scripted + chaos), or a specific scenario name.
    #[arg(long, default_value = "chaos")]
    scenario: String,
    /// Optional cap on total seeds (omit to run continuously until Ctrl-C).
    #[arg(long)]
    seeds: Option<u64>,
    /// Optional wall-clock budget in seconds.
    #[arg(long)]
    duration: Option<u64>,
    /// Parallel worker threads (default: 1; e.g. `--jobs 4`).
    #[arg(long, default_value_t = 1, overrides_with = "jobs")]
    jobs: usize,
    /// Number of random operations per chaos seed.
    #[arg(long, default_value_t = 40)]
    ops: usize,
    /// Optional deterministic master seed controlling the generated `(scenario, seed)` sequence.
    #[arg(long)]
    master_seed: Option<u64>,
    /// Optional per-seed wall-clock watchdog timeout in seconds (aborts & logs hung seeds).
    #[arg(long)]
    seed_timeout: Option<u64>,
    /// Print aggregated property coverage and assert required properties were hit.
    #[arg(long)]
    assert_coverage: bool,
    /// Additional required coverage property names to verify (repeatable).
    #[arg(long)]
    require_coverage: Vec<String>,
    /// Automatically shrink failing `chaos` seeds (with bounded step/time budget) and print
    /// the minimized op sequence + exact repro command.
    #[arg(long)]
    auto_shrink: bool,
    /// Directory where failure logs and `failed-seeds.txt` are persisted.
    #[arg(long, default_value = ".local/sim-failures")]
    trace_dir: PathBuf,
    /// Optional path to write a structured JSON summary report (written on both pass and fail).
    #[arg(long)]
    report_json: Option<PathBuf>,
    /// Optional peak RSS ceiling in MiB; fails the run if process peak RSS exceeds this limit.
    #[arg(long)]
    max_rss_mib: Option<u64>,
    /// Optional virtual address space ceiling in MiB (`RLIMIT_AS` on Linux) for nightly soak.
    #[arg(long)]
    max_as_mib: Option<u64>,
}

/// Configuration arguments for `canban-sim perf`.
#[derive(clap::Args, Clone, Debug)]
struct PerfArgs {
    /// Deterministic seed (default: 2026).
    #[arg(long, default_value_t = 2026)]
    seed: u64,
    /// Number of deterministic workload operations (default: 40).
    #[arg(long, default_value_t = 40)]
    ops: usize,
    /// Fixed one-way link latency in milliseconds (default: 150).
    #[arg(long, default_value_t = 150)]
    rtt_ms: u64,
    /// Enforce deterministic performance and message-amplification budgets (exit non-zero on violation).
    #[arg(long)]
    assert_budgets: bool,
    /// Optional path to write a structured JSON performance report (written on both pass and fail).
    #[arg(long)]
    report_json: Option<PathBuf>,
}

/// Configuration arguments for `canban-sim fuzz`.
#[derive(clap::Args, Clone, Debug)]
struct FuzzArgs {
    /// Deterministic seed (default: 2026).
    #[arg(long, default_value_t = 2026)]
    seed: u64,
    /// Operations per target (default: 10000).
    #[arg(long, default_value_t = canban_sim::fuzz::DEFAULT_FUZZ_OPS)]
    ops: usize,
    /// Target subsystem: `all`, `committed_writes`, `sync_outbox_replay`, `transport_framing`, or `workflow_migration`.
    #[arg(long, default_value = "all")]
    target: String,
    /// Fast smoke mode (uses the standard 10,000-op smoke budget per target).
    #[arg(long)]
    smoke: bool,
    /// Optional path to write a structured JSON fuzz report (written on both pass and fail).
    #[arg(long)]
    report_json: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Command {
    /// Run one complete deterministic simulation round (all 18 scripted scenarios + chaos),
    /// or replay a specific `--seed` / `--scenario` or `--replay-file`.
    Run(RunArgs),
    /// Run a fixed deterministic multi-host performance & message-amplification benchmark.
    Perf(PerfArgs),
    /// Run sub-second deterministic subsystem micro-fuzzers (10,000+ ops/target).
    Fuzz(FuzzArgs),
    /// Intentionally trigger a known invariant violation and exit non-zero (`[CANARY]`)
    /// to verify CI/soak failure detection has not silently rotted.
    Canary,
    /// Shrink a failing `chaos` seed down to a minimal reproducing operation sequence.
    Shrink {
        /// Failing chaos seed to minimize.
        #[arg(long)]
        seed: u64,
        /// Original operation budget of the failing chaos run.
        #[arg(long, default_value_t = 40)]
        ops: usize,
    },
    /// Continuously run random-seed simulations until Ctrl-C, printing failing seeds
    /// (pass `--fail-fast` to stop immediately on the first failure).
    Random(RandomArgs),
    /// Replay every regression seed recorded in a corpus file (`<scenario> <seed> [ops]`).
    Corpus {
        /// Path to the corpus file (default: `crates/sim/corpus/regressions.txt`).
        #[arg(long, default_value = DEFAULT_CORPUS_FILE)]
        file: PathBuf,
        /// Parallel worker threads (default: 1; e.g. `--jobs 4`).
        #[arg(long, default_value_t = 1, overrides_with = "jobs")]
        jobs: usize,
        /// Default operations count when a corpus line omits `[ops]`.
        #[arg(long, default_value_t = 40)]
        ops: usize,
        /// Optional per-seed wall-clock watchdog timeout in seconds (aborts & logs hung seeds).
        #[arg(long)]
        seed_timeout: Option<u64>,
        /// Directory where failure logs and `failed-seeds.txt` are persisted.
        #[arg(long, default_value = ".local/sim-failures")]
        trace_dir: PathBuf,
        /// Optional path to write a structured JSON summary report (written on both pass and fail).
        #[arg(long)]
        report_json: Option<PathBuf>,
        /// Optional peak RSS ceiling in MiB; fails the run if process peak RSS exceeds this limit.
        #[arg(long)]
        max_rss_mib: Option<u64>,
        /// Optional virtual address space ceiling in MiB (`RLIMIT_AS` on Linux) for nightly soak.
        #[arg(long)]
        max_as_mib: Option<u64>,
    },
    /// Internal single-seed worker invoked by multi-seed / parallel runners so every seed starts
    /// with a fresh process-global Tokio `OwnedTasks` ID counter (`NEXT_ID == 1`), preventing
    /// cross-thread shard-drop-order nondeterminism on `turmoil::Sim::crash` / `bounce`.
    #[command(hide = true, name = "internal-seed-worker")]
    InternalSeedWorker {
        #[arg(long)]
        scenario: String,
        #[arg(long)]
        seed: u64,
        #[arg(long, default_value_t = 40)]
        ops: usize,
        #[arg(long)]
        result_json: PathBuf,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReplayEntry {
    scenario: Scenario,
    seed: u64,
    ops: usize,
}

#[derive(Clone, Debug)]
struct ActiveSeed {
    scenario: &'static str,
    seed: u64,
    ops: usize,
    started: Instant,
}

type TimeoutHook = Arc<dyn Fn(&ActiveSeed, Duration, &anyhow::Error) + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct NamedCount {
    name: String,
    count: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ArmedVsFiredEntry {
    name: String,
    armed: u64,
    fired: u64,
    vacuous: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CoverageHighlights {
    delivery_batch_entered: u64,
    shell_executed: u64,
    read_your_writes_checked: u64,
    at_most_once_checked: u64,
    committed_durability_checked: u64,
    natural_quiesce_recovered: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CoverageReport {
    distinct_properties: usize,
    required_passed: usize,
    required_total: usize,
    missing_required: Vec<String>,
    coverage_gate_passed: bool,
    never_gate_passed: bool,
    never_violations: Vec<NamedCount>,
    vacuous_faults: Vec<String>,
    vacuous_fault_seeds: BTreeMap<String, Vec<String>>,
    armed_vs_fired: Vec<ArmedVsFiredEntry>,
    cold_top_10: Vec<NamedCount>,
    highlights: CoverageHighlights,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ShrunkReport {
    orig_ops: usize,
    shrunk_ops: usize,
    digest: Option<String>,
    ops_lines: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FailureReport {
    scenario: String,
    seed: u64,
    ops: usize,
    profile: Option<String>,
    error: String,
    fingerprint: String,
    digest: Option<String>,
    timed_out: bool,
    shrunk: Option<ShrunkReport>,
    hotspots: Option<trace::FailureHotspotSummary>,
}

#[derive(Clone, Debug, PartialEq)]
struct SeedDigest {
    scenario: &'static str,
    seed: u64,
    ops: usize,
    digest: u64,
    elapsed_secs: f64,
    vacuous_faults: Vec<String>,
}

// Collect only for requested, bounded reports. Sort by replay identity so
// completing the same seeds in a different worker order produces the same array.
#[derive(Clone)]
struct SeedDigests(Option<Arc<Mutex<Vec<SeedDigest>>>>);

impl SeedDigests {
    fn new(enabled: bool) -> Self {
        Self(enabled.then(|| Arc::new(Mutex::new(Vec::new()))))
    }

    fn record(
        &self,
        scenario: Scenario,
        seed: u64,
        ops: usize,
        digest: u64,
        elapsed_secs: f64,
        vacuous_faults: Vec<String>,
    ) {
        if let Some(rows) = &self.0 {
            rows.lock().unwrap().push(SeedDigest {
                scenario: scenario.name(),
                seed,
                ops,
                digest,
                elapsed_secs,
                vacuous_faults,
            });
        }
    }

    fn report(&self) -> Vec<SeedDigest> {
        // The watchdog must be able to write a partial report even if a worker is stuck.
        let mut rows = self
            .0
            .as_ref()
            .and_then(|rows| rows.try_lock().ok().map(|rows| rows.clone()))
            .unwrap_or_default();
        rows.sort_unstable_by_key(|row| (row.scenario, row.seed, row.ops, row.digest));
        rows
    }
}

// Tracks per-fault seed labels for any seed that armed a fault without firing it.
// Because aggregate `fired == 0` implies every individual seed had `fired == 0`,
// filtering this map by aggregate `vacuous_faults` yields the exact triggering seed(s).
#[derive(Clone, Default)]
struct VacuousFaultSeeds(Arc<Mutex<BTreeMap<String, BTreeSet<String>>>>);

impl VacuousFaultSeeds {
    fn new() -> Self {
        Self::default()
    }

    fn record(&self, scenario: Scenario, seed: u64, ops: usize, faults: &[String]) {
        if faults.is_empty() {
            return;
        }
        let label = format!("{} seed={seed} ops={ops}", scenario.name());
        let mut map = self.0.lock().unwrap();
        for fault in faults {
            map.entry(fault.clone()).or_default().insert(label.clone());
        }
    }

    fn for_vacuous_faults(&self, vacuous_faults: &[String]) -> BTreeMap<String, Vec<String>> {
        if vacuous_faults.is_empty() {
            return BTreeMap::new();
        }
        let Ok(guard) = self.0.try_lock() else {
            return BTreeMap::new();
        };
        let mut out = BTreeMap::new();
        for fault in vacuous_faults {
            if let Some(seeds) = guard.get(fault) {
                out.insert(fault.clone(), seeds.iter().cloned().collect());
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RssSnapshot {
    current_rss_kib: u64,
    peak_rss_kib: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RssReport {
    start_rss_kib: u64,
    end_rss_kib: u64,
    rss_growth_kib: i64,
    max_rss_kib: u64,
}

impl RssReport {
    fn from_snapshots(start: RssSnapshot, end: RssSnapshot) -> Self {
        let start_rss_kib = start.current_rss_kib;
        let end_rss_kib = end.current_rss_kib;
        let max_rss_kib = start
            .peak_rss_kib
            .max(end.peak_rss_kib)
            .max(start_rss_kib)
            .max(end_rss_kib);
        let rss_growth_kib = (end_rss_kib as i64).saturating_sub(start_rss_kib as i64);
        Self {
            start_rss_kib,
            end_rss_kib,
            rss_growth_kib,
            max_rss_kib,
        }
    }
}

#[cfg(target_os = "linux")]
fn sample_process_rss() -> RssSnapshot {
    let mut current_rss_kib = 0u64;
    let mut peak_rss_kib = 0u64;
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                current_rss_kib = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
            } else if let Some(rest) = line.strip_prefix("VmHWM:") {
                peak_rss_kib = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
            }
        }
    }
    RssSnapshot {
        current_rss_kib,
        peak_rss_kib: peak_rss_kib.max(current_rss_kib),
    }
}

#[cfg(target_os = "macos")]
fn sample_process_rss() -> RssSnapshot {
    #[repr(C)]
    struct Timeval {
        tv_sec: i64,
        tv_usec: i32,
    }
    #[repr(C)]
    struct Rusage {
        ru_utime: Timeval,
        ru_stime: Timeval,
        ru_maxrss: i64,
        ru_rest: [i64; 13],
    }
    unsafe extern "C" {
        fn getrusage(who: i32, usage: *mut Rusage) -> i32;
    }
    const RUSAGE_SELF: i32 = 0;
    let mut usage = std::mem::MaybeUninit::<Rusage>::zeroed();
    // SAFETY: `getrusage(RUSAGE_SELF, &mut usage)` writes a valid `rusage` struct on success.
    let rc = unsafe { getrusage(RUSAGE_SELF, usage.as_mut_ptr()) };
    if rc == 0 {
        let usage = unsafe { usage.assume_init() };
        // macOS reports `ru_maxrss` in bytes.
        let peak_rss_kib = u64::try_from(usage.ru_maxrss).unwrap_or(0) / 1024;
        RssSnapshot {
            current_rss_kib: peak_rss_kib,
            peak_rss_kib,
        }
    } else {
        RssSnapshot::default()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn sample_process_rss() -> RssSnapshot {
    RssSnapshot::default()
}

fn check_max_rss_gate(rss: RssReport, max_rss_mib: Option<u64>) -> Result<()> {
    let Some(limit_mib) = max_rss_mib else {
        return Ok(());
    };
    let limit_kib = limit_mib.saturating_mul(1024);
    if rss.max_rss_kib > limit_kib {
        let peak_mib = rss.max_rss_kib as f64 / 1024.0;
        bail!(
            "Peak RSS gate FAILED: peak RSS {peak_mib:.1} MiB ({} KiB) exceeded --max-rss-mib {limit_mib} ({limit_kib} KiB) [start={} KiB, end={} KiB, growth={:+} KiB]",
            rss.max_rss_kib,
            rss.start_rss_kib,
            rss.end_rss_kib,
            rss.rss_growth_kib,
        );
    }
    Ok(())
}

/// Strict end-of-run open file descriptor delta ceiling (after all worker threads and
/// `SimWorld` instances have been dropped). Catches leaked SQLite handles, sockets, or temp files.
const MAX_END_OF_RUN_FD_DELTA: i64 = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FdReport {
    start_fds: Option<usize>,
    end_fds: Option<usize>,
    fd_delta: Option<i64>,
}

impl FdReport {
    fn from_samples(start_fds: Option<usize>, end_fds: Option<usize>) -> Self {
        let fd_delta = match (start_fds, end_fds) {
            (Some(s), Some(e)) => Some((e as i64).saturating_sub(s as i64)),
            _ => None,
        };
        Self {
            start_fds,
            end_fds,
            fd_delta,
        }
    }
}

fn sample_open_fd_count() -> Option<usize> {
    canban_sim::world::SimWorld::sample_open_fd_count()
}

fn check_end_of_run_fd_gate(fd: FdReport) -> Result<()> {
    if let (Some(start), Some(end), Some(delta)) = (fd.start_fds, fd.end_fds, fd.fd_delta)
        && delta > MAX_END_OF_RUN_FD_DELTA
    {
        bail!(
            "End-of-run FD leak gate FAILED: open FD delta {delta:+} exceeded ceiling +{MAX_END_OF_RUN_FD_DELTA} (start={start}, end={end})"
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn apply_max_as_mib(max_as_mib: Option<u64>) -> Result<()> {
    let Some(limit_mib) = max_as_mib else {
        return Ok(());
    };
    #[repr(C)]
    struct Rlimit {
        rlim_cur: u64,
        rlim_max: u64,
    }
    unsafe extern "C" {
        fn getrlimit(resource: i32, rlim: *mut Rlimit) -> i32;
        fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
    }
    // Linux `RLIMIT_AS` == 9 across architectures.
    const RLIMIT_AS: i32 = 9;
    let limit_bytes = limit_mib
        .checked_mul(1024 * 1024)
        .context("--max-as-mib overflowed u64 bytes")?;
    let mut cur = Rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `getrlimit` populates `cur` with current `RLIMIT_AS` soft/hard limits.
    if unsafe { getrlimit(RLIMIT_AS, &mut cur) } != 0 {
        bail!(
            "Failed to query RLIMIT_AS via getrlimit: {}",
            io::Error::last_os_error()
        );
    }
    let new_lim = Rlimit {
        rlim_cur: limit_bytes.min(cur.rlim_max),
        rlim_max: cur.rlim_max,
    };
    // SAFETY: `setrlimit` applies a valid `Rlimit` with `rlim_cur <= rlim_max`.
    if unsafe { setrlimit(RLIMIT_AS, &new_lim) } != 0 {
        bail!(
            "Failed to apply --max-as-mib {limit_mib} ({limit_bytes} bytes) via setrlimit(RLIMIT_AS): {}",
            io::Error::last_os_error()
        );
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn apply_max_as_mib(max_as_mib: Option<u64>) -> Result<()> {
    if let Some(limit_mib) = max_as_mib {
        eprintln!(
            "WARNING: --max-as-mib {limit_mib} (RLIMIT_AS) is only enforced on Linux; ignoring on this platform."
        );
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
struct SimReport {
    command: &'static str,
    scenario: String,
    master_seed: Option<u64>,
    ops: usize,
    duration_secs: Option<u64>,
    elapsed_secs: f64,
    passed: u64,
    failed: u64,
    timed_out: u64,
    total: u64,
    rss: RssReport,
    fd: FdReport,
    coverage: CoverageReport,
    successful_seeds: Vec<SeedDigest>,
    failures: Vec<FailureReport>,
}

impl SimReport {
    fn to_json(&self) -> serde_json::Value {
        let never_violations: Vec<serde_json::Value> = self
            .coverage
            .never_violations
            .iter()
            .map(|v| serde_json::json!({ "name": v.name, "count": v.count }))
            .collect();
        let armed_vs_fired: Vec<serde_json::Value> = self
            .coverage
            .armed_vs_fired
            .iter()
            .map(|row| {
                serde_json::json!({
                    "name": row.name,
                    "armed": row.armed,
                    "fired": row.fired,
                    "vacuous": row.vacuous,
                })
            })
            .collect();
        let cold_top_10: Vec<serde_json::Value> = self
            .coverage
            .cold_top_10
            .iter()
            .map(|row| serde_json::json!({ "name": row.name, "count": row.count }))
            .collect();
        let failures: Vec<serde_json::Value> = self
            .failures
            .iter()
            .map(|f| {
                let shrunk = f.shrunk.as_ref().map(|s| {
                    serde_json::json!({
                        "orig_ops": s.orig_ops,
                        "shrunk_ops": s.shrunk_ops,
                        "digest": s.digest,
                        "ops_lines": s.ops_lines,
                    })
                });
                let hotspots = f
                    .hotspots
                    .as_ref()
                    .map(trace::FailureHotspotSummary::to_json);
                serde_json::json!({
                    "scenario": f.scenario,
                    "seed": f.seed,
                    "ops": f.ops,
                    "profile": f.profile,
                    "error": f.error,
                    "fingerprint": f.fingerprint,
                    "digest": f.digest,
                    "timed_out": f.timed_out,
                    "shrunk": shrunk,
                    "hotspots": hotspots,
                })
            })
            .collect();
        serde_json::json!({
            "command": self.command,
            "scenario": self.scenario,
            "master_seed": self.master_seed,
            "ops": self.ops,
            "duration_secs": self.duration_secs,
            "elapsed_secs": (self.elapsed_secs * 1000.0).round() / 1000.0,
            "passed": self.passed,
            "failed": self.failed,
            "timed_out": self.timed_out,
            "total": self.total,
            "rss": {
                "start_rss_kib": self.rss.start_rss_kib,
                "end_rss_kib": self.rss.end_rss_kib,
                "rss_growth_kib": self.rss.rss_growth_kib,
                "max_rss_kib": self.rss.max_rss_kib,
            },
            "fd": {
                "start_fds": self.fd.start_fds,
                "end_fds": self.fd.end_fds,
                "fd_delta": self.fd.fd_delta,
            },
            "coverage": {
                "distinct_properties": self.coverage.distinct_properties,
                "required_passed": self.coverage.required_passed,
                "required_total": self.coverage.required_total,
                "missing_required": self.coverage.missing_required,
                "coverage_gate_passed": self.coverage.coverage_gate_passed,
                "never_gate_passed": self.coverage.never_gate_passed,
                "never_violations": never_violations,
                "vacuous_faults": self.coverage.vacuous_faults,
                "vacuous_fault_seeds": self.coverage.vacuous_fault_seeds,
                "armed_vs_fired": armed_vs_fired,
                "cold_top_10": cold_top_10,
                "highlights": {
                    "delivery_batch_entered": self.coverage.highlights.delivery_batch_entered,
                    "shell_executed": self.coverage.highlights.shell_executed,
                    "read_your_writes_checked": self.coverage.highlights.read_your_writes_checked,
                    "at_most_once_checked": self.coverage.highlights.at_most_once_checked,
                    "committed_durability_checked": self.coverage.highlights.committed_durability_checked,
                    "natural_quiesce_recovered": self.coverage.highlights.natural_quiesce_recovered,
                },
            },
            "successful_seeds": self.successful_seeds.iter().map(|run| serde_json::json!({
                "scenario": run.scenario,
                "seed": run.seed,
                "ops": run.ops,
                "digest": format!("{:#018x}", run.digest),
                "elapsed_secs": (run.elapsed_secs * 1000.0).round() / 1000.0,
                "vacuous_faults": run.vacuous_faults,
            })).collect::<Vec<_>>(),
            "failures": failures,
        })
    }
}

fn extract_digest_from_error(err: &str) -> Option<String> {
    err.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Digest:")?.trim();
        (!rest.is_empty()).then(|| rest.to_owned())
    })
}

fn build_failure_report(
    scenario: &str,
    seed: u64,
    ops: usize,
    error: String,
    timed_out: bool,
    shrunk: Option<ShrunkReport>,
) -> FailureReport {
    let profile = (scenario == "chaos").then(|| scenarios::chaos::profile_name(seed));
    let fingerprint = scenarios::chaos::error_class_fingerprint(&error);
    let digest = extract_digest_from_error(&error);
    let hotspots = trace::FailureHotspotSummary::parse_from_error(&error);
    FailureReport {
        scenario: scenario.to_owned(),
        seed,
        ops,
        profile,
        error,
        fingerprint,
        digest,
        timed_out,
        shrunk,
        hotspots,
    }
}

fn build_shrunk_report(report: &scenarios::chaos::ShrinkReport) -> ShrunkReport {
    let ops_lines = report
        .ops
        .iter()
        .enumerate()
        .map(|(idx, op)| format!("[{idx:02}] {op:?}"))
        .collect();
    ShrunkReport {
        orig_ops: report.original_len,
        shrunk_ops: report.minimized_len,
        digest: extract_digest_from_error(&report.error),
        ops_lines,
    }
}

fn build_coverage_report(
    tracker: &CoverageTracker,
    assert_coverage: bool,
    extra_required: &[String],
    required_properties: &[&str],
    vacuous_seeds: Option<&VacuousFaultSeeds>,
) -> CoverageReport {
    let mut required: Vec<&str> = Vec::new();
    if assert_coverage {
        required.extend_from_slice(required_properties);
    }
    for prop in extra_required {
        required.push(prop.as_str());
    }
    let required_total = required.len();
    let missing_required: Vec<String> = required
        .iter()
        .copied()
        .filter(|p| tracker.count(p) == 0)
        .map(str::to_owned)
        .collect();
    let required_passed = required_total.saturating_sub(missing_required.len());
    let never_violations: Vec<NamedCount> =
        match tracker.assert_never_zero(NEVER_COVERAGE_PROPERTIES) {
            Ok(()) => Vec::new(),
            Err(violations) => violations
                .into_iter()
                .map(|(name, count)| NamedCount { name, count })
                .collect(),
        };
    let never_gate_passed = never_violations.is_empty();
    let vacuous_faults = tracker.vacuous_armed_faults();
    let vacuous_fault_seeds = vacuous_seeds
        .map(|tracker| tracker.for_vacuous_faults(&vacuous_faults))
        .unwrap_or_default();
    let coverage_gate_passed = if assert_coverage {
        missing_required.is_empty() && never_gate_passed && vacuous_faults.is_empty()
    } else if !extra_required.is_empty() {
        missing_required.is_empty()
    } else {
        true
    };
    let armed_vs_fired = tracker
        .armed_vs_fired_report()
        .into_iter()
        .map(|row| ArmedVsFiredEntry {
            name: row.name,
            armed: row.armed,
            fired: row.fired,
            vacuous: row.vacuous,
        })
        .collect();
    let cold_top_10 = tracker
        .cold_properties(COLD_PROPERTIES_TOP_N)
        .into_iter()
        .map(|(name, count)| NamedCount { name, count })
        .collect();
    CoverageReport {
        distinct_properties: tracker.counts().len(),
        required_passed,
        required_total,
        missing_required,
        coverage_gate_passed,
        never_gate_passed,
        never_violations,
        vacuous_faults,
        vacuous_fault_seeds,
        armed_vs_fired,
        cold_top_10,
        highlights: CoverageHighlights {
            delivery_batch_entered: tracker.count("chaos.delivery_batch_entered"),
            shell_executed: tracker.count("exec.shell_executed"),
            read_your_writes_checked: tracker.count("oracle.read_your_writes_checked"),
            at_most_once_checked: tracker.count("oracle.at_most_once_checked"),
            committed_durability_checked: tracker.count("oracle.committed_durability_checked"),
            natural_quiesce_recovered: tracker.count("chaos.natural_quiesce_recovered"),
        },
    }
}

fn write_report_json(path: &Path, report: &SimReport) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create report directory {}", parent.display()))?;
    }
    let payload = serde_json::to_string_pretty(&report.to_json())
        .context("serialize simulation JSON report")?;
    std::fs::write(path, format!("{payload}\n"))
        .with_context(|| format!("write simulation JSON report {}", path.display()))?;
    Ok(())
}

fn persist_optional_report(
    report_json: Option<&Path>,
    report: &SimReport,
    propagate_error: bool,
) -> Result<()> {
    let Some(path) = report_json else {
        return Ok(());
    };
    if let Err(err) = write_report_json(path, report) {
        eprintln!(
            "ERROR: failed to write --report-json {}: {err:#}",
            path.display()
        );
        if propagate_error {
            return Err(err);
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct CorpusFailure {
    index: usize,
    entry: ReplayEntry,
    replay: String,
    report: FailureReport,
}

#[derive(Clone, Debug)]
struct SuiteFailure {
    index: usize,
    seed: u64,
    scenario: &'static str,
    ops: usize,
    replay: String,
    report: FailureReport,
}

#[derive(Clone, Debug)]
struct RandomFailure {
    seed: u64,
    scenario: String,
    replay: String,
    report: FailureReport,
}

struct WatchdogHandle {
    active: Arc<Mutex<BTreeMap<usize, ActiveSeed>>>,
    done: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WatchdogHandle {
    fn start(
        timeout_secs: Option<u64>,
        trace_dir: PathBuf,
        on_timeout: Option<TimeoutHook>,
    ) -> Self {
        let active: Arc<Mutex<BTreeMap<usize, ActiveSeed>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let done = Arc::new(AtomicBool::new(false));
        let thread = timeout_secs.filter(|&s| s > 0).map(|secs| {
            let active_ref = Arc::clone(&active);
            let done_ref = Arc::clone(&done);
            let limit = Duration::from_secs(secs);
            std::thread::spawn(move || {
                while !done_ref.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(200));
                    if done_ref.load(Ordering::Relaxed) {
                        break;
                    }
                    let timed_out = {
                        let guard = active_ref.lock().unwrap();
                        guard.iter().find_map(|(&worker_id, item)| {
                            let elapsed = item.started.elapsed();
                            (elapsed >= limit).then(|| (worker_id, item.clone(), elapsed))
                        })
                    };
                    if let Some((worker_id, item, elapsed)) = timed_out {
                        let replay = replay_cmd(item.seed, item.scenario, item.ops);
                        let err = anyhow!(
                            "SEED TIMEOUT: worker w{worker_id} exceeded --seed-timeout {secs}s (elapsed {:.2}s) on scenario={} seed={} ops={}",
                            elapsed.as_secs_f64(),
                            item.scenario,
                            item.seed,
                            item.ops,
                        );
                        let saved =
                            write_failure_log(&trace_dir, item.seed, item.scenario, item.ops, &err);
                        if let Some(ref hook) = on_timeout {
                            hook(&item, elapsed, &err);
                        }
                        eprintln!(
                            "\n=== CANBAN DST SEED TIMEOUT ===\nWorker:   w{worker_id}\nScenario: {}\nSeed:     {}\nOps:      {}\nElapsed:  {:.2}s (limit: {secs}s)\nReplay:   {replay}\n{}",
                            item.scenario,
                            item.seed,
                            item.ops,
                            elapsed.as_secs_f64(),
                            saved
                                .map(|p| format!("Log:      {}\n", p.display()))
                                .unwrap_or_default()
                        );
                        let _ = io::stderr().flush();
                        let _ = io::stdout().flush();
                        std::process::exit(124);
                    }
                }
            })
        });
        Self {
            active,
            done,
            thread,
        }
    }

    fn begin_seed(&self, worker_id: usize, sc: Scenario, seed: u64, ops: usize) {
        self.active.lock().unwrap().insert(
            worker_id,
            ActiveSeed {
                scenario: sc.name(),
                seed,
                ops,
                started: Instant::now(),
            },
        );
    }

    fn end_seed(&self, worker_id: usize) {
        self.active.lock().unwrap().remove(&worker_id);
    }
}

impl Drop for WatchdogHandle {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn replay_cmd(seed: u64, scenario: &str, ops: usize) -> String {
    if scenario == "chaos" {
        format!("mise run sim -- --seed {seed} --scenario chaos --ops {ops}")
    } else {
        format!("mise run sim -- --seed {seed} --scenario {scenario}")
    }
}

fn failure_log_filename(scenario: &str, seed: u64, ops: usize) -> String {
    format!("{scenario}-seed-{seed}-ops-{ops}.log")
}

fn write_failure_log(
    dir: &Path,
    seed: u64,
    scenario: &str,
    ops: usize,
    err: &anyhow::Error,
) -> Option<PathBuf> {
    if std::fs::create_dir_all(dir).is_err() {
        return None;
    }
    let replay = replay_cmd(seed, scenario, ops);
    let path = dir.join(failure_log_filename(scenario, seed, ops));
    let body = format!(
        "=== CANBAN DST FAILURE ===\nScenario: {scenario}\nSeed: {seed}\nOps: {ops}\nReplay: {replay}\n\nError:\n{err:#}\n"
    );
    std::fs::write(&path, body).ok()?;
    let _guard = FAILED_SEEDS_LOCK.lock().unwrap();
    if let Ok(mut index) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("failed-seeds.txt"))
    {
        let _ = writeln!(
            index,
            "seed={seed} scenario={scenario} ops={ops} replay=\"{replay}\""
        );
    }
    Some(path)
}

fn format_panic_payload(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".into()
    }
}

struct SeedWorkerPayload {
    digest: std::result::Result<u64, String>,
    coverage: CoverageTracker,
    wire: WirePayloadTracker,
}

fn run_internal_seed_worker(
    scenario: String,
    seed: u64,
    ops: usize,
    result_json: PathBuf,
) -> Result<()> {
    let sc = Scenario::parse(&scenario)?;
    let (res, coverage, wire) = std::thread::Builder::new()
        .name("sim-seed-worker".into())
        .stack_size(SIM_WORKER_STACK_BYTES)
        .spawn(move || execute_seed_caught(sc, seed, ops))
        .context("spawn isolated seed worker thread")?
        .join()
        .map_err(|payload| anyhow!("PANIC: {}", format_panic_payload(payload.as_ref())))?;
    let payload = match res {
        Ok(digest) => serde_json::json!({
            "ok": true,
            "digest": digest,
            "coverage": coverage.to_worker_json(),
            "wire": wire.to_worker_json(),
        }),
        Err(err) => serde_json::json!({
            "ok": false,
            "error": format!("{err:#}"),
            "coverage": coverage.to_worker_json(),
            "wire": wire.to_worker_json(),
        }),
    };
    let encoded = serde_json::to_vec(&payload).context("serialize seed worker payload")?;
    std::fs::write(&result_json, encoded)
        .with_context(|| format!("write seed worker payload to {}", result_json.display()))?;
    Ok(())
}

/// Runs a single simulation seed in a fresh child `canban-sim internal-seed-worker` process so
/// process-global counters inside dependencies (notably Tokio's `OwnedTasks` 4-shard
/// `ShardedList` indexed by process-global `task::Id::NEXT_ID % 4`) always start at `1` and
/// cannot be scrambled across concurrent `--jobs > 1` worker threads or prior seeds.
fn execute_seed_isolated(
    sc: Scenario,
    seed: u64,
    ops: usize,
) -> (Result<u64>, CoverageTracker, WirePayloadTracker) {
    let run = || -> Result<SeedWorkerPayload> {
        let exe = std::env::current_exe().context("resolve current canban-sim executable")?;
        let result_file = tempfile::Builder::new()
            .prefix("canban-sim-worker-")
            .suffix(".json")
            .tempfile()
            .context("create temp result file for isolated seed worker")?;
        let result_path = result_file.path().to_path_buf();

        struct ChildGuard(Option<std::process::Child>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        let mut cmd = canban_exec::raw_command(exe);
        cmd.arg("internal-seed-worker")
            .arg("--scenario")
            .arg(sc.name())
            .arg("--seed")
            .arg(seed.to_string())
            .arg("--ops")
            .arg(ops.to_string())
            .arg("--result-json")
            .arg(&result_path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null());
        let child = cmd
            .spawn()
            .with_context(|| format!("spawn isolated worker for {} seed={seed}", sc.name()))?;
        let mut guard = ChildGuard(Some(child));
        let status = guard
            .0
            .as_mut()
            .expect("child present")
            .wait()
            .context("wait for isolated seed worker")?;
        guard.0 = None;
        if !status.success() {
            bail!(
                "isolated seed worker exited with {status} for {} seed={seed} ops={ops}",
                sc.name()
            );
        }
        let raw = std::fs::read(&result_path)
            .with_context(|| format!("read seed worker result from {}", result_path.display()))?;
        let val: serde_json::Value =
            serde_json::from_slice(&raw).context("decode seed worker payload JSON")?;
        let digest = if val["ok"].as_bool() == Some(true) {
            Ok(val["digest"]
                .as_u64()
                .ok_or_else(|| anyhow!("missing digest in seed worker payload"))?)
        } else {
            Err(val["error"]
                .as_str()
                .unwrap_or("isolated seed worker failed")
                .to_owned())
        };
        let coverage = CoverageTracker::from_worker_json(&val["coverage"])
            .context("decode seed worker coverage")?;
        let wire = WirePayloadTracker::from_worker_json(&val["wire"])
            .context("decode seed worker wire telemetry")?;
        Ok(SeedWorkerPayload {
            digest,
            coverage,
            wire,
        })
    };

    match run() {
        Ok(payload) => (
            payload.digest.map_err(anyhow::Error::msg),
            payload.coverage,
            payload.wire,
        ),
        Err(err) => (Err(err), CoverageTracker::new(), WirePayloadTracker::new()),
    }
}

fn execute_seed_caught(
    sc: Scenario,
    seed: u64,
    ops: usize,
) -> (Result<u64>, CoverageTracker, WirePayloadTracker) {
    trace::reset_thread_coverage();
    wire_telemetry::reset_thread_wire_telemetry();
    let mark_scopes: Vec<canban_types::dst_marks::MarkScope> = TRACKED_DST_MARKS
        .iter()
        .map(|&name| canban_types::dst_marks::check_mark(name))
        .collect();
    trace::record_coverage_hit("sim.scenario.started");
    trace::record_coverage_hit(&format!("sim.scenario.{}", sc.name()));
    let outcome = match catch_unwind(AssertUnwindSafe(|| scenarios::run_scenario(sc, seed, ops))) {
        Ok(Ok(digest)) => {
            trace::record_coverage_hit("sim.scenario.passed");
            Ok(digest)
        }
        Ok(Err(e)) => Err(e),
        Err(payload) => Err(anyhow!("PANIC: {}", format_panic_payload(payload.as_ref()))),
    };
    let mut cov = trace::take_thread_coverage();
    for scope in mark_scopes {
        let hits = scope.hits();
        if hits > 0 {
            cov.hit_n(&format!("dst_mark.{}", scope.name()), hits);
        }
    }
    let wire = wire_telemetry::take_thread_wire_telemetry();
    (outcome, cov, wire)
}

fn strip_inline_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_replay_line(line: &str, default_ops: usize) -> Result<Option<ReplayEntry>> {
    let trimmed = strip_inline_comment(line).trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains("seed=") || trimmed.contains("scenario=") {
        let mut seed: Option<u64> = None;
        let mut scenario: Option<Scenario> = None;
        let mut ops = default_ops;
        for token in trimmed.split_whitespace() {
            if let Some(val) = token.strip_prefix("seed=") {
                seed = Some(
                    val.parse::<u64>()
                        .with_context(|| format!("invalid seed '{val}'"))?,
                );
            } else if let Some(val) = token.strip_prefix("scenario=") {
                scenario = Some(Scenario::parse(val)?);
            } else if let Some(val) = token.strip_prefix("ops=") {
                ops = val
                    .parse::<usize>()
                    .with_context(|| format!("invalid ops '{val}'"))?;
            }
        }
        let seed = seed.with_context(|| format!("replay line missing seed=: {trimmed}"))?;
        let scenario =
            scenario.with_context(|| format!("replay line missing scenario=: {trimmed}"))?;
        return Ok(Some(ReplayEntry {
            scenario,
            seed,
            ops,
        }));
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() < 2 {
        bail!("invalid replay line (expected `<scenario> <seed> [ops]`): {trimmed}");
    }
    let scenario = Scenario::parse(parts[0])?;
    let seed = parts[1]
        .parse::<u64>()
        .with_context(|| format!("invalid seed '{}'", parts[1]))?;
    let ops = if let Some(ops_str) = parts.get(2) {
        ops_str
            .parse::<usize>()
            .with_context(|| format!("invalid ops '{ops_str}'"))?
    } else {
        default_ops
    };
    Ok(Some(ReplayEntry {
        scenario,
        seed,
        ops,
    }))
}

fn load_replay_file(path: &Path, default_ops: usize) -> Result<Vec<ReplayEntry>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read replay file {}", path.display()))?;
    let mut entries = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        if let Some(entry) = parse_replay_line(line, default_ops)
            .with_context(|| format!("{}:{}", path.display(), idx + 1))?
        {
            entries.push(entry);
        }
    }
    if entries.is_empty() {
        bail!(
            "replay file {} contained no runnable entries",
            path.display()
        );
    }
    Ok(entries)
}

const BASE_REQUIRED_COVERAGE: &[&str] = &[
    "sim.scenario.started",
    "sim.scenario.passed",
    "sim.canonical_digest_mixed",
    "oracle.quiescent_invariants_checked",
    "oracle.resource_leak_gate_checked",
    "oracle.sqlite_integrity_checked",
    "world.leak_gate.zero_active_turns_checked",
];

/// UI probe scenarios mount real desktop/mobile components without a `SimWorld`, so they
/// emit `sim.scenario.started` and `sim.scenario.passed` alongside their per-scenario
/// coverage keys rather than full `BASE_REQUIRED_COVERAGE`.
fn ui_probe_required_coverage(sc: Scenario) -> Vec<&'static str> {
    let mut keys = vec!["sim.scenario.started", "sim.scenario.passed"];
    keys.extend_from_slice(required_coverage_for_scenario(sc));
    keys
}

/// Additional full-suite coverage properties emitted by older scenarios that do not yet
/// define per-scenario `*_REQUIRED_COVERAGE` arrays, plus cross-scenario oracle properties.
/// Per-scenario properties are gathered mechanically from `Scenario::ALL_NAMED`.
const FULL_SUITE_EXTRA_REQUIRED_COVERAGE: &[&str] = &[
    "oracle.outbox_file_scanned",
    "oracle.committed_durability_checked",
    "notifications.non_empty_both_hosts",
    "workflow.rework",
    "workflow.stop",
    "remote_faults.three_way_auto_merge",
    "remote_faults.client_bounce_outbox_recovery",
    "github.collaborator_trust_gating",
    "github.pagination_multi_page",
    "env_sync.lww_converged",
    "workflow_faults.condition_external_pr_gated",
    "multi_client.two_client_three_way_auto_merge",
    "multi_client.device_local_preferences_isolated",
    "workspaces.worktree_created",
    "workspaces.files_host_routed",
    "workspaces.editor_survives_sync",
    "workspaces.files_atomic_retry",
    "workspaces.files_conflict_keeps_disk",
    "workspaces.files_save_as",
    "workspaces.files_download",
    "workspaces.files_list",
    "workflow.script_executed",
    "workflow.script_herdr_pty",
    "workflow.script_herdr_crash_recovery",
    "workflow.admit_checked",
    "delivery.merge_batch_passed",
    "delivery.test_failure_rework",
    "delivery.hold_auto_merge",
    "delivery.multi_card_batch",
    "delivery.conflict_evict",
    "delivery.squash_or_merge",
    "delivery.per_card_batch_provenance_verified",
    "delivery.sync_upstream_pushed",
    "bundle.exported",
    "bundle.managed_files_roundtrip",
    "bundle.github_linked_import",
    "bundle.schedules_multi_host",
    "bundle.imported_multi_host",
    "bundle.cross_host_ops_isolated",
    "bundle.project_archive_restore",
    "bundle.fault_recovery",
    "storage.full_sync_verified",
    "storage.fault_busy_rollback",
    "storage.fault_ioerror_rollback",
    "storage.fault_torn_wal_tail_recovery",
    "storage.fault_silent_page_bitflip_recovery",
    "storage.corrupt_outbox_recovery",
    "review.preview_checked",
    "review.agent_steered",
    "review.merged_cleanly",
    "review.draft_scope_isolated",
    "ask_reviewer.shell_metachar_blocked",
    "ask_reviewer.heterogeneous_target_persisted",
    "ask_reviewer.readonly_enforced",
    "ask_reviewer.draft_reconciled_non_destructive",
    "ask_reviewer.send_queue_steer_handoff",
    "ask_reviewer.worktree_violation_discards_staged",
    "ask_reviewer.cancel_timeout_restart_recovery",
    "github.pr_published",
    "github.pr_refreshed",
    "github.pr_merged",
    "github.pr_remote_merge_reconciled",
    "drafts.conflict_and_persistence",
    "events.journal_listed",
    "events.subscription_delivery_and_ack",
    "events.subscription_crash_retry",
    "oracle.committed_merge_batch_checked",
    // Phase 1A: backend DST migrations
    "card_automation.rank_move_compaction",
    "card_automation.resolve_reopen_auto_archive",
    "profile_removal.workflow_v15_migration_and_validation",
    "profile_removal.workflow_dispatch_modes_no_leaks",
    "profile_removal.task_chat_attribution_and_bot_only_mentions",
    "profile_removal.option1_passive_refs_and_legacy_tolerance",
    "profile_removal.config_migration_strips_roles",
    "env_sync.secret_masking_and_warm_pty",
    "workflow_faults.external_secret_stripping",
    "herdr.standalone_git_workbench",
    "delivery.manual_deliver_gc_and_target_advanced",
    // Phase 1B: Shadow UI Projection Oracles
    "oracle.ui_committed_writes_checked",
    "oracle.ui_index_checked",
    "oracle.ui_overview_checked",
    "oracle.ui_quick_merge_checked",
    "oracle.column_ranks_ordered_checked",
    "oracle.no_zombie_replaced_schedules_checked",
    // Phase 2A: core RPC, schedule, workflow & configuration session migrations
    "review_events.comments_notes_tags",
    "review_events.git_client_rpcs",
    "review_events.upstream_default_base_ref_verified",
    "bundle.project_crud_and_onboarding",
    "schedules_budget.crud_and_artifact_read",
    "schedules_budget.delete_and_archive_reconcile",
    // Phase 2B: GitHub browse/CI/intake
    "github.browse_and_references",
    "github.ci_fast_fail_and_cardless_issue",
    "github.intake_suppression_and_closure",
    // GitHub Issue #3: API polling efficiency, identity caching, tiered focus & rate-limit backoff
    "oracle.github_polling_checked",
    "github.cli.cached_identity",
    "github.pr.closed_skip",
    "github.pr.304_skip_subresources",
    "github.pr.fast_ci_only",
    "github.focus.tiered",
    "github.ratelimit.backoff",
    "github.notification.targeted_pr_refresh",
    // Cross-scenario ACP wire/tool oracles
    "oracle.acp_pre_steer_boundary_checked",
    "oracle.acp_unsolicited_idle_order_checked",
    "oracle.acp_tool_call_fidelity_checked",
    // Phase 7B: production dst_mark! coverage gates
    "dst_mark.multi_host.entity_claimed",
    "dst_mark.multi_host.push_lag_resync",
    "dst_mark.multi_host.route_resolved",
    "dst_mark.multi_host.rpc_connection_dropped",
    "dst_mark.multi_host.slot_disconnected",
    "dst_mark.noise.client_handshake_complete",
    "dst_mark.noise.client_handshake_start",
    "dst_mark.noise.host_key_mismatch",
    "dst_mark.noise.server_legacy_plaintext_rejected",
    "dst_mark.outbox.blocked_card_skipped_fifo",
    "dst_mark.outbox.coalesce_update_into_create",
    "dst_mark.outbox.conflict_blocks_card_fifo",
    "dst_mark.outbox.crash_recovery_requeues_inflight",
    "dst_mark.outbox.discard_unblocks_card_fifo",
    "dst_mark.outbox.idempotent_retry_reuses_key",
    "dst_mark.outbox.queue_cap_enforced",
    "dst_mark.outbox.retry_transient_connection_error",
    "dst_mark.storage.vfs_fsync_error",
    "dst_mark.storage.vfs_read_error",
    "dst_mark.storage.vfs_silent_page_bitflip",
    "dst_mark.storage.vfs_torn_wal_tail",
    "dst_mark.storage.wal_vfs_fsync_error_fired",
    "dst_mark.storage.wal_vfs_read_hook_armed",
    "dst_mark.storage.wal_vfs_torn_tail_fired",
    "dst_mark.storage.wal_vfs_write_error_fired",
    "dst_mark.transport.mux_connect_complete",
    "dst_mark.transport.mux_rpc_eof",
    "dst_mark.transport.mux_rpc_roundtrip",
    "dst_mark.transport.rpc_error_decoded",
    "dst_mark.web_engine.snapshot_hydrated",
    "dst_mark.web_engine.ws_connect_spawned",
    "dst_mark.web_engine.ws_ping_timeout_zombie_close",
    "dst_mark.web_engine.ws_reconnect_resync",
    "dst_mark.web_engine.ws_reconnect_scheduled",
    "dst_mark.workflow.conflict_rework_dispatched",
    "dst_mark.workflow.delivery_held",
    "dst_mark.workflow.migration_already_current",
    "dst_mark.workflow.migration_step_applied",
    "dst_mark.workflow.run_started",
    "dst_mark.workflow.run_stopped",
];

const RECLAIM_REQUIRED_COVERAGE: &[&str] = &[
    "reclaim.legacy_pty_agent_rejected",
    "reclaim.manual_shell_immune",
];

const SCHEDULER_CONTENTION_REQUIRED_COVERAGE: &[&str] = &[
    "sched_contention.natural_quiesce",
    "transport.local_framed_rpc",
    "oracle.read_your_writes_checked",
    "oracle.at_most_once_checked",
    "world.quiesce_natural",
];

const TRANSPORT_AUTH_REQUIRED_COVERAGE: &[&str] = &[
    "auth.invite_single_use",
    "auth.client_pair_persisted",
    "auth.duplicate_server_rejected",
    "auth.revoke_kicks_live_stream",
    "auth.client_revoked_auth_failed",
    "auth.rpc_app_error_preserves_connection",
    "auth.api_mismatch",
    "noise.host_key_pinning",
    "noise.wire_confidentiality",
    "noise.unauth_client_rejected",
    "noise.plaintext_rejected",
    "noise.tamper_rejected",
    "noise.tailscale_tofu_pinned",
    "noise.key_rotation_mismatch",
    "transport_auth.polling_fallback_and_discovery",
    "transport_auth.heartbeat_timeout_recovery",
    "transport_auth.stream_rst",
    "oracle.auth_failed_zero_dials_checked",
    "dst_mark.push_supervisor.retry_scheduled",
];

const UI_PERF_ASYNC_REQUIRED_COVERAGE: &[&str] = &[
    "ui_perf_async.board_fixture_1x",
    "ui_perf_async.board_fixture_5x",
    "ui_perf_async.review_fixture_1x",
    "ui_perf_async.review_fixture_5x",
    "ui_perf_async.board_drag_metadata_and_rejection",
    "ui_perf_async.review_refs_identity",
    "ui_perf_async.review_stage_pending_and_outcomes",
    "ui_perf_async.review_warm_loading",
    "ui_perf_async.review_stale_checkout",
    "ui_perf_async.board_startup",
    "ui_perf_async.surface_switch_retention",
    "ui_perf_async.optimistic_ttff_0ms_all_mutations",
    "ui_perf_async.optimistic_zero_flicker_monotonicity",
    "ui_perf_async.optimistic_rollback_and_failure_notice",
    "ui_perf_async.desktop_ux_invariants",
    "ui_perf_async.wan_card_edit_optimistic_and_unblocked",
    "ui_perf_async.new_card_direct_submit_with_popup_open",
    "ui_perf_async.right_sidebar_focus_robustness",
    "ui_perf_async.mutation_policy_exhaustive",
    "desktop_ui.chat_cache_lru_bounded",
    "desktop_ui.chat_delta_gap_recovered",
    "desktop_ui.concurrent_reload_queued",
    "ui_perf_async.conv_create_immediate_feedback_and_dedup",
    "ui_perf_async.conv_create_cross_host_concurrency",
    "ui_perf_async.conv_create_completion_and_cleanup",
    "ui_perf_async.conv_create_general_scope_and_dedup",
    "ui_perf_async.per_machine_general_multihost",
    "ui_perf_async.conv_create_failure_rollback_and_retry",
    "ui_perf_async.conv_create_offline_local_intent_queue",
    "ui_perf_async.mobile_conv_create_feedback_and_concurrency",
    "ui_perf_async.transient_refresh_and_mutation_decoupled",
    "ui_perf_async.committed_writes_and_settled_turns_reconcile",
    "ui_perf_async.deferred_outbox_wakeup_isolation_verified",
];

const MULTIHOST_CHAT_FASTPATH_REQUIRED_COVERAGE: &[&str] = &[
    "oracle.bots_invariants_checked",
    "oracle.bots_client_server_parity_checked",
    "multihost_chat_fastpath.high_latency_single_rtt_create",
    "multihost_chat_fastpath.high_latency_single_rtt_update_and_read",
    "multihost_chat_fastpath.high_latency_single_rtt_delete",
    "multihost_chat_fastpath.high_latency_single_rtt_send_steer_cancel",
    "multihost_chat_fastpath.mismatched_active_project_immediate_followup",
    "multihost_chat_fastpath.local_routing_under_remote_active_project",
    "multihost_chat_fastpath.per_machine_general_e2e_routing",
    "multihost_chat_fastpath.extreme_30s_rtt_single_rtt",
    "multihost_chat_fastpath.wan_handshake_subscribe_under_high_rtt",
    "multihost_chat_fastpath.next_retry_at_lifecycle",
    "multihost_chat_fastpath.remote_channel_rpc_routing",
    "multihost_chat_fastpath.agent_received_zero_extra_delay",
    "multihost_chat_fastpath.corrupt_byte_and_duplicate_frame_verified",
    "net.fault.corrupt_byte",
    "net.fault.duplicate_frame",
];

const MULTIHOST_UI_INTERACTION_REQUIRED_COVERAGE: &[&str] = &[
    "oracle.bots_invariants_checked",
    "oracle.acp_zero_duplicate_delivery_checked",
    "multihost_ui.issue1_zero_lag_remote_chat_and_deltas",
    "multihost_ui.issue2_composer_input_history",
    "multihost_ui.issue3_offline_local_intent_and_fifo_replay",
    "multihost_ui.issue4_cache_first_instant_switching",
    "multihost_ui.issue5_no_banners_and_compact_reconnect_status",
    "multihost_ui.webui_mounted_sync_engine_and_wan_bounds",
    "multihost_ui.webui_slow_wan_health_and_optimistic_online_chat",
    "multihost_ui.item4_lifecycle_queue_drain_and_dedup",
    "multihost_ui.item6_wan_jitter_and_monotonic_sync",
    "multihost_ui.item7_idle_zero_rpc_and_streaming_efficiency",
    "multihost_ui.item8_strict_virtual_clock_bounds",
    "wire_dedup.zero_duplicate_streaming_and_lists_verified",
    "content_parity.extreme_network_task_conv_bot_verified",
    "multihost_ui.desktop_sleep_resume_webui_sync_verified",
];

const UI_STUCK_WRITING_RECOVERY_REQUIRED_COVERAGE: &[&str] = &[
    "oracle.bots_invariants_checked",
    "oracle.acp_zero_duplicate_delivery_checked",
    "stuck_writing.mobile_resync_recovered",
    "stuck_writing.non_tail_cursor_rewound",
    "stuck_writing.delta_log_rollover_recovered",
    "stuck_writing.settled_turns_and_split_pane_verified",
    "multihost_ui.steer_switch_thread_causal_order_verified",
    "multihost_ui.steer_background_unread_count_verified",
    "multihost_ui.mobile_steer_switch_thread_causal_order_verified",
];

const UI_WIRE_TO_DOM_PARITY_REQUIRED_COVERAGE: &[&str] = &[
    "oracle.bots_invariants_checked",
    "oracle.acp_zero_duplicate_delivery_checked",
    "multihost_ui.all_4_acp_backends_wire_to_dom_parity_verified",
    "multihost_ui.tool_error_output_desktop_mobile_parity_verified",
    "multihost_ui.empty_plan_header_desktop_mobile_parity_verified",
    "multihost_ui.pending_placeholder_full_page_merge_order_preserved",
];

fn full_suite_required_coverage() -> Vec<&'static str> {
    let mut seen: std::collections::BTreeSet<&'static str> =
        BASE_REQUIRED_COVERAGE.iter().copied().collect();
    let mut out = Vec::new();
    for &sc in Scenario::ALL_NAMED {
        for &key in required_coverage_for_scenario(sc) {
            if seen.insert(key) {
                out.push(key);
            }
        }
    }
    for &key in FULL_SUITE_EXTRA_REQUIRED_COVERAGE {
        if seen.insert(key) {
            out.push(key);
        }
    }
    out
}

const ACP_LIFECYCLE_REQUIRED_COVERAGE: &[&str] = &[
    "oracle.bots_invariants_checked",
    "oracle.acp_payload_invariants_checked",
    "oracle.acp_zero_duplicate_delivery_checked",
    "desktop_live_chat.chat_topic_preserved",
    "desktop_live_chat.chat_delta_streamed",
    "acp.partial_chunks_and_tool_call",
    "acp.cancel_race_handled",
    "acp.mid_stream_eof_handled",
    "acp.reconcile_startup_recovered",
    "acp.session_load_recovered",
    "acp.new_context_memory_injected",
    "acp.prompt_image_delivered",
    "acp.chat_steer_verified",
    "acp.agy_profile_resolution_no_fallback",
    "acp.codex_app_server_framing",
    "acp.subagent_lifecycle_verified",
    "acp.mid_handshake_cancel_steer_zero_zombie",
    "acp.offline_multi_send_and_steer_cancel_verified",
    "acp.archive_mid_stream_cancels_and_rejects",
    "acp.card_thread_new_context_persisted",
    "dst_mark.acp.live_session_evicted",
];

const ACP_SUBAGENT_PROTOCOLS_REQUIRED_COVERAGE: &[&str] = &[
    "oracle.bots_invariants_checked",
    "oracle.orchestration_db_checked",
    "oracle.orchestration_inline_checked",
    "acp_proto.claude_nested_depth2_verified",
    "acp_proto.claude_mid_child_permission_verified",
    "acp_proto.claude_agent_id_resume_verified",
    "acp_proto.claude_teams_verified",
    "acp_proto.orphan_child_first_verified",
    "acp_proto.duplicate_out_of_order_verified",
    "acp_proto.opencode_task_coarse_verified",
    "acp_proto.gemini_coarse_subagent_verified",
    "acp_proto.pi_negative_gating_verified",
    "acp_proto.non_pi_false_positive_guard_verified",
    "acp_proto.depth2_permission_and_inline_bounds_verified",
    "acp_proto.bot_delegation_survives_caller_idle_verified",
    "acp_pump.swarm_coordinator_self_session_final_reply_verified",
    "acp_pump.swarm_channel_async_final_reply_delivered_verified",
    "oracle.zero_coordinator_hijack_checked",
    "oracle.session_completeness_no_empty_completed_checked",
    "oracle.session_completeness_conversation_checked",
    "oracle.session_completeness_task_checked",
    "oracle.session_completeness_bot_checked",
    "oracle.acp_wire_reply_completeness_checked",
    "oracle.acp_wire_reply_causal_order_checked",
    "oracle.channel_reply_completeness_checked",
];

const MCP_SECURITY_REQUIRED_COVERAGE: &[&str] = &[
    "oracle.bots_invariants_checked",
    "mcp.sock_isolation_verified",
    "mcp.token_forged_expired_revoked_rejected",
    "mcp.auto_vs_require_approval_verified",
    "mcp.untrusted_hard_wall_verified",
    "mcp.cross_bot_memory_blocked",
    "mcp.remote_call_allowlist_verified",
    "mcp.route_taint_propagation_no_double_prompt",
    "mcp.task_resolve_reopen_archive_verified",
];

const BOT_DECOUPLING_REQUIRED_COVERAGE: &[&str] = &[
    "oracle.bots_invariants_checked",
    "bot_decoupling.cardless_chat_and_memory",
    "bot_decoupling.cardless_bot_post_and_ask_entered",
    "bot_decoupling.bot_ask_default_choice_across_restart",
    "bot_decoupling.bot_ask_on_timeout_branch",
    "bot_decoupling.bot_ask_expired_cleanly",
    "bot_decoupling.zero_projects_and_cards",
    "workflow.bot_post_ask_main_thread_without_custom_bots",
];

const CHAT_DELIVERY_REQUIRED_COVERAGE: &[&str] = &[
    "oracle.bots_invariants_checked",
    "oracle.bots_action_card_sync_checked",
    "oracle.bots_card_embed_checked",
    "chat_delivery.proposal_dispatched_to_card",
    "chat_delivery.direct_dispatch_card_and_live_embed",
    "chat_delivery.conversation_lifecycle_verified",
    "chat_delivery.live_status_embed_posted",
    "chat_delivery.card_subconv_inline_permission",
    "chat_delivery.concurrent_action_resolve_cas",
    "chat_delivery.unified_role_bot_card_turn",
    "chat_delivery.chat_message_promoted_to_card",
    "chat_delivery.workflow_agent_bot_alias",
    "chat_delivery.review_gate_merged",
    "chat_delivery.project_bundle_roundtrip",
];

const MULTIHOST_CHIEF_REQUIRED_COVERAGE: &[&str] = &[
    "oracle.bots_invariants_checked",
    "multihost_chief.sqlite_v30_migration_verified",
    "multihost_chief.bot_projection_folding_and_promotion",
    "multihost_chief.bot_host_isolation_and_counts",
    "multihost_chief.red_team_failover_refs_and_collision_verified",
    "multihost_chief.host_autonomous_main_bots",
    "multihost_chief.host_routed_bot_crud",
    "multihost_chief.host_routed_acp_runtimes_and_bot_ops",
    "multihost_chief.cross_host_dispatch_verified",
    "multihost_chief.host_offline_marked",
    "multihost_chief.reconnect_idempotent_resolve",
    "multihost_chief.reconnect_autonomous_recovery",
];

const BOT_REDESIGN_LIFECYCLE_REQUIRED_COVERAGE: &[&str] = &[
    "oracle.bots_invariants_checked",
    "bot_redesign.sqlite_v27_migration_verified",
    "bot_redesign.acp_live_model_mode_switch",
    "bot_redesign.acp_clear_model_rotates_session",
    "bot_redesign.acp_set_model_mode_unsupported_fallback",
    "bot_redesign.warm_session_invalidation_and_deferred_eviction",
    "bot_redesign.disabled_bot_rejected",
    "bot_redesign.permission_preset_strict_auto_hard_wall",
    "bot_redesign.delegation_wakeup_writeback_and_guards",
    "bot_redesign.bot_schedules_and_mcp_isolation",
    "bot_schedules.omitted_bot_id_and_scope_verified",
    "bot_redesign.workflow_fallback_and_acp_runtimes",
    "bot_redesign.worktree_mcp_and_rich_embed",
    "bot_redesign.git_observe_milestone_dedup_and_global_skip",
    "bot_redesign.acp_available_commands_and_cache",
    "bot_redesign.project_skills_discovery_and_isolation",
    "bot_redesign.thread_override_isolation_and_cross_agent_no_leak",
    "bot_redesign.acp_runtimes_force_refresh_and_event",
    "bot_redesign.agy_orchestrator_discovery_and_future_models",
    "bot_redesign.model_effort_switch_zero_rebuild",
    "bot_redesign.toggle_back_zero_rebuild",
    "bot_redesign.acp_agent_lazy_rebuild",
    "bot_redesign.agy_orchestrator_lazy_rebuild_and_pre_args",
    "bot_redesign.active_turn_toggle_back_and_lazy_steer",
    "oracle.agy_orchestrator_pre_args_checked",
];

const WEB_GATEWAY_LIFECYCLE_REQUIRED_COVERAGE: &[&str] = &[
    "web_gateway.pairing_rate_limit_and_single_use",
    "web_gateway.session_lifecycle_and_revocation",
    "web_gateway.push_ssrf_and_vapid_persisted",
    "web_gateway.push_foreground_suppression",
    "web_gateway.push_gone_and_failure_pruning",
    "web_gateway.bounce_recovery",
    "web_gateway.cloudflare_tunnel_lifecycle_and_recovery",
    "web_gateway.cloudflare_tunnel_vault_and_restart",
    "web_gateway.public_internet_security_hardening",
    "web_gateway.nsh_js_brotli_precompressed",
    "web.wasm_brotli_and_etag_verified",
];

const MULTI_HOST_WEB_PAYLOAD_REQUIRED_COVERAGE: &[&str] = &[
    "multi_host_web_payload.mobile_strip_verified",
    "multi_host_web_payload.if_none_match_verified",
    "multi_host_web_payload.gzip_compression_verified",
    "multi_host_web_payload.large_history_slow_wan_verified",
    "multi_host_web_payload.adaptive_shrink_recovery_verified",
    "multi_host_web_payload.transport_zstd_verified",
    "multi_host_web_payload.bounce_resync_verified",
];

const WEB_FLAKY_RECONNECT_AND_STREAM_REQUIRED_COVERAGE: &[&str] = &[
    "web_flaky.incremental_chat_delta_verified",
    "web_flaky.reconnect_coalesced_verified",
    "web_flaky.outbox_queue_fifo_idempotent_verified",
    "web_flaky.idle_completed_card_embed_push_verified",
    "web_flaky.chat_cache_incremental_sync_verified",
    "web_flaky.chat_cache_gap_and_reset_recovery_verified",
    "web_flaky.chat_cache_eviction_and_corrupt_recovery_verified",
    "web_flaky.offline_outbox_reconnect_cache_parity_verified",
    "web_flaky.chat_load_error_retry_recovery_verified",
    "web_flaky.streaming_zero_state_changed_storm",
    "web_flaky.web_sync_engine_outbox_and_sync_actions",
    "web_flaky.web_sync_engine_monotonic_read_cache",
    "web_flaky.cold_boot_delayed_storage_restore_verified",
    "web_flaky.quota_exceeded_priority_eviction_verified",
    "web_flaky.corrupt_storage_lossy_recovery_verified",
    "web_flaky.multi_tab_reload_convergence_verified",
    "web_flaky.ws_stale_socket_fencing_verified",
    "web_flaky.startup_auth_transient_recovery_verified",
    "web_flaky.ws_zombie_ping_and_network_wakeup_verified",
    "web_flaky.outbox_long_offline_and_502_transient_verified",
    "web_flaky.offline_cold_boot_snapshot_hydrate",
    "web_flaky.quota_eviction_preserves_outbox",
    "web_flaky.non_hol_per_entity_outbox",
    "web_flaky.network_health_degraded_and_watchdog",
    "web_flaky.drafts_and_acp_runtimes_session_isolation",
    "web_flaky.webui_live_steer_dom_order_and_reload_parity",
    "dst_mark.web_engine.ws_connecting_offline_close",
];

const CLIENT_PAGES_REQUIRED_COVERAGE: &[&str] = &[
    "client_pages.ui_presenter_pagination_checked",
    "client_pages.ui_event_batch_checked",
    "client_pages.mobile_terminal_ui_checked",
    "client_pages.comment_draft_survives_sync",
    "client_pages.mobile_terminal_keyboard_enter",
    "client_pages.mobile_chat_embed_and_refresh_checked",
    "client_pages.insights_and_activity",
    "client_pages.remote_last_project_preference",
    "client_pages.cross_host_entity_scoping",
    "client_pages.remote_agent_terminal_host_routing",
    "profile_removal.ui_task_agent_and_bot_only_mentions",
    "profile_removal.mobile_board_filter_mine",
    "mobile_ui.rapid_nav_dom_bounded",
    "mobile_ui.multihost_bots_parity_verified",
    canban_sim::scenarios::MOBILE_COMPOSER_QUEUE_BAR_COVERAGE,
    "mobile_ui.create_card_stays_on_board_verified",
    "mobile_ui.ambient_status_zero_layout_shift",
    "mobile_ui.offline_cached_diff_renders",
    "mobile_ui.chat_draft_survives_nav",
    "mobile_ui.swarm_header_ambient_status",
    "mobile_ui.web_safe_area_and_reconnect_recovery_verified",
    "mobile_ui.create_card_client_id_open_and_commit",
    "mobile_ui.offline_empty_acp_runtimes_composer_usable",
    "mobile_ui.tool_call_zero_flicker_50_burst_verified",
];

const WORKFLOW_BOT_ACP_EXECUTION_REQUIRED_COVERAGE: &[&str] = &[
    "workflow_bot_acp.completed_verified",
    "workflow_bot_acp.retry_verified",
    "workflow_bot_acp.cancel_verified",
    "workflow_bot_acp.agent_open_routed_verified",
    "workflow_bot_acp.zero_pty_agents_verified",
];

const CHANNEL_TELEGRAM_LIFECYCLE_REQUIRED_COVERAGE: &[&str] = &[
    "channel.offset_crash_recovery_verified",
    "channel.dm_scope_isolation_verified",
    "channel.binding_precedence_verified",
    "channel.dual_write_failpoints_verified",
    "dst_mark.channel.inbound_dedup_skipped",
];

const CHANNEL_SECURITY_AND_FORMATTING_REQUIRED_COVERAGE: &[&str] = &[
    "channel.pairing_expiry_and_approval_verified",
    "channel.group_security_ambient_and_loop_guard_verified",
    "channel.utf16_chunking_and_html_fallback_verified",
];

const CHANNEL_MULTIPLATFORM_AND_ACP_MODE_REQUIRED_COVERAGE: &[&str] = &[
    "oracle.channel_protocol_invariants_checked",
    "channel.multiplatform_lifecycle_and_vault_verified",
    "channel.protocol_and_dedup_verified",
    "channel.parsers_and_feishu_proto3_verified",
    "channel.untrusted_external_guardrail_under_default_auto_verified",
    "acp.mode_and_reasoning_effort_verified",
    "acp.runtime_defaults_unified_session_verified",
    "dst_mark.channel.inbound_dedup_skipped",
];

const AGY_SWARM_REQUIRED_COVERAGE: &[&str] = &[
    "agy_swarm.pure_parsers_and_traversal_guards_verified",
    "agy_swarm.wire_folding_and_coarse_invoke_verified",
    "agy_swarm.roster_and_bounded_anchor_verified",
    "agy_swarm.board_and_transcript_pagination_verified",
    "agy_swarm.sidecar_torn_read_recovered",
    "agy_swarm.crash_mid_swarm_and_board_catchup_verified",
    "agy_swarm.acp_v2_forward_compat_verified",
    "agy_swarm.swarm_list_and_workspace_verified",
    "agy_swarm.crash_continue_steer_causal_order_verified",
    "oracle.orchestration_inline_checked",
    "oracle.orchestration_db_checked",
    "oracle.zero_coordinator_hijack_checked",
    "oracle.acp_wire_reply_causal_order_checked",
    "oracle.post_bounce_recovery_checked",
];

const REMOTE_HOST_REBOOT_REQUIRED_COVERAGE: &[&str] = &[
    "fault.remote_host_reboot",
    "remote_host_reboot.phase1_preserve_verified",
    "remote_host_reboot.phase1_drop_sessions_verified",
    "remote_host_reboot.phase1_reject_load_unsupported_verified",
    "remote_host_reboot.phase2_herdr_workflow_mergebatch_verified",
    "remote_host_reboot.phase3_orchestration_schedule_channel_parity_verified",
    "oracle.reboot_zero_streaming_and_active_acp_checked",
    "oracle.reboot_terminal_core_id_checked",
    "oracle.reboot_zero_slot_leak_checked",
];

fn required_coverage_for_scenario(sc: Scenario) -> &'static [&'static str] {
    match sc {
        Scenario::ClientPages => CLIENT_PAGES_REQUIRED_COVERAGE,
        Scenario::Reclaim => RECLAIM_REQUIRED_COVERAGE,
        Scenario::RemoteHostReboot => REMOTE_HOST_REBOOT_REQUIRED_COVERAGE,
        Scenario::SchedulerCrossContention => SCHEDULER_CONTENTION_REQUIRED_COVERAGE,
        Scenario::TransportAuth => TRANSPORT_AUTH_REQUIRED_COVERAGE,
        Scenario::UiHoverStability => &[
            canban_sim::scenarios::UI_HOVER_STABILITY_COVERAGE,
            canban_sim::scenarios::COMPOSER_QUEUE_BAR_COVERAGE,
            "ui_hover_stability.tool_call_collapsed_and_expanded_verified",
            "ui_hover_stability.tool_call_zero_flicker_50_burst_verified",
        ],
        Scenario::UiPerfAsync => UI_PERF_ASYNC_REQUIRED_COVERAGE,
        Scenario::AcpLifecycleRecovery => ACP_LIFECYCLE_REQUIRED_COVERAGE,
        Scenario::AcpPersistentPump => {
            canban_sim::scenarios::acp_persistent_pump::ACP_PERSISTENT_PUMP_REQUIRED_COVERAGE
        }
        Scenario::AcpStateMachineAndSteer => {
            canban_sim::scenarios::acp_state_machine_and_steer::ACP_STATE_MACHINE_REQUIRED_COVERAGE
        }
        Scenario::AgySwarm => AGY_SWARM_REQUIRED_COVERAGE,
        Scenario::AcpSubagentProtocols => ACP_SUBAGENT_PROTOCOLS_REQUIRED_COVERAGE,
        Scenario::McpPermissionAndSecurity => MCP_SECURITY_REQUIRED_COVERAGE,
        Scenario::BotKanbanDecoupling => BOT_DECOUPLING_REQUIRED_COVERAGE,
        Scenario::BotRedesignLifecycle => BOT_REDESIGN_LIFECYCLE_REQUIRED_COVERAGE,
        Scenario::ChatLongHistory => {
            canban_sim::scenarios::chat_long_history::CHAT_LONG_HISTORY_REQUIRED_COVERAGE
        }
        Scenario::ChatToKanbanDelivery => CHAT_DELIVERY_REQUIRED_COVERAGE,
        Scenario::MultihostChiefAggregation => MULTIHOST_CHIEF_REQUIRED_COVERAGE,
        Scenario::MultihostChatFastpath => MULTIHOST_CHAT_FASTPATH_REQUIRED_COVERAGE,
        Scenario::MultihostUiInteraction => MULTIHOST_UI_INTERACTION_REQUIRED_COVERAGE,
        Scenario::UiStuckWritingRecovery => UI_STUCK_WRITING_RECOVERY_REQUIRED_COVERAGE,
        Scenario::UiWireToDomParity => UI_WIRE_TO_DOM_PARITY_REQUIRED_COVERAGE,
        Scenario::MultiHostWebPayload => MULTI_HOST_WEB_PAYLOAD_REQUIRED_COVERAGE,
        Scenario::WebFlakyReconnectAndStream => WEB_FLAKY_RECONNECT_AND_STREAM_REQUIRED_COVERAGE,
        Scenario::WebGatewayLifecycle => WEB_GATEWAY_LIFECYCLE_REQUIRED_COVERAGE,
        Scenario::WorkflowBotAcpExecution => WORKFLOW_BOT_ACP_EXECUTION_REQUIRED_COVERAGE,
        Scenario::ChannelTelegramLifecycle => CHANNEL_TELEGRAM_LIFECYCLE_REQUIRED_COVERAGE,
        Scenario::ChannelSecurityAndFormatting => CHANNEL_SECURITY_AND_FORMATTING_REQUIRED_COVERAGE,
        Scenario::ChannelMultiplatformAndAcpMode => {
            CHANNEL_MULTIPLATFORM_AND_ACP_MODE_REQUIRED_COVERAGE
        }
        Scenario::CodexSubagent => {
            canban_sim::scenarios::codex_subagent::CODEX_SUBAGENT_REQUIRED_COVERAGE
        }
        Scenario::SubagentSwarmUi => canban_sim::scenarios::subagent_swarm_ui::COVERAGE_PROPERTIES,
        Scenario::TokenUsage => canban_sim::scenarios::token_usage::TOKEN_USAGE_REQUIRED_COVERAGE,
        Scenario::WorkbenchAnnotations => {
            canban_sim::scenarios::workbench_annotations::WORKBENCH_ANNOTATIONS_REQUIRED_COVERAGE
        }
        Scenario::ChatWorktreeAttribution => {
            canban_sim::scenarios::chat_worktree_attribution::CHAT_WORKTREE_ATTRIBUTION_REQUIRED_COVERAGE
        }
        Scenario::UpgradeMigration => {
            canban_sim::scenarios::upgrade_migration::UPGRADE_MIGRATION_REQUIRED_COVERAGE
        }
        Scenario::PromptSnippets => {
            canban_sim::scenarios::prompt_snippets::PROMPT_SNIPPETS_REQUIRED_COVERAGE
        }
        Scenario::WorkflowQueueTrigger => {
            canban_sim::scenarios::workflow_queue_trigger::WORKFLOW_QUEUE_TRIGGER_REQUIRED_COVERAGE
        }
        Scenario::MermaidRender => {
            canban_sim::scenarios::mermaid_render::MERMAID_RENDER_REQUIRED_COVERAGE
        }
        Scenario::BotAutopilotLifecycle => {
            canban_sim::scenarios::bot_autopilot_lifecycle::BOT_AUTOPILOT_LIFECYCLE_REQUIRED_COVERAGE
        }
        _ => &[],
    }
}

const CHAOS_RANDOM_REQUIRED_COVERAGE: &[&str] = &[
    "liveness.partial_core_converged",
    "chaos.host_freeze_delayed_rpc",
    "chaos.editor_snapshot_stable",
    "chaos.editor_draft_selection",
    "chaos.editor_late_read",
    "chaos.editor_download",
    "chaos.terminal_history_held",
    "chaos.terminal_followed",
    "chaos.comment_draft_survives_sync",
    "oracle.committed_durability_checked",
    "oracle.read_your_writes_checked",
    "oracle.at_most_once_checked",
    "oracle.auth_failed_zero_dials_checked",
    "oracle.ui_committed_writes_checked",
    "oracle.ui_index_checked",
    "oracle.ui_overview_checked",
    "oracle.ui_quick_merge_checked",
    "oracle.column_ranks_ordered_checked",
    "oracle.no_zombie_replaced_schedules_checked",
    "oracle.github_polling_checked",
    "oracle.bots_invariants_checked",
    "oracle.bots_client_server_parity_checked",
    "oracle.acp_payload_invariants_checked",
    "oracle.acp_zero_duplicate_delivery_checked",
    "oracle.zero_coordinator_hijack_checked",
    "oracle.session_completeness_no_empty_completed_checked",
    "oracle.session_completeness_conversation_checked",
    "oracle.session_completeness_task_checked",
    "oracle.session_completeness_bot_checked",
    "oracle.acp_wire_reply_completeness_checked",
    "oracle.acp_wire_reply_causal_order_checked",
    "oracle.acp_pre_steer_boundary_checked",
    "oracle.acp_unsolicited_idle_order_checked",
    "oracle.acp_tool_call_fidelity_checked",
    "oracle.acp_post_cancel_no_ghost_checked",
    "oracle.channel_protocol_invariants_checked",
    "oracle.interactive_latency_budget_checked",
    "oracle.interactive_latency_budget_verified",
    "oracle.latency_budget.card.move",
    "oracle.latency_budget.card.archive",
    "oracle.latency_budget.chat.thread.create",
    "oracle.latency_budget.chat.send",
    "oracle.latency_budget.bot.create",
    "oracle.latency_budget.bot.update",
    "oracle.latency_budget.channel.binding.upsert",
    "chaos.bots.conversation_lifecycle",
    "chaos.bots.dispatch_card_mcp",
    "chaos.bots.chat_send_idempotent",
    "chaos.bots.chat_steer",
    "chaos.bots.agy_native_prompt_steer",
    "chaos.bots.agy_eof_continue_steer",
    "chaos.bots.codex_native_steer",
    "chaos.bots.codex_native_steer_reject_fallback",
    "chaos.bots.pi_steer",
    "chaos.bots.pi_cancel_trailing_update",
    "chaos.bots.agy_swarm_native_steer",
    "chaos.bots.remote_client_chat_op",
    "chaos.bots.mcp_tool_call",
    "chaos.bots.config_updated",
    "chaos.bots.mode_and_effort_updated",
    "chaos.bots.schedule_ops",
    "chaos.bots.worktree_mcp",
    "chaos.bots.git_observe_milestone",
    "chaos.bots.git_observe_dedup",
    "chaos.bots.global_observe_skipped",
    "chaos.bots.commands_listed",
    "chaos.bots.subagent_protocols",
    "chaos.bots.agy_swarm_session_lifecycle",
    "chaos.bots.model_effort_switch_zero_rebuild",
    "chaos.bots.toggle_back_zero_rebuild",
    "chaos.bots.agent_and_orchestrator_lazy_rebuild",
    "oracle.agy_orchestrator_pre_args_checked",
    "chaos.channels.telegram_lifecycle",
    "chaos.channels.pairing_and_group_guard",
    "chaos.channels.multiplatform_lifecycle",
    "chaos.web.pair_and_push",
    "chaos.web.mobile_payload_budget",
    "chaos.web.flaky_queue_and_delta",
    "chaos.web.chat_cache_zero_dup_sync",
    "chaos.web.offline_outbox_fifo_parity",
    "chaos.web.offline_outbox_gap_recovery",
    "chaos.web.offline_outbox_contiguous_flush",
    "chaos.app_focus",
    "transport.local_framed_rpc",
    "world.quiesce_natural",
    "chaos.profile.desktop",
    "chaos.profile.mobile",
    "chaos.net_partition",
    "chaos.server_crash_bounce",
    "chaos.client_bounce",
    "chaos.env_save",
    "chaos.faulty_stream_chunk",
    "chaos.faulty_stream_rst_or_eof",
    "chaos.faulty_stream_stall",
    "chaos.half_open_blackhole",
    "chaos.keepalive_timeout_fired",
    "chaos.multi_client_race",
    "chaos.schedule_ops",
    "chaos.worktree_delivery_ops",
    "chaos.delivery_batch_entered",
    "exec.shell_executed",
    "chaos.storage_fault_busy",
    "chaos.storage_fault_io_error",
    "chaos.grey_fault.fsync_error",
    "chaos.grey_fault.read_error",
    "chaos.grey_fault.torn_wal_tail",
    "chaos.grey_fault.silent_page_bitflip",
    "chaos.grey_fault.bandwidth_cap",
    "chaos.grey_fault.path_clog",
    "chaos.grey_fault.corrupt_byte",
    "chaos.grey_fault.duplicate_frame",
    "chaos.failpoint_herdr_terminal_run",
    "chaos.auth_revoke_recover",
    "chaos.project_archive_restore",
    "chaos.card_resolve_reopen",
    "chaos.ranked_card_move",
    "chaos.natural_quiesce_recovered",
    "chaos.ui_wan_swarm.desktop",
    "chaos.ui_wan_swarm.desktop_steer_causal_order",
    "chaos.ui_wan_swarm.desktop_sleep_resume_webui_sync",
    "chaos.ui_wan_swarm.mobile",
    "chaos.ui_wan_swarm.mobile_steer_causal_order",
    "chaos.ui_wan_swarm.webui",
    "chaos.ui_wan_swarm.webui_steer_causal_order",
    "chaos.ui_wan_swarm.webui_large_history_slow_wan",
    "chaos.wan.asymmetric_jitter_spike",
    "chaos.wire_and_app_state_budget_checked",
];

const CHAOS_SWARM_PROFILE_REQUIRED_COVERAGE: &[&str] = &[
    "chaos.profile.delivery_and_storage",
    "chaos.profile.workflow_and_schedule",
    "chaos.profile.auth_multi_client_blackhole",
    "chaos.profile.sessions_mention_reclaim_clock",
    "chaos.profile.bundle_github_partition",
    "chaos.profile.full_mix",
];

const RANDOM_SUMMARY_HIGHLIGHT_PROPERTIES: &[&str] = &[
    "chaos.delivery_batch_entered",
    "exec.shell_executed",
    "oracle.read_your_writes_checked",
    "oracle.at_most_once_checked",
    "oracle.committed_durability_checked",
    "chaos.natural_quiesce_recovered",
];

fn format_random_coverage_overview(tracker: &CoverageTracker) -> String {
    let mut out = format!(
        "\nCoverage overview ({} distinct properties hit):\n",
        tracker.counts().len()
    );
    for prop in RANDOM_SUMMARY_HIGHLIGHT_PROPERTIES {
        out.push_str(&format!("  {:<42} {}\n", prop, tracker.count(prop)));
    }
    match tracker.assert_never_zero(NEVER_COVERAGE_PROPERTIES) {
        Ok(()) => {
            let watched: Vec<String> = NEVER_COVERAGE_PROPERTIES
                .iter()
                .map(|p| format!("{p}=0"))
                .collect();
            out.push_str(&format!(
                "Never-property gate: PASS ({})\n",
                watched.join(", ")
            ));
        }
        Err(violations) => {
            let details: Vec<String> = violations.iter().map(|(p, c)| format!("{p}={c}")).collect();
            out.push_str(&format!(
                "Never-property gate: FAIL ({})\n",
                details.join(", ")
            ));
        }
    }
    out
}

fn print_fault_telemetry_table(tracker: &CoverageTracker) {
    let rows = tracker.armed_vs_fired_report();
    if rows.is_empty() {
        println!("\nArmed vs Fired Faults: (none recorded)");
        return;
    }
    let vacuous_count = rows.iter().filter(|r| r.vacuous).count();
    println!(
        "\nArmed vs Fired Faults ({} fault(s), {} vacuous):",
        rows.len(),
        vacuous_count
    );
    println!("  {:<44} {:>8} {:>8}  STATUS", "FAULT", "ARMED", "FIRED");
    println!("  {:-<44} {:-<8} {:-<8}  {:-<28}", "", "", "", "");
    for row in &rows {
        let status = if row.vacuous {
            "VACUOUS (armed > 0, fired == 0)"
        } else {
            "OK"
        };
        println!(
            "  {:<44} {:>8} {:>8}  {status}",
            row.name, row.armed, row.fired
        );
    }
}

fn print_cold_properties_table(tracker: &CoverageTracker, limit: usize) {
    let cold = tracker.cold_properties(limit);
    if cold.is_empty() {
        println!("\nCold / Rare Properties (Top {limit}): (none recorded)");
        return;
    }
    println!("\nCold / Rare Properties (Top {}):", cold.len());
    for (idx, (prop, count)) in cold.iter().enumerate() {
        println!("  {:>2}. {:<42} {count}", idx + 1, prop);
    }
}

fn check_never_zero_gate(tracker: &CoverageTracker) -> Result<()> {
    if let Err(violations) = tracker.assert_never_zero(NEVER_COVERAGE_PROPERTIES) {
        eprintln!("\nNEVER-PROPERTY VIOLATION(S) DETECTED:");
        for (prop, count) in &violations {
            eprintln!("  - {prop}: hit {count} time(s) (must be 0)");
        }
        let summary: Vec<String> = violations
            .into_iter()
            .map(|(prop, count)| format!("{prop}={count}"))
            .collect();
        bail!(
            "Never-property coverage gate failed; forbidden properties hit: [{}]",
            summary.join(", ")
        );
    }
    Ok(())
}

fn verify_coverage(
    tracker: &CoverageTracker,
    assert_coverage: bool,
    extra_required: &[String],
    required_properties: &[&str],
) -> Result<()> {
    if !assert_coverage && extra_required.is_empty() {
        return Ok(());
    }
    println!(
        "\nProperty coverage summary ({} distinct properties):\n{}",
        tracker.counts().len(),
        tracker.summary()
    );
    let mut required: Vec<&str> = Vec::new();
    if assert_coverage {
        required.extend_from_slice(required_properties);
    }
    for prop in extra_required {
        required.push(prop.as_str());
    }
    tracker.assert_required(&required)?;
    if assert_coverage {
        check_never_zero_gate(tracker)?;
        let vacuous = tracker.vacuous_armed_faults();
        if !vacuous.is_empty() {
            eprintln!("\nVACUOUS ARMED FAULT(S) DETECTED (armed > 0, fired == 0):");
            for name in &vacuous {
                eprintln!(
                    "  - {name} (armed={}, fired=0)",
                    tracker.fault_armed_count(name)
                );
            }
            bail!(
                "Coverage gate failed; vacuous armed faults never fired: [{}]",
                vacuous.join(", ")
            );
        }
    }
    println!(
        "Coverage gate PASSED: {}/{} required properties verified ({} total distinct properties hit; never-gate clean).",
        required.len(),
        required.len(),
        tracker.counts().len(),
    );
    Ok(())
}

fn format_shrink_report(
    report: &scenarios::chaos::ShrinkReport,
    orig_ops: usize,
    timed_out: bool,
) -> String {
    let replay = replay_cmd(report.seed, "chaos", orig_ops);
    let mut out = format!(
        "\n=== CHAOS SHRINK RESULT ===\nSeed:      {}\nMinimized: {} -> {} ops ({} attempts{})\nReplay:    {replay}\nShrink:    cargo run --release -p canban-sim --bin canban-sim -- shrink --seed {} --ops {}\nError:     {}\nMinimal op sequence:\n",
        report.seed,
        report.original_len,
        report.minimized_len,
        report.attempts,
        if timed_out {
            ", time budget reached"
        } else {
            ""
        },
        report.seed,
        orig_ops,
        report.error,
    );
    for (idx, op) in report.ops.iter().enumerate() {
        out.push_str(&format!("  [{idx:02}] {op:?}\n"));
    }
    out
}

fn print_shrink_report(report: &scenarios::chaos::ShrinkReport) {
    eprint!(
        "{}",
        format_shrink_report(report, report.original_len, false)
    );
}

fn auto_shrink_chaos_bounded(
    seed: u64,
    ops: usize,
    initial_error: String,
    max_attempts: usize,
    time_budget: Duration,
) -> (scenarios::chaos::ShrinkReport, bool) {
    let started = Instant::now();
    let (profile, generated) = scenarios::chaos::generate_ops(seed, ops);
    let original_len = generated.len();
    let mut timed_out = false;
    let (minimized, attempts, final_err) =
        scenarios::chaos::shrink_ops(generated, initial_error, max_attempts, |candidate| {
            if started.elapsed() >= time_budget {
                timed_out = true;
                return None;
            }
            trace::reset_thread_coverage();
            wire_telemetry::reset_thread_wire_telemetry();
            let outcome = match catch_unwind(AssertUnwindSafe(|| {
                scenarios::chaos::run_ops(seed, &profile, candidate)
            })) {
                Ok(Ok(_)) => None,
                Ok(Err(e)) => Some(format!("{e:#}")),
                Err(payload) => Some(format!("PANIC: {}", format_panic_payload(payload.as_ref()))),
            };
            let _ = trace::take_thread_coverage();
            let _ = wire_telemetry::take_thread_wire_telemetry();
            outcome
        });
    (
        scenarios::chaos::ShrinkReport {
            seed,
            original_len,
            minimized_len: minimized.len(),
            attempts,
            ops: minimized,
            error: final_err,
        },
        timed_out,
    )
}

fn resolve_corpus_path(file: &Path) -> PathBuf {
    if file.exists() {
        return file.to_path_buf();
    }
    if file == Path::new(DEFAULT_CORPUS_FILE) {
        let fallback = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("corpus")
            .join("regressions.txt");
        if fallback.exists() {
            return fallback;
        }
    }
    file.to_path_buf()
}

fn scenario_cost_rank(sc: Scenario) -> u16 {
    match sc {
        Scenario::MultihostUiInteraction => 1000,
        Scenario::GitHubSync => 900,
        Scenario::ClientPages => 850,
        Scenario::WorkspacesDelivery => 800,
        Scenario::CardAutomation => 780,
        Scenario::Chaos => 750,
        Scenario::ProjectImportExport => 720,
        Scenario::AcpStateMachineAndSteer => 680,
        Scenario::UiPerfAsync => 650,
        Scenario::UiStuckWritingRecovery => 640,
        Scenario::ReviewAndEvents => 620,
        Scenario::BotRedesignLifecycle => 610,
        Scenario::UiWireToDomParity => 590,
        Scenario::ChannelMultiplatformAndAcpMode => 580,
        Scenario::RemoteHostReboot => 500,
        Scenario::UiHoverStability => 450,
        Scenario::AcpLifecycleRecovery => 440,
        Scenario::MultihostChatFastpath => 400,
        Scenario::WorkbenchAnnotations => 390,
        Scenario::ChatWorktreeAttribution => 395,
        Scenario::RemoteFaults => 380,
        Scenario::EnvSync => 360,
        Scenario::TransportAuth => 340,
        _ => 200,
    }
}

fn lpt_schedule_key(entry: &ReplayEntry) -> (u64, usize) {
    let base_rank = u64::from(scenario_cost_rank(entry.scenario));
    if entry.scenario == Scenario::Chaos {
        let scaled_rank = base_rank.saturating_mul(entry.ops as u64) / 40;
        (scaled_rank, entry.ops)
    } else {
        (base_rank, 0)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_corpus(
    file: PathBuf,
    jobs: usize,
    default_ops: usize,
    seed_timeout: Option<u64>,
    trace_dir: PathBuf,
    report_json: Option<PathBuf>,
    max_rss_mib: Option<u64>,
    max_as_mib: Option<u64>,
) -> Result<()> {
    apply_max_as_mib(max_as_mib)?;
    let start_rss = sample_process_rss();
    let start_fds = sample_open_fd_count();
    let resolved = resolve_corpus_path(&file);
    let entries = load_replay_file(&resolved, default_ops)?;
    let total = entries.len();
    let workers = jobs.max(1).min(total.max(1));
    let mut indexed_entries: Vec<(usize, ReplayEntry)> = entries
        .into_iter()
        .enumerate()
        .map(|(i, e)| (i + 1, e))
        .collect();
    if workers > 1 {
        indexed_entries.sort_by(|a, b| {
            lpt_schedule_key(&b.1)
                .cmp(&lpt_schedule_key(&a.1))
                .then_with(|| a.0.cmp(&b.0))
        });
    }

    println!(
        "Replaying {} corpus regression seed(s) from {} (jobs={workers}, seed_timeout={})...",
        total,
        resolved.display(),
        seed_timeout
            .map(|s| format!("{s}s"))
            .unwrap_or_else(|| "none".into()),
    );
    let _ = io::stdout().flush();

    let next_idx = Arc::new(AtomicUsize::new(0));
    let digests = SeedDigests::new(report_json.is_some());
    let vacuous_seeds = VacuousFaultSeeds::new();
    let passed_count = Arc::new(AtomicU64::new(0));
    let failed_count = Arc::new(AtomicU64::new(0));
    let failures: Arc<Mutex<Vec<CorpusFailure>>> = Arc::new(Mutex::new(Vec::new()));
    let total_coverage: Arc<Mutex<CoverageTracker>> = Arc::new(Mutex::new(CoverageTracker::new()));
    let total_wire: Arc<Mutex<WirePayloadTracker>> =
        Arc::new(Mutex::new(WirePayloadTracker::new()));
    let entries_ref = Arc::new(indexed_entries);
    let started = Instant::now();

    let timeout_hook: Option<TimeoutHook> = report_json.clone().map(|report_path| {
        let digests = digests.clone();
        let vacuous_seeds = vacuous_seeds.clone();
        let passed_ref = Arc::clone(&passed_count);
        let failed_ref = Arc::clone(&failed_count);
        let failures_ref = Arc::clone(&failures);
        let cov_ref = Arc::clone(&total_coverage);
        Arc::new(
            move |item: &ActiveSeed, _elapsed: Duration, err: &anyhow::Error| {
                let passed = passed_ref.load(Ordering::Relaxed);
                let failed = failed_ref.load(Ordering::Relaxed);
                let mut fail_list: Vec<FailureReport> = failures_ref
                    .try_lock()
                    .map(|guard| {
                        let mut sorted: Vec<&CorpusFailure> = guard.iter().collect();
                        sorted.sort_by_key(|f| f.index);
                        sorted.into_iter().map(|f| f.report.clone()).collect()
                    })
                    .unwrap_or_default();
                fail_list.push(build_failure_report(
                    item.scenario,
                    item.seed,
                    item.ops,
                    format!("{err:#}"),
                    true,
                    None,
                ));
                let coverage = cov_ref
                    .try_lock()
                    .map(|guard| {
                        build_coverage_report(&guard, false, &[], &[], Some(&vacuous_seeds))
                    })
                    .unwrap_or_else(|_| {
                        build_coverage_report(
                            &CoverageTracker::new(),
                            false,
                            &[],
                            &[],
                            Some(&vacuous_seeds),
                        )
                    });
                let report = SimReport {
                    command: "corpus",
                    scenario: "corpus".into(),
                    master_seed: None,
                    ops: default_ops,
                    duration_secs: None,
                    elapsed_secs: started.elapsed().as_secs_f64(),
                    passed,
                    failed,
                    timed_out: 1,
                    total: passed + failed + 1,
                    rss: RssReport::from_snapshots(start_rss, sample_process_rss()),
                    fd: FdReport::from_samples(start_fds, sample_open_fd_count()),
                    coverage,
                    successful_seeds: digests.report(),
                    failures: fail_list,
                };
                let _ = persist_optional_report(Some(&report_path), &report, false);
            },
        ) as TimeoutHook
    });
    let watchdog = Arc::new(WatchdogHandle::start(
        seed_timeout,
        trace_dir.clone(),
        timeout_hook,
    ));

    std::thread::scope(|scope| {
        for worker_id in 0..workers {
            let entries = Arc::clone(&entries_ref);
            let next_idx = Arc::clone(&next_idx);
            let digests = digests.clone();
            let vacuous_seeds = vacuous_seeds.clone();
            let passed_count = Arc::clone(&passed_count);
            let failed_count = Arc::clone(&failed_count);
            let failures = Arc::clone(&failures);
            let total_coverage = Arc::clone(&total_coverage);
            let total_wire = Arc::clone(&total_wire);
            let watchdog = Arc::clone(&watchdog);
            let trace_dir = trace_dir.clone();
            std::thread::Builder::new()
                .name(format!("sim-corpus-w{worker_id}"))
                .stack_size(SIM_WORKER_STACK_BYTES)
                .spawn_scoped(scope, move || {
                    loop {
                        let idx = next_idx.fetch_add(1, Ordering::SeqCst);
                        let Some((n, entry)) = entries.get(idx) else {
                            break;
                        };
                        let n = *n;
                        println!(
                            "[{n}/{total} w{worker_id}] START {:<15} seed={} ops={}",
                            entry.scenario.name(),
                            entry.seed,
                            entry.ops,
                        );
                        let _ = io::stdout().flush();

                        watchdog.begin_seed(worker_id, entry.scenario, entry.seed, entry.ops);
                        let t0 = Instant::now();
                        let (res, cov, wire) = if total > 1 {
                            execute_seed_isolated(entry.scenario, entry.seed, entry.ops)
                        } else {
                            execute_seed_caught(entry.scenario, entry.seed, entry.ops)
                        };
                        watchdog.end_seed(worker_id);
                        let seed_vacuous = cov.vacuous_armed_faults();
                        vacuous_seeds.record(entry.scenario, entry.seed, entry.ops, &seed_vacuous);
                        total_coverage.lock().unwrap().merge(&cov);
                        total_wire.lock().unwrap().merge(&wire);

                        match res {
                            Ok(digest) => {
                                let elapsed_secs = t0.elapsed().as_secs_f64();
                                digests.record(
                                    entry.scenario,
                                    entry.seed,
                                    entry.ops,
                                    digest,
                                    elapsed_secs,
                                    seed_vacuous,
                                );
                                passed_count.fetch_add(1, Ordering::Relaxed);
                                println!(
                                    "[{n}/{total} w{worker_id}] PASS  {:<15} seed={:<20} ops={:<4} digest={:#018x} ({:.2}s)",
                                    entry.scenario.name(),
                                    entry.seed,
                                    entry.ops,
                                    digest,
                                    elapsed_secs,
                                );
                            }
                            Err(e) => {
                                failed_count.fetch_add(1, Ordering::Relaxed);
                                let saved = write_failure_log(
                                    &trace_dir,
                                    entry.seed,
                                    entry.scenario.name(),
                                    entry.ops,
                                    &e,
                                );
                                let replay =
                                    replay_cmd(entry.seed, entry.scenario.name(), entry.ops);
                                eprintln!(
                                    "[{n}/{total} w{worker_id}] FAIL  {:<15} seed={} ops={}\n  Replay: {replay}\n{}  Error:  {e:#}",
                                    entry.scenario.name(),
                                    entry.seed,
                                    entry.ops,
                                    saved
                                        .map(|p| format!("  Log:    {}\n", p.display()))
                                        .unwrap_or_default(),
                                );
                                let fail_report = build_failure_report(
                                    entry.scenario.name(),
                                    entry.seed,
                                    entry.ops,
                                    format!("{e:#}"),
                                    false,
                                    None,
                                );
                                failures.lock().unwrap().push(CorpusFailure {
                                    index: n,
                                    entry: entry.clone(),
                                    replay,
                                    report: fail_report,
                                });
                            }
                        }
                    }
                })
                .expect("spawn sim corpus worker thread");
        }
    });

    drop(watchdog);

    let passed = passed_count.load(Ordering::Relaxed);
    let failed = failed_count.load(Ordering::Relaxed);
    let elapsed = started.elapsed().as_secs_f64();
    let mut recorded = failures.lock().unwrap();
    recorded.sort_by_key(|f| f.index);
    let cov = total_coverage.lock().unwrap();
    let rss = RssReport::from_snapshots(start_rss, sample_process_rss());
    let fd = FdReport::from_samples(start_fds, sample_open_fd_count());
    let rss_res = check_max_rss_gate(rss, max_rss_mib);
    let fd_res = check_end_of_run_fd_gate(fd);

    let report = SimReport {
        command: "corpus",
        scenario: "corpus".into(),
        master_seed: None,
        ops: default_ops,
        duration_secs: None,
        elapsed_secs: elapsed,
        passed,
        failed,
        timed_out: 0,
        total: passed + failed,
        rss,
        fd,
        coverage: build_coverage_report(&cov, false, &[], &[], Some(&vacuous_seeds)),
        successful_seeds: digests.report(),
        failures: recorded.iter().map(|f| f.report.clone()).collect(),
    };
    persist_optional_report(
        report_json.as_deref(),
        &report,
        recorded.is_empty() && rss_res.is_ok() && fd_res.is_ok(),
    )?;

    println!(
        "\nCorpus summary ({}): {passed} passed, {failed} failed ({total} total) in {elapsed:.2}s. Peak RSS: {:.1} MiB ({} KiB, growth={:+} KiB). Open FDs: {:?}->{:?} (delta={:?}).",
        resolved.display(),
        rss.max_rss_kib as f64 / 1024.0,
        rss.max_rss_kib,
        rss.rss_growth_kib,
        fd.start_fds,
        fd.end_fds,
        fd.fd_delta,
    );
    {
        let wire = total_wire.lock().unwrap();
        if !wire.is_empty() {
            print!("{}", wire.format_report());
        }
    }
    if !recorded.is_empty() {
        eprintln!("Failed corpus seed(s):");
        for item in recorded.iter() {
            eprintln!(
                "  - #{} {} seed={} ops={} -> {}",
                item.index,
                item.entry.scenario.name(),
                item.entry.seed,
                item.entry.ops,
                item.replay,
            );
        }
        bail!("{failed} corpus regression seed(s) failed");
    }
    rss_res?;
    fd_res
}

fn run_shrink_cmd(seed: u64, ops: usize) -> Result<()> {
    println!("Shrinking chaos seed={seed} ops={ops}...");
    let _ = io::stdout().flush();
    match scenarios::chaos::shrink(seed, ops)? {
        Some(report) => {
            print_shrink_report(&report);
            Ok(())
        }
        None => {
            println!("Seed {seed} (ops={ops}) PASSED without error — nothing to shrink.");
            Ok(())
        }
    }
}

fn run_suite(args: RunArgs) -> Result<()> {
    let RunArgs {
        scenario,
        seed: base_seed,
        seeds,
        jobs,
        ops,
        shrink: shrink_on_fail,
        replay_file,
        continue_on_error,
        seed_timeout,
        assert_coverage,
        require_coverage,
        trace_dir,
        report_json,
        max_rss_mib,
        max_as_mib,
    } = args;
    apply_max_as_mib(max_as_mib)?;
    let start_rss = sample_process_rss();
    let start_fds = sample_open_fd_count();
    let is_full_suite = replay_file.is_none() && scenario.is_none();
    let single_scenario = match (&replay_file, &scenario) {
        (None, Some(name)) => Some(Scenario::parse(name)?),
        _ => None,
    };
    let report_scenario = if replay_file.is_some() {
        "replay_file".to_owned()
    } else if let Some(sc) = single_scenario {
        sc.name().to_owned()
    } else {
        "all".to_owned()
    };
    let scenario_required = if is_full_suite {
        full_suite_required_coverage()
    } else if let Some(sc) = single_scenario {
        required_coverage_for_scenario(sc).to_vec()
    } else {
        Vec::new()
    };
    let plan: Vec<ReplayEntry> = if let Some(path) = replay_file {
        load_replay_file(&path, ops)?
    } else {
        let list: Vec<Scenario> = match single_scenario {
            Some(sc) => vec![sc],
            None => {
                let mut full = Scenario::ALL_NAMED.to_vec();
                full.push(Scenario::Chaos);
                full
            }
        };
        let mut items = Vec::new();
        for sc in list {
            for offset in 0..seeds {
                items.push(ReplayEntry {
                    scenario: sc,
                    seed: base_seed.wrapping_add(offset),
                    ops,
                });
            }
        }
        items
    };

    let required = if plan
        .iter()
        .all(|entry| entry.scenario == Scenario::UiHoverStability)
    {
        ui_probe_required_coverage(Scenario::UiHoverStability)
    } else if plan
        .iter()
        .all(|entry| entry.scenario == Scenario::SubagentSwarmUi)
    {
        ui_probe_required_coverage(Scenario::SubagentSwarmUi)
    } else {
        [BASE_REQUIRED_COVERAGE, &scenario_required].concat()
    };

    let started = Instant::now();
    let digests = SeedDigests::new(report_json.is_some());
    let vacuous_seeds = VacuousFaultSeeds::new();
    let passed_count = Arc::new(AtomicU64::new(0));
    let failures: Arc<Mutex<Vec<SuiteFailure>>> = Arc::new(Mutex::new(Vec::new()));
    let total_coverage: Arc<Mutex<CoverageTracker>> = Arc::new(Mutex::new(CoverageTracker::new()));
    let total_wire: Arc<Mutex<WirePayloadTracker>> =
        Arc::new(Mutex::new(WirePayloadTracker::new()));

    let timeout_hook: Option<TimeoutHook> = report_json.clone().map(|report_path| {
        let digests = digests.clone();
        let vacuous_seeds = vacuous_seeds.clone();
        let passed_ref = Arc::clone(&passed_count);
        let failures_ref = Arc::clone(&failures);
        let cov_ref = Arc::clone(&total_coverage);
        let report_scenario = report_scenario.clone();
        let req_cov = require_coverage.clone();
        let required = required.clone();
        Arc::new(
            move |item: &ActiveSeed, _elapsed: Duration, err: &anyhow::Error| {
                let passed = passed_ref.load(Ordering::Relaxed);
                let mut fail_list: Vec<FailureReport> = failures_ref
                    .try_lock()
                    .map(|guard| {
                        let mut sorted: Vec<&SuiteFailure> = guard.iter().collect();
                        sorted.sort_by_key(|f| f.index);
                        sorted.into_iter().map(|f| f.report.clone()).collect()
                    })
                    .unwrap_or_default();
                let prior_failed = fail_list.len() as u64;
                fail_list.push(build_failure_report(
                    item.scenario,
                    item.seed,
                    item.ops,
                    format!("{err:#}"),
                    true,
                    None,
                ));
                let coverage = cov_ref
                    .try_lock()
                    .map(|guard| {
                        build_coverage_report(
                            &guard,
                            assert_coverage,
                            &req_cov,
                            &required,
                            Some(&vacuous_seeds),
                        )
                    })
                    .unwrap_or_else(|_| {
                        build_coverage_report(
                            &CoverageTracker::new(),
                            assert_coverage,
                            &req_cov,
                            &required,
                            Some(&vacuous_seeds),
                        )
                    });
                let report = SimReport {
                    command: "run",
                    scenario: report_scenario.clone(),
                    master_seed: None,
                    ops,
                    duration_secs: None,
                    elapsed_secs: started.elapsed().as_secs_f64(),
                    passed,
                    failed: prior_failed,
                    timed_out: 1,
                    total: passed + prior_failed + 1,
                    rss: RssReport::from_snapshots(start_rss, sample_process_rss()),
                    fd: FdReport::from_samples(start_fds, sample_open_fd_count()),
                    coverage,
                    successful_seeds: digests.report(),
                    failures: fail_list,
                };
                let _ = persist_optional_report(Some(&report_path), &report, false);
            },
        ) as TimeoutHook
    });
    let watchdog = Arc::new(WatchdogHandle::start(
        seed_timeout,
        trace_dir.clone(),
        timeout_hook,
    ));
    let total = plan.len();
    let workers = jobs.max(1).min(total.max(1));
    let mut indexed_plan: Vec<(usize, ReplayEntry)> = plan.into_iter().enumerate().collect();
    if workers > 1 {
        indexed_plan.sort_by(|a, b| {
            lpt_schedule_key(&b.1)
                .cmp(&lpt_schedule_key(&a.1))
                .then_with(|| a.0.cmp(&b.0))
        });
    }
    let plan_ref = Arc::new(indexed_plan);
    let next_idx = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let shrink_lock: Arc<Mutex<()>> = Arc::new(Mutex::new(()));
    let early_err: Arc<Mutex<Option<(usize, anyhow::Error)>>> = Arc::new(Mutex::new(None));

    std::thread::scope(|scope| {
        for worker_id in 0..workers {
            let plan = Arc::clone(&plan_ref);
            let next_idx = Arc::clone(&next_idx);
            let stop = Arc::clone(&stop);
            let digests = digests.clone();
            let vacuous_seeds = vacuous_seeds.clone();
            let passed_count = Arc::clone(&passed_count);
            let failures = Arc::clone(&failures);
            let total_coverage = Arc::clone(&total_coverage);
            let total_wire = Arc::clone(&total_wire);
            let watchdog = Arc::clone(&watchdog);
            let shrink_lock = Arc::clone(&shrink_lock);
            let early_err = Arc::clone(&early_err);
            let trace_dir = trace_dir.clone();
            std::thread::Builder::new()
                .name(format!("sim-suite-w{worker_id}"))
                .stack_size(SIM_WORKER_STACK_BYTES)
                .spawn_scoped(scope, move || {
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let idx = next_idx.fetch_add(1, Ordering::SeqCst);
                        let Some((orig_idx, entry)) = plan.get(idx) else {
                            break;
                        };
                        let orig_idx = *orig_idx;
                        if workers > 1 {
                            println!(
                                "[{}/{total} w{worker_id}] START {:<20} seed={:<12} ops={}",
                                idx + 1,
                                entry.scenario.name(),
                                entry.seed,
                                entry.ops,
                            );
                        } else {
                            println!(
                                "START {:<20} seed={:<12} ops={}",
                                entry.scenario.name(),
                                entry.seed,
                                entry.ops,
                            );
                        }
                        let _ = io::stdout().flush();

                        watchdog.begin_seed(worker_id, entry.scenario, entry.seed, entry.ops);
                        let t0 = Instant::now();
                        let (res, cov, wire) = if total > 1 {
                            execute_seed_isolated(entry.scenario, entry.seed, entry.ops)
                        } else {
                            execute_seed_caught(entry.scenario, entry.seed, entry.ops)
                        };
                        watchdog.end_seed(worker_id);
                        let seed_vacuous = cov.vacuous_armed_faults();
                        vacuous_seeds.record(entry.scenario, entry.seed, entry.ops, &seed_vacuous);
                        total_coverage.lock().unwrap().merge(&cov);
                        total_wire.lock().unwrap().merge(&wire);

                        match res {
                            Ok(digest) => {
                                let elapsed_secs = t0.elapsed().as_secs_f64();
                                digests.record(
                                    entry.scenario,
                                    entry.seed,
                                    entry.ops,
                                    digest,
                                    elapsed_secs,
                                    seed_vacuous,
                                );
                                passed_count.fetch_add(1, Ordering::Relaxed);
                                if workers > 1 {
                                    println!(
                                        "[{}/{total} w{worker_id}] PASS  {:<20} seed={:<12} digest={:#018x} ({:.2}s)",
                                        idx + 1,
                                        entry.scenario.name(),
                                        entry.seed,
                                        digest,
                                        elapsed_secs
                                    );
                                } else {
                                    println!(
                                        "PASS  {:<20} seed={:<12} digest={:#018x} ({:.2}s)",
                                        entry.scenario.name(),
                                        entry.seed,
                                        digest,
                                        elapsed_secs
                                    );
                                }
                            }
                            Err(e) => {
                                let saved = write_failure_log(
                                    &trace_dir,
                                    entry.seed,
                                    entry.scenario.name(),
                                    entry.ops,
                                    &e,
                                );
                                let replay =
                                    replay_cmd(entry.seed, entry.scenario.name(), entry.ops);
                                eprintln!(
                                    "FAIL  {:<20} seed={} ops={}\nReplay: {replay}\n{}Error:  {e:#}",
                                    entry.scenario.name(),
                                    entry.seed,
                                    entry.ops,
                                    saved
                                        .map(|p| format!("Log:    {}\n", p.display()))
                                        .unwrap_or_default(),
                                );
                                let mut shrunk = None;
                                if shrink_on_fail && entry.scenario == Scenario::Chaos {
                                    let _shrink_guard = shrink_lock.lock().unwrap();
                                    if let Ok(Some(report)) =
                                        scenarios::chaos::shrink(entry.seed, entry.ops)
                                    {
                                        print_shrink_report(&report);
                                        shrunk = Some(build_shrunk_report(&report));
                                    }
                                }
                                let fail_report = build_failure_report(
                                    entry.scenario.name(),
                                    entry.seed,
                                    entry.ops,
                                    format!("{e:#}"),
                                    false,
                                    shrunk,
                                );
                                failures.lock().unwrap().push(SuiteFailure {
                                    index: orig_idx,
                                    seed: entry.seed,
                                    scenario: entry.scenario.name(),
                                    ops: entry.ops,
                                    replay,
                                    report: fail_report,
                                });
                                if !continue_on_error {
                                    stop.store(true, Ordering::SeqCst);
                                    let mut slot = early_err.lock().unwrap();
                                    if slot
                                        .as_ref()
                                        .is_none_or(|(prev_idx, _)| orig_idx < *prev_idx)
                                    {
                                        *slot = Some((orig_idx, e));
                                    }
                                    break;
                                }
                            }
                        }
                    }
                })
                .expect("spawn sim suite worker thread");
        }
    });

    drop(watchdog);

    let passed = passed_count.load(Ordering::Relaxed);
    let mut recorded = failures.lock().unwrap();
    recorded.sort_by_key(|f| f.index);
    let cov = total_coverage.lock().unwrap();
    let failed = recorded.len() as u64;

    if let Some((_, err)) = early_err.lock().unwrap().take() {
        let rss = RssReport::from_snapshots(start_rss, sample_process_rss());
        let fd = FdReport::from_samples(start_fds, sample_open_fd_count());
        let report = SimReport {
            command: "run",
            scenario: report_scenario,
            master_seed: None,
            ops,
            duration_secs: None,
            elapsed_secs: started.elapsed().as_secs_f64(),
            passed,
            failed,
            timed_out: 0,
            total: passed + failed,
            rss,
            fd,
            coverage: build_coverage_report(
                &cov,
                assert_coverage,
                &require_coverage,
                &required,
                Some(&vacuous_seeds),
            ),
            successful_seeds: digests.report(),
            failures: recorded.iter().map(|f| f.report.clone()).collect(),
        };
        persist_optional_report(report_json.as_deref(), &report, false)?;
        return Err(err);
    }

    if !recorded.is_empty() {
        if let Err(violations) = cov.assert_never_zero(NEVER_COVERAGE_PROPERTIES) {
            eprintln!("\nWARNING: NEVER-PROPERTY VIOLATION(S) DETECTED:");
            for (prop, count) in &violations {
                eprintln!("  - {prop}: hit {count} time(s) (must be 0)");
            }
        }
        eprintln!(
            "\nSimulation suite finished with {passed} passed, {failed} failed in {:.2}s:",
            started.elapsed().as_secs_f64()
        );
        for item in recorded.iter() {
            eprintln!(
                "  - seed={} ({}, ops={}) -> {}",
                item.seed, item.scenario, item.ops, item.replay
            );
        }
        let rss = RssReport::from_snapshots(start_rss, sample_process_rss());
        let fd = FdReport::from_samples(start_fds, sample_open_fd_count());
        let report = SimReport {
            command: "run",
            scenario: report_scenario,
            master_seed: None,
            ops,
            duration_secs: None,
            elapsed_secs: started.elapsed().as_secs_f64(),
            passed,
            failed,
            timed_out: 0,
            total: passed + failed,
            rss,
            fd,
            coverage: build_coverage_report(
                &cov,
                assert_coverage,
                &require_coverage,
                &required,
                Some(&vacuous_seeds),
            ),
            successful_seeds: digests.report(),
            failures: recorded.iter().map(|f| f.report.clone()).collect(),
        };
        persist_optional_report(report_json.as_deref(), &report, false)?;
        bail!("{failed} deterministic simulation run(s) failed");
    }

    let rss = RssReport::from_snapshots(start_rss, sample_process_rss());
    let fd = FdReport::from_samples(start_fds, sample_open_fd_count());
    println!(
        "\nAll {passed} deterministic simulation run(s) passed in {:.2}s. Peak RSS: {:.1} MiB ({} KiB, growth={:+} KiB). Open FDs: {:?}->{:?} (delta={:?}).",
        started.elapsed().as_secs_f64(),
        rss.max_rss_kib as f64 / 1024.0,
        rss.max_rss_kib,
        rss.rss_growth_kib,
        fd.start_fds,
        fd.end_fds,
        fd.fd_delta,
    );
    {
        let wire = total_wire.lock().unwrap();
        if !wire.is_empty() && single_scenario != Some(Scenario::MultiHostWebPayload) {
            print!("{}", wire.format_report());
        }
    }
    if !assert_coverage && let Err(violations) = cov.assert_never_zero(NEVER_COVERAGE_PROPERTIES) {
        eprintln!("\nWARNING: NEVER-PROPERTY VIOLATION(S) DETECTED:");
        for (prop, count) in &violations {
            eprintln!("  - {prop}: hit {count} time(s) (must be 0)");
        }
    }
    if assert_coverage {
        print_fault_telemetry_table(&cov);
        print_cold_properties_table(&cov, COLD_PROPERTIES_TOP_N);
    }
    let cov_res = verify_coverage(&cov, assert_coverage, &require_coverage, &required);
    let rss_res = check_max_rss_gate(rss, max_rss_mib);
    let fd_res = check_end_of_run_fd_gate(fd);
    let report = SimReport {
        command: "run",
        scenario: report_scenario,
        master_seed: None,
        ops,
        duration_secs: None,
        elapsed_secs: started.elapsed().as_secs_f64(),
        passed,
        failed: 0,
        timed_out: 0,
        total: passed,
        rss,
        fd,
        coverage: build_coverage_report(
            &cov,
            assert_coverage,
            &require_coverage,
            &required,
            Some(&vacuous_seeds),
        ),
        successful_seeds: digests.report(),
        failures: Vec::new(),
    };
    persist_optional_report(
        report_json.as_deref(),
        &report,
        cov_res.is_ok() && rss_res.is_ok() && fd_res.is_ok(),
    )?;
    cov_res?;
    rss_res?;
    fd_res
}

enum RandomTarget {
    Single(Scenario),
    AllMixed,
}

impl RandomTarget {
    fn parse(s: &str) -> Result<Self> {
        if s.trim().eq_ignore_ascii_case("all") {
            Ok(Self::AllMixed)
        } else {
            Ok(Self::Single(Scenario::parse(s)?))
        }
    }

    fn pick(&self, rng: &mut impl Rng) -> Scenario {
        match self {
            Self::Single(sc) => *sc,
            Self::AllMixed => {
                // 50% full-spectrum chaos, 50% one of the focused scenarios.
                if rng.random_bool(0.5) {
                    Scenario::Chaos
                } else {
                    let idx = rng.random_range(0..Scenario::ALL_NAMED.len());
                    Scenario::ALL_NAMED[idx]
                }
            }
        }
    }
}

fn spawn_ctrlc_watcher(stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        rt.block_on(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                stop.store(true, Ordering::SeqCst);
                eprintln!(
                    "\nReceived Ctrl-C — finishing in-flight seed(s) and printing summary (press Ctrl-C again to force quit)..."
                );
                if tokio::signal::ctrl_c().await.is_ok() {
                    std::process::exit(130);
                }
            }
        });
    });
}

fn random_required_coverage(
    scenario_arg: &str,
    passed: u64,
    cov: &CoverageTracker,
) -> Vec<&'static str> {
    if scenario_arg
        .trim()
        .eq_ignore_ascii_case("ui_hover_stability")
    {
        return ui_probe_required_coverage(Scenario::UiHoverStability);
    }
    if scenario_arg
        .trim()
        .eq_ignore_ascii_case("subagent_swarm_ui")
        || scenario_arg.trim().eq_ignore_ascii_case("orchestration_ui")
    {
        return ui_probe_required_coverage(Scenario::SubagentSwarmUi);
    }
    let mut random_req = BASE_REQUIRED_COVERAGE.to_vec();
    if scenario_arg.trim().eq_ignore_ascii_case("chaos") && passed >= 10 {
        random_req.extend_from_slice(CHAOS_RANDOM_REQUIRED_COVERAGE);
        if passed >= 36 {
            random_req.extend_from_slice(CHAOS_SWARM_PROFILE_REQUIRED_COVERAGE);
        }
    } else if scenario_arg.trim().eq_ignore_ascii_case("all") && passed >= 12 {
        random_req.extend_from_slice(&[
            "oracle.post_bounce_recovery_checked",
            "oracle.outbox_file_scanned",
            "oracle.committed_durability_checked",
        ]);
        if cov.count("sim.scenario.chaos") >= 6 {
            random_req.extend_from_slice(&[
                "chaos.net_partition",
                "chaos.server_crash_bounce",
                "chaos.client_bounce",
                "chaos.env_save",
            ]);
        }
    }
    random_req
}

fn run_random(args: RandomArgs) -> Result<()> {
    let RandomArgs {
        fail_fast,
        scenario: scenario_arg,
        seeds: max_seeds,
        duration: duration_secs,
        jobs,
        ops,
        master_seed,
        seed_timeout,
        assert_coverage,
        require_coverage,
        auto_shrink,
        trace_dir,
        report_json,
        max_rss_mib,
        max_as_mib,
    } = args;
    apply_max_as_mib(max_as_mib)?;
    let start_rss = sample_process_rss();
    let start_fds = sample_open_fd_count();
    let target = Arc::new(RandomTarget::parse(&scenario_arg)?);
    let workers = jobs.max(1);
    let resolved_master_seed = master_seed.unwrap_or_else(|| rand::rng().random());
    let generator = Arc::new(Mutex::new(StdRng::seed_from_u64(resolved_master_seed)));
    let started = Instant::now();
    let deadline = duration_secs.map(|s| started + Duration::from_secs(s));
    let claimed = Arc::new(AtomicU64::new(0));
    let digests =
        SeedDigests::new(report_json.is_some() && (max_seeds.is_some() || duration_secs.is_some()));
    let vacuous_seeds = VacuousFaultSeeds::new();
    let passed_count = Arc::new(AtomicU64::new(0));
    let failed_count = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let failures: Arc<Mutex<Vec<RandomFailure>>> = Arc::new(Mutex::new(Vec::new()));
    let total_coverage: Arc<Mutex<CoverageTracker>> = Arc::new(Mutex::new(CoverageTracker::new()));
    let total_wire: Arc<Mutex<WirePayloadTracker>> =
        Arc::new(Mutex::new(WirePayloadTracker::new()));
    let shrink_lock: Arc<Mutex<()>> = Arc::new(Mutex::new(()));

    let timeout_hook: Option<TimeoutHook> = report_json.clone().map(|report_path| {
        let digests = digests.clone();
        let vacuous_seeds = vacuous_seeds.clone();
        let passed_ref = Arc::clone(&passed_count);
        let failed_ref = Arc::clone(&failed_count);
        let failures_ref = Arc::clone(&failures);
        let cov_ref = Arc::clone(&total_coverage);
        let scenario_name = scenario_arg.clone();
        let req_cov = require_coverage.clone();
        Arc::new(
            move |item: &ActiveSeed, _elapsed: Duration, err: &anyhow::Error| {
                let passed = passed_ref.load(Ordering::Relaxed);
                let failed = failed_ref.load(Ordering::Relaxed);
                let mut fail_list: Vec<FailureReport> = failures_ref
                    .try_lock()
                    .map(|guard| guard.iter().map(|f| f.report.clone()).collect())
                    .unwrap_or_default();
                fail_list.push(build_failure_report(
                    item.scenario,
                    item.seed,
                    item.ops,
                    format!("{err:#}"),
                    true,
                    None,
                ));
                let coverage = cov_ref
                    .try_lock()
                    .map(|guard| {
                        let req = random_required_coverage(&scenario_name, passed, &guard);
                        build_coverage_report(
                            &guard,
                            assert_coverage,
                            &req_cov,
                            &req,
                            Some(&vacuous_seeds),
                        )
                    })
                    .unwrap_or_else(|_| {
                        build_coverage_report(
                            &CoverageTracker::new(),
                            assert_coverage,
                            &req_cov,
                            &random_required_coverage(
                                &scenario_name,
                                passed,
                                &CoverageTracker::new(),
                            ),
                            Some(&vacuous_seeds),
                        )
                    });
                let report = SimReport {
                    command: "random",
                    scenario: scenario_name.clone(),
                    master_seed: Some(resolved_master_seed),
                    ops,
                    duration_secs,
                    elapsed_secs: started.elapsed().as_secs_f64(),
                    passed,
                    failed,
                    timed_out: 1,
                    total: passed + failed + 1,
                    rss: RssReport::from_snapshots(start_rss, sample_process_rss()),
                    fd: FdReport::from_samples(start_fds, sample_open_fd_count()),
                    coverage,
                    successful_seeds: digests.report(),
                    failures: fail_list,
                };
                let _ = persist_optional_report(Some(&report_path), &report, false);
            },
        ) as TimeoutHook
    });
    let watchdog = Arc::new(WatchdogHandle::start(
        seed_timeout,
        trace_dir.clone(),
        timeout_hook,
    ));
    spawn_ctrlc_watcher(Arc::clone(&stop));

    println!(
        "Starting Canban random-sim (scenario={scenario_arg}, jobs={workers}, ops={ops}, master_seed={resolved_master_seed}, fail_fast={fail_fast}, auto_shrink={auto_shrink}, seeds={}, duration={}, seed_timeout={})...",
        max_seeds
            .map(|n| n.to_string())
            .unwrap_or_else(|| "infinite (Ctrl-C to stop)".into()),
        duration_secs
            .map(|s| format!("{s}s"))
            .unwrap_or_else(|| "unlimited".into()),
        seed_timeout
            .map(|s| format!("{s}s"))
            .unwrap_or_else(|| "none".into()),
    );
    let _ = io::stdout().flush();

    std::thread::scope(|scope| {
        for worker_id in 0..workers {
            let target = Arc::clone(&target);
            let generator = Arc::clone(&generator);
            let claimed = Arc::clone(&claimed);
            let digests = digests.clone();
            let vacuous_seeds = vacuous_seeds.clone();
            let passed_count = Arc::clone(&passed_count);
            let failed_count = Arc::clone(&failed_count);
            let stop = Arc::clone(&stop);
            let failures = Arc::clone(&failures);
            let total_coverage = Arc::clone(&total_coverage);
            let total_wire = Arc::clone(&total_wire);
            let shrink_lock = Arc::clone(&shrink_lock);
            let watchdog = Arc::clone(&watchdog);
            let trace_dir = trace_dir.clone();
            std::thread::Builder::new()
                .name(format!("sim-rand-w{worker_id}"))
                .stack_size(SIM_WORKER_STACK_BYTES)
                .spawn_scoped(scope, move || {
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        if let Some(dl) = deadline
                            && Instant::now() >= dl
                        {
                            break;
                        }
                        let slot = claimed.fetch_add(1, Ordering::SeqCst);
                        if let Some(limit) = max_seeds
                            && slot >= limit
                        {
                            claimed.fetch_sub(1, Ordering::SeqCst);
                            break;
                        }
                        let (seed, sc) = {
                            let mut rng = generator.lock().unwrap();
                            let seed: u64 = rng.random();
                            let sc = target.pick(&mut *rng);
                            (seed, sc)
                        };
                        let n = slot + 1;
                        println!(
                            "[w{worker_id} #{n:<5}] RUN  {:<15} seed={seed} ops={ops}",
                            sc.name(),
                        );
                        let _ = io::stdout().flush();

                        watchdog.begin_seed(worker_id, sc, seed, ops);
                        let t0 = Instant::now();
                        let (res, cov, wire) = if max_seeds != Some(1) {
                            execute_seed_isolated(sc, seed, ops)
                        } else {
                            execute_seed_caught(sc, seed, ops)
                        };
                        watchdog.end_seed(worker_id);
                        let seed_vacuous = cov.vacuous_armed_faults();
                        vacuous_seeds.record(sc, seed, ops, &seed_vacuous);
                        total_coverage.lock().unwrap().merge(&cov);
                        total_wire.lock().unwrap().merge(&wire);

                        match res {
                            Ok(digest) => {
                                let elapsed_secs = t0.elapsed().as_secs_f64();
                                digests.record(sc, seed, ops, digest, elapsed_secs, seed_vacuous);
                                passed_count.fetch_add(1, Ordering::Relaxed);
                                println!(
                                    "[w{worker_id} #{n:<5}] PASS {:<15} seed={:<20} digest={:#018x} ({:.2}s)",
                                    sc.name(),
                                    seed,
                                    digest,
                                    elapsed_secs,
                                );
                            }
                            Err(e) => {
                                failed_count.fetch_add(1, Ordering::Relaxed);
                                let saved =
                                    write_failure_log(&trace_dir, seed, sc.name(), ops, &e);
                                let replay = replay_cmd(seed, sc.name(), ops);
                                eprintln!(
                                    "\n[w{worker_id} #{n:<5}] FAIL {:<15} seed={seed} ops={ops}\n  Replay: {replay}\n{}  Error:  {e:#}\n",
                                    sc.name(),
                                    saved
                                        .as_ref()
                                        .map(|p| format!("  Log:    {}\n", p.display()))
                                        .unwrap_or_default()
                                );
                                let err_str = format!("{e:#}");
                                let fail_report = build_failure_report(
                                    sc.name(),
                                    seed,
                                    ops,
                                    err_str.clone(),
                                    false,
                                    None,
                                );
                                let fail_idx = {
                                    let mut guard = failures.lock().unwrap();
                                    guard.push(RandomFailure {
                                        seed,
                                        scenario: sc.name().to_owned(),
                                        replay,
                                        report: fail_report,
                                    });
                                    guard.len() - 1
                                };
                                if fail_fast {
                                    stop.store(true, Ordering::SeqCst);
                                }
                                if auto_shrink && sc == Scenario::Chaos {
                                    let _shrink_guard = shrink_lock.lock().unwrap();
                                    eprintln!(
                                        "[w{worker_id} #{n:<5}] AUTO-SHRINK chaos seed={seed} ops={ops} (max_attempts={AUTO_SHRINK_MAX_ATTEMPTS}, budget={}s)...",
                                        AUTO_SHRINK_TIME_BUDGET.as_secs()
                                    );
                                    let (report, timed_out) = auto_shrink_chaos_bounded(
                                        seed,
                                        ops,
                                        err_str,
                                        AUTO_SHRINK_MAX_ATTEMPTS,
                                        AUTO_SHRINK_TIME_BUDGET,
                                    );
                                    let shrunk = build_shrunk_report(&report);
                                    if let Some(entry) = failures.lock().unwrap().get_mut(fail_idx) {
                                        entry.report.shrunk = Some(shrunk);
                                    }
                                    let formatted = format_shrink_report(&report, ops, timed_out);
                                    eprint!("{formatted}");
                                    if let Some(ref log_path) = saved
                                        && let Ok(mut f) =
                                            OpenOptions::new().append(true).open(log_path)
                                    {
                                        let _ = f.write_all(formatted.as_bytes());
                                    }
                                }
                                if fail_fast {
                                    break;
                                }
                            }
                        }
                    }
                })
                .expect("spawn sim random worker thread");
        }
    });

    drop(watchdog);

    let passed = passed_count.load(Ordering::Relaxed);
    let failed = failed_count.load(Ordering::Relaxed);
    let elapsed = started.elapsed().as_secs_f64();
    let recorded = failures.lock().unwrap();
    let cov = total_coverage.lock().unwrap();
    let random_req = random_required_coverage(&scenario_arg, passed, &cov);
    let rss = RssReport::from_snapshots(start_rss, sample_process_rss());

    println!(
        "\nrandom-sim summary: {passed} passed, {failed} failed ({} total, master_seed={resolved_master_seed}) in {elapsed:.2}s. Peak RSS: {:.1} MiB ({} KiB, growth={:+} KiB).",
        passed + failed,
        rss.max_rss_kib as f64 / 1024.0,
        rss.max_rss_kib,
        rss.rss_growth_kib,
    );
    print_fault_telemetry_table(&cov);
    print_cold_properties_table(&cov, COLD_PROPERTIES_TOP_N);
    print!("{}", format_random_coverage_overview(&cov));
    {
        let wire = total_wire.lock().unwrap();
        if !wire.is_empty() {
            print!("{}", wire.format_report());
        }
    }
    if (!assert_coverage || !recorded.is_empty())
        && let Err(violations) = cov.assert_never_zero(NEVER_COVERAGE_PROPERTIES)
    {
        eprintln!("\nWARNING: NEVER-PROPERTY VIOLATION(S) DETECTED:");
        for (prop, count) in &violations {
            eprintln!("  - {prop}: hit {count} time(s) (must be 0)");
        }
    }

    let fd = FdReport::from_samples(start_fds, sample_open_fd_count());
    if !recorded.is_empty() {
        eprintln!("\nFailed seed(s):");
        for item in recorded.iter() {
            eprintln!(
                "  - seed={} ({}) -> {}",
                item.seed, item.scenario, item.replay
            );
        }
        let report = SimReport {
            command: "random",
            scenario: scenario_arg,
            master_seed: Some(resolved_master_seed),
            ops,
            duration_secs,
            elapsed_secs: elapsed,
            passed,
            failed,
            timed_out: 0,
            total: passed + failed,
            rss,
            fd,
            coverage: build_coverage_report(
                &cov,
                assert_coverage,
                &require_coverage,
                &random_req,
                Some(&vacuous_seeds),
            ),
            successful_seeds: digests.report(),
            failures: recorded.iter().map(|f| f.report.clone()).collect(),
        };
        persist_optional_report(report_json.as_deref(), &report, false)?;
        bail!("{failed} random-sim seed(s) failed");
    }

    let cov_res = verify_coverage(&cov, assert_coverage, &require_coverage, &random_req);
    let rss_res = check_max_rss_gate(rss, max_rss_mib);
    let fd_res = check_end_of_run_fd_gate(fd);
    let report = SimReport {
        command: "random",
        scenario: scenario_arg,
        master_seed: Some(resolved_master_seed),
        ops,
        duration_secs,
        elapsed_secs: elapsed,
        passed,
        failed: 0,
        timed_out: 0,
        total: passed,
        rss,
        fd,
        coverage: build_coverage_report(
            &cov,
            assert_coverage,
            &require_coverage,
            &random_req,
            Some(&vacuous_seeds),
        ),
        successful_seeds: digests.report(),
        failures: Vec::new(),
    };
    persist_optional_report(
        report_json.as_deref(),
        &report,
        cov_res.is_ok() && rss_res.is_ok() && fd_res.is_ok(),
    )?;
    cov_res?;
    rss_res?;
    fd_res
}

fn run_perf_cmd(args: PerfArgs) -> Result<()> {
    trace::reset_thread_coverage();
    wire_telemetry::reset_thread_wire_telemetry();

    let report = scenarios::perf_benchmark::run_perf(scenarios::perf_benchmark::PerfConfig {
        seed: args.seed,
        ops: args.ops,
        rtt_ms: args.rtt_ms,
    })?;

    print!("{}", report.format_summary());

    if let Some(path) = args.report_json.as_deref() {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create perf report directory {}", parent.display()))?;
        }
        let payload = serde_json::to_string_pretty(&report.to_json())
            .context("serialize perf JSON report")?;
        std::fs::write(path, format!("{payload}\n"))
            .with_context(|| format!("write perf JSON report {}", path.display()))?;
    }

    if args.assert_budgets && !report.budgets_passed {
        bail!(
            "Performance budget gate FAILED ({} violation(s)):\n  - {}",
            report.budget_violations.len(),
            report.budget_violations.join("\n  - ")
        );
    }
    Ok(())
}

fn run_fuzz_cmd(args: FuzzArgs) -> Result<()> {
    let targets = canban_sim::fuzz::FuzzTarget::parse_selection(&args.target)?;
    let ops = if args.smoke {
        args.ops.min(canban_sim::fuzz::SMOKE_FUZZ_OPS)
    } else {
        args.ops
    };
    let started = Instant::now();
    let mut results = Vec::with_capacity(targets.len());
    let mut first_err: Option<anyhow::Error> = None;

    for target in targets {
        match canban_sim::fuzz::run_target(target, args.seed, ops) {
            Ok(res) => {
                println!(
                    "PASS fuzz {:<20} seed={} ops={} digest={:#018x} elapsed={:.3}s throughput={} ops/s",
                    res.target.name(),
                    res.seed,
                    res.ops,
                    res.digest,
                    res.elapsed_secs,
                    res.ops_per_sec,
                );
                results.push(res);
            }
            Err(err) => {
                eprintln!(
                    "FAIL fuzz {:<20} seed={} ops={} error={err:#}",
                    target.name(),
                    args.seed,
                    ops,
                );
                first_err = Some(err);
                break;
            }
        }
    }

    let elapsed_secs = started.elapsed().as_secs_f64();
    if let Some(report_path) = &args.report_json {
        if let Some(parent) = report_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create report directory {}", parent.display()))?;
        }
        let payload = serde_json::json!({
            "command": "fuzz",
            "seed": args.seed,
            "ops": ops,
            "smoke": args.smoke,
            "target": args.target,
            "passed": first_err.is_none(),
            "elapsed_secs": (elapsed_secs * 1000.0).round() / 1000.0,
            "targets": results.iter().map(|r| serde_json::json!({
                "target": r.target.name(),
                "seed": r.seed,
                "ops": r.ops,
                "digest": format!("{:#018x}", r.digest),
                "elapsed_secs": (r.elapsed_secs * 1000.0).round() / 1000.0,
                "ops_per_sec": r.ops_per_sec,
            })).collect::<Vec<_>>(),
            "error": first_err.as_ref().map(|e| format!("{e:#}")),
        });
        let text = serde_json::to_string_pretty(&payload).context("serialize fuzz JSON report")?;
        std::fs::write(report_path, format!("{text}\n"))
            .with_context(|| format!("write fuzz JSON report {}", report_path.display()))?;
    }

    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

fn run_canary_cmd() -> Result<()> {
    match canban_sim::fuzz::run_canary() {
        Err(err) => {
            let mut trace = trace::EventTrace::new(2026, "canary").with_ops(3);
            trace.record_actor(1, 10, "remote-a", "server.rpc", "card.create");
            trace.record_actor(2, 25, "remote-a", "server.rpc", "card.update");
            trace.record_actor(
                3,
                40,
                "ui-client",
                "client.rpc",
                "app.state has_active=true",
            );
            trace.record_actor(4, 55, "remote-a", "exec.shell", "git status");
            let summary = "  server[remote-a]: UP projects=1 cards=1 wf_runs=0 terminals=0 notices=0 reminders=0 herdr_subs=0 exec_cmds=3\n";
            let formatted = trace.format_failure_with_state(&err.to_string(), Some(summary));
            let hotspots = trace::FailureHotspotSummary::parse_from_error(&formatted);
            debug_assert!(
                hotspots.is_some(),
                "canary failure formatting must include parseable FailureHotspotSummary"
            );
            eprintln!("{formatted}");
            Err(err)
        }
        Ok(()) => {
            eprintln!(
                "[CANARY] Unexpected pass: canary invariant check did not fail as expected (exiting 0 so CI non-zero check trips)"
            );
            Ok(())
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        None => run_suite(RunArgs::default()),
        Some(Command::Run(args)) => run_suite(args),
        Some(Command::Perf(args)) => run_perf_cmd(args),
        Some(Command::Fuzz(args)) => run_fuzz_cmd(args),
        Some(Command::Canary) => run_canary_cmd(),
        Some(Command::Shrink { seed, ops }) => run_shrink_cmd(seed, ops),
        Some(Command::Random(args)) => run_random(args),
        Some(Command::Corpus {
            file,
            jobs,
            ops,
            seed_timeout,
            trace_dir,
            report_json,
            max_rss_mib,
            max_as_mib,
        }) => run_corpus(
            file,
            jobs,
            ops,
            seed_timeout,
            trace_dir,
            report_json,
            max_rss_mib,
            max_as_mib,
        ),
        Some(Command::InternalSeedWorker {
            scenario,
            seed,
            ops,
            result_json,
        }) => run_internal_seed_worker(scenario, seed, ops, result_json),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_log_filename_is_non_colliding() {
        assert_eq!(
            failure_log_filename("chaos", 42, 40),
            "chaos-seed-42-ops-40.log"
        );
        assert_eq!(
            failure_log_filename("github_sync", 42, 40),
            "github_sync-seed-42-ops-40.log"
        );
    }

    #[test]
    fn parse_replay_lines_handles_failed_seeds_and_shorthand_formats() {
        assert_eq!(parse_replay_line("  # comment ", 40).unwrap(), None);
        assert_eq!(parse_replay_line("", 40).unwrap(), None);

        let e1 = parse_replay_line(
            "seed=1337 scenario=chaos ops=75 replay=\"mise run sim -- --seed 1337 --scenario chaos --ops 75\"",
            40,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            e1,
            ReplayEntry {
                scenario: Scenario::Chaos,
                seed: 1337,
                ops: 75,
            }
        );

        let e2 = parse_replay_line("remote_faults 99", 40).unwrap().unwrap();
        assert_eq!(
            e2,
            ReplayEntry {
                scenario: Scenario::RemoteFaults,
                seed: 99,
                ops: 40,
            }
        );
    }

    #[test]
    fn panic_payload_formatting_extracts_messages() {
        let s: Box<dyn Any + Send> = Box::new("boom");
        assert_eq!(format_panic_payload(s.as_ref()), "boom");
        let owned: Box<dyn Any + Send> = Box::new(String::from("owned boom"));
        assert_eq!(format_panic_payload(owned.as_ref()), "owned boom");
    }

    #[test]
    fn full_suite_coverage_gate_requires_unique_properties() {
        use std::collections::BTreeSet;

        let full_suite = full_suite_required_coverage();
        let all: Vec<&str> = BASE_REQUIRED_COVERAGE
            .iter()
            .chain(&full_suite)
            .copied()
            .collect();
        let unique: BTreeSet<&str> = all.iter().copied().collect();
        assert!(
            !all.is_empty(),
            "full suite coverage gate must require at least one property"
        );
        assert_eq!(
            unique.len(),
            all.len(),
            "full suite coverage gate must not contain duplicate property keys"
        );

        let mut tracker = CoverageTracker::new();
        for key in &all {
            tracker.hit(key);
        }
        verify_coverage(&tracker, true, &[], &all).unwrap();

        let mut incomplete = CoverageTracker::new();
        for key in all.iter().skip(1) {
            incomplete.hit(key);
        }
        assert!(verify_coverage(&incomplete, true, &[], &all).is_err());

        // Per-scenario coverage properties must be unique and included in Gate A.
        for sc in [
            Scenario::ClientPages,
            Scenario::SchedulerCrossContention,
            Scenario::TransportAuth,
            Scenario::UiHoverStability,
            Scenario::UiPerfAsync,
            Scenario::MultihostChatFastpath,
            Scenario::MultihostUiInteraction,
            Scenario::UiStuckWritingRecovery,
            Scenario::UiWireToDomParity,
            Scenario::MultiHostWebPayload,
            Scenario::WebFlakyReconnectAndStream,
            Scenario::WebGatewayLifecycle,
        ] {
            let per_sc = required_coverage_for_scenario(sc);
            assert!(
                !per_sc.is_empty(),
                "expected per-scenario required coverage for {}",
                sc.name()
            );
            let sc_set: BTreeSet<&str> = per_sc.iter().copied().collect();
            assert_eq!(sc_set.len(), per_sc.len());
            for key in per_sc {
                assert!(
                    unique.contains(key),
                    "per-scenario key '{key}' for {} missing from Gate A FULL_SUITE_REQUIRED_COVERAGE",
                    sc.name()
                );
            }
        }

        let chaos_all: Vec<&str> = BASE_REQUIRED_COVERAGE
            .iter()
            .chain(CHAOS_RANDOM_REQUIRED_COVERAGE.iter())
            .copied()
            .collect();
        let chaos_unique: BTreeSet<&str> = chaos_all.iter().copied().collect();
        assert!(
            !chaos_all.is_empty(),
            "chaos random coverage gate must require at least one property"
        );
        assert_eq!(
            chaos_unique.len(),
            chaos_all.len(),
            "chaos random coverage gate must not contain duplicate property keys"
        );

        let chaos_36_all: Vec<&str> = chaos_all
            .iter()
            .chain(CHAOS_SWARM_PROFILE_REQUIRED_COVERAGE.iter())
            .copied()
            .collect();
        let chaos_36_unique: BTreeSet<&str> = chaos_36_all.iter().copied().collect();
        assert!(
            chaos_36_all.len() > chaos_all.len(),
            "chaos 36-seed coverage gate must include swarm profile properties"
        );
        assert_eq!(
            chaos_36_unique.len(),
            chaos_36_all.len(),
            "chaos 36-seed coverage gate must not contain duplicate property keys"
        );
        let empty_cov = CoverageTracker::new();
        assert_eq!(
            random_required_coverage("chaos", 24, &empty_cov).len(),
            chaos_all.len(),
            "24-seed default chaos tier must require BASE + CHAOS_RANDOM without swarm profile cliff"
        );
        assert_eq!(
            random_required_coverage("chaos", 36, &empty_cov).len(),
            chaos_36_all.len(),
            "36+ seed deep chaos tier must include CHAOS_SWARM_PROFILE_REQUIRED_COVERAGE"
        );

        let mut chaos_tracker = CoverageTracker::new();
        for key in &chaos_all {
            chaos_tracker.hit(key);
        }
        verify_coverage(&chaos_tracker, true, &[], &chaos_all).unwrap();

        let mut chaos_incomplete = CoverageTracker::new();
        for key in chaos_all.iter().skip(1) {
            chaos_incomplete.hit(key);
        }
        assert!(verify_coverage(&chaos_incomplete, true, &[], &chaos_all).is_err());
    }

    #[test]
    fn parse_replay_lines_handles_inline_comments_and_corpus_file() {
        let e1 = parse_replay_line("chaos 6581024343186838594 40  # Bug #5: outbox", 40)
            .unwrap()
            .unwrap();
        assert_eq!(
            e1,
            ReplayEntry {
                scenario: Scenario::Chaos,
                seed: 6_581_024_343_186_838_594,
                ops: 40,
            }
        );

        let e2 = parse_replay_line("remote_faults 99 # no explicit ops", 55)
            .unwrap()
            .unwrap();
        assert_eq!(
            e2,
            ReplayEntry {
                scenario: Scenario::RemoteFaults,
                seed: 99,
                ops: 55,
            }
        );

        let corpus_path = resolve_corpus_path(Path::new(DEFAULT_CORPUS_FILE));
        let entries = load_replay_file(&corpus_path, 40).expect("load corpus/regressions.txt");
        assert!(
            entries.len() >= 14,
            "expected at least 14 corpus regression entries, got {}",
            entries.len()
        );
        for (seed, ops) in [
            (6_581_024_343_186_838_594_u64, 40_usize),
            (14_542_862_646_255_385_444, 50),
            (13_580_682_392_153_143_971, 50),
            (10_298_014_112_690_665_752, 50),
            (13_893_003_159_721_802_437, 50),
            (7_015_526_293_144_434_493, 60),
            (10_281_633_911_761_585_129, 60),
            (267_765_175_692_156_043, 60),
            (15_097_008_142_518_856_235, 60),
            (7_914_532_405_096_322_517, 60),
            (17_295_058_876_053_817_750, 60),
            (1_983_678_568_783_011_277, 60),
            (18_325_773_721_672_025_168, 60),
        ] {
            assert!(
                entries
                    .iter()
                    .any(|e| e.scenario == Scenario::Chaos && e.seed == seed && e.ops == ops),
                "expected regression entry chaos seed={seed} ops={ops} in corpus/regressions.txt"
            );
        }
    }

    #[test]
    fn verify_coverage_enforces_never_zero_and_vacuous_fault_gates() {
        let mut tracker = CoverageTracker::new();
        for key in BASE_REQUIRED_COVERAGE {
            tracker.hit(key);
        }
        tracker.add_fault_counts("herdr.after_terminal_run_before_db_commit", 2, 2);
        verify_coverage(&tracker, true, &[], BASE_REQUIRED_COVERAGE).expect("clean tracker passes");

        // Hitting `exec.blocked_command` must fail the `never!` gate.
        let mut with_blocked = tracker.clone();
        with_blocked.hit("exec.blocked_command");
        let err = verify_coverage(&with_blocked, true, &[], BASE_REQUIRED_COVERAGE)
            .expect_err("exec.blocked_command > 0 must fail --assert-coverage");
        assert!(err.to_string().contains("exec.blocked_command"));

        // An armed-but-never-fired fault must fail the vacuous fault gate under `--assert-coverage`.
        let with_vacuous = tracker.clone();
        with_vacuous.arm_fault("git.after_push_before_batch_finalize");
        let err = verify_coverage(&with_vacuous, true, &[], BASE_REQUIRED_COVERAGE)
            .expect_err("vacuous armed fault must fail --assert-coverage");
        assert!(
            err.to_string()
                .contains("git.after_push_before_batch_finalize")
        );
    }

    #[test]
    fn random_coverage_overview_reports_distinct_count_highlights_and_never_gate() {
        let mut tracker = CoverageTracker::new();
        tracker.hit("chaos.delivery_batch_entered");
        tracker.hit("chaos.delivery_batch_entered");
        tracker.hit("exec.shell_executed");
        let clean = format_random_coverage_overview(&tracker);
        assert!(clean.contains("2 distinct properties hit"), "{clean}");
        assert!(clean.contains("chaos.delivery_batch_entered"), "{clean}");
        assert!(clean.contains("exec.shell_executed"), "{clean}");
        assert!(
            clean.contains("Never-property gate: PASS (exec.blocked_command=0)"),
            "{clean}"
        );

        tracker.hit("exec.blocked_command");
        let violated = format_random_coverage_overview(&tracker);
        assert!(violated.contains("3 distinct properties hit"), "{violated}");
        assert!(
            violated.contains("Never-property gate: FAIL (exec.blocked_command=1)"),
            "{violated}"
        );
    }

    #[test]
    fn cli_parses_optional_report_json_on_run_random_and_corpus() {
        let cli_run = Cli::try_parse_from([
            "canban-sim",
            "run",
            "--seeds",
            "1",
            "--report-json",
            "out/gate-a.json",
        ])
        .expect("parse run with --report-json");
        match cli_run.command {
            Some(Command::Run(args)) => {
                assert_eq!(args.report_json, Some(PathBuf::from("out/gate-a.json")));
            }
            _ => panic!("expected Run command"),
        }

        let cli_run_default =
            Cli::try_parse_from(["canban-sim", "run"]).expect("parse run without --report-json");
        match cli_run_default.command {
            Some(Command::Run(args)) => assert_eq!(args.report_json, None),
            _ => panic!("expected Run command"),
        }

        let cli_random = Cli::try_parse_from([
            "canban-sim",
            "random",
            "--scenario",
            "chaos",
            "--duration",
            "300",
            "--report-json",
            "out/soak.json",
        ])
        .expect("parse random with --report-json");
        match cli_random.command {
            Some(Command::Random(args)) => {
                assert_eq!(args.report_json, Some(PathBuf::from("out/soak.json")));
            }
            _ => panic!("expected Random command"),
        }

        let cli_corpus = Cli::try_parse_from([
            "canban-sim",
            "corpus",
            "--jobs",
            "4",
            "--report-json",
            "out/corpus.json",
        ])
        .expect("parse corpus with --report-json");
        match cli_corpus.command {
            Some(Command::Corpus { report_json, .. }) => {
                assert_eq!(report_json, Some(PathBuf::from("out/corpus.json")));
            }
            _ => panic!("expected Corpus command"),
        }
    }

    #[test]
    fn report_json_serialization_and_parent_dir_creation() {
        let mut tracker = CoverageTracker::new();
        for key in BASE_REQUIRED_COVERAGE {
            tracker.hit(key);
        }
        tracker.hit_n("chaos.delivery_batch_entered", 5);
        tracker.hit_n("exec.shell_executed", 9);
        tracker.hit_n("oracle.read_your_writes_checked", 42);
        tracker.hit_n("oracle.at_most_once_checked", 17);
        tracker.hit_n("oracle.committed_durability_checked", 11);
        tracker.hit_n("chaos.natural_quiesce_recovered", 6);
        tracker.add_fault_counts("herdr.after_terminal_run_before_db_commit", 3, 2);
        tracker.arm_fault("git.after_push_before_batch_finalize");

        let vacuous_seeds = VacuousFaultSeeds::new();
        vacuous_seeds.record(
            Scenario::Chaos,
            7,
            60,
            &["git.after_push_before_batch_finalize".to_owned()],
        );
        let coverage = build_coverage_report(
            &tracker,
            true,
            &["chaos.unhit_example".to_owned()],
            BASE_REQUIRED_COVERAGE,
            Some(&vacuous_seeds),
        );
        assert!(!coverage.coverage_gate_passed);
        assert!(coverage.never_gate_passed);
        assert_eq!(
            coverage.missing_required,
            vec!["chaos.unhit_example".to_owned()]
        );
        assert_eq!(
            coverage.vacuous_faults,
            vec!["git.after_push_before_batch_finalize".to_owned()]
        );
        assert_eq!(
            coverage
                .vacuous_fault_seeds
                .get("git.after_push_before_batch_finalize"),
            Some(&vec!["chaos seed=7 ops=60".to_owned()])
        );

        let err_text = "=== CANBAN DST FAILURE ===\nScenario: chaos\nSeed: 42\nOps: 60\nDigest: 0x0011223344556677\nReason: [primary] RYW VIOLATION: Card c9 regressed to rev 2 < 3\n";
        let shrunk = ShrunkReport {
            orig_ops: 60,
            shrunk_ops: 2,
            digest: Some("0x0011223344556677".into()),
            ops_lines: vec!["[00] CreateCard".into(), "[01] BounceClient".into()],
        };
        let fail_rep = build_failure_report("chaos", 42, 60, err_text.into(), false, Some(shrunk));
        assert!(
            fail_rep
                .profile
                .as_deref()
                .unwrap_or_default()
                .starts_with("delivery_and_storage (")
        );
        assert_eq!(fail_rep.digest.as_deref(), Some("0x0011223344556677"));
        assert_eq!(
            fail_rep.fingerprint,
            "RYW VIOLATION: Card # regressed to rev # < #"
        );

        let sim_report = SimReport {
            command: "random",
            scenario: "chaos".into(),
            master_seed: Some(2026),
            ops: 60,
            duration_secs: Some(300),
            elapsed_secs: 12.3456,
            passed: 19,
            failed: 1,
            timed_out: 0,
            total: 20,
            rss: RssReport::default(),
            fd: FdReport::default(),
            coverage,
            successful_seeds: vec![SeedDigest {
                scenario: "chaos",
                seed: 7,
                ops: 60,
                digest: 0x99,
                elapsed_secs: 1.2345,
                vacuous_faults: vec!["git.after_push_before_batch_finalize".to_owned()],
            }],
            failures: vec![fail_rep],
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let report_path = tmp.path().join("nested").join("reports").join("soak.json");
        write_report_json(&report_path, &sim_report).expect("write report json");
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&report_path).expect("read report"))
                .expect("parse report json");

        assert_eq!(parsed["command"], "random");
        assert_eq!(parsed["scenario"], "chaos");
        assert_eq!(parsed["master_seed"], 2026);
        assert_eq!(parsed["ops"], 60);
        assert_eq!(parsed["duration_secs"], 300);
        assert_eq!(parsed["passed"], 19);
        assert_eq!(parsed["failed"], 1);
        assert_eq!(parsed["timed_out"], 0);
        assert_eq!(parsed["total"], 20);
        assert_eq!(parsed["coverage"]["coverage_gate_passed"], false);
        assert_eq!(parsed["coverage"]["never_gate_passed"], true);
        assert_eq!(
            parsed["coverage"]["missing_required"],
            serde_json::json!(["chaos.unhit_example"])
        );
        assert_eq!(
            parsed["coverage"]["vacuous_fault_seeds"]["git.after_push_before_batch_finalize"],
            serde_json::json!(["chaos seed=7 ops=60"])
        );
        assert_eq!(
            parsed["coverage"]["highlights"]["delivery_batch_entered"],
            5
        );
        assert_eq!(parsed["coverage"]["highlights"]["shell_executed"], 9);
        assert_eq!(
            parsed["coverage"]["highlights"]["read_your_writes_checked"],
            42
        );
        assert_eq!(parsed["coverage"]["highlights"]["at_most_once_checked"], 17);
        assert_eq!(
            parsed["coverage"]["highlights"]["natural_quiesce_recovered"],
            6
        );
        assert_eq!(
            parsed["coverage"]["armed_vs_fired"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(
            !parsed["coverage"]["cold_top_10"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let f0 = &parsed["failures"][0];
        assert_eq!(f0["scenario"], "chaos");
        assert_eq!(f0["seed"], 42);
        assert_eq!(f0["ops"], 60);
        assert_eq!(f0["timed_out"], false);
        assert_eq!(
            parsed["successful_seeds"][0]["digest"],
            "0x0000000000000099"
        );
        assert_eq!(parsed["successful_seeds"][0]["elapsed_secs"], 1.235);
        assert_eq!(
            parsed["successful_seeds"][0]["vacuous_faults"],
            serde_json::json!(["git.after_push_before_batch_finalize"])
        );
        assert_eq!(f0["digest"], "0x0011223344556677");
        assert_eq!(f0["shrunk"]["orig_ops"], 60);
        assert_eq!(f0["shrunk"]["shrunk_ops"], 2);
        assert_eq!(f0["shrunk"]["ops_lines"][0], "[00] CreateCard");
    }
}
