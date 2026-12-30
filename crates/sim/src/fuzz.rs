//! Sub-second deterministic subsystem micro-fuzzers and CI canary probe,
//! modeled on TigerBeetle's `src/fuzz_tests.zig`.
//!
//! Each target drives real production types directly using the zero-float
//! deterministic [`Prng`](crate::prng::Prng) and verifies deep state-machine
//! invariants against an in-memory reference model, emitting a bit-identical
//! 64-bit FNV-1a digest for any given `(target, seed, ops)`.

use crate::prng::{Prng, Ratio};
use anyhow::{Context, Result, anyhow, bail, ensure};
use canban_sync::{
    MAX_OUTBOX_OPS, Mutation, MutationKind, MutationState, Outbox, UpdateBase,
    replay::{
        DrainReport, FinishOutcome, StepAction, StepDelivery, finish_step, prepare_next_step,
    },
};
use canban_transport::{
    framing::{
        ZSTD_COMPRESS_MIN_BYTES, ZSTD_FRAME_MAGIC, read_bounded_line_sync,
        read_bounded_line_with_stats, write_json_frame_async,
    },
    noise::{
        DeterministicNoiseRng, HostKeyMismatchError, NoiseKeypair, ServerHandshakeOutcome,
        client_handshake_xx, decode_pubkey, encode_pubkey, server_handshake_xx,
    },
};
use canban_types::{
    Card, CardResolution, ChatThreadSummary, DeterministicIdGen, IdGen, Snapshot, ThreadOwner,
};
use canban_ui::presenter::submission::{InFlightMutationKind, SnapshotProjection};
use canban_workflow_engine::{
    migrations::{BASELINE, CURRENT, upgrade, upgrade_yaml},
    source,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Cursor,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    time::Instant,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader as AsyncBufReader};

/// Default operation count per micro-fuzzer target.
pub const DEFAULT_FUZZ_OPS: usize = 10_000;
/// Fast smoke operation count per micro-fuzzer target (`--smoke`).
pub const SMOKE_FUZZ_OPS: usize = 10_000;

/// Selectable micro-fuzzer targets for `canban-sim fuzz --target <name>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FuzzTarget {
    CommittedWrites,
    SyncOutboxReplay,
    TransportFraming,
    WorkflowMigration,
}

impl FuzzTarget {
    pub const ALL: &'static [FuzzTarget] = &[
        FuzzTarget::CommittedWrites,
        FuzzTarget::SyncOutboxReplay,
        FuzzTarget::TransportFraming,
        FuzzTarget::WorkflowMigration,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::CommittedWrites => "committed_writes",
            Self::SyncOutboxReplay => "sync_outbox_replay",
            Self::TransportFraming => "transport_framing",
            Self::WorkflowMigration => "workflow_migration",
        }
    }

    pub fn parse_selection(raw: &str) -> Result<Vec<Self>> {
        match raw {
            "all" => Ok(Self::ALL.to_vec()),
            "committed_writes" => Ok(vec![Self::CommittedWrites]),
            "sync_outbox_replay" => Ok(vec![Self::SyncOutboxReplay]),
            "transport_framing" => Ok(vec![Self::TransportFraming]),
            "workflow_migration" => Ok(vec![Self::WorkflowMigration]),
            other => bail!(
                "Unknown fuzz target '{other}'. Expected one of: all, committed_writes, sync_outbox_replay, transport_framing, workflow_migration"
            ),
        }
    }

    /// Distinct domain-separation salt so each target starts with an independent PRNG stream
    /// even when sharing a single CLI `--seed`.
    fn seed_salt(self) -> u64 {
        match self {
            Self::CommittedWrites => 0x51a7_c0de_0000_0001,
            Self::SyncOutboxReplay => 0x51a7_c0de_0000_0002,
            Self::TransportFraming => 0x51a7_c0de_0000_0003,
            Self::WorkflowMigration => 0x51a7_c0de_0000_0004,
        }
    }
}

/// Deterministic summary emitted by a single micro-fuzzer target run.
#[derive(Clone, Debug)]
pub struct FuzzTargetResult {
    pub target: FuzzTarget,
    pub seed: u64,
    pub ops: usize,
    pub digest: u64,
    pub elapsed_secs: f64,
    pub ops_per_sec: u64,
}

/// Execute a single micro-fuzzer target deterministically and return its digest and throughput.
pub fn run_target(target: FuzzTarget, seed: u64, ops: usize) -> Result<FuzzTargetResult> {
    ensure!(ops > 0, "fuzz --ops must be > 0");
    let derived_seed = seed ^ target.seed_salt();
    let started = Instant::now();
    let digest = match target {
        FuzzTarget::CommittedWrites => fuzz_committed_writes(derived_seed, ops)?,
        FuzzTarget::SyncOutboxReplay => fuzz_sync_outbox_replay(derived_seed, ops)?,
        FuzzTarget::TransportFraming => fuzz_transport_framing(derived_seed, ops)?,
        FuzzTarget::WorkflowMigration => fuzz_workflow_migration(derived_seed, ops)?,
    };
    let elapsed = started.elapsed();
    let elapsed_secs = elapsed.as_secs_f64();
    let ops_per_sec = if elapsed.as_nanos() == 0 {
        ops as u64
    } else {
        ((ops as u128).saturating_mul(1_000_000_000) / elapsed.as_nanos()) as u64
    };
    Ok(FuzzTargetResult {
        target,
        seed,
        ops,
        digest,
        elapsed_secs,
        ops_per_sec,
    })
}

/// Intentionally trigger a known invariant violation and return an `Err` with a `[CANARY]`
/// diagnostic payload, used by CI and soak jobs to prove failure detection has not silently rotted.
pub fn run_canary() -> Result<()> {
    let mut projection = SnapshotProjection::default();
    let mut snap = Snapshot::default();
    let card_v1 = make_card("canary-card", 1, "Canary Title v1", "body", "backlog", 1);
    snap.cards.push(card_v1.clone());

    let card_v3 = make_card("canary-card", 1, "Canary Title v3", "body", "develop", 3);
    projection.record_committed_write(
        "card.update",
        &serde_json::to_value(&card_v3).context("serialize canary card")?,
        "local",
        None,
    );
    let projected = projection.overlay_committed(&snap);
    let observed_rev = projected
        .cards
        .iter()
        .find(|c| c.id == "canary-card")
        .map(|c| c.revision)
        .unwrap_or(0);

    // Deliberately assert an impossible post-condition (v3 must have regressed to v1)
    // to guarantee non-zero exit with a clear [CANARY] diagnostic.
    if observed_rev != 1 {
        bail!(
            "[CANARY] Intentional invariant violation triggered: CommittedWrites preserved card 'canary-card' at revision {observed_rev} (expected synthetic canary failure rev == 1). CI failure reporting is armed and working."
        );
    }
    Ok(())
}

/// Deterministic 64-bit FNV-1a hasher (platform-independent, zero randomness).
struct DigestHasher {
    state: u64,
}

impl DigestHasher {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    fn new(seed: u64) -> Self {
        let mut h = Self {
            state: Self::OFFSET_BASIS,
        };
        h.mix_u64(seed);
        h
    }

    #[inline]
    fn mix_u8(&mut self, byte: u8) {
        self.state ^= u64::from(byte);
        self.state = self.state.wrapping_mul(Self::PRIME);
    }

    #[inline]
    fn mix_u64(&mut self, value: u64) {
        for b in value.to_le_bytes() {
            self.mix_u8(b);
        }
    }

    #[inline]
    fn mix_bytes(&mut self, bytes: &[u8]) {
        self.mix_u64(bytes.len() as u64);
        for &b in bytes {
            self.mix_u8(b);
        }
    }

    #[inline]
    fn finish(self) -> u64 {
        self.state
    }
}

fn make_card(id: &str, number: u64, title: &str, body: &str, stage: &str, revision: u64) -> Card {
    serde_json::from_value(json!({
        "id": id,
        "project_id": "proj-1",
        "number": number,
        "title": title,
        "body": body,
        "stage": stage,
        "revision": revision,
        "created_at": 1_700_000_000_u64,
        "created_by": "user",
    }))
    .expect("static card fixture deserializes")
}

// ============================================================================
// Target 1: committed_writes
// ============================================================================

#[derive(Clone)]
struct InFlightModelEntry {
    op_id: u64,
    card_id: String,
}

fn fuzz_committed_writes(seed: u64, ops: usize) -> Result<u64> {
    const CARD_COUNT: usize = 8;
    const STAGES: &[&str] = &["backlog", "develop", "review", "done"];

    let mut prng = Prng::from_seed(seed);
    let mut digest = DigestHasher::new(seed);
    let mut projection = SnapshotProjection::default();

    // Authoritative server model state.
    let mut server_cards: Vec<Card> = (0..CARD_COUNT)
        .map(|i| {
            make_card(
                &format!("card-{i}"),
                (i + 1) as u64,
                &format!("Title {i} v1"),
                &format!("Body {i} v1"),
                "backlog",
                1,
            )
        })
        .collect();

    let build_server_snapshot = |cards: &[Card]| -> Snapshot {
        Snapshot {
            cards: cards.to_vec(),
            ..Default::default()
        }
    };

    let mut displayed = build_server_snapshot(&server_cards);
    // Ring buffer of historical snapshots so we can deliver stale snapshots out of order.
    let mut snapshot_history: Vec<Snapshot> = vec![displayed.clone()];
    // Active in-flight optimistic mutations tracked by the reference model.
    let mut active_in_flight: Vec<InFlightModelEntry> = Vec::new();
    // Reference model of highest live committed revision per card since last full server catch-up.
    let mut model_min_rev: BTreeMap<String, u64> = BTreeMap::new();
    let mut model_removed: BTreeSet<String> = BTreeSet::new();

    for step in 0..ops {
        let card_idx = prng.index(CARD_COUNT);
        let card_id = server_cards[card_idx].id.clone();

        // Weighted action selection (zero floats).
        // 0: begin_in_flight
        // 1: rollback in_flight (RPC failed -> must leave zero phantom overlay)
        // 2: commit write + settle in_flight (RPC succeeded -> monotonic revision)
        // 3: stale/out-of-order receipt (must never regress revision)
        // 4: deliver stale snapshot (must never drop newer committed writes)
        // 5: deliver fresh authoritative snapshot (reconcile & drain)
        let action = prng.weighted_index(&[22, 18, 28, 10, 10, 12]);

        match action {
            0 => {
                // Begin an optimistic in-flight mutation.
                if active_in_flight.len() < 6 {
                    let kind = match prng.index(7) {
                        0 => InFlightMutationKind::CardUpdate {
                            title: format!("OptTitle s{step}"),
                            body: format!("OptBody s{step}"),
                        },
                        1 => InFlightMutationKind::CardMove {
                            stage: (*prng.choose(STAGES)).to_owned(),
                        },
                        2 => InFlightMutationKind::CardArchive {
                            archived_at: 1_700_000_000 + step as u64,
                        },
                        3 => InFlightMutationKind::CardRestore,
                        4 => InFlightMutationKind::CardResolve {
                            resolved_at: 1_700_000_000 + step as u64,
                        },
                        5 => InFlightMutationKind::CardReopen,
                        _ => InFlightMutationKind::CardHoldAutoMerge { hold: prng.bool() },
                    };
                    let tr = projection.begin_in_flight(&displayed, card_id.clone(), kind);
                    active_in_flight.push(InFlightModelEntry {
                        op_id: tr.op_id,
                        card_id: card_id.clone(),
                    });
                    ensure!(
                        tr.signals.count == active_in_flight.len(),
                        "step {step}: in_flight signal count mismatch ({} != {})",
                        tr.signals.count,
                        active_in_flight.len()
                    );
                    let next = tr
                        .projected
                        .ok_or_else(|| anyhow!("step {step}: begin_in_flight returned None"))?;
                    displayed = next;
                }
            }
            1 => {
                // Rollback a random active in-flight mutation without committing.
                if !active_in_flight.is_empty() {
                    let pos = prng.index(active_in_flight.len());
                    let removed = active_in_flight.remove(pos);
                    let tr = projection.finish_in_flight(removed.op_id);
                    ensure!(
                        tr.signals.count == active_in_flight.len(),
                        "step {step}: rollback signal count mismatch ({} != {})",
                        tr.signals.count,
                        active_in_flight.len()
                    );
                    if let Some(proj) = tr.projected {
                        displayed = proj;
                    }
                    // When all in-flight ops have settled, verify zero phantom optimistic titles.
                    if active_in_flight.is_empty() {
                        for c in &displayed.cards {
                            ensure!(
                                !c.title.starts_with("OptTitle "),
                                "step {step}: phantom optimistic title leaked on {} after rollback: {}",
                                c.id,
                                c.title
                            );
                        }
                    }
                }
            }
            2 => {
                // Commit an authoritative server mutation on `card_idx` and record its receipt.
                let card = &mut server_cards[card_idx];
                let prev_rev = card.revision;
                let method = match prng.index(7) {
                    0 => {
                        card.removed_at = None;
                        card.revision += 1;
                        card.title = format!("Committed s{step}");
                        card.body = format!("Body s{step}");
                        "card.update"
                    }
                    1 => {
                        card.removed_at = None;
                        card.revision += 1;
                        card.stage = (*prng.choose(STAGES)).to_owned();
                        "card.move"
                    }
                    2 => {
                        card.removed_at = None;
                        card.revision += 1;
                        card.archived_at = Some(1_700_000_000 + step as u64);
                        "card.archive"
                    }
                    3 => {
                        card.removed_at = None;
                        card.archived_at = None;
                        card.revision += 1;
                        "card.restore"
                    }
                    4 => {
                        card.removed_at = None;
                        card.revision += 1;
                        card.resolution = Some(CardResolution {
                            resolved_at: 1_700_000_000 + step as u64,
                            kind: "manual".into(),
                            reason: None,
                            actor: "user".into(),
                        });
                        "card.resolve"
                    }
                    5 => {
                        card.removed_at = None;
                        card.revision += 1;
                        card.resolution = None;
                        "card.reopen"
                    }
                    _ => {
                        card.removed_at = None;
                        card.revision += 1;
                        card.hold_auto_merge = !card.hold_auto_merge;
                        "card.hold_auto_merge"
                    }
                };
                ensure!(card.revision == prev_rev + 1, "server revision monotonic");
                let reply = serde_json::to_value(&*card).context("serialize committed card")?;
                let committed_rev = card.revision;

                projection.record_committed_write(method, &reply, "local", None);
                model_removed.remove(&card_id);
                model_min_rev
                    .entry(card_id.clone())
                    .and_modify(|r| *r = (*r).max(committed_rev))
                    .or_insert(committed_rev);

                // Settle a matching in-flight op if one exists.
                if let Some(pos) = active_in_flight.iter().position(|e| e.card_id == card_id) {
                    let entry = active_in_flight.remove(pos);
                    let tr = projection.finish_in_flight(entry.op_id);
                    if let Some(proj) = tr.projected {
                        displayed = proj;
                    }
                }
                displayed = projection.overlay_committed(&displayed);

                // Assert monotonic revision in CommittedWrites and displayed snapshot.
                let tracked_rev = projection
                    .committed()
                    .pending_card_revisions()
                    .get(&card_id)
                    .copied()
                    .unwrap_or(0);
                ensure!(
                    tracked_rev >= committed_rev,
                    "step {step}: CommittedWrites revision regressed for {card_id}: {tracked_rev} < {committed_rev}"
                );
                let displayed_rev = displayed
                    .cards
                    .iter()
                    .find(|c| c.id == card_id)
                    .map(|c| c.revision)
                    .unwrap_or(0);
                ensure!(
                    displayed_rev >= committed_rev,
                    "step {step}: projected snapshot revision regressed for {card_id}: {displayed_rev} < {committed_rev}"
                );

                // Record snapshot in history (bounded to 8 entries).
                if snapshot_history.len() >= 8 {
                    snapshot_history.remove(0);
                }
                snapshot_history.push(build_server_snapshot(&server_cards));
            }
            3 => {
                // Deliver a stale/out-of-order receipt with strictly lower revision than an
                // active pending receipt; CommittedWrites must never regress revision or payload.
                let cur = &server_cards[card_idx];
                if let Some(prev) = projection
                    .committed()
                    .pending_card_revisions()
                    .get(&card_id)
                    .copied()
                    && prev > 1
                {
                    let stale_rev = prng.range_inclusive(1, prev - 1);
                    let mut stale_card = cur.clone();
                    stale_card.revision = stale_rev;
                    stale_card.title = format!("StaleTitle s{step}");
                    let reply = serde_json::to_value(&stale_card)?;
                    projection.record_committed_write("card.update", &reply, "local", None);
                    displayed = projection.overlay_committed(&displayed);
                    let after_rev = projection
                        .committed()
                        .pending_card_revisions()
                        .get(&card_id)
                        .copied()
                        .unwrap_or(0);
                    ensure!(
                        after_rev >= prev,
                        "step {step}: stale receipt regressed {card_id} tracked revision from {prev} to {after_rev}"
                    );
                    let mut probe = Snapshot {
                        cards: vec![make_card(&card_id, cur.number, "Old", "Old", "backlog", 1)],
                        ..Default::default()
                    };
                    projection.committed().overlay(&mut probe);
                    let overlaid_card = probe
                        .cards
                        .iter()
                        .find(|c| c.id == card_id)
                        .ok_or_else(|| anyhow!("step {step}: probe missing {card_id}"))?;
                    ensure!(
                        overlaid_card.revision >= prev
                            && !overlaid_card.title.starts_with("StaleTitle "),
                        "step {step}: stale receipt corrupted {card_id} (rev={} title='{}', expected rev >= {prev} and non-stale title)",
                        overlaid_card.revision,
                        overlaid_card.title
                    );
                }
            }
            4 => {
                // Deliver a stale snapshot from history and verify committed writes survive.
                let stale_snap = prng.choose(&snapshot_history).clone();
                let applied = projection.apply_server_snapshot(stale_snap.clone(), None);
                displayed = applied.projected;
                for (cid, &min_rev) in &model_min_rev {
                    let seen_rev = displayed
                        .cards
                        .iter()
                        .find(|c| c.id == *cid)
                        .map(|c| c.revision)
                        .unwrap_or(0);
                    ensure!(
                        seen_rev >= min_rev,
                        "step {step}: stale snapshot regressed committed card {cid} ({seen_rev} < {min_rev})"
                    );
                }
                // Mirror CommittedWrites reconciliation: any card already covered by
                // `stale_snap` has been drained from the pending receipt layer.
                model_min_rev.retain(|cid, min_rev| {
                    !stale_snap
                        .cards
                        .iter()
                        .any(|c| &c.id == cid && c.revision >= *min_rev)
                });
            }
            _ => {
                // Deliver fresh authoritative server snapshot and verify reconciliation drain.
                let epoch = projection.write_epoch();
                let fresh = build_server_snapshot(&server_cards);
                let applied = projection.apply_server_snapshot(fresh, Some(epoch));
                displayed = applied.projected;
                // Because `fresh` contains the latest server revision for every card, all
                // pending card receipts must have reconciled and drained to 0!
                ensure!(
                    projection.committed().pending_card_count() == 0,
                    "step {step}: CommittedWrites failed to drain pending cards on fresh snapshot (remaining={})",
                    projection.committed().pending_card_count()
                );
                model_min_rev.clear();
            }
        }

        // Periodic quiescence barrier every 256 ops.
        if (step + 1) % 256 == 0 {
            verify_committed_writes_quiescence(
                step,
                &mut projection,
                &mut active_in_flight,
                &server_cards,
                &mut displayed,
                &mut model_min_rev,
            )?;
        }

        digest.mix_u64(projection.committed().pending_card_count() as u64);
        digest.mix_u64(projection.write_epoch());
        digest.mix_u64(active_in_flight.len() as u64);
        if let Some(c) = displayed.cards.get(card_idx) {
            digest.mix_u64(c.revision);
        }
    }

    // Final quiescence barrier.
    verify_committed_writes_quiescence(
        ops,
        &mut projection,
        &mut active_in_flight,
        &server_cards,
        &mut displayed,
        &mut model_min_rev,
    )?;
    for c in &displayed.cards {
        digest.mix_bytes(c.id.as_bytes());
        digest.mix_u64(c.revision);
        digest.mix_bytes(c.title.as_bytes());
        digest.mix_bytes(c.stage.as_bytes());
    }
    Ok(digest.finish())
}

fn verify_committed_writes_quiescence(
    step: usize,
    projection: &mut SnapshotProjection,
    active_in_flight: &mut Vec<InFlightModelEntry>,
    server_cards: &[Card],
    displayed: &mut Snapshot,
    model_min_rev: &mut BTreeMap<String, u64>,
) -> Result<()> {
    for entry in active_in_flight.drain(..) {
        let tr = projection.finish_in_flight(entry.op_id);
        if let Some(proj) = tr.projected {
            *displayed = proj;
        }
    }
    let epoch = projection.write_epoch();
    let fresh = Snapshot {
        cards: server_cards.to_vec(),
        ..Default::default()
    };
    let applied = projection.apply_server_snapshot(fresh, Some(epoch));
    *displayed = applied.projected;
    model_min_rev.clear();

    ensure!(
        projection.committed().pending_card_count() == 0,
        "step {step} quiescence: pending_card_count != 0 ({})",
        projection.committed().pending_card_count()
    );
    ensure!(
        projection.committed().pending_card_revisions().is_empty(),
        "step {step} quiescence: pending_card_revisions not empty ({})",
        projection.committed().pending_card_revisions().len()
    );
    ensure!(
        displayed.cards.len() == server_cards.len(),
        "step {step} quiescence: card count mismatch ({} != {})",
        displayed.cards.len(),
        server_cards.len()
    );
    for expected in server_cards {
        let actual = displayed
            .cards
            .iter()
            .find(|c| c.id == expected.id)
            .ok_or_else(|| anyhow!("step {step} quiescence: missing card {}", expected.id))?;
        ensure!(
            actual.revision == expected.revision
                && actual.title == expected.title
                && actual.body == expected.body
                && actual.stage == expected.stage
                && actual.archived_at == expected.archived_at
                && actual.removed_at == expected.removed_at
                && actual.resolution.is_some() == expected.resolution.is_some()
                && actual.hold_auto_merge == expected.hold_auto_merge,
            "step {step} quiescence: phantom overlay or state mismatch on card {}",
            expected.id
        );
    }
    Ok(())
}

// ============================================================================
// Target 2: sync_outbox_replay
// ============================================================================

fn make_thread_summary(id: &str) -> ChatThreadSummary {
    ChatThreadSummary {
        id: id.to_owned(),
        owner: ThreadOwner::Bot {
            bot_id: "bot-1".to_owned(),
        },
        scope_id: Some("proj-1".to_owned()),
        bot_id: Some("bot-1".to_owned()),
        title: format!("Thread {id}"),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: 1_700_000_000,
        last_sequence: 10,
        last_read_sequence: 0,
        unread_count: 10,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        active_acp_state: None,
        active_orchestration: None,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: 1_700_000_000,
    }
}

fn fuzz_sync_outbox_replay(seed: u64, ops: usize) -> Result<u64> {
    const CARD_COUNT: usize = 6;
    const THREAD_COUNT: usize = 3;
    const STAGES: &[&str] = &["backlog", "develop", "review", "done"];

    let mut prng = Prng::from_seed(seed);
    let mut digest = DigestHasher::new(seed);
    let mut outbox = Outbox::new_in_memory();

    let mut server_snap = Snapshot::default();
    for i in 0..CARD_COUNT {
        server_snap.cards.push(make_card(
            &format!("c-{i}"),
            (i + 1) as u64,
            &format!("Card {i}"),
            &format!("Body {i}"),
            "backlog",
            1,
        ));
    }
    for i in 0..THREAD_COUNT {
        server_snap
            .chat_threads
            .push(make_thread_summary(&format!("t-{i}")));
    }

    let mut client_snap = server_snap.clone();
    let mut next_mut_seq: u64 = 1;
    let mut total_applied: u64 = 0;
    let mut total_conflicts: u64 = 0;
    let mut total_failed: u64 = 0;
    let mut total_deferred: u64 = 0;
    let mut applied_keys: BTreeSet<String> = BTreeSet::new();

    for step in 0..ops {
        // Weighted action mix:
        // 0: enqueue new mutation
        // 1: duplicate id enqueue (dedup check)
        // 2: replay step (prepare_next_step + simulated server outcome + finish_step)
        // 3: discard blocked op (Conflict / Failed)
        // 4: crash-recovery round-trip (to_json_bytes -> from_json_bytes)
        let action = prng.weighted_index(&[34, 8, 42, 10, 6]);

        match action {
            0 => {
                if outbox.len() < MAX_OUTBOX_OPS {
                    let mid = format!("m-{next_mut_seq}");
                    next_mut_seq += 1;
                    let card_idx = prng.index(CARD_COUNT);
                    let cid = format!("c-{card_idx}");
                    let tid = format!("t-{}", prng.index(THREAD_COUNT));
                    let (kind, target_card_id, params, base) = match prng.index(9) {
                        0 => {
                            let new_cid = format!("c-dyn-{}", prng.index(4));
                            (
                                MutationKind::CreateCard,
                                new_cid.clone(),
                                json!({
                                    "id": new_cid,
                                    "project_id": "proj-1",
                                    "title": format!("New {step}"),
                                    "body": format!("Body {step}"),
                                }),
                                UpdateBase::default(),
                            )
                        }
                        1 => {
                            let cur = client_snap.cards.iter().find(|c| c.id == cid);
                            let base = UpdateBase {
                                title: cur.map(|c| c.title.clone()),
                                body: cur.map(|c| c.body.clone()),
                            };
                            (
                                MutationKind::UpdateCard,
                                cid.clone(),
                                json!({
                                    "card_id": cid,
                                    "title": format!("Upd {step}"),
                                    "body": format!("UpdBody {step}"),
                                }),
                                base,
                            )
                        }
                        2 => (
                            MutationKind::MoveCard,
                            cid.clone(),
                            json!({
                                "card_id": cid,
                                "stage": *prng.choose(STAGES),
                            }),
                            UpdateBase::default(),
                        ),
                        3 => (
                            MutationKind::AddComment,
                            cid.clone(),
                            json!({
                                "card_id": cid,
                                "body": format!("Comment {step}"),
                            }),
                            UpdateBase::default(),
                        ),
                        4 => (
                            MutationKind::ResolveCard,
                            cid.clone(),
                            json!({ "card_id": cid }),
                            UpdateBase::default(),
                        ),
                        5 => (
                            MutationKind::ReopenCard,
                            cid.clone(),
                            json!({ "card_id": cid }),
                            UpdateBase::default(),
                        ),
                        6 => (
                            MutationKind::ChatMarkRead,
                            tid.clone(),
                            json!({
                                "thread_id": tid,
                                "sequence": prng.range_inclusive(1, 20),
                            }),
                            UpdateBase::default(),
                        ),
                        7 => (
                            MutationKind::ReviewDraftSet,
                            cid.clone(),
                            json!({
                                "card_id": cid,
                                "body": format!("Draft {step}"),
                            }),
                            UpdateBase::default(),
                        ),
                        _ => (
                            MutationKind::SyncGlobalEnv,
                            String::new(),
                            json!({ "entries": [] }),
                            UpdateBase::default(),
                        ),
                    };

                    let mutation = Mutation {
                        id: mid,
                        host_id: "remote-a".into(),
                        card_id: target_card_id,
                        kind,
                        params: params.clone(),
                        base,
                        sent_params: Value::Null,
                        retry_same_params: false,
                        state: MutationState::Queued,
                        created_at: 1_700_000_000 + step as u64,
                        attempts: 0,
                    };
                    let len_before = outbox.len();
                    let (_stored, coalesced) = outbox.enqueue(mutation)?;
                    if coalesced {
                        ensure!(
                            outbox.len() <= len_before,
                            "step {step}: coalesced enqueue grew outbox ({} > {len_before})",
                            outbox.len()
                        );
                    } else {
                        ensure!(
                            outbox.len() <= MAX_OUTBOX_OPS,
                            "step {step}: outbox exceeded MAX_OUTBOX_OPS"
                        );
                    }
                }
            }
            1 => {
                // Re-enqueue an existing mutation ID: must deduplicate without growing outbox.
                if !outbox.ops.is_empty() {
                    let existing = prng.choose(&outbox.ops).clone();
                    let len_before = outbox.len();
                    let (returned, coalesced) = outbox.enqueue(existing.clone())?;
                    ensure!(
                        !coalesced && outbox.len() == len_before && returned.id == existing.id,
                        "step {step}: duplicate mutation.id '{}' was not deduplicated cleanly",
                        existing.id
                    );
                }
            }
            2 => {
                // Run a single FIFO replay step and verify per-entity ordering invariants.
                let mut blocked = outbox.blocked_cards();
                let mut report = DrainReport::default();
                let action =
                    prepare_next_step(&mut outbox, &client_snap, &mut blocked, &mut report);
                total_applied += report.applied as u64;
                total_conflicts += report.conflicts as u64;
                total_failed += report.failed as u64;

                if let StepAction::Send {
                    mutation_id,
                    method,
                    sent_params,
                    ..
                } = action
                {
                    // Verify FIFO invariant: the chosen mutation MUST be the first op for its
                    // `block_key`, and no earlier op on the same `block_key` may exist!
                    let pos = outbox
                        .ops
                        .iter()
                        .position(|m| m.id == mutation_id)
                        .ok_or_else(|| {
                            anyhow!("step {step}: sent mutation {mutation_id} missing from outbox")
                        })?;
                    let bkey = outbox.ops[pos].block_key();
                    for earlier in &outbox.ops[..pos] {
                        ensure!(
                            earlier.block_key() != bkey,
                            "step {step}: FIFO violation on block_key '{bkey}': sent '{}' while earlier '{}' ({:?}) is still ahead of it",
                            mutation_id,
                            earlier.id,
                            earlier.state
                        );
                    }
                    ensure!(
                        matches!(outbox.ops[pos].state, MutationState::InFlight),
                        "step {step}: sent mutation {mutation_id} not marked InFlight"
                    );

                    // Pick deterministic transport/server outcome.
                    let outcome_kind = prng.weighted_index(&[58, 14, 10, 10, 8]);
                    let delivery = match outcome_kind {
                        0 => {
                            // Server accepts and applies mutation (idempotently on request_key).
                            let reply = apply_model_server_mutation(
                                &mut server_snap,
                                &mut applied_keys,
                                method,
                                &sent_params,
                                &mutation_id,
                                step as u64,
                            );
                            StepDelivery::Reply(reply)
                        }
                        1 => StepDelivery::ConnectionError(anyhow!("simulated tcp reset")),
                        2 => StepDelivery::TransientStorageError(anyhow!("SQLITE_BUSY: locked")),
                        3 => {
                            // Simulate concurrent server edit causing revision_conflict.
                            if let Some(cid) = sent_params
                                .get("card_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                                && let Some(card) =
                                    server_snap.cards.iter_mut().find(|c| c.id == cid)
                            {
                                card.revision += 1;
                                card.title = format!("ServerConcurrent s{step}");
                            }
                            StepDelivery::RejectedWithSnapshot {
                                error: anyhow!("revision_conflict: stale revision"),
                                snapshot: Box::new(server_snap.clone()),
                                allow_revision_rebuild: true,
                            }
                        }
                        _ => StepDelivery::Rejected(anyhow!("permanent validation error")),
                    };

                    let mut finish_report = DrainReport::default();
                    let finish = finish_step(
                        &mut outbox,
                        &mut client_snap,
                        &mutation_id,
                        delivery,
                        &mut blocked,
                        &mut finish_report,
                    );
                    total_applied += finish_report.applied as u64;
                    total_conflicts += finish_report.conflicts as u64;
                    total_failed += finish_report.failed as u64;
                    total_deferred += finish_report.deferred as u64;

                    match outcome_kind {
                        0 => {
                            ensure!(
                                finish == FinishOutcome::Continue,
                                "step {step}: expected Continue on Reply, got {finish:?}"
                            );
                            ensure!(
                                !outbox.ops.iter().any(|m| m.id == mutation_id),
                                "step {step}: applied mutation {mutation_id} remained in outbox"
                            );
                        }
                        1 => {
                            ensure!(
                                finish == FinishOutcome::StopConnection,
                                "step {step}: expected StopConnection, got {finish:?}"
                            );
                            let op = outbox.ops.iter().find(|m| m.id == mutation_id).ok_or_else(
                                || anyhow!("step {step}: connection-errored op vanished"),
                            )?;
                            ensure!(
                                matches!(op.state, MutationState::Queued) && op.retry_same_params,
                                "step {step}: connection-errored op must be Queued with retry_same_params=true"
                            );
                        }
                        2 => {
                            ensure!(
                                finish == FinishOutcome::StopDeferred,
                                "step {step}: expected StopDeferred on SQLITE_BUSY, got {finish:?}"
                            );
                        }
                        4 => {
                            let op = outbox.ops.iter().find(|m| m.id == mutation_id);
                            ensure!(
                                op.is_some_and(|m| matches!(m.state, MutationState::Failed { .. })),
                                "step {step}: permanently rejected op must transition to Failed"
                            );
                        }
                        _ => {}
                    }
                }
            }
            3 => {
                // Discard a blocked (Conflict / Failed) mutation and verify unblock.
                let blocked_ids: Vec<String> = outbox
                    .ops
                    .iter()
                    .filter(|m| {
                        matches!(
                            m.state,
                            MutationState::Conflict { .. } | MutationState::Failed { .. }
                        )
                    })
                    .map(|m| m.id.clone())
                    .collect();
                if !blocked_ids.is_empty() {
                    let id = prng.choose(&blocked_ids).clone();
                    let removed = outbox.remove_by_id(&id)?;
                    ensure!(
                        removed.is_some(),
                        "step {step}: remove_by_id failed for blocked op {id}"
                    );
                }
            }
            _ => {
                // Crash-recovery serialization round-trip.
                let bytes = outbox.to_json_bytes()?;
                let recovered = Outbox::from_json_bytes(&bytes)?;
                ensure!(
                    recovered.len() == outbox.len(),
                    "step {step}: recovered outbox length mismatch ({} != {})",
                    recovered.len(),
                    outbox.len()
                );
                for op in &recovered.ops {
                    ensure!(
                        !matches!(op.state, MutationState::InFlight),
                        "step {step}: recovered outbox retained InFlight op {}",
                        op.id
                    );
                }
                outbox = recovered;
            }
        }

        // Global outbox structural invariants on every step.
        ensure!(
            outbox.len() <= MAX_OUTBOX_OPS,
            "step {step}: outbox exceeded MAX_OUTBOX_OPS"
        );
        let mut seen_ids = BTreeSet::new();
        for op in &outbox.ops {
            ensure!(
                seen_ids.insert(op.id.as_str()),
                "step {step}: duplicate mutation id '{}' in outbox",
                op.id
            );
        }

        digest.mix_u64(outbox.len() as u64);
        digest.mix_u64(outbox.conflict_count() as u64);
        digest.mix_u64(total_applied);
        digest.mix_u64(total_conflicts);
        digest.mix_u64(total_failed);
        digest.mix_u64(total_deferred);
    }

    for card in &server_snap.cards {
        digest.mix_bytes(card.id.as_bytes());
        digest.mix_u64(card.revision);
    }
    Ok(digest.finish())
}

fn apply_model_server_mutation(
    server: &mut Snapshot,
    applied_keys: &mut BTreeSet<String>,
    method: &str,
    params: &Value,
    mutation_id: &str,
    step: u64,
) -> Value {
    let req_key = params
        .get("request_key")
        .and_then(Value::as_str)
        .unwrap_or(mutation_id)
        .to_owned();
    let first_time = applied_keys.insert(req_key);
    match method {
        "card.create" => {
            let cid = params["id"].as_str().unwrap_or(mutation_id);
            if let Some(existing) = server.cards.iter().find(|c| c.id == cid) {
                return serde_json::to_value(existing).unwrap_or_else(|_| json!({ "id": cid }));
            }
            let card = make_card(
                cid,
                (server.cards.len() + 1) as u64,
                params["title"].as_str().unwrap_or("Untitled"),
                params["body"].as_str().unwrap_or(""),
                "backlog",
                1,
            );
            server.cards.push(card.clone());
            serde_json::to_value(&card).unwrap_or_else(|_| json!({ "id": cid }))
        }
        "card.update" => {
            let cid = params["card_id"].as_str().unwrap_or("");
            if let Some(card) = server.cards.iter_mut().find(|c| c.id == cid) {
                if first_time {
                    if let Some(t) = params.get("title").and_then(Value::as_str) {
                        card.title = t.to_owned();
                    }
                    if let Some(b) = params.get("body").and_then(Value::as_str) {
                        card.body = b.to_owned();
                    }
                    card.revision += 1;
                }
                return serde_json::to_value(card).unwrap_or_else(|_| json!({ "id": cid }));
            }
            json!({ "id": cid })
        }
        "card.move" => {
            let cid = params["card_id"].as_str().unwrap_or("");
            if let Some(card) = server.cards.iter_mut().find(|c| c.id == cid) {
                if first_time && let Some(stage) = params.get("stage").and_then(Value::as_str) {
                    card.stage = stage.to_owned();
                    card.revision += 1;
                }
                return serde_json::to_value(card).unwrap_or_else(|_| json!({ "id": cid }));
            }
            json!({ "id": cid })
        }
        "card.resolve" => {
            let cid = params["card_id"].as_str().unwrap_or("");
            if let Some(card) = server.cards.iter_mut().find(|c| c.id == cid) {
                if first_time {
                    card.resolution = Some(CardResolution {
                        resolved_at: 1_700_000_000 + step,
                        kind: "manual".into(),
                        reason: None,
                        actor: "user".into(),
                    });
                    card.revision += 1;
                }
                return serde_json::to_value(card).unwrap_or_else(|_| json!({ "id": cid }));
            }
            json!({ "id": cid })
        }
        "card.reopen" => {
            let cid = params["card_id"].as_str().unwrap_or("");
            if let Some(card) = server.cards.iter_mut().find(|c| c.id == cid) {
                if first_time {
                    card.resolution = None;
                    card.revision += 1;
                }
                return serde_json::to_value(card).unwrap_or_else(|_| json!({ "id": cid }));
            }
            json!({ "id": cid })
        }
        "chat.mark_read" => {
            let tid = params["thread_id"].as_str().unwrap_or("");
            let seq = params["sequence"].as_u64().unwrap_or(0);
            if let Some(th) = server.chat_threads.iter_mut().find(|t| t.id == tid) {
                th.last_read_sequence = th.last_read_sequence.max(seq);
            }
            json!({ "read_cursor": { "last_read_sequence": seq } })
        }
        _ => json!({ "ok": true }),
    }
}

// ============================================================================
// Target 3: transport_framing
// ============================================================================

fn fuzz_transport_framing(seed: u64, ops: usize) -> Result<u64> {
    const FUZZ_MAX_FRAME_BYTES: usize = 4096;

    let mut prng = Prng::from_seed(seed);
    let mut digest = DigestHasher::new(seed);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .context("build single-thread tokio runtime for transport_framing fuzzer")?;

    let id_gen: Arc<dyn IdGen> = Arc::new(DeterministicIdGen::new(seed));
    let noise_rng = DeterministicNoiseRng::arc(id_gen);
    let server_kp = NoiseKeypair::generate_with_rng(noise_rng.as_ref())?;
    let client_kp = NoiseKeypair::generate_with_rng(noise_rng.as_ref())?;
    let wrong_kp = NoiseKeypair::generate_with_rng(noise_rng.as_ref())?;

    // Verify pubkey round-trip once up front.
    let encoded_pk = encode_pubkey(server_kp.public_bytes());
    let decoded_pk = decode_pubkey(&encoded_pk)?;
    ensure!(
        &decoded_pk == server_kp.public_bytes(),
        "Noise pubkey encode/decode round-trip mismatch"
    );

    let mut valid_roundtrips: u64 = 0;
    let mut compressed_roundtrips: u64 = 0;
    let mut rejected_corrupt: u64 = 0;
    let mut noise_sessions: u64 = 0;

    for step in 0..ops {
        // Weighted action mix:
        // 0: valid frame round-trip (plain + zstd compressed, async + sync readers)
        // 1: truncated frame rejection (zero panics)
        // 2: random byte-flip mutation on valid wire frame (zero panics)
        // 3: oversized frame & zstd decompression bomb rejection
        // 4: random arbitrary wire bytes + random pubkey decode fuzzing
        let action = prng.weighted_index(&[36, 20, 20, 12, 12]);

        match action {
            0 => {
                let make_large = prng.chance(Ratio::percent(45));
                let payload = if make_large {
                    // Highly compressible > 1024B payload so zstd frame path triggers.
                    let repeat_count = prng.range_inclusive(40, 100) as usize;
                    let chunk = format!("item-{step:04}-payload-");
                    json!({
                        "jsonrpc": "2.0",
                        "id": step,
                        "result": {
                            "blob": chunk.repeat(repeat_count),
                            "seq": prng.next_u64(),
                        }
                    })
                } else {
                    json!({
                        "jsonrpc": "2.0",
                        "id": step,
                        "method": "card.update",
                        "params": {
                            "card_id": format!("c-{}", prng.index(16)),
                            "rev": prng.range_inclusive(1, 500),
                        }
                    })
                };
                let compress = prng.bool();
                let mut wire = Vec::new();
                let write_stats =
                    rt.block_on(write_json_frame_async(&mut wire, &payload, compress))?;

                // Async bounded read must round-trip identically and match wire stats.
                let mut async_reader = AsyncBufReader::new(Cursor::new(wire.clone()));
                let (line_async, read_stats) = rt
                    .block_on(read_bounded_line_with_stats(
                        &mut async_reader,
                        FUZZ_MAX_FRAME_BYTES * 4,
                    ))?
                    .ok_or_else(|| {
                        anyhow!("step {step}: async reader returned EOF on valid frame")
                    })?;
                ensure!(
                    read_stats.wire_bytes == write_stats.wire_bytes
                        && read_stats.raw_bytes == write_stats.raw_bytes
                        && read_stats.compressed == write_stats.compressed,
                    "step {step}: frame stats mismatch: write={write_stats:?} read={read_stats:?}"
                );
                let parsed_async: Value = serde_json::from_str(&line_async)?;
                ensure!(
                    parsed_async == payload,
                    "step {step}: async frame round-trip payload mismatch"
                );

                // Sync bounded read must produce the exact same line.
                let mut sync_reader = std::io::BufReader::new(Cursor::new(wire));
                let line_sync = read_bounded_line_sync(&mut sync_reader, FUZZ_MAX_FRAME_BYTES * 4)?
                    .ok_or_else(|| {
                        anyhow!("step {step}: sync reader returned EOF on valid frame")
                    })?;
                ensure!(
                    line_sync == line_async,
                    "step {step}: sync vs async frame decode divergence"
                );

                valid_roundtrips += 1;
                if write_stats.compressed {
                    compressed_roundtrips += 1;
                }
                digest.mix_u64(write_stats.wire_bytes as u64);
                digest.mix_u8(u8::from(write_stats.compressed));
            }
            1 => {
                // Truncate a valid plain or zstd frame at a random prefix.
                let repeat_count = prng.range_inclusive(45, 70) as usize;
                let payload = json!({
                    "id": step,
                    "data": "abcdef0123456789".repeat(repeat_count),
                });
                let compress = prng.bool();
                let mut wire = Vec::new();
                let write_stats =
                    rt.block_on(write_json_frame_async(&mut wire, &payload, compress))?;
                let trunc_len = prng.index(wire.len());
                wire.truncate(trunc_len);

                let res_async = catch_unwind(AssertUnwindSafe(|| {
                    let mut r = AsyncBufReader::new(Cursor::new(wire.clone()));
                    rt.block_on(read_bounded_line_with_stats(&mut r, FUZZ_MAX_FRAME_BYTES))
                }))
                .map_err(|_| anyhow!("step {step}: panic on truncated async frame"))?;
                let res_sync = catch_unwind(AssertUnwindSafe(|| {
                    let mut r = std::io::BufReader::new(Cursor::new(wire.clone()));
                    read_bounded_line_sync(&mut r, FUZZ_MAX_FRAME_BYTES)
                }))
                .map_err(|_| anyhow!("step {step}: panic on truncated sync frame"))?;

                if write_stats.compressed && trunc_len > 0 {
                    ensure!(
                        res_async.is_err() && res_sync.is_err(),
                        "step {step}: truncated zstd frame ({trunc_len}/{}) was not rejected",
                        write_stats.wire_bytes
                    );
                    rejected_corrupt += 1;
                } else if trunc_len == 0 {
                    ensure!(
                        matches!(res_async, Ok(None)) && matches!(res_sync, Ok(None)),
                        "step {step}: empty buffer must return Ok(None)"
                    );
                } else if let Ok(Some((line, _))) = &res_async {
                    ensure!(
                        serde_json::from_str::<Value>(line).is_err(),
                        "step {step}: truncated JSON line unexpectedly parsed as valid JSON"
                    );
                }
                digest.mix_u64(trunc_len as u64);
            }
            2 => {
                // Flip 1..=4 random bytes in a valid zstd or plain frame.
                let payload = json!({
                    "id": step,
                    "blob": "canban-frame-data-".repeat(80),
                });
                let compress = prng.chance(Ratio::percent(75));
                let mut wire = Vec::new();
                let _ = rt.block_on(write_json_frame_async(&mut wire, &payload, compress))?;
                let flips = prng.range_inclusive(1, 4) as usize;
                for _ in 0..flips {
                    let idx = prng.index(wire.len());
                    let mask = (prng.range_inclusive(1, 255)) as u8;
                    wire[idx] ^= mask;
                }
                let res_async = catch_unwind(AssertUnwindSafe(|| {
                    let mut r = AsyncBufReader::new(Cursor::new(wire.clone()));
                    rt.block_on(read_bounded_line_with_stats(&mut r, FUZZ_MAX_FRAME_BYTES))
                }))
                .map_err(|_| anyhow!("step {step}: panic on byte-flipped async frame"))?;
                let res_sync = catch_unwind(AssertUnwindSafe(|| {
                    let mut r = std::io::BufReader::new(Cursor::new(wire.clone()));
                    read_bounded_line_sync(&mut r, FUZZ_MAX_FRAME_BYTES)
                }))
                .map_err(|_| anyhow!("step {step}: panic on byte-flipped sync frame"))?;
                ensure!(
                    res_async.is_ok() == res_sync.is_ok(),
                    "step {step}: async vs sync error parity mismatch on flipped frame"
                );
                if res_async.is_err() {
                    rejected_corrupt += 1;
                }
                digest.mix_u8(u8::from(res_async.is_err()));
            }
            3 => {
                // Oversized frames: plain line > max_bytes, zstd header len=0 or > max_bytes,
                // or zstd decompression bomb (small compressed body, decompressed > max_bytes).
                let wire = match prng.index(4) {
                    0 => {
                        let mut v = vec![b'a'; FUZZ_MAX_FRAME_BYTES + 16];
                        v.push(b'\n');
                        v
                    }
                    1 => {
                        // Zstd frame with len == 0.
                        vec![ZSTD_FRAME_MAGIC, 0, 0, 0, 0]
                    }
                    2 => {
                        // Zstd frame declaring len > max_bytes.
                        let bad_len =
                            (FUZZ_MAX_FRAME_BYTES as u32) + 1 + (prng.next_u64() as u32 % 1024);
                        let mut v = Vec::with_capacity(9);
                        v.push(ZSTD_FRAME_MAGIC);
                        v.extend_from_slice(&bad_len.to_be_bytes());
                        v.extend_from_slice(&[0u8; 4]);
                        v
                    }
                    _ => {
                        // Zstd decompression bomb: small compressed bytes expanding > FUZZ_MAX_FRAME_BYTES.
                        let raw = vec![b'Z'; FUZZ_MAX_FRAME_BYTES + 512];
                        let compressed = zstd::bulk::compress(&raw, 1)?;
                        let mut v = Vec::with_capacity(5 + compressed.len());
                        v.push(ZSTD_FRAME_MAGIC);
                        v.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
                        v.extend_from_slice(&compressed);
                        v
                    }
                };
                let mut ar = AsyncBufReader::new(Cursor::new(wire.clone()));
                let res_async =
                    rt.block_on(read_bounded_line_with_stats(&mut ar, FUZZ_MAX_FRAME_BYTES));
                let mut sr = std::io::BufReader::new(Cursor::new(wire));
                let res_sync = read_bounded_line_sync(&mut sr, FUZZ_MAX_FRAME_BYTES);
                ensure!(
                    res_async.is_err() && res_sync.is_err(),
                    "step {step}: oversized/bomb frame was not rejected (async={:?}, sync={:?})",
                    res_async.is_ok(),
                    res_sync.is_ok()
                );
                rejected_corrupt += 1;
                digest.mix_u64(rejected_corrupt);
            }
            _ => {
                // Random garbage bytes (including occasional ZSTD_FRAME_MAGIC prefix) + pubkey fuzz.
                let len = prng.range_inclusive(1, 96) as usize;
                let mut wire = Vec::with_capacity(len);
                if prng.bool() {
                    wire.push(ZSTD_FRAME_MAGIC);
                }
                while wire.len() < len {
                    wire.push((prng.next_u64() & 0xff) as u8);
                }
                catch_unwind(AssertUnwindSafe(|| {
                    let mut r = std::io::BufReader::new(Cursor::new(wire.clone()));
                    let _ = read_bounded_line_sync(&mut r, FUZZ_MAX_FRAME_BYTES);
                }))
                .map_err(|_| anyhow!("step {step}: panic on random wire bytes"))?;

                let pk_str: String = wire
                    .iter()
                    .take(48)
                    .map(|&b| (32 + (b % 95)) as char)
                    .collect();
                let _ = decode_pubkey(&pk_str);
                digest.mix_u64(len as u64);
            }
        }

        // Exercise real Noise_XX encrypted transport handshake, AEAD round-trip, and
        // wrong-pinned-key / corrupt-ciphertext rejection periodically (sub-second budget).
        if step % 128 == 0 {
            let msg_len = prng.range_inclusive(1, 1500) as usize;
            let mut msg = vec![0u8; msg_len];
            for b in &mut msg {
                *b = (prng.next_u64() & 0xff) as u8;
            }
            let test_mismatch = (step / 128) % 4 == 1;
            let test_corrupt_preface = (step / 128) % 4 == 2;
            rt.block_on(async {
                if test_corrupt_preface {
                    let (mut c_io, s_io) = tokio::io::duplex(4096);
                    let (_stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
                    let srv_kp = server_kp.clone();
                    let srv_rng = noise_rng.clone();
                    let server_task = tokio::spawn(async move {
                        server_handshake_xx(s_io, &srv_kp, srv_rng.as_ref(), &mut stop_rx).await
                    });
                    c_io.write_all(b"XXXX\x00\x04bad!").await?;
                    c_io.shutdown().await?;
                    let res = server_task.await?;
                    ensure!(
                        !matches!(res, Ok(ServerHandshakeOutcome::Established(_))),
                        "step {step}: corrupt Noise preface must not establish session"
                    );
                } else if test_mismatch {
                    let (c_io, s_io) = tokio::io::duplex(8192);
                    let (_stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
                    let srv_kp = server_kp.clone();
                    let srv_rng = noise_rng.clone();
                    let server_task = tokio::spawn(async move {
                        server_handshake_xx(s_io, &srv_kp, srv_rng.as_ref(), &mut stop_rx).await
                    });
                    let err = client_handshake_xx(
                        c_io,
                        &client_kp,
                        Some(wrong_kp.public_bytes()),
                        noise_rng.as_ref(),
                    )
                    .await
                    .err()
                    .ok_or_else(|| {
                        anyhow!("step {step}: Noise handshake accepted mismatched server key")
                    })?;
                    ensure!(
                        err.downcast_ref::<HostKeyMismatchError>().is_some(),
                        "step {step}: expected HostKeyMismatchError, got {err:#}"
                    );
                    let _ = server_task.await;
                } else {
                    let (c_io, s_io) = tokio::io::duplex(16 * 1024);
                    let (_stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
                    let srv_kp = server_kp.clone();
                    let srv_rng = noise_rng.clone();
                    let server_task = tokio::spawn(async move {
                        server_handshake_xx(s_io, &srv_kp, srv_rng.as_ref(), &mut stop_rx).await
                    });
                    let mut client_stream = client_handshake_xx(
                        c_io,
                        &client_kp,
                        Some(server_kp.public_bytes()),
                        noise_rng.as_ref(),
                    )
                    .await?;
                    let ServerHandshakeOutcome::Established(mut server_stream) =
                        server_task.await??
                    else {
                        bail!("step {step}: Noise server handshake did not establish");
                    };
                    client_stream.write_all(&msg).await?;
                    client_stream.flush().await?;
                    let mut echoed = vec![0u8; msg.len()];
                    server_stream.read_exact(&mut echoed).await?;
                    ensure!(
                        echoed == msg,
                        "step {step}: Noise encrypted transport payload mismatch"
                    );
                }
                Ok::<_, anyhow::Error>(())
            })?;
            noise_sessions += 1;
            digest.mix_u64(noise_sessions);
            digest.mix_u64(msg_len as u64);
        }
    }

    ensure!(
        valid_roundtrips > 0 && compressed_roundtrips > 0 && rejected_corrupt > 0,
        "transport_framing fuzzer did not exercise all frame paths (valid={valid_roundtrips}, compressed={compressed_roundtrips}, rejected={rejected_corrupt})"
    );
    digest.mix_u64(valid_roundtrips);
    digest.mix_u64(compressed_roundtrips);
    digest.mix_u64(rejected_corrupt);
    digest.mix_u64(noise_sessions);
    digest.mix_u64(ZSTD_COMPRESS_MIN_BYTES as u64);
    Ok(digest.finish())
}

// ============================================================================
// Target 4: workflow_migration
// ============================================================================

fn fuzz_workflow_migration(seed: u64, ops: usize) -> Result<u64> {
    const V1_BUILTIN_PROMPT: &str = "Implement the card task in the supplied working directory. Explain your changes and validation in your report.";
    const V8_REVIEW_BUILTIN: &str = "Review the Card diff and earlier results without unrelated edits. Verify correctness, edge cases, and validation coverage, then report findings and remaining concerns with `--state completed` (or `--state blocked` if critical issues require human attention).";

    let mut prng = Prng::from_seed(seed);
    let mut digest = DigestHasher::new(seed);
    let mut upgraded_count: u64 = 0;
    let mut current_idempotent_count: u64 = 0;
    let mut rejected_invalid_schema: u64 = 0;
    let mut malformed_handled: u64 = 0;

    for step in 0..ops {
        // Weighted action mix:
        // 0: valid workflow at schema 1..=CURRENT -> upgrade, parse, idempotence, round-trip
        // 1: unsupported schema version (0, CURRENT+1, 9999, negative) -> must error cleanly
        // 2: mutated / malformed / unknown-field YAML -> zero panics, idempotent if accepted
        let action = prng.weighted_index(&[58, 14, 28]);

        match action {
            0 => {
                let schema_ver =
                    prng.range_inclusive(u64::from(BASELINE), u64::from(CURRENT)) as u32;
                let has_header = prng.bool();
                let is_global = schema_ver >= 9 && prng.chance(Ratio::percent(20));
                let yaml = generate_versioned_workflow_yaml(
                    &mut prng,
                    schema_ver,
                    has_header,
                    is_global,
                    V1_BUILTIN_PROMPT,
                    V8_REVIEW_BUILTIN,
                );

                let res = upgrade_yaml(&yaml).with_context(|| {
                    format!("step {step}: upgrade_yaml failed on generated valid schema {schema_ver} YAML")
                })?;

                if schema_ver == CURRENT {
                    ensure!(
                        res.is_none(),
                        "step {step}: schema CURRENT ({CURRENT}) returned Some from upgrade_yaml"
                    );
                    let mut doc = source::parse(&yaml).with_context(|| {
                        format!("step {step}: source::parse failed on schema CURRENT YAML")
                    })?;
                    ensure!(doc.schema == CURRENT);
                    ensure!(
                        !upgrade(&mut doc)?,
                        "step {step}: upgrade(&mut doc) must return false on CURRENT"
                    );
                    current_idempotent_count += 1;
                    digest.mix_u64(doc.steps.len() as u64);
                } else {
                    let upgraded = res.ok_or_else(|| {
                        anyhow!(
                            "step {step}: schema {schema_ver} (< {CURRENT}) returned None from upgrade_yaml"
                        )
                    })?;
                    if has_header {
                        ensure!(
                            upgraded.starts_with("# Workflow header\n"),
                            "step {step}: leading header comment was lost during migration from v{schema_ver}"
                        );
                    }
                    let mut doc = source::parse(&upgraded).with_context(|| {
                        format!(
                            "step {step}: upgraded YAML from v{schema_ver} failed source::parse"
                        )
                    })?;
                    ensure!(
                        doc.schema == CURRENT,
                        "step {step}: upgraded doc schema {} != {CURRENT}",
                        doc.schema
                    );
                    // Strict idempotence on CURRENT.
                    ensure!(
                        upgrade_yaml(&upgraded)?.is_none(),
                        "step {step}: upgraded YAML from v{schema_ver} is not idempotent"
                    );
                    ensure!(
                        !upgrade(&mut doc)?,
                        "step {step}: upgrade(&mut doc) on upgraded v{schema_ver} returned true"
                    );
                    // Canonical encode -> parse round-trip stability.
                    let reencoded = source::encode(&doc)?;
                    let reparsed = source::parse(&reencoded)?;
                    ensure!(
                        reparsed == doc,
                        "step {step}: encode/parse round-trip diverged after migrating v{schema_ver}"
                    );
                    upgraded_count += 1;
                    digest.mix_u64(u64::from(schema_ver));
                    digest.mix_u64(doc.steps.len() as u64);
                }
            }
            1 => {
                // Invalid schema numbers must fail cleanly without panicking.
                let bad_schema = match prng.index(4) {
                    0 => "0".to_owned(),
                    1 => (CURRENT + 1).to_string(),
                    2 => (CURRENT + 100 + (prng.next_u64() as u32 % 900)).to_string(),
                    _ => "-1".to_owned(),
                };
                let yaml = format!(
                    "schema: {bad_schema}\nid: bad:wf\nname: Bad\non:\n  ev:\n    event: card.column_entered\n    start_at: __end\nsteps:\n  - id: __end\n    uses: complete\n"
                );
                let res = catch_unwind(AssertUnwindSafe(|| upgrade_yaml(&yaml)))
                    .map_err(|_| anyhow!("step {step}: panic on invalid schema {bad_schema}"))?;
                ensure!(
                    res.is_err(),
                    "step {step}: invalid schema {bad_schema} was unexpectedly accepted"
                );
                rejected_invalid_schema += 1;
                digest.mix_u64(rejected_invalid_schema);
            }
            _ => {
                // Malformed / edge / mutated YAML: must never panic.
                let base_ver = prng.range_inclusive(u64::from(BASELINE), u64::from(CURRENT)) as u32;
                let base = generate_versioned_workflow_yaml(
                    &mut prng,
                    base_ver,
                    false,
                    false,
                    V1_BUILTIN_PROMPT,
                    V8_REVIEW_BUILTIN,
                );
                let mutated = match prng.index(6) {
                    0 => {
                        // Truncate at a random byte boundary aligned to UTF-8.
                        let cut = prng.index(base.len().max(1));
                        let mut end = cut;
                        while end > 0 && !base.is_char_boundary(end) {
                            end -= 1;
                        }
                        base[..end].to_owned()
                    }
                    1 => {
                        // Inject unknown top-level field (must be rejected by deny_unknown_fields).
                        format!("{base}\nunknown_extra_field: 123\n")
                    }
                    2 => {
                        // Empty or comment-only document.
                        if prng.bool() {
                            String::new()
                        } else {
                            "# only comments\n# nothing else\n".to_owned()
                        }
                    }
                    3 => {
                        // Random ASCII punctuation/control YAML stress.
                        let n = prng.range_inclusive(1, 80) as usize;
                        const ALPHABET: &[u8] = b"ab: -[]{}#\n\t0123\"'\\!*&";
                        let mut s = String::with_capacity(n);
                        for _ in 0..n {
                            s.push(*prng.choose(ALPHABET) as char);
                        }
                        s
                    }
                    4 => {
                        // Duplicate/corrupt scalar types.
                        base.replace("uses: agent", "uses: [1, 2, 3]")
                    }
                    _ => {
                        // Deeply nested brackets.
                        let depth = prng.range_inclusive(4, 24) as usize;
                        format!("{}{}", "[".repeat(depth), "]".repeat(depth))
                    }
                };
                let res = catch_unwind(AssertUnwindSafe(|| upgrade_yaml(&mutated)))
                    .map_err(|_| anyhow!("step {step}: panic in upgrade_yaml on malformed YAML"))?;
                let _ =
                    catch_unwind(AssertUnwindSafe(|| source::parse(&mutated))).map_err(|_| {
                        anyhow!("step {step}: panic in source::parse on malformed YAML")
                    })?;
                if let Ok(Some(upgraded)) = res {
                    ensure!(
                        upgrade_yaml(&upgraded)?.is_none(),
                        "step {step}: accepted mutated YAML was not idempotent after upgrade"
                    );
                }
                malformed_handled += 1;
                digest.mix_u64(malformed_handled);
            }
        }
    }

    ensure!(
        upgraded_count > 0
            && current_idempotent_count > 0
            && rejected_invalid_schema > 0
            && malformed_handled > 0,
        "workflow_migration fuzzer missed expected paths (upgraded={upgraded_count}, current={current_idempotent_count}, invalid_schema={rejected_invalid_schema}, malformed={malformed_handled})"
    );
    digest.mix_u64(upgraded_count);
    digest.mix_u64(current_idempotent_count);
    digest.mix_u64(rejected_invalid_schema);
    digest.mix_u64(malformed_handled);
    Ok(digest.finish())
}

fn generate_versioned_workflow_yaml(
    prng: &mut Prng,
    schema_ver: u32,
    has_header: bool,
    is_global: bool,
    v1_builtin: &str,
    v8_review_builtin: &str,
) -> String {
    let mut out = String::with_capacity(512);
    if has_header {
        out.push_str("# Workflow header\n");
    }
    out.push_str(&format!("schema: {schema_ver}\n"));
    out.push_str("id: fuzz:workflow\n");
    out.push_str("name: Fuzz Workflow\n");
    if is_global {
        out.push_str("scope: global\n");
    }
    if prng.bool() {
        out.push_str("env:\n  FOO: bar\n");
    }

    // `on:` trigger block
    out.push_str("on:\n");
    if schema_ver >= 8 && prng.chance(Ratio::percent(30)) {
        out.push_str("  nightly:\n    event: schedule\n    cron: \"0 3 * * *\"\n");
        if schema_ver < 15 && prng.bool() {
            out.push_str("    timezone: local\n");
        }
        out.push_str("    start_at: step_a\n");
    } else {
        out.push_str("  trigger:\n    event: card.column_entered\n    start_at: step_a\n");
        out.push_str("    match:\n      column: develop\n");
        if schema_ver >= 11 && prng.bool() {
            out.push_str("      repository: \"  acme/repo  \"\n");
        }
    }

    // `steps:` block tailored to exercise migrations across versions 1..=16.
    out.push_str("steps:\n");
    match prng.index(4) {
        0 => {
            // Agent step with legacy or current fields.
            out.push_str("  - id: step_a\n    uses: agent\n    with:\n");
            if schema_ver < 15 {
                let role = *prng.choose(&["developer", "reviewer", "codex", "custom-bot"]);
                let key = if schema_ver >= 13 && prng.bool() {
                    "default_agent"
                } else {
                    "profile"
                };
                out.push_str(&format!("      {key}: {role}\n"));
            } else if prng.bool() {
                out.push_str("      runtime: codex\n");
            }
            if schema_ver < 3 && prng.bool() {
                out.push_str(&format!("      instruction: \"{v1_builtin}\"\n"));
            } else if schema_ver < 10 && prng.bool() {
                out.push_str(&format!("      instruction: \"{v8_review_builtin}\"\n"));
            } else {
                out.push_str("      instruction: Custom check instruction.\n");
            }
            out.push_str("    next: __end\n");
        }
        1 => {
            // Deliver step exercising v4, v5, v7, v15.
            out.push_str("  - id: step_a\n    uses: deliver\n    with:\n");
            if schema_ver < 15 && prng.bool() {
                out.push_str("      profile: merger\n");
            }
            let strategy = *prng.choose(&["rebase", "squash", "merge"]);
            out.push_str(&format!("      strategy: {strategy}\n"));
            if schema_ver < 7 {
                out.push_str("      batch_size: 5\n");
                out.push_str("      test_command: \"   \"\n");
            } else if prng.bool() {
                out.push_str("      batch_size: 10\n");
            }
            out.push_str("    next: __end\n");
        }
        2 => {
            // Script step exercising v6 and v16.
            out.push_str("  - id: step_a\n    uses: script\n");
            if schema_ver < 6 {
                out.push_str("    with:\n      run: echo ok\n    continue_on_error: false\n");
            } else {
                out.push_str("    run: echo ok\n");
            }
            if schema_ver < 16 && prng.bool() {
                out.push_str("    max_reworks: 1\n");
            }
            out.push_str("    next: __end\n");
        }
        _ => {
            // Parallel or bot.post step exercising v14 and v16.
            if schema_ver >= 14 && prng.bool() {
                out.push_str("  - id: step_a\n    uses: bot.post\n    with:\n      bot: \" helper \"\n      message: hello\n");
                if schema_ver < 14 {
                    out.push_str("      title: \"\"\n");
                }
                out.push_str("    next: __end\n");
            } else {
                out.push_str("  - id: step_a\n    uses: parallel\n    with:\n");
                if schema_ver < 16 {
                    out.push_str("      mode: read_only\n      failure_policy: allow_partial\n      publish_draft: true\n");
                }
                out.push_str("      branches: []\n    next: __end\n");
            }
        }
    }
    out.push_str("  - id: __end\n    uses: complete\n");
    out
}
