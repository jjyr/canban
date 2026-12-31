pub mod autopilots;
pub mod bots;
pub mod channels;
pub mod env;
pub mod migrations;
pub mod orchestration;
pub mod queued_workflows;
pub mod snippets;
pub mod token_usage;
pub mod vault;
pub mod web_push;
pub mod web_sessions;
use anyhow::{Context, Result};
pub use bots::ResolvePendingActionOutcome;
use canban_types::*;
pub use channels::ChannelAmbientMessage;
use rusqlite::{Connection, params};
use serde::{Serialize, de::DeserializeOwned};
pub use snippets::MAX_PROMPT_SNIPPETS_TOTAL_BYTES;
use std::path::{Path, PathBuf};

pub const SNAPSHOT_ACTIVE_CHAT_THREADS_LIMIT: usize = 200;
pub const SNAPSHOT_ARCHIVED_CHAT_THREADS_LIMIT: usize = 200;

/// Returns `true` iff `err` represents a genuine SQLite missing-row (`QueryReturnedNoRows`) error.
/// SQLite I/O, busy/lock, corruption, and JSON decode errors always return `false`.
pub fn is_not_found(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::QueryReturnedNoRows)
        )
    })
}

pub trait Record: Serialize + DeserializeOwned {
    const TABLE: &'static str;
    fn data(&self) -> Result<String> {
        Ok(serde_json::to_string(self)?)
    }
    fn id(&self) -> &str;
    fn project(&self) -> Option<&str> {
        None
    }
    fn card(&self) -> Option<&str> {
        None
    }
    fn state(&self) -> &str {
        ""
    }
    fn number(&self) -> u64 {
        0
    }
    fn revision(&self) -> Option<u64> {
        None
    }
}
macro_rules! record {
    ($ty:ty,$table:literal) => {
        impl Record for $ty {
            const TABLE: &'static str = $table;
            fn id(&self) -> &str {
                &self.id
            }
        }
    };
    ($ty:ty,$table:literal,project) => {
        impl Record for $ty {
            const TABLE: &'static str = $table;
            fn id(&self) -> &str {
                &self.id
            }
            fn project(&self) -> Option<&str> {
                (!self.project_id.is_empty() && self.project_id != GLOBAL_PROJECT_ID)
                    .then_some(self.project_id.as_str())
            }
        }
    };
    ($ty:ty,$table:literal,card) => {
        impl Record for $ty {
            const TABLE: &'static str = $table;
            fn id(&self) -> &str {
                &self.id
            }
            fn project(&self) -> Option<&str> {
                (!self.project_id.is_empty() && self.project_id != GLOBAL_PROJECT_ID)
                    .then_some(self.project_id.as_str())
            }
            fn card(&self) -> Option<&str> {
                Some(&self.card_id)
            }
        }
    };
}
record!(Project, "projects");
record!(WorkflowSource, "workflow_sources", project);
record!(WorkflowTemplate, "workflow_templates");
record!(ConfigurationSession, "configuration_sessions", project);
record!(MergeBatch, "merge_batches", project);
record!(ScheduleState, "schedule_states", project);
impl Record for ScheduledRun {
    const TABLE: &'static str = "scheduled_runs";
    fn id(&self) -> &str {
        &self.id
    }
    fn project(&self) -> Option<&str> {
        Some(&self.project_id)
    }
    fn card(&self) -> Option<&str> {
        self.card_id.as_deref()
    }
    fn state(&self) -> &str {
        &self.state
    }
    fn number(&self) -> u64 {
        self.number
    }
}
record!(WorkflowRevision, "workflow_revisions", project);
impl Record for WorkflowRun {
    const TABLE: &'static str = "workflow_runs";
    fn id(&self) -> &str {
        &self.id
    }
    fn project(&self) -> Option<&str> {
        Some(&self.project_id)
    }
    fn card(&self) -> Option<&str> {
        self.card_id.as_deref().filter(|s| !s.is_empty())
    }
    fn state(&self) -> &str {
        &self.state
    }
}
record!(EventSubscription, "event_subscriptions");
record!(EventDelivery, "event_deliveries");
record!(GitHubIssueSnapshot, "github_issues", project);
record!(ManagedWorktree, "managed_worktrees", project);
record!(Note, "notes", project);
record!(NoteRevision, "note_revisions", project);
record!(NoteEvent, "note_events", project);
impl Record for Notice {
    const TABLE: &'static str = "notifications";
    fn id(&self) -> &str {
        &self.id
    }
    fn project(&self) -> Option<&str> {
        (!self.project_id.is_empty() && !is_global_project_id(&self.project_id))
            .then_some(self.project_id.as_str())
    }
    fn card(&self) -> Option<&str> {
        (!self.card_id.is_empty()).then_some(self.card_id.as_str())
    }
}
record!(CardRead, "card_reads", card);
record!(Artifact, "artifacts", card);
impl Record for Report {
    const TABLE: &'static str = "reports";
    fn id(&self) -> &str {
        &self.id
    }
    fn project(&self) -> Option<&str> {
        (!self.project_id.is_empty() && !is_global_project_id(&self.project_id))
            .then_some(self.project_id.as_str())
    }
    fn card(&self) -> Option<&str> {
        (!self.card_id.is_empty()).then_some(self.card_id.as_str())
    }
}
record!(Conversation, "conversations", card);
record!(Question, "questions", card);
impl Record for TerminalEntry {
    const TABLE: &'static str = "terminals";
    fn id(&self) -> &str {
        &self.id
    }
    fn project(&self) -> Option<&str> {
        self.agent
            .as_ref()
            .map(|a| a.project_id.as_str())
            .or_else(|| {
                self.id
                    .strip_prefix("merge-queue:")
                    .or_else(|| self.id.strip_prefix("configuration:"))
                    .or_else(|| self.id.strip_prefix("scheduled:"))
                    .and_then(|rest| rest.split(':').next())
            })
            .filter(|id| !id.is_empty() && !is_global_project_id(id))
    }
    fn card(&self) -> Option<&str> {
        self.agent.as_ref().map(|a| a.card_id.as_str())
    }
    fn state(&self) -> &str {
        if let Some(a) = &self.agent {
            &a.state
        } else if let Some(r) = &self.runtime {
            &r.state
        } else {
            ""
        }
    }
    fn number(&self) -> u64 {
        self.number
    }
}
impl Record for Card {
    const TABLE: &'static str = "cards";
    fn data(&self) -> Result<String> {
        let mut saved = self.clone();
        if let Some(source) = saved.github_issue() {
            saved.title = format!("{}#{}", source.repository, source.number);
        }
        // Delivery binding/checkpoint stays durable. Checks and review summaries are remote views.
        for pr in saved
            .pull_request
            .iter_mut()
            .chain(saved.pull_request_history.iter_mut())
        {
            pr.checks.clear();
            pr.checks_summary = None;
            pr.review_summary.clear();
            if matches!(pr.state.as_str(), "open" | "closed") {
                pr.state = "published".into();
            }
            pr.merged = false;
        }
        Ok(serde_json::to_string(&saved)?)
    }
    fn id(&self) -> &str {
        &self.id
    }
    fn project(&self) -> Option<&str> {
        (!self.project_id.is_empty() && !is_global_project_id(&self.project_id))
            .then_some(self.project_id.as_str())
    }
    fn state(&self) -> &str {
        &self.stage
    }
    fn number(&self) -> u64 {
        self.number
    }
    fn revision(&self) -> Option<u64> {
        Some(self.revision)
    }
}
impl Record for Event {
    const TABLE: &'static str = "events";
    fn data(&self) -> Result<String> {
        anyhow::ensure!(
            !matches!(
                self.kind.as_str(),
                "github.comment" | "github.pr_comment" | "github.pr_review"
            ),
            "Remote discussions belong in the GitHub cache"
        );
        Ok(serde_json::to_string(self)?)
    }
    fn id(&self) -> &str {
        &self.id
    }
    fn project(&self) -> Option<&str> {
        (!self.project_id.is_empty() && !is_global_project_id(&self.project_id))
            .then_some(self.project_id.as_str())
    }
    fn card(&self) -> Option<&str> {
        (!self.card_id.is_empty()).then_some(self.card_id.as_str())
    }
    fn number(&self) -> u64 {
        self.sequence
    }
}

type CommitHook = std::sync::Arc<dyn Fn(u64, &'static str) + Send + Sync>;

mod wal_fault;

type SlowIoObserver = std::sync::Arc<dyn Fn(u64) + Send + Sync>;
type FaultObserver = std::sync::Arc<dyn Fn(StorageFaultKind) + Send + Sync>;

/// Storage fault class that [`StorageFaultInjector`] can deterministically inject
/// into [`Store`] SQLite operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageFaultKind {
    /// Holds a competing SQLite write transaction when the store attempts to begin.
    Busy,
    /// Fails the SQLite WAL write (`xWrite`) during transaction commit with `SQLITE_IOERR_WRITE`.
    IoError,
    /// Fails the SQLite WAL fsync (`xSync`) during transaction commit with `SQLITE_IOERR_FSYNC`.
    FsyncError,
    /// Fails a SQLite VFS read (`xRead`) with `SQLITE_IOERR_READ`.
    ReadError,
    /// Writes a partial/truncated uncommitted WAL frame payload to `-wal` during commit and
    /// fails with `SQLITE_IOERR_WRITE`, simulating power loss mid-WAL-append.
    TornWalTail,
    /// Flips a bit in a SQLite B-tree page header on `xRead` (returning `SQLITE_OK` with
    /// corrupted page bytes so SQLite surfaces `SQLITE_CORRUPT`).
    SilentPageBitFlip,
    /// Simulates a slow disk write by invoking the configured deterministic virtual-clock
    /// observer with `delay_ms` (never wall-clock sleeping) before committing.
    SlowIo { delay_ms: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScheduledStorageFault {
    skip_writes: usize,
    kind: StorageFaultKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScheduledReadFault {
    skip_reads: usize,
    remaining: usize,
    kind: StorageFaultKind,
}

/// Bounded deterministic probabilistic background storage grey-fault configuration for
/// [`StorageFaultInjector`]. Uses pure integer arithmetic (zero floats) and a hard `max_fires`
/// budget so background faults never starve liveness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackgroundStorageFaultConfig {
    /// Deterministic PRNG seed for per-write fault selection.
    pub seed: u64,
    /// Probability in parts-per-million (`0..=1_000_000`, e.g. `200_000` = 20%).
    /// `0` disables background fault firing.
    pub rate_ppm: u32,
    /// Hard maximum number of background faults allowed to fire before auto-disarming.
    pub max_fires: u32,
    /// Deterministic virtual-clock delay (in ms) used when [`StorageFaultKind::SlowIo`] is picked.
    pub slow_io_delay_ms: u64,
    /// Relative integer weight for [`StorageFaultKind::SlowIo`].
    pub weight_slow_io: u32,
    /// Relative integer weight for [`StorageFaultKind::Busy`].
    pub weight_busy: u32,
    /// Relative integer weight for [`StorageFaultKind::FsyncError`].
    pub weight_fsync_error: u32,
}

#[derive(Clone, Copy, Debug)]
struct BackgroundFaultState {
    cfg: BackgroundStorageFaultConfig,
    prng_state: u64,
    writes_seen: u64,
    fires_remaining: u32,
}

fn next_bg_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Thread-safe, per-[`Store`] deterministic fault injector for storage durability testing.
///
/// Uses zero process-global state so concurrent multi-worker DST runs (`--jobs N`) remain
/// completely isolated. Production builds leave [`StoreOptions::fault_injector`] as `None`.
#[derive(Default)]
pub struct StorageFaultInjector {
    queue: std::sync::Mutex<std::collections::VecDeque<ScheduledStorageFault>>,
    read_queue: std::sync::Mutex<std::collections::VecDeque<ScheduledReadFault>>,
    background: std::sync::Mutex<Option<BackgroundFaultState>>,
    pending_reads: std::sync::atomic::AtomicUsize,
    needs_page_cache_flush: std::sync::atomic::AtomicBool,
    triggered: std::sync::atomic::AtomicU64,
    fsync_armed: std::sync::atomic::AtomicU64,
    fsync_fired: std::sync::atomic::AtomicU64,
    read_armed: std::sync::atomic::AtomicU64,
    read_fired: std::sync::atomic::AtomicU64,
    torn_wal_tail_armed: std::sync::atomic::AtomicU64,
    torn_wal_tail_fired: std::sync::atomic::AtomicU64,
    bitflip_armed: std::sync::atomic::AtomicU64,
    bitflip_fired: std::sync::atomic::AtomicU64,
    background_armed: std::sync::atomic::AtomicU64,
    background_fired: std::sync::atomic::AtomicU64,
    total_slow_io_ms: std::sync::atomic::AtomicU64,
    slow_io_observer: std::sync::Mutex<Option<SlowIoObserver>>,
    fault_observer: std::sync::Mutex<Option<FaultObserver>>,
    background_fault_observer: std::sync::Mutex<Option<FaultObserver>>,
}

impl std::fmt::Debug for StorageFaultInjector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageFaultInjector")
            .field("pending_writes", &self.queue.lock().unwrap().len())
            .field(
                "pending_reads",
                &self
                    .pending_reads
                    .load(std::sync::atomic::Ordering::Acquire),
            )
            .field(
                "triggered",
                &self.triggered.load(std::sync::atomic::Ordering::SeqCst),
            )
            .field(
                "fsync_armed",
                &self.fsync_armed.load(std::sync::atomic::Ordering::SeqCst),
            )
            .field(
                "fsync_fired",
                &self.fsync_fired.load(std::sync::atomic::Ordering::SeqCst),
            )
            .field(
                "read_armed",
                &self.read_armed.load(std::sync::atomic::Ordering::SeqCst),
            )
            .field(
                "read_fired",
                &self.read_fired.load(std::sync::atomic::Ordering::SeqCst),
            )
            .field(
                "torn_wal_tail_armed",
                &self
                    .torn_wal_tail_armed
                    .load(std::sync::atomic::Ordering::SeqCst),
            )
            .field(
                "torn_wal_tail_fired",
                &self
                    .torn_wal_tail_fired
                    .load(std::sync::atomic::Ordering::SeqCst),
            )
            .field(
                "bitflip_armed",
                &self.bitflip_armed.load(std::sync::atomic::Ordering::SeqCst),
            )
            .field(
                "bitflip_fired",
                &self.bitflip_fired.load(std::sync::atomic::Ordering::SeqCst),
            )
            .field(
                "background_armed",
                &self
                    .background_armed
                    .load(std::sync::atomic::Ordering::SeqCst),
            )
            .field(
                "background_fired",
                &self
                    .background_fired
                    .load(std::sync::atomic::Ordering::SeqCst),
            )
            .field(
                "background_active",
                &self.background.lock().unwrap().is_some(),
            )
            .field(
                "total_slow_io_ms",
                &self
                    .total_slow_io_ms
                    .load(std::sync::atomic::Ordering::SeqCst),
            )
            .field(
                "has_slow_io_observer",
                &self.slow_io_observer.lock().unwrap().is_some(),
            )
            .field(
                "has_fault_observer",
                &self.fault_observer.lock().unwrap().is_some(),
            )
            .finish()
    }
}

impl StorageFaultInjector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures a deterministic virtual-clock observer invoked when [`StorageFaultKind::SlowIo`]
    /// fires. Never performs wall-clock sleeping.
    pub fn set_slow_io_observer(&self, observer: Option<SlowIoObserver>) {
        *self.slow_io_observer.lock().unwrap() = observer;
    }

    /// Configures an observer invoked whenever any injected storage fault fires.
    pub fn set_fault_observer(&self, observer: Option<FaultObserver>) {
        *self.fault_observer.lock().unwrap() = observer;
    }

    /// Configures an observer invoked strictly when a continuous background grey-fault fires.
    pub fn set_background_fault_observer(&self, observer: Option<FaultObserver>) {
        *self.background_fault_observer.lock().unwrap() = observer;
    }

    /// Arms bounded deterministic probabilistic continuous background grey-faults
    /// (`SlowIo` / `Busy` / `FsyncError`) that fire asynchronously across concurrent store writes
    /// until `cfg.max_fires` is exhausted or [`Self::clear`] / [`Self::clear_background_faults`]
    /// is called.
    pub fn arm_background_faults(&self, cfg: BackgroundStorageFaultConfig) {
        let total_weight = cfg
            .weight_slow_io
            .saturating_add(cfg.weight_busy)
            .saturating_add(cfg.weight_fsync_error);
        if cfg.rate_ppm == 0 || cfg.max_fires == 0 || total_weight == 0 {
            self.clear_background_faults();
            return;
        }
        self.background_armed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self.background.lock().unwrap() = Some(BackgroundFaultState {
            cfg,
            prng_state: cfg.seed ^ 0xA076_1D64_78BD_642F,
            writes_seen: 0,
            fires_remaining: cfg.max_fires,
        });
    }

    /// Disarms continuous background grey-faults without resetting telemetry counters.
    pub fn clear_background_faults(&self) {
        *self.background.lock().unwrap() = None;
    }

    /// Returns `true` when a continuous background grey-fault schedule is currently armed.
    pub fn has_active_background_faults(&self) -> bool {
        self.background
            .lock()
            .unwrap()
            .is_some_and(|bg| bg.fires_remaining > 0)
    }

    /// Total number of times continuous background grey-faults were armed on this injector.
    pub fn background_armed_count(&self) -> u64 {
        self.background_armed
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Total number of continuous background grey-faults actually fired on this injector.
    pub fn background_fired_count(&self) -> u64 {
        self.background_fired
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Schedule `kind` to trigger on the very next matching operation (write transaction, or
    /// SQLite VFS read for [`StorageFaultKind::ReadError`] / [`StorageFaultKind::SilentPageBitFlip`]).
    pub fn inject_next(&self, kind: StorageFaultKind) {
        match kind {
            StorageFaultKind::ReadError => self.inject_after_reads(0, 1),
            StorageFaultKind::SilentPageBitFlip => self.inject_after_bitflip_reads(0, 1),
            _ => self.inject_after_writes(0, kind),
        }
    }

    /// Schedule `kind` to trigger after `n` write transactions have proceeded cleanly
    /// (`n == 0` is equivalent to [`Self::inject_next`]). For read-side faults, delegates to
    /// [`Self::inject_after_reads`] or [`Self::inject_after_bitflip_reads`].
    pub fn inject_after_writes(&self, n: usize, kind: StorageFaultKind) {
        if kind == StorageFaultKind::ReadError {
            self.inject_after_reads(n, 1);
            return;
        }
        if kind == StorageFaultKind::SilentPageBitFlip {
            self.inject_after_bitflip_reads(n, 1);
            return;
        }
        if kind == StorageFaultKind::FsyncError {
            self.fsync_armed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        if kind == StorageFaultKind::TornWalTail {
            self.torn_wal_tail_armed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.queue.lock().unwrap().push_back(ScheduledStorageFault {
            skip_writes: n,
            kind,
        });
    }

    /// Arm `count` consecutive [`StorageFaultKind::FsyncError`] faults on upcoming write commits.
    pub fn inject_fsync_errors(&self, count: usize) {
        if count == 0 {
            return;
        }
        self.fsync_armed
            .fetch_add(count as u64, std::sync::atomic::Ordering::SeqCst);
        let mut guard = self.queue.lock().unwrap();
        for _ in 0..count {
            guard.push_back(ScheduledStorageFault {
                skip_writes: 0,
                kind: StorageFaultKind::FsyncError,
            });
        }
    }

    /// Arm `count` consecutive [`StorageFaultKind::TornWalTail`] faults on upcoming write commits.
    pub fn inject_torn_wal_tails(&self, count: usize) {
        if count == 0 {
            return;
        }
        self.torn_wal_tail_armed
            .fetch_add(count as u64, std::sync::atomic::Ordering::SeqCst);
        let mut guard = self.queue.lock().unwrap();
        for _ in 0..count {
            guard.push_back(ScheduledStorageFault {
                skip_writes: 0,
                kind: StorageFaultKind::TornWalTail,
            });
        }
    }

    /// Arm `count` consecutive [`StorageFaultKind::ReadError`] faults on upcoming SQLite `xRead`
    /// calls.
    pub fn inject_read_errors(&self, count: usize) {
        self.inject_after_reads(0, count);
    }

    /// Arm `count` [`StorageFaultKind::ReadError`] faults after `skip_reads` clean `xRead` calls.
    pub fn inject_after_reads(&self, skip_reads: usize, count: usize) {
        if count == 0 {
            return;
        }
        self.read_armed
            .fetch_add(count as u64, std::sync::atomic::Ordering::SeqCst);
        self.read_queue
            .lock()
            .unwrap()
            .push_back(ScheduledReadFault {
                skip_reads,
                remaining: count,
                kind: StorageFaultKind::ReadError,
            });
        self.pending_reads
            .fetch_add(count, std::sync::atomic::Ordering::Release);
    }

    /// Arm `count` consecutive [`StorageFaultKind::SilentPageBitFlip`] faults on upcoming SQLite
    /// B-tree page `xRead` calls.
    pub fn inject_silent_page_bitflips(&self, count: usize) {
        self.inject_after_bitflip_reads(0, count);
    }

    /// Arm `count` [`StorageFaultKind::SilentPageBitFlip`] faults after `skip_reads` clean
    /// B-tree page `xRead` calls.
    pub fn inject_after_bitflip_reads(&self, skip_reads: usize, count: usize) {
        if count == 0 {
            return;
        }
        self.bitflip_armed
            .fetch_add(count as u64, std::sync::atomic::Ordering::SeqCst);
        self.read_queue
            .lock()
            .unwrap()
            .push_back(ScheduledReadFault {
                skip_reads,
                remaining: count,
                kind: StorageFaultKind::SilentPageBitFlip,
            });
        self.pending_reads
            .fetch_add(count, std::sync::atomic::Ordering::Release);
    }

    /// Remove all pending scheduled write, read, and continuous background faults without
    /// resetting telemetry counters.
    pub fn clear(&self) {
        self.queue.lock().unwrap().clear();
        self.read_queue.lock().unwrap().clear();
        *self.background.lock().unwrap() = None;
        self.pending_reads
            .store(0, std::sync::atomic::Ordering::Release);
    }

    /// Total number of faults triggered by this injector instance.
    pub fn triggered_count(&self) -> u64 {
        self.triggered.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Total number of [`StorageFaultKind::FsyncError`] faults armed on this injector instance.
    pub fn fsync_armed_count(&self) -> u64 {
        self.fsync_armed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Total number of [`StorageFaultKind::FsyncError`] faults fired on this injector instance.
    pub fn fsync_fired_count(&self) -> u64 {
        self.fsync_fired.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Total number of [`StorageFaultKind::ReadError`] faults armed on this injector instance.
    pub fn read_armed_count(&self) -> u64 {
        self.read_armed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Total number of [`StorageFaultKind::ReadError`] faults fired on this injector instance.
    pub fn read_fired_count(&self) -> u64 {
        self.read_fired.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Total number of [`StorageFaultKind::TornWalTail`] faults armed on this injector instance.
    pub fn torn_wal_tail_armed_count(&self) -> u64 {
        self.torn_wal_tail_armed
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Total number of [`StorageFaultKind::TornWalTail`] faults fired on this injector instance.
    pub fn torn_wal_tail_fired_count(&self) -> u64 {
        self.torn_wal_tail_fired
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Total number of [`StorageFaultKind::SilentPageBitFlip`] faults armed on this injector
    /// instance.
    pub fn bitflip_armed_count(&self) -> u64 {
        self.bitflip_armed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Total number of [`StorageFaultKind::SilentPageBitFlip`] faults fired on this injector
    /// instance.
    pub fn bitflip_fired_count(&self) -> u64 {
        self.bitflip_fired.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Cumulative virtual slow-I/O delay (in milliseconds) observed by this injector instance.
    pub fn total_slow_io_delay_ms(&self) -> u64 {
        self.total_slow_io_ms
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn has_pending_read_fault(&self) -> bool {
        self.pending_reads
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
    }

    pub(crate) fn take_page_cache_flush(&self) -> bool {
        self.needs_page_cache_flush
            .swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    pub(crate) fn peek_read_fault_kind(&self) -> Option<StorageFaultKind> {
        if !self.has_pending_read_fault() {
            return None;
        }
        self.read_queue
            .lock()
            .unwrap()
            .front()
            .map(|front| front.kind)
    }

    fn take_matching_read_fault(&self, expected: StorageFaultKind) -> bool {
        if !self.has_pending_read_fault() {
            return false;
        }
        let mut guard = self.read_queue.lock().unwrap();
        let Some(front) = guard.front_mut() else {
            return false;
        };
        if front.kind != expected {
            return false;
        }
        if front.skip_reads > 0 {
            front.skip_reads -= 1;
            false
        } else {
            front.remaining -= 1;
            if front.remaining == 0 {
                guard.pop_front();
            }
            self.pending_reads
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            true
        }
    }

    pub(crate) fn take_read_error_fault(&self) -> bool {
        let fired = self.take_matching_read_fault(StorageFaultKind::ReadError);
        if fired {
            self.read_fired
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            canban_types::dst_mark!("storage.vfs_read_error");
            self.fired_kind(StorageFaultKind::ReadError);
        }
        fired
    }

    pub(crate) fn take_silent_page_bitflip_fault(&self) -> bool {
        let fired = self.take_matching_read_fault(StorageFaultKind::SilentPageBitFlip);
        if fired {
            self.needs_page_cache_flush
                .store(true, std::sync::atomic::Ordering::Release);
            self.bitflip_fired
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            canban_types::dst_mark!("storage.vfs_silent_page_bitflip");
            self.fired_kind(StorageFaultKind::SilentPageBitFlip);
        }
        fired
    }

    fn take_next_fault(&self, allow_background_fsync: bool) -> Option<(StorageFaultKind, bool)> {
        {
            let mut guard = self.queue.lock().unwrap();
            if let Some(front) = guard.front_mut() {
                if front.skip_writes > 0 {
                    front.skip_writes -= 1;
                    return None;
                }
                return guard.pop_front().map(|fault| (fault.kind, false));
            }
        }
        let mut bg_guard = self.background.lock().unwrap();
        let bg = bg_guard.as_mut()?;
        if bg.fires_remaining == 0 || bg.cfg.rate_ppm == 0 {
            *bg_guard = None;
            return None;
        }
        let w_slow = bg.cfg.weight_slow_io;
        let w_busy = bg.cfg.weight_busy;
        let w_fsync = if allow_background_fsync {
            bg.cfg.weight_fsync_error
        } else {
            0
        };
        let total_weight = w_slow.saturating_add(w_busy).saturating_add(w_fsync);
        if total_weight == 0 {
            return None;
        }
        bg.writes_seen = bg.writes_seen.saturating_add(1);
        let roll = (next_bg_u64(&mut bg.prng_state) % 1_000_000) as u32;
        if roll >= bg.cfg.rate_ppm {
            return None;
        }
        bg.fires_remaining -= 1;
        let pick = (next_bg_u64(&mut bg.prng_state) % u64::from(total_weight)) as u32;
        let kind = if pick < w_slow {
            StorageFaultKind::SlowIo {
                delay_ms: bg.cfg.slow_io_delay_ms.max(1),
            }
        } else if pick < w_slow.saturating_add(w_busy) {
            StorageFaultKind::Busy
        } else {
            StorageFaultKind::FsyncError
        };
        if bg.fires_remaining == 0 {
            *bg_guard = None;
        }
        Some((kind, true))
    }

    fn refund_background_fire(&self) {
        if let Some(bg) = self.background.lock().unwrap().as_mut() {
            bg.fires_remaining = bg.fires_remaining.saturating_add(1);
        }
    }

    fn fired_background(&self, kind: StorageFaultKind) {
        self.background_fired
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let observer = self.background_fault_observer.lock().unwrap().clone();
        if let Some(cb) = observer {
            cb(kind);
        }
    }

    fn fired_kind(&self, kind: StorageFaultKind) {
        self.triggered
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let observer = self.fault_observer.lock().unwrap().clone();
        if let Some(cb) = observer {
            cb(kind);
        }
    }

    fn fired_fsync(&self) {
        self.fsync_fired
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        canban_types::dst_mark!("storage.vfs_fsync_error");
        self.fired_kind(StorageFaultKind::FsyncError);
    }

    fn fired_torn_wal_tail(&self) {
        self.torn_wal_tail_fired
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        canban_types::dst_mark!("storage.vfs_torn_wal_tail");
        self.fired_kind(StorageFaultKind::TornWalTail);
    }

    fn observe_slow_io(&self, delay_ms: u64) {
        self.total_slow_io_ms
            .fetch_add(delay_ms, std::sync::atomic::Ordering::SeqCst);
        self.fired_kind(StorageFaultKind::SlowIo { delay_ms });
        let observer = self.slow_io_observer.lock().unwrap().clone();
        if let Some(cb) = observer {
            cb(delay_ms);
        }
    }

    fn retry_on_next_write(&self, kind: StorageFaultKind) {
        self.queue
            .lock()
            .unwrap()
            .push_front(ScheduledStorageFault {
                skip_writes: 0,
                kind,
            });
    }
}

/// Options controlling SQLite durability and fault injection when opening [`Store`].
#[derive(Clone, Debug, Default)]
pub struct StoreOptions {
    /// When `true`, uses `PRAGMA synchronous = OFF` while keeping `PRAGMA journal_mode = WAL`.
    /// Intended for ephemeral deterministic simulation testing (DST); production uses `false` (`FULL`).
    pub synchronous_off: bool,
    /// Optional per-instance fault injector for deterministic `SQLITE_BUSY` / `SQLITE_IOERR` testing.
    /// Production leaves this `None` for zero overhead.
    pub fault_injector: Option<std::sync::Arc<StorageFaultInjector>>,
}

pub struct Store {
    // Declared BEFORE `conn` so VFS read hooks always restore native `pMethods` before
    // `rusqlite::Connection` closes its SQLite file handles.
    read_fault_hooks: wal_fault::ReadFaultHooks,
    conn: Connection,
    pub home: PathBuf,
    on_commit: Option<CommitHook>,
    fault_injector: Option<std::sync::Arc<StorageFaultInjector>>,
    synchronous_off: bool,
}
#[derive(Clone, Copy)]
pub struct Db<'a> {
    pub conn: &'a Connection,
}
impl Store {
    pub fn open(home: &Path) -> Result<Self> {
        Self::open_with_progress(home, |_, _| {})
    }
    pub fn open_with_progress(home: &Path, on_progress: impl FnMut(&str, &str)) -> Result<Self> {
        Self::open_with_progress_and_options(home, StoreOptions::default(), on_progress)
    }
    pub fn open_with_progress_and_options(
        home: &Path,
        options: StoreOptions,
        mut on_progress: impl FnMut(&str, &str),
    ) -> Result<Self> {
        std::fs::create_dir_all(home)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700))?;
        }
        on_progress("storage", "Opening canban.sqlite (WAL mode)…");
        let mut conn = Connection::open(home.join("canban.sqlite"))?;
        let busy_timeout = if options.fault_injector.is_some() {
            0
        } else {
            5
        };
        conn.busy_timeout(std::time::Duration::from_secs(busy_timeout))?;
        let sync_mode = if options.synchronous_off {
            "OFF"
        } else {
            "FULL"
        };
        conn.execute_batch(&format!(
            "PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous={sync_mode};"
        ))?;
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        anyhow::ensure!(mode == "wal", "SQLite WAL could not be enabled");
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        anyhow::ensure!(
            version <= migrations::CURRENT as i64,
            "Database schema is newer than this application"
        );
        if version < migrations::CURRENT as i64 {
            on_progress(
                "migrate",
                &format!(
                    "Migrating SQLite schema (v{version} → v{})…",
                    migrations::CURRENT
                ),
            );
        }
        if version == 0 {
            conn.execute_batch("BEGIN IMMEDIATE; CREATE TABLE counters (id TEXT PRIMARY KEY, value INTEGER NOT NULL); CREATE TABLE operations (id TEXT PRIMARY KEY, fingerprint TEXT NOT NULL, result TEXT NOT NULL);")?;
            for table in [
                "projects",
                "cards",
                "events",
                "requests",
                "attempts",
                "reports",
                "notes",
                "notifications",
                "artifacts",
            ] {
                let refs = if table == "projects" {
                    ""
                } else {
                    ", FOREIGN KEY(project_id) REFERENCES projects(id)"
                };
                let card_ref = if matches!(table, "projects" | "cards" | "notes") {
                    ""
                } else {
                    ", FOREIGN KEY(card_id) REFERENCES cards(id)"
                };
                conn.execute_batch(&format!("CREATE TABLE {table} (id TEXT PRIMARY KEY, project_id TEXT, card_id TEXT, state TEXT NOT NULL, number INTEGER NOT NULL, data TEXT NOT NULL{refs}{card_ref}); CREATE INDEX {table}_scope ON {table}(project_id,card_id,state);"))?;
            }
            conn.execute_batch("CREATE UNIQUE INDEX card_numbers ON cards(project_id,number); CREATE UNIQUE INDEX event_order ON events(card_id,number); CREATE UNIQUE INDEX report_keys ON reports(json_extract(data,'$.request_key')); PRAGMA user_version=1; COMMIT;")?;
        }
        if version < 2 {
            conn.execute_batch("BEGIN IMMEDIATE; CREATE TABLE conversations (id TEXT PRIMARY KEY, project_id TEXT REFERENCES projects(id),card_id TEXT REFERENCES cards(id),state TEXT NOT NULL,number INTEGER NOT NULL,data TEXT NOT NULL); CREATE UNIQUE INDEX conversation_profiles ON conversations(card_id,json_extract(data,'$.profile_id')); CREATE TABLE questions (id TEXT PRIMARY KEY,project_id TEXT REFERENCES projects(id),card_id TEXT REFERENCES cards(id),state TEXT NOT NULL,number INTEGER NOT NULL,data TEXT NOT NULL); PRAGMA user_version=2; COMMIT;")?;
        }
        if version < 3 {
            conn.execute_batch("BEGIN IMMEDIATE; CREATE TABLE note_revisions (id TEXT PRIMARY KEY,project_id TEXT REFERENCES projects(id),card_id TEXT,state TEXT NOT NULL,number INTEGER NOT NULL,data TEXT NOT NULL); CREATE TABLE note_events (id TEXT PRIMARY KEY,project_id TEXT REFERENCES projects(id),card_id TEXT,state TEXT NOT NULL,number INTEGER NOT NULL,data TEXT NOT NULL); CREATE UNIQUE INDEX note_revision_order ON note_revisions(json_extract(data,'$.note_id'),json_extract(data,'$.revision')); CREATE UNIQUE INDEX note_event_order ON note_events(json_extract(data,'$.note_id'),json_extract(data,'$.sequence'));")?;
            let db = Db { conn: &conn };
            for n in db.list::<Note>()? {
                db.save(&NoteRevision {
                    id: format!("{}:{}", n.id, n.revision),
                    project_id: n.project_id.clone(),
                    note_id: n.id.clone(),
                    revision: n.revision,
                    title: n.title,
                    body: n.body,
                    created_at: n.created_at,
                })?;
            }
            conn.execute_batch("PRAGMA user_version=3; COMMIT;")?;
        }
        if version < 4 {
            conn.execute_batch("BEGIN IMMEDIATE; CREATE TABLE terminals (id TEXT PRIMARY KEY,project_id TEXT REFERENCES projects(id),card_id TEXT REFERENCES cards(id),state TEXT NOT NULL,number INTEGER NOT NULL UNIQUE,data TEXT NOT NULL);")?;
            let db = Db { conn: &conn };
            for c in db.list::<Conversation>()? {
                db.agent_terminal(&c)?;
            }
            conn.execute_batch("PRAGMA user_version=4; COMMIT;")?;
        }
        if version < 5 {
            conn.execute_batch("BEGIN IMMEDIATE;")?;
            let rows = {
                let mut q = conn.prepare("SELECT data FROM terminals")?;
                q.query_map([], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let db = Db { conn: &conn };
            for row in rows {
                let item = TerminalEntry::from_json(serde_json::from_str(&row)?)?;
                db.save(&item)?;
            }
            conn.execute_batch("PRAGMA user_version=5; COMMIT;")?;
        }
        if version < 6 {
            conn.execute_batch("BEGIN IMMEDIATE; PRAGMA user_version=6; COMMIT;")?;
        }
        if version < 7 {
            conn.execute_batch("BEGIN IMMEDIATE; CREATE TABLE github_issues (id TEXT PRIMARY KEY, project_id TEXT REFERENCES projects(id), card_id TEXT, state TEXT NOT NULL, number INTEGER NOT NULL,data TEXT NOT NULL); CREATE UNIQUE INDEX github_card_source ON cards(project_id,json_extract(data,'$.content.source.repository_id'),json_extract(data,'$.content.source.issue_id')) WHERE json_extract(data,'$.content.kind')='github_issue'; PRAGMA user_version=7; COMMIT;")?;
        }
        if version < 8 {
            conn.execute_batch("BEGIN IMMEDIATE; CREATE TABLE card_reads (id TEXT PRIMARY KEY,project_id TEXT REFERENCES projects(id),card_id TEXT REFERENCES cards(id),state TEXT NOT NULL,number INTEGER NOT NULL,data TEXT NOT NULL); PRAGMA user_version=8;")?;
            // Existing history is a quiet baseline; upgrading must not turn every
            // historical Agent result into an unread notification.
            let db = Db { conn: &conn };
            let events = db.list::<Event>()?;
            let mut latest = std::collections::BTreeMap::<&str, u64>::new();
            for e in &events {
                latest
                    .entry(&e.card_id)
                    .and_modify(|seq| *seq = (*seq).max(e.sequence))
                    .or_insert(e.sequence);
            }
            for c in db.list::<Card>()? {
                db.save(&CardRead {
                    id: c.id.clone(),
                    project_id: c.project_id,
                    card_id: c.id.clone(),
                    sequence: latest.get(c.id.as_str()).copied().unwrap_or(0),
                })?;
            }
            conn.execute_batch("COMMIT;")?;
        }
        migrations::prepare(home, &conn, migrations::CURRENT)?;
        migrations::apply_with_progress(&mut conn, migrations::CURRENT, |step, target| {
            on_progress(
                "migrate",
                &format!("Applying schema migration v{step} / v{target}…"),
            );
        })?;
        migrations::sync_paths(home, &conn)?;
        on_progress(
            "storage_ready",
            &format!("SQLite WAL ready (schema v{})", migrations::CURRENT),
        );
        Ok(Self {
            read_fault_hooks: wal_fault::ReadFaultHooks::new(),
            conn,
            home: home.to_owned(),
            on_commit: None,
            fault_injector: options.fault_injector,
            synchronous_off: options.synchronous_off,
        })
    }
    pub fn set_on_commit(&mut self, hook: impl Fn(u64, &'static str) + Send + Sync + 'static) {
        self.on_commit = Some(std::sync::Arc::new(hook));
    }
    pub fn db(&self) -> Db<'_> {
        if let Some(injector) = &self.fault_injector {
            self.read_fault_hooks.arm_if_pending(&self.conn, injector);
        }
        Db { conn: &self.conn }
    }
    pub fn write<T>(&mut self, f: impl FnOnce(Db<'_>) -> Result<T>) -> Result<T> {
        self.write_topic("application", f)
    }
    pub fn write_topic<T>(
        &mut self,
        topic: &'static str,
        f: impl FnOnce(Db<'_>) -> Result<T>,
    ) -> Result<T> {
        self.write_inner(Some(topic), f)
    }
    /// Commits a SQLite write transaction without invoking `on_commit` broadcast hooks.
    /// Used for high-frequency incremental chat streaming chunks delivered exclusively via
    /// `PushEvent::ChatDelta` so token updates never trigger `StateChanged` / `app.state` storms.
    pub fn write_silent<T>(&mut self, f: impl FnOnce(Db<'_>) -> Result<T>) -> Result<T> {
        self.write_inner(None, f)
    }
    fn write_inner<T>(
        &mut self,
        topic: Option<&'static str>,
        f: impl FnOnce(Db<'_>) -> Result<T>,
    ) -> Result<T> {
        if let Some(injector) = &self.fault_injector {
            self.read_fault_hooks.restore_all();
            if injector.take_page_cache_flush() {
                wal_fault::release_page_cache(&self.conn);
            }
        }
        let allow_bg_fsync = !self.synchronous_off;
        let injected_fault = self.fault_injector.as_deref().and_then(|injector| {
            injector
                .take_next_fault(allow_bg_fsync)
                .map(|(kind, is_bg)| (injector, kind, is_bg))
        });
        if let Some((injector, StorageFaultKind::Busy, is_bg)) = injected_fault {
            let mut competing = Connection::open(self.home.join("canban.sqlite"))?;
            competing.busy_timeout(std::time::Duration::ZERO)?;
            let _held =
                competing.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let err = self
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .err()
                .context("SQLite allowed a second immediate write transaction")?;
            anyhow::ensure!(
                err.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy),
                "Expected SQLITE_BUSY from competing write transaction, got {err}"
            );
            injector.fired_kind(StorageFaultKind::Busy);
            if is_bg {
                injector.fired_background(StorageFaultKind::Busy);
            }
            return Err(
                anyhow::Error::new(err).context("SQLITE_BUSY from competing write transaction")
            );
        }
        if let Some((injector, StorageFaultKind::SlowIo { delay_ms }, is_bg)) = injected_fault {
            injector.observe_slow_io(delay_ms);
            if is_bg {
                injector.fired_background(StorageFaultKind::SlowIo { delay_ms });
            }
        }
        let before = self.conn.total_changes();
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out = f(Db { conn: &tx });
        let out = if let Some((injector, StorageFaultKind::IoError, _is_bg)) = injected_fault {
            let value = match out {
                Ok(value) => value,
                Err(err) => {
                    injector.retry_on_next_write(StorageFaultKind::IoError);
                    return Err(err);
                }
            };
            let (commit, fired) = wal_fault::commit_with_write_error(&tx)?;
            if fired {
                anyhow::ensure!(
                    matches!(&commit, Err(rusqlite::Error::SqliteFailure(code, _))
                        if code.extended_code == rusqlite::ffi::SQLITE_IOERR_WRITE),
                    "Expected SQLITE_IOERR_WRITE from SQLite WAL commit, got {commit:?}"
                );
                injector.fired_kind(StorageFaultKind::IoError);
                return commit
                    .context("SQLITE_IOERR_WRITE from SQLite WAL commit")
                    .map(|()| value);
            }
            // A no-op can commit without reaching a WAL write.
            injector.retry_on_next_write(StorageFaultKind::IoError);
            commit?;
            drop(tx);
            value
        } else if let Some((injector, StorageFaultKind::FsyncError, is_bg)) = injected_fault {
            let value = match out {
                Ok(value) => value,
                Err(err) => {
                    if is_bg {
                        injector.refund_background_fire();
                    } else {
                        injector.retry_on_next_write(StorageFaultKind::FsyncError);
                    }
                    return Err(err);
                }
            };
            let (commit, fired) = wal_fault::commit_with_fsync_error(&tx)?;
            if fired {
                anyhow::ensure!(
                    matches!(&commit, Err(rusqlite::Error::SqliteFailure(code, _))
                        if code.extended_code == rusqlite::ffi::SQLITE_IOERR_FSYNC),
                    "Expected SQLITE_IOERR_FSYNC from SQLite WAL fsync, got {commit:?}"
                );
                injector.fired_fsync();
                if is_bg {
                    injector.fired_background(StorageFaultKind::FsyncError);
                }
                return commit
                    .context("SQLITE_IOERR_FSYNC from SQLite WAL commit")
                    .map(|()| value);
            }
            // A no-op or `PRAGMA synchronous = OFF` commit may not reach WAL xSync.
            if is_bg {
                injector.refund_background_fire();
            } else {
                injector.retry_on_next_write(StorageFaultKind::FsyncError);
            }
            commit?;
            drop(tx);
            value
        } else if let Some((injector, StorageFaultKind::TornWalTail, _is_bg)) = injected_fault {
            let value = match out {
                Ok(value) => value,
                Err(err) => {
                    injector.retry_on_next_write(StorageFaultKind::TornWalTail);
                    return Err(err);
                }
            };
            let (commit, fired) = wal_fault::commit_with_torn_wal_tail(&tx)?;
            if fired {
                anyhow::ensure!(
                    matches!(&commit, Err(rusqlite::Error::SqliteFailure(code, _))
                        if code.extended_code == rusqlite::ffi::SQLITE_IOERR_WRITE),
                    "Expected SQLITE_IOERR_WRITE from torn SQLite WAL tail, got {commit:?}"
                );
                injector.fired_torn_wal_tail();
                return commit
                    .context("SQLITE_IOERR_WRITE from torn SQLite WAL tail")
                    .map(|()| value);
            }
            // A no-op can commit without writing a WAL frame payload.
            injector.retry_on_next_write(StorageFaultKind::TornWalTail);
            commit?;
            drop(tx);
            value
        } else {
            let out = out?;
            tx.commit()?;
            out
        };
        let after = self.conn.total_changes();
        assert!(
            after >= before,
            "storage transaction invariant violated: total_changes regressed from {before} to {after}"
        );
        if after != before
            && let Some(topic) = topic
            && let Some(hook) = &self.on_commit
        {
            hook(after, topic);
        }
        Ok(out)
    }
    pub fn snapshot(&self) -> Result<Snapshot> {
        self.db().snapshot()
    }
}
impl Db<'_> {
    pub fn agent_terminal(&self, c: &Conversation) -> Result<()> {
        if !self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM terminals WHERE id=?1)",
            [&c.id],
            |r| r.get::<_, bool>(0),
        )? {
            self.save(&TerminalEntry {
                id: c.id.clone(),
                conversation_id: Some(c.id.clone()),
                number: self.counter("terminal-number")?,
                name: None,
                origin_card_id: None,
                agent_engine: None,
                runtime: None,
                agent: None,
                created_at: c.created_at,
            })?;
        }
        Ok(())
    }
    pub fn save<T: Record>(&self, record: &T) -> Result<()> {
        anyhow::ensure!(
            T::TABLE != "github_issues",
            "GitHub source bodies belong in the disposable cache"
        );
        let id = record.id();
        assert!(
            !id.is_empty(),
            "storage save invariant violated: empty record id for table {}",
            T::TABLE
        );
        if canban_types::DST_ASSERT_ENABLED
            && let Some(new_rev) = record.revision()
            && let Ok(prev_rev) = self.conn.query_row(
                &format!(
                    "SELECT CAST(json_extract(data, '$.revision') AS INTEGER) FROM {} WHERE id=?1",
                    T::TABLE
                ),
                [id],
                |r| r.get::<_, Option<u64>>(0),
            )
            && let Some(prev_rev) = prev_rev
        {
            canban_types::dst_assert!(
                new_rev >= prev_rev,
                "storage save pair invariant violated: {} id {id} revision regressed from {prev_rev} to {new_rev}",
                T::TABLE
            );
        }
        let affected = self.conn.execute(&format!("INSERT INTO {}(id,project_id,card_id,state,number,data) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(id) DO UPDATE SET project_id=excluded.project_id,card_id=excluded.card_id,state=excluded.state,number=excluded.number,data=excluded.data",T::TABLE),params![id,record.project(),record.card(),record.state(),record.number(),record.data()?])?;
        assert!(
            affected == 1,
            "storage save invariant violated: expected 1 row affected for table {} id {id}, got {affected}",
            T::TABLE
        );
        Ok(())
    }
    pub fn get<T: Record>(&self, id: &str) -> Result<T> {
        let json: String =
            self.conn
                .query_row(
                    &format!("SELECT data FROM {} WHERE id=?1", T::TABLE),
                    [id],
                    |r| r.get(0),
                )
                .map_err(|err| match &err {
                    rusqlite::Error::QueryReturnedNoRows => {
                        anyhow::Error::new(err).context(format!("{} not found: {id}", T::TABLE))
                    }
                    rusqlite::Error::SqliteFailure(code, _)
                        if code.extended_code == rusqlite::ffi::SQLITE_IOERR_READ =>
                    {
                        anyhow::Error::new(err)
                            .context(format!("SQLITE_IOERR_READ reading {} row {id}", T::TABLE))
                    }
                    _ => anyhow::Error::new(err)
                        .context(format!("failed to read {} row {id}", T::TABLE)),
                })?;
        let record: T = serde_json::from_str(&json)?;
        canban_types::dst_assert!(
            !record.id().is_empty() && record.id() == id,
            "storage read/write pair invariant violated: table {} row id {id} decoded invalid id {}",
            T::TABLE,
            record.id()
        );
        assert_eq!(
            record.id(),
            id,
            "storage read/write pair invariant violated: table {} row id {id} decoded mismatched record id {}",
            T::TABLE,
            record.id()
        );
        Ok(record)
    }
    pub fn list<T: Record>(&self) -> Result<Vec<T>> {
        let mut q = self
            .conn
            .prepare(&format!("SELECT data FROM {} ORDER BY rowid", T::TABLE))?;
        let rows = q.query_map([], |r| r.get::<_, String>(0))?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }
    /// Permanently remove a Project and all its Canban-side SQLite records in FK-safe order.
    /// Does not touch any user repository or Git worktrees on disk.
    pub fn delete_project(&self, project_id: &str) -> Result<usize> {
        let _project: Project = self.get(project_id)?;
        let card_ids: Vec<String> = {
            let mut q = self
                .conn
                .prepare("SELECT id FROM cards WHERE project_id=?1")?;
            let rows = q.query_map([project_id], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let sub_prefix = format!("source:{project_id}:");
        let sub_ids: Vec<String> = self
            .list::<EventSubscription>()?
            .into_iter()
            .filter(|s| {
                s.id.starts_with(&sub_prefix)
                    || s.selector.project_id.as_deref() == Some(project_id)
            })
            .map(|s| s.id)
            .collect();

        // 1. Delete event_journal and event_deliveries referencing project events or subscriptions.
        self.conn.execute(
            "DELETE FROM event_journal WHERE event_id IN (\
                SELECT id FROM events WHERE project_id=?1 \
                OR card_id IN (SELECT id FROM cards WHERE project_id=?1)\
             )",
            [project_id],
        )?;
        self.conn.execute(
            "DELETE FROM event_deliveries WHERE json_extract(data,'$.event_id') IN (\
                SELECT id FROM events WHERE project_id=?1 \
                OR card_id IN (SELECT id FROM cards WHERE project_id=?1)\
             )",
            [project_id],
        )?;
        for sub_id in &sub_ids {
            self.conn.execute(
                "DELETE FROM event_deliveries WHERE json_extract(data,'$.subscription_id')=?1",
                [sub_id],
            )?;
            self.conn
                .execute("DELETE FROM event_subscriptions WHERE id=?1", [sub_id])?;
        }

        // 2. Detach any legacy manual terminals before deleting project-owned child rows.
        self.conn.execute(
            "UPDATE terminals SET project_id=NULL WHERE project_id=?1 \
             AND card_id IS NULL \
             AND id NOT LIKE 'merge-queue:%' \
             AND id NOT LIKE 'configuration:%' \
             AND id NOT LIKE 'scheduled:%'",
            [project_id],
        )?;

        // Delete child tables referencing cards(id) and/or projects(id).
        for table in [
            "card_reads",
            "artifacts",
            "reports",
            "questions",
            "terminals",
            "conversations",
            "events",
            "notifications",
            "workflow_runs",
            "scheduled_runs",
            "managed_worktrees",
        ] {
            self.conn.execute(
                &format!(
                    "DELETE FROM {table} WHERE project_id=?1 \
                     OR card_id IN (SELECT id FROM cards WHERE project_id=?1)"
                ),
                [project_id],
            )?;
        }

        // 3. Delete project-scoped tables without card_id FK.
        for table in [
            "note_revisions",
            "note_events",
            "notes",
            "github_issues",
            "workflow_sources",
            "workflow_revisions",
            "configuration_sessions",
            "merge_batches",
            "schedule_states",
            "prompt_snippets",
            "queued_workflows",
            "project_autopilots",
        ] {
            self.conn.execute(
                &format!("DELETE FROM {table} WHERE project_id=?1"),
                [project_id],
            )?;
        }

        // 4. Clean up non-FK auxiliary rows (drafts, counters, observations).
        self.conn.execute(
            "DELETE FROM editor_drafts WHERE id=?1",
            [format!("new-card:{project_id}")],
        )?;
        self.conn.execute(
            "DELETE FROM counters WHERE id=?1",
            [format!("cards:{project_id}")],
        )?;
        for cid in &card_ids {
            self.conn.execute(
                "DELETE FROM editor_drafts WHERE id=?1 OR id=?2",
                params![format!("card:{cid}"), format!("review-draft:{cid}")],
            )?;
            self.conn.execute(
                "DELETE FROM counters WHERE id=?1",
                [format!("timeline:{cid}")],
            )?;
        }
        self.conn.execute(
            "DELETE FROM source_observations WHERE id=?1 OR id LIKE ?2",
            params![
                format!("github:{project_id}"),
                format!("github:{project_id}:%")
            ],
        )?;

        // 5. Delete project-scoped bots/threads, secrets, cards and finally the project itself.
        bots::delete_project_bot_rows(self.conn, project_id)?;
        env::delete_scope(self.conn, env::SCOPE_PROJECT, project_id)?;
        self.conn
            .execute("DELETE FROM cards WHERE project_id=?1", [project_id])?;
        self.conn
            .execute("DELETE FROM projects WHERE id=?1", [project_id])?;
        Ok(card_ids.len())
    }
    pub fn counter(&self, key: &str) -> Result<u64> {
        assert!(
            !key.is_empty(),
            "storage counter invariant violated: empty counter key"
        );
        let prev = if canban_types::DST_ASSERT_ENABLED {
            match self
                .conn
                .query_row("SELECT value FROM counters WHERE id=?1", [key], |r| {
                    r.get::<_, u64>(0)
                }) {
                Ok(v) => Some(v),
                Err(rusqlite::Error::QueryReturnedNoRows) => Some(0),
                Err(_) => None,
            }
        } else {
            None
        };
        self.conn.execute("INSERT INTO counters(id,value) VALUES(?1,1) ON CONFLICT(id) DO UPDATE SET value=value+1",[key])?;
        let value: u64 =
            self.conn
                .query_row("SELECT value FROM counters WHERE id=?1", [key], |r| {
                    r.get(0)
                })?;
        if let Some(prev) = prev {
            canban_types::dst_assert_eq!(
                value,
                prev + 1,
                "storage counter monotonicity invariant violated for key {key}"
            );
        }
        assert!(
            value >= 1,
            "storage counter invariant violated: counter {key} must be >= 1 after increment, got {value}"
        );
        Ok(value)
    }
    pub fn append(&self, mut event: Event) -> Result<Event> {
        assert!(
            !event.id.is_empty(),
            "storage append invariant violated: empty event id"
        );
        if !event.card_id.is_empty() {
            event.sequence = self.counter(&format!("timeline:{}", event.card_id))?;
            canban_types::dst_assert!(
                event.sequence >= 1 && !event.kind.is_empty(),
                "storage append invariant violated: card event {} for card {} has sequence={} kind={:?}",
                event.id,
                event.card_id,
                event.sequence,
                event.kind
            );
            assert!(
                event.sequence >= 1,
                "storage append invariant violated: card event {} for card {} must have sequence >= 1, got {}",
                event.id,
                event.card_id,
                event.sequence
            );
            if let Ok(card) = self.get::<Card>(&event.card_id)
                && event.data.is_object()
            {
                event.data["stage"] = serde_json::json!(card.stage);
                event.data["source_kind"] = serde_json::json!(match card.content {
                    CardContent::Local => "local",
                    CardContent::GitHubIssue { .. } => "github.issue",
                    CardContent::GitHubPr { .. } => "github.pr",
                });
                event.data["card_revision"] = serde_json::json!(card.revision);
            }
        }
        if event.data.is_object() && event.data.get("reason").is_none() {
            let reason = match event.kind.as_str() {
                "card.created" => Some("manual"),
                "card.restored" => Some("restoration"),
                "card.archived" => Some("archive"),
                "card.removed" => Some("removal"),
                "card.resolved" => Some("resolution"),
                "card.reopened" => Some("reopen"),
                _ => None,
            };
            if let Some(reason) = reason {
                event.data["reason"] = serde_json::json!(reason);
            }
        }
        if event.data.is_object() && event.data.get("origin").is_none() {
            event.data["origin"] = serde_json::json!(if event.actor == "github" {
                "github"
            } else {
                "local"
            });
        }
        if event.data.get("workflow_run_id").is_none()
            && let Some(entry) = event.data["terminal_id"]
                .as_str()
                .and_then(|id| self.get::<TerminalEntry>(id).ok())
            && let Some(agent) = entry.agent
            && let Some(run) = agent.workflow_run_id
        {
            event.data["workflow_run_id"] = serde_json::json!(run);
            event.data["workflow_step"] = serde_json::json!(agent.workflow_step);
        }
        if event.data.get("workflow_run_id").is_some() && event.data["origin"] == "local" {
            event.data["origin"] = serde_json::json!("workflow");
        }
        if let Some(revision) = event.data.get("after_revision").cloned() {
            event.data["card_revision"] = revision;
        }
        self.save(&event)?;
        let journal_rows = self.conn.execute(
            "INSERT INTO event_journal(event_id) VALUES(?1)",
            [&event.id],
        )?;
        assert!(
            journal_rows == 1,
            "storage append invariant violated: expected 1 event_journal row for event {}, got {journal_rows}",
            event.id
        );
        Ok(event)
    }
    /// The scheduler's admission inputs, excluding unrelated content/history.
    /// Keep questions: pending assignments affect idle-session slot eligibility.
    pub fn admission_snapshot(&self) -> Result<Snapshot> {
        Ok(Snapshot {
            cards: self.list()?,
            terminals: self.list()?,
            workflow_runs: self.list()?,
            configuration_sessions: self.list()?,
            merge_batches: self.list()?,
            scheduled_runs: self.list()?,
            questions: self.list()?,
            acp_sessions: self.list_acp_sessions(200)?,
            ..Default::default()
        })
    }

    /// Terminal naming and directory association inputs, without Timeline,
    /// reports, workflow revisions or other unrelated history.
    pub fn terminal_snapshot(&self) -> Result<Snapshot> {
        Ok(Snapshot {
            projects: self.list()?,
            cards: self
                .list::<Card>()?
                .into_iter()
                .filter(|c| c.removed_at.is_none())
                .collect(),
            terminals: self.list()?,
            worktrees: self.list()?,
            configuration_sessions: self.list()?,
            merge_batches: self.list()?,
            scheduled_runs: self.list()?,
            ..Default::default()
        })
    }

    /// Deadline decisions need current runtime and report timestamps, not Timeline bodies.
    pub fn runtime_snapshot(&self) -> Result<Snapshot> {
        let mut snapshot = self.admission_snapshot()?;
        snapshot.projects = self.list()?;
        snapshot.reports = self.list()?;
        snapshot.schedule_states = self.list()?;
        snapshot.project_autopilots = self.list_project_autopilots()?;
        Ok(snapshot)
    }

    pub fn events_for_card(&self, card_id: &str) -> Result<Vec<Event>> {
        let mut q = self
            .conn
            .prepare("SELECT data FROM events WHERE card_id=?1 ORDER BY number")?;
        let rows = q.query_map([card_id], |r| r.get::<_, String>(0))?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }

    pub fn card_events(&self) -> Result<Vec<Event>> {
        let mut q = self.conn.prepare(
            "SELECT data FROM events WHERE card_id IS NOT NULL ORDER BY card_id, number",
        )?;
        let rows = q.query_map([], |r| r.get::<_, String>(0))?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }

    pub fn prune_cardless_events(
        &self,
        max_age_ms: u64,
        keep_recent: usize,
        max_journal_offset: u64,
        now_ms: u64,
    ) -> Result<usize> {
        let cutoff = now_ms.saturating_sub(max_age_ms);
        let mut q = self.conn.prepare(
            "SELECT e.id, COALESCE(CAST(json_extract(e.data, '$.created_at') AS INTEGER), 0) AS created_at \
             FROM events e \
             JOIN event_journal j ON j.event_id = e.id \
             WHERE e.card_id IS NULL \
               AND j.offset <= ?1 \
               AND NOT EXISTS ( \
                   SELECT 1 FROM event_deliveries d \
                   WHERE json_extract(d.data, '$.event_id') = e.id \
                     AND json_extract(d.data, '$.state') = 'pending' \
               ) \
             ORDER BY j.offset DESC",
        )?;
        let rows = q
            .query_map(params![max_journal_offset], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let to_delete: Vec<String> = rows
            .into_iter()
            .enumerate()
            .filter_map(|(idx, (id, created_at))| {
                if idx >= keep_recent || created_at < cutoff {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        if to_delete.is_empty() {
            return Ok(0);
        }
        // Delete from event_journal before events (FK event_journal.event_id REFERENCES events(id)).
        let mut del_journal = self
            .conn
            .prepare("DELETE FROM event_journal WHERE event_id = ?1")?;
        let mut del_event = self.conn.prepare("DELETE FROM events WHERE id = ?1")?;
        for id in &to_delete {
            del_journal.execute([id])?;
            del_event.execute([id])?;
        }
        Ok(to_delete.len())
    }

    pub fn timeline_page(&self, card: &str, after: u64, limit: usize) -> Result<Vec<Event>> {
        let mut span = canban_profiler::Span::new("timeline.load");
        let mut query = self.conn.prepare(
            "SELECT data FROM events WHERE card_id=?1 AND number>?2 ORDER BY number LIMIT ?3",
        )?;
        let rows = query.query_map(rusqlite::params![card, after, limit as u64], |row| {
            row.get::<_, String>(0)
        })?;
        let mut bytes = 0;
        let events = rows
            .map(|row| {
                let json = row?;
                bytes += json.len();
                Ok(serde_json::from_str(&json)?)
            })
            .collect::<Result<Vec<Event>>>()?;
        span.counts(events.len(), bytes);
        Ok(events)
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        let _span = canban_profiler::Span::new("state.load_db");
        let sources: Vec<WorkflowSource> = self.list()?;
        let mut query = self.conn.prepare(
            "SELECT r.data FROM workflow_revisions r WHERE r.id IN (SELECT json_extract(data,'$.revision_id') FROM workflow_sources) ORDER BY r.rowid",
        )?;
        let rows = query.query_map([], |row| row.get::<_, String>(0))?;
        let active = rows
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect::<Result<Vec<WorkflowRevision>>>()?;
        let cards: Vec<Card> = self
            .list::<Card>()?
            .into_iter()
            .filter(|c| c.removed_at.is_none())
            .collect();
        let active_card_ids: std::collections::HashSet<&str> = cards
            .iter()
            .filter(|c| c.archived_at.is_none())
            .map(|c| c.id.as_str())
            .collect();
        let review_drafts = {
            let mut q = self.conn.prepare(
                "SELECT revision, data FROM editor_drafts WHERE id LIKE 'review-draft:%' AND data != 'null' ORDER BY updated_at DESC, id",
            )?;
            let rows = q.query_map([], |row| {
                Ok((row.get::<_, u64>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.filter_map(|row| {
                let (rev, raw) = row.ok()?;
                let mut draft = serde_json::from_str::<ReviewDraft>(&raw).ok()?;
                if !active_card_ids.contains(draft.card_id.as_str()) {
                    return None;
                }
                if draft.revision == 0 {
                    draft.revision = rev;
                }
                Some(draft)
            })
            .collect::<Vec<_>>()
        };
        let (global_env, scoped_env) = env::list_all_snapshot_env(self.conn)?;
        let manual_workflows = queued_workflows::compute_manual_workflow_options(&sources, &active);
        let queued_workflows = self.list_queued_workflows(MAX_QUEUED_WORKFLOWS)?;
        canban_types::dst_assert!(
            cards
                .iter()
                .all(|c| c.removed_at.is_none() && !c.id.is_empty())
                && review_drafts
                    .iter()
                    .all(|d| active_card_ids.contains(d.card_id.as_str())),
            "storage snapshot consistency invariant violated: removed card or orphaned review draft present"
        );
        Ok(Snapshot {
            github_sync: Default::default(),
            workflow_runs: self.list()?,
            workflow_revisions: active,
            workflow_sources: sources,
            workflow_templates: self.list()?,
            event_subscriptions: self.list()?,
            configuration_sessions: self.list()?,
            merge_batches: self.list()?,
            schedule_states: self.list()?,
            scheduled_runs: self.list()?,
            card_reads: self.list()?,
            github: Default::default(),
            github_issues: Vec::new(),
            worktrees: self.list()?,
            terminals: self.list()?,
            terminal_contexts: Vec::new(),
            merging_cards: Vec::new(),
            projects: self.list()?,
            cards,
            reports: self.list()?,
            notes: self.list()?,
            notices: self.list()?,
            artifacts: self.list()?,
            conversations: self.list()?,
            questions: self.list()?,
            note_events: self.list()?,
            review_drafts,
            global_env,
            scoped_env,
            bots: self.list_bots()?,
            bot_schedules: self
                .list_bot_schedules(None)?
                .into_iter()
                .take(200)
                .collect(),
            chat_threads: self.list_snapshot_chat_thread_summaries(
                SNAPSHOT_ACTIVE_CHAT_THREADS_LIMIT,
                SNAPSHOT_ARCHIVED_CHAT_THREADS_LIMIT,
            )?,
            pending_actions: self.list_pending_actions(Some(PendingActionStatus::Open), 200)?,
            acp_sessions: self.list_acp_sessions(200)?,
            channel_accounts: self.list_channel_accounts()?,
            channel_bindings: self.list_channel_bindings(None, None)?,
            channel_pairings: self.list_snapshot_channel_pairings(50)?,
            prompt_snippets: self.list_prompt_snippets_bounded(
                MAX_PROMPT_SNIPPETS,
                MAX_PROMPT_SNIPPETS_TOTAL_BYTES,
            )?,
            global_snippets_fingerprint: Some(self.global_snippets_fingerprint()?),
            queued_workflows,
            manual_workflows,
            project_autopilots: self.list_project_autopilots()?,
            ..Default::default()
        })
    }

    pub fn insert_activity_segments(&self, segments: &[ActivitySegment]) -> Result<usize> {
        if segments.is_empty() {
            return Ok(0);
        }
        let mut stmt = self.conn.prepare(
            "INSERT INTO activity_segments(kind, start_ms, end_ms, project_id, card_id, terminal_id, data) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for seg in segments {
            let data = serde_json::to_string(&seg.data)?;
            stmt.execute(params![
                seg.kind.as_str(),
                seg.start_ms as i64,
                seg.end_ms as i64,
                seg.project_id.as_deref(),
                seg.card_id.as_deref(),
                seg.terminal_id.as_deref(),
                data,
            ])?;
        }
        Ok(segments.len())
    }

    pub fn query_activity_segments(
        &self,
        from_ms: u64,
        to_ms: u64,
        project_id: Option<&str>,
        kinds: Option<&[ActivityKind]>,
        limit: usize,
    ) -> Result<(Vec<ActivitySegment>, bool)> {
        let mut segments = Vec::new();
        if let Some([]) = kinds {
            return Ok((segments, false));
        }
        let kind_clause = activity_kind_clause(kinds);
        let sql = format!(
            "SELECT id, kind, start_ms, end_ms, project_id, card_id, terminal_id, data \
             FROM activity_segments \
             WHERE {kind_clause} AND end_ms > ?1 AND start_ms < ?2 \
               AND (?3 IS NULL OR project_id = ?3) \
             ORDER BY start_ms ASC, id ASC \
             LIMIT ?4"
        );
        let mut q = self.conn.prepare(&sql)?;
        let rows = q.query_map(
            params![
                from_ms as i64,
                to_ms as i64,
                project_id,
                (limit.saturating_add(1)) as i64
            ],
            decode_activity_row,
        )?;
        for row in rows {
            segments.push(row?);
        }
        let truncated = segments.len() > limit;
        if truncated {
            segments.truncate(limit);
        }
        Ok((segments, truncated))
    }

    pub fn for_each_activity_segment(
        &self,
        from_ms: u64,
        to_ms: u64,
        project_id: Option<&str>,
        kinds: Option<&[ActivityKind]>,
        mut f: impl FnMut(ActivitySegment) -> Result<()>,
    ) -> Result<()> {
        if let Some([]) = kinds {
            return Ok(());
        }
        let kind_clause = activity_kind_clause(kinds);
        let sql = format!(
            "SELECT id, kind, start_ms, end_ms, project_id, card_id, terminal_id, data \
             FROM activity_segments \
             WHERE {kind_clause} AND end_ms > ?1 AND start_ms < ?2 \
               AND (?3 IS NULL OR project_id = ?3) \
             ORDER BY start_ms ASC, id ASC"
        );
        let mut q = self.conn.prepare(&sql)?;
        let rows = q.query_map(
            params![from_ms as i64, to_ms as i64, project_id],
            decode_activity_row,
        )?;
        for row in rows {
            f(row?)?;
        }
        Ok(())
    }

    pub fn prune_activity_segments(&self, max_age_ms: u64, now_ms: u64) -> Result<usize> {
        let cutoff = now_ms.saturating_sub(max_age_ms);
        let deleted = self.conn.execute(
            "DELETE FROM activity_segments WHERE end_ms < ?1",
            params![cutoff as i64],
        )?;
        Ok(deleted)
    }
}

fn activity_kind_clause(kinds: Option<&[ActivityKind]>) -> &'static str {
    match kinds {
        Some([ActivityKind::Dwell]) => "kind = 'dwell'",
        Some([ActivityKind::Agent]) => "kind = 'agent'",
        _ => "kind IN ('dwell', 'agent')",
    }
}

fn decode_activity_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ActivitySegment> {
    let row_id: i64 = row.get(0)?;
    let kind_raw: String = row.get(1)?;
    let start_ms: i64 = row.get(2)?;
    let end_ms: i64 = row.get(3)?;
    let project_id: Option<String> = row.get(4)?;
    let card_id: Option<String> = row.get(5)?;
    let terminal_id: Option<String> = row.get(6)?;
    let data_raw: String = row.get(7)?;
    let kind = match kind_raw.as_str() {
        "dwell" => ActivityKind::Dwell,
        "agent" => ActivityKind::Agent,
        other => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                format!("unknown activity kind '{other}'").into(),
            ));
        }
    };
    let data: ActivityDetail = serde_json::from_str(&data_raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(ActivitySegment {
        id: Some(row_id),
        kind,
        start_ms: u64::try_from(start_ms).unwrap_or(0),
        end_ms: u64::try_from(end_ms).unwrap_or(0),
        project_id,
        card_id,
        terminal_id,
        open: false,
        data,
    })
}
