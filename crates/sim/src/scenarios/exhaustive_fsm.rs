//! Exhaustive small-FSM verification scenario (`exhaustive_fsm`).
//!
//! Uses [`crate::exhaustigen::Gen`] and [`crate::prng::Prng`] / [`crate::prng::Ratio`] to
//! exhaustively verify:
//! 1. Real `canban_sync::Outbox` + `canban_sync::replay` state-machine permutations across
//!    thousands of reachable sequences (FIFO per-card ordering, `dst_assert!` legality,
//!    exact state counts, attempts monotonicity, and crash-recovery normalization).
//! 2. Zero-float `Prng` + `Ratio` determinism, exact boundary guarantees (`0/1` never fires,
//!    `1/1` always fires), `shuffle` multiset preservation, and `weighted_index` sanity.
//! 3. Real `canban_workflow_engine::runtime::WorkflowTx::record_parallel_branch_outcome`
//!    concurrent workflow-gate ordering permutations (order-independence / confluence under
//!    `AllowPartial` + `min_quorum`, and immediate cancellation under `FailFast`).

use crate::{
    exhaustigen::Gen,
    prng::{Prng, Ratio},
    trace::{self, EventTrace},
};
use anyhow::{Result, anyhow, bail, ensure};
use canban_storage::{Store, StoreOptions};
use canban_sync::{
    MAX_OUTBOX_OPS, Mutation, MutationKind, MutationState, Outbox, UpdateBase,
    replay::{
        DrainReport, FinishOutcome, StepAction, StepDelivery, finish_step, prepare_next_step,
    },
};
use canban_types::{
    Card, ParallelBranch, ParallelFailurePolicy, ParallelMode, Snapshot, WorkflowDefinition,
    WorkflowRun, WorkflowScope, WorkflowStep, WorkspaceSettings, check_mark,
};
use canban_workflow_engine::runtime::{ParallelBarrierResult, ParallelBranchOutcome, WorkflowTx};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const OUTBOX_MAX_DEPTH: usize = 5;

pub fn run(seed: u64) -> Result<u64> {
    ensure!(
        canban_sync::DST_ASSERT,
        "exhaustive_fsm requires canban-sync `dst-assert` feature to be enabled"
    );
    ensure!(
        canban_types::DST_MARKS_ENABLED,
        "exhaustive_fsm requires canban-types `dst-marks` feature to be enabled"
    );

    let mut trace = EventTrace::new(seed, "exhaustive_fsm");
    trace.mix_u64(seed);

    let outbox_digest = verify_outbox_fsm_exhaustive(&mut trace)?;
    trace.mix_u64(outbox_digest);
    trace::record_coverage_hit("exhaustive.outbox_fsm_verified");
    trace::record_coverage_hit("dst_marks.verified");

    let prng_digest = verify_prng_and_ratio(seed, &mut trace)?;
    trace.mix_u64(prng_digest);
    trace::record_coverage_hit("prng.ratio_verified");

    let gate_digest = verify_workflow_gate_permutations(&mut trace)?;
    trace.mix_u64(gate_digest);
    trace::record_coverage_hit("exhaustive.gate_fsm_verified");

    Ok(trace.digest())
}

fn make_snapshot_two_cards() -> Snapshot {
    let mut snap = Snapshot::default();
    for (id, num, title) in [("c1", 1u64, "Card One"), ("c2", 2u64, "Card Two")] {
        let card: Card = serde_json::from_value(json!({
            "id": id,
            "project_id": "p1",
            "number": num,
            "title": title,
            "body": "initial-body",
            "stage": "backlog",
            "revision": 1,
            "created_at": 100,
            "created_by": "user",
        }))
        .expect("valid synthetic Card");
        snap.cards.push(card);
    }
    snap
}

fn make_card_update_mutation(
    id: &str,
    card_id: &str,
    base_title: &str,
    new_title: &str,
    created_at: u64,
) -> Mutation {
    let params = json!({
        "card_id": card_id,
        "title": new_title,
        "request_key": id,
    });
    Mutation {
        id: id.to_owned(),
        host_id: "remote-a".to_owned(),
        card_id: card_id.to_owned(),
        kind: MutationKind::UpdateCard,
        params,
        base: UpdateBase {
            title: Some(base_title.to_owned()),
            body: None,
        },
        sent_params: Value::Null,
        retry_same_params: false,
        state: MutationState::Queued,
        created_at,
        attempts: 0,
    }
}

fn make_comment_mutation(id: &str, card_id: &str, created_at: u64) -> Mutation {
    let params = json!({
        "card_id": card_id,
        "body": format!("comment-{id}"),
        "request_key": id,
    });
    Mutation {
        id: id.to_owned(),
        host_id: "remote-a".to_owned(),
        card_id: card_id.to_owned(),
        kind: MutationKind::AddComment,
        params,
        base: UpdateBase::default(),
        sent_params: Value::Null,
        retry_same_params: false,
        state: MutationState::Queued,
        created_at,
        attempts: 0,
    }
}

fn check_outbox_invariants(
    outbox: &Outbox,
    max_attempts_seen: &mut BTreeMap<String, u32>,
    in_flight_id: Option<&str>,
    context: &str,
) -> Result<()> {
    let mut queued = 0usize;
    let mut in_flight = 0usize;
    let mut conflict = 0usize;
    let mut failed = 0usize;
    let mut expected_blocked = BTreeSet::new();
    let mut last_created_by_card: BTreeMap<&str, u64> = BTreeMap::new();
    let mut seen_ids = BTreeSet::new();

    for op in &outbox.ops {
        ensure!(
            seen_ids.insert(op.id.as_str()),
            "[{context}] duplicate mutation id in outbox: {}",
            op.id
        );

        // Per-card FIFO ordering: timestamps of remaining ops for each card are strictly increasing.
        if let Some(&prev_ts) = last_created_by_card.get(op.card_id.as_str()) {
            ensure!(
                op.created_at > prev_ts,
                "[{context}] per-card FIFO ordering violated for card {}: {} <= {}",
                op.card_id,
                op.created_at,
                prev_ts
            );
        }
        last_created_by_card.insert(op.card_id.as_str(), op.created_at);

        // Attempts monotonicity: attempts for a surviving op can never regress.
        let prev_attempts = max_attempts_seen.get(&op.id).copied().unwrap_or(0);
        ensure!(
            op.attempts >= prev_attempts,
            "[{context}] attempts regressed for {}: {} < {}",
            op.id,
            op.attempts,
            prev_attempts
        );
        max_attempts_seen.insert(op.id.clone(), op.attempts);

        match &op.state {
            MutationState::Queued => queued += 1,
            MutationState::InFlight => {
                in_flight += 1;
                ensure!(
                    in_flight_id == Some(op.id.as_str()),
                    "[{context}] unexpected InFlight op {} (expected {:?})",
                    op.id,
                    in_flight_id
                );
            }
            MutationState::Conflict { .. } => {
                conflict += 1;
                expected_blocked.insert(op.block_key());
            }
            MutationState::Failed { .. } => {
                failed += 1;
                expected_blocked.insert(op.block_key());
            }
        }
    }

    // Exact state counts and blocked set parity.
    ensure!(
        outbox.len() == queued + in_flight + conflict + failed,
        "[{context}] outbox len mismatch"
    );
    ensure!(
        in_flight <= 1,
        "[{context}] at most one InFlight op permitted, found {in_flight}"
    );
    if in_flight_id.is_some() {
        ensure!(
            in_flight == 1,
            "[{context}] expected tracked InFlight op {:?} to exist in outbox",
            in_flight_id
        );
    }
    ensure!(
        outbox.conflict_count() == conflict + failed,
        "[{context}] conflict_count mismatch: {} != {}",
        outbox.conflict_count(),
        conflict + failed
    );
    ensure!(
        outbox.blocked_cards() == expected_blocked,
        "[{context}] blocked_cards mismatch: {:?} != {:?}",
        outbox.blocked_cards(),
        expected_blocked
    );
    Ok(())
}

/// Exhaustively enumerates all reachable 5-step action sequences on a real `canban_sync::Outbox`
/// over 2 cards (`c1`, `c2`), exercising enqueue, `prepare_next_step`, `finish_step`
/// (ok / conflict / failed / connection_error), discard, and crash-recovery normalization.
fn verify_outbox_fsm_exhaustive(trace: &mut EventTrace) -> Result<u64> {
    let m_crash = check_mark("outbox.crash_recovery_requeues_inflight");
    let m_conflict = check_mark("outbox.conflict_blocks_card_fifo");
    let m_conn = check_mark("outbox.retry_transient_connection_error");
    let m_idem = check_mark("outbox.idempotent_retry_reuses_key");
    let m_discard = check_mark("outbox.discard_unblocks_card_fifo");
    let m_skip = check_mark("outbox.blocked_card_skipped_fifo");
    let m_cap_unused = check_mark("outbox.queue_cap_enforced");

    let mut g = Gen::new();
    let mut sequences: u64 = 0;
    let mut total_steps: u64 = 0;
    let mut sends: u64 = 0;
    let mut applied: u64 = 0;
    let mut conflicts: u64 = 0;
    let mut failures: u64 = 0;
    let mut conn_errors: u64 = 0;
    let mut recoveries: u64 = 0;
    let mut discards: u64 = 0;

    while !g.done() {
        sequences += 1;
        let mut outbox = Outbox::new_in_memory();
        let mut snapshot = make_snapshot_two_cards();
        let mut blocked = BTreeSet::new();
        let mut report = DrainReport::default();
        let mut max_attempts_seen: BTreeMap<String, u32> = BTreeMap::new();
        let mut in_flight: Option<(String, String)> = None; // (mutation_id, card_id)
        let mut seq_counter: u64 = 0;

        for step in 0..OUTBOX_MAX_DEPTH {
            total_steps += 1;
            if let Some((mut_id, card_id)) = in_flight.clone() {
                // An op is currently InFlight: enumerate all valid completions + crash + concurrent enqueue.
                let action = g.int_inclusive(5);
                match action {
                    0 => {
                        // finish_ok
                        let reply = if let Some(card) =
                            snapshot.cards.iter().find(|c| c.id == card_id).cloned()
                        {
                            let mut next = card;
                            next.revision += 1;
                            if let Some(op) = outbox.ops.iter().find(|o| o.id == mut_id)
                                && let Some(title) = op.params.get("title").and_then(Value::as_str)
                            {
                                next.title = title.to_owned();
                            }
                            serde_json::to_value(next)?
                        } else {
                            json!({ "ok": true })
                        };
                        let outcome = finish_step(
                            &mut outbox,
                            &mut snapshot,
                            &mut_id,
                            StepDelivery::Reply(reply),
                            &mut blocked,
                            &mut report,
                        );
                        ensure!(
                            outcome == FinishOutcome::Continue,
                            "finish_ok must return FinishOutcome::Continue, got {outcome:?}"
                        );
                        ensure!(
                            !outbox.ops.iter().any(|o| o.id == mut_id),
                            "finish_ok must remove completed mutation {mut_id}"
                        );
                        in_flight = None;
                        applied += 1;
                    }
                    1 => {
                        // finish_conflict (via revision_conflict + concurrently modified card title)
                        let mut fresh = snapshot.clone();
                        if let Some(card) = fresh.cards.iter_mut().find(|c| c.id == card_id) {
                            card.revision += 10;
                            card.title = format!("server-concurrent-{step}");
                        }
                        let op_kind = outbox.ops.iter().find(|o| o.id == mut_id).map(|o| o.kind);
                        let outcome = finish_step(
                            &mut outbox,
                            &mut snapshot,
                            &mut_id,
                            StepDelivery::RejectedWithSnapshot {
                                error: anyhow!("revision_conflict: stale revision"),
                                snapshot: Box::new(fresh),
                                allow_revision_rebuild: false,
                            },
                            &mut blocked,
                            &mut report,
                        );
                        if op_kind == Some(MutationKind::UpdateCard) {
                            let op = outbox
                                .ops
                                .iter()
                                .find(|o| o.id == mut_id)
                                .ok_or_else(|| anyhow!("conflicted update disappeared"))?;
                            ensure!(
                                matches!(op.state, MutationState::Conflict { .. }),
                                "expected Conflict state on concurrent title edit, got {:?}",
                                op.state
                            );
                            conflicts += 1;
                        } else {
                            // AddComment is not field-merged; with allow_revision_rebuild=false it defers as Queued.
                            ensure!(
                                outcome == FinishOutcome::Deferred,
                                "expected Deferred for AddComment revision_conflict, got {outcome:?}"
                            );
                        }
                        in_flight = None;
                    }
                    2 => {
                        // finish_failed
                        let outcome = finish_step(
                            &mut outbox,
                            &mut snapshot,
                            &mut_id,
                            StepDelivery::Rejected(anyhow!("validation failed: invalid payload")),
                            &mut blocked,
                            &mut report,
                        );
                        ensure!(
                            outcome == FinishOutcome::Continue,
                            "finish_failed must return Continue, got {outcome:?}"
                        );
                        let op = outbox
                            .ops
                            .iter()
                            .find(|o| o.id == mut_id)
                            .ok_or_else(|| anyhow!("failed op disappeared"))?;
                        ensure!(
                            matches!(op.state, MutationState::Failed { .. }),
                            "expected Failed state, got {:?}",
                            op.state
                        );
                        in_flight = None;
                        failures += 1;
                    }
                    3 => {
                        // finish_connection_error
                        let outcome = finish_step(
                            &mut outbox,
                            &mut snapshot,
                            &mut_id,
                            StepDelivery::ConnectionError(anyhow!("transport reset by peer")),
                            &mut blocked,
                            &mut report,
                        );
                        ensure!(
                            outcome == FinishOutcome::StopConnection,
                            "finish_connection_error must return StopConnection, got {outcome:?}"
                        );
                        let op = outbox
                            .ops
                            .iter()
                            .find(|o| o.id == mut_id)
                            .ok_or_else(|| anyhow!("connection-error op disappeared"))?;
                        ensure!(
                            matches!(op.state, MutationState::Queued) && op.retry_same_params,
                            "connection error must reset op to Queued with retry_same_params=true"
                        );
                        in_flight = None;
                        conn_errors += 1;
                    }
                    4 => {
                        // crash_recovery while InFlight: serialize and reload via Outbox::from_json_bytes
                        let pre_len = outbox.len();
                        let pre_sent = outbox
                            .ops
                            .iter()
                            .find(|o| o.id == mut_id)
                            .map(|o| o.sent_params.clone())
                            .unwrap_or(Value::Null);
                        let bytes = outbox.to_json_bytes()?;
                        outbox = Outbox::from_json_bytes(&bytes)?;
                        blocked = outbox.blocked_cards();
                        in_flight = None;
                        ensure!(
                            outbox.len() == pre_len,
                            "crash recovery changed outbox length: {} != {pre_len}",
                            outbox.len()
                        );
                        ensure!(
                            !outbox
                                .ops
                                .iter()
                                .any(|o| matches!(o.state, MutationState::InFlight)),
                            "crash recovery left an InFlight op un-normalized"
                        );
                        let recovered = outbox
                            .ops
                            .iter()
                            .find(|o| o.id == mut_id)
                            .ok_or_else(|| anyhow!("recovered op {mut_id} missing"))?;
                        ensure!(
                            matches!(recovered.state, MutationState::Queued)
                                && recovered.retry_same_params
                                && recovered.sent_params == pre_sent,
                            "crash recovery failed to normalize InFlight -> Queued with retry_same_params & sent_params"
                        );
                        recoveries += 1;
                    }
                    5 => {
                        // Enqueue a new mutation on the OTHER card while one is InFlight.
                        seq_counter += 1;
                        let other_card = if card_id == "c1" { "c2" } else { "c1" };
                        let new_id = format!("m-{sequences}-{step}-{seq_counter}");
                        let op = make_comment_mutation(&new_id, other_card, 1000 + seq_counter);
                        let (_, coalesced) = outbox.enqueue(op)?;
                        ensure!(!coalesced, "AddComment should not coalesce");
                    }
                    _ => unreachable!(),
                }
            } else {
                // No op is currently InFlight: enumerate enqueue on c1/c2, begin_drain, discard, crash_recovery.
                let action = g.int_inclusive(4);
                match action {
                    0 => {
                        // Enqueue UpdateCard on c1 (may conflict if c1 title diverged, or send cleanly).
                        seq_counter += 1;
                        let id = format!("m-c1-{sequences}-{step}-{seq_counter}");
                        let base_title = snapshot
                            .cards
                            .iter()
                            .find(|c| c.id == "c1")
                            .map(|c| c.title.as_str())
                            .unwrap_or("Card One");
                        let op = make_card_update_mutation(
                            &id,
                            "c1",
                            base_title,
                            &format!("c1-edit-{seq_counter}"),
                            1000 + seq_counter,
                        );
                        outbox.enqueue(op)?;
                    }
                    1 => {
                        // Enqueue AddComment on c2.
                        seq_counter += 1;
                        let id = format!("m-c2-{sequences}-{step}-{seq_counter}");
                        let op = make_comment_mutation(&id, "c2", 1000 + seq_counter);
                        outbox.enqueue(op)?;
                    }
                    2 => {
                        // begin_drain (`prepare_next_step`): verify FIFO head selection per card!
                        let action =
                            prepare_next_step(&mut outbox, &snapshot, &mut blocked, &mut report);
                        if let StepAction::Send { mutation_id, .. } = action {
                            let sent_pos = outbox
                                .ops
                                .iter()
                                .position(|o| o.id == mutation_id)
                                .ok_or_else(|| anyhow!("sent mutation missing from outbox"))?;
                            let sent_card = outbox.ops[sent_pos].card_id.clone();
                            // Assert strict per-card FIFO: no earlier op in outbox has the same block_key!
                            let sent_key = outbox.ops[sent_pos].block_key();
                            for earlier in &outbox.ops[..sent_pos] {
                                ensure!(
                                    earlier.block_key() != sent_key,
                                    "FIFO violation: sent {} on {} while earlier {} is still ahead in outbox",
                                    mutation_id,
                                    sent_key,
                                    earlier.id
                                );
                            }
                            in_flight = Some((mutation_id, sent_card));
                            sends += 1;
                        }
                    }
                    3 => {
                        // Discard the first blocked op (or head op if none blocked), unblocking that card.
                        let target_id = outbox
                            .ops
                            .iter()
                            .find(|o| {
                                matches!(
                                    o.state,
                                    MutationState::Conflict { .. } | MutationState::Failed { .. }
                                )
                            })
                            .or_else(|| outbox.ops.first())
                            .map(|o| o.id.clone());
                        if let Some(id) = target_id {
                            let removed = outbox.remove_by_id(&id)?;
                            ensure!(removed.is_some(), "discard failed to remove {id}");
                            blocked = outbox.blocked_cards();
                            discards += 1;
                        }
                    }
                    4 => {
                        // Crash recovery while idle: must preserve all queued/conflict/failed ops identically.
                        let pre_ops = outbox.ops.clone();
                        let bytes = outbox.to_json_bytes()?;
                        outbox = Outbox::from_json_bytes(&bytes)?;
                        ensure!(
                            outbox.ops == pre_ops,
                            "idle crash recovery mutated persisted outbox ops"
                        );
                        blocked = outbox.blocked_cards();
                        recoveries += 1;
                    }
                    _ => unreachable!(),
                }
            }

            check_outbox_invariants(
                &outbox,
                &mut max_attempts_seen,
                in_flight.as_ref().map(|(id, _)| id.as_str()),
                &format!("seq={sequences} step={step}"),
            )?;
        }
    }

    ensure!(
        sequences >= 3_000,
        "expected thousands of exhaustive outbox sequences, got {sequences}"
    );
    ensure!(
        sends > 0
            && applied > 0
            && conflicts > 0
            && failures > 0
            && conn_errors > 0
            && recoveries > 0
            && discards > 0,
        "exhaustive outbox exploration missed a transition class: sends={sends} applied={applied} conflicts={conflicts} failures={failures} conn_errors={conn_errors} recoveries={recoveries} discards={discards}"
    );

    // Production-to-DST requirements traceability checks for every exercised outbox branch.
    m_crash.expect_hit().map_err(anyhow::Error::msg)?;
    m_conflict.expect_hit().map_err(anyhow::Error::msg)?;
    m_conn.expect_hit().map_err(anyhow::Error::msg)?;
    m_idem.expect_hit().map_err(anyhow::Error::msg)?;
    m_discard.expect_hit().map_err(anyhow::Error::msg)?;
    m_skip.expect_hit().map_err(anyhow::Error::msg)?;
    m_cap_unused.expect_not_hit().map_err(anyhow::Error::msg)?;

    // Targeted check for CreateCard + UpdateCard coalescing.
    let m_coalesce = check_mark("outbox.coalesce_update_into_create");
    let mut coalesce_outbox = Outbox::new_in_memory();
    coalesce_outbox.enqueue(Mutation {
        id: "m-coal-create".into(),
        host_id: "remote-a".into(),
        card_id: "c-coal".into(),
        kind: MutationKind::CreateCard,
        params: json!({
            "id": "c-coal",
            "project_id": "p1",
            "title": "Init",
            "body": "B0",
            "request_key": "m-coal-create",
        }),
        base: UpdateBase::default(),
        sent_params: Value::Null,
        retry_same_params: false,
        state: MutationState::Queued,
        created_at: 1,
        attempts: 0,
    })?;
    let (_, coalesced) = coalesce_outbox.enqueue(make_card_update_mutation(
        "m-coal-upd",
        "c-coal",
        "Init",
        "Updated",
        2,
    ))?;
    ensure!(
        coalesced && coalesce_outbox.len() == 1,
        "expected UpdateCard to coalesce into queued CreateCard"
    );
    m_coalesce.expect_hit().map_err(anyhow::Error::msg)?;

    // Targeted check for queue-cap enforcement (`MAX_OUTBOX_OPS`).
    let m_cap = check_mark("outbox.queue_cap_enforced");
    let mut cap_outbox = Outbox::new_in_memory();
    for i in 0..MAX_OUTBOX_OPS {
        let op = make_comment_mutation(&format!("cap-{i}"), &format!("card-{i}"), 10 + i as u64);
        cap_outbox.enqueue(op)?;
    }
    let overflow = make_comment_mutation("cap-overflow", "card-overflow", 99_999);
    ensure!(
        cap_outbox.enqueue(overflow).is_err(),
        "expected Outbox::enqueue to reject beyond MAX_OUTBOX_OPS"
    );
    m_cap.expect_hit().map_err(anyhow::Error::msg)?;

    trace.record_actor(
        0,
        0,
        "exhaustive",
        "outbox_fsm",
        format!(
            "sequences={sequences} steps={total_steps} sends={sends} applied={applied} conflicts={conflicts} failures={failures} conn_errors={conn_errors} recoveries={recoveries} discards={discards}"
        ),
    );
    Ok(sequences
        ^ total_steps.rotate_left(7)
        ^ sends.rotate_left(13)
        ^ applied.rotate_left(19)
        ^ conflicts.rotate_left(25)
        ^ failures.rotate_left(31)
        ^ conn_errors.rotate_left(37)
        ^ recoveries.rotate_left(43)
        ^ discards.rotate_left(49))
}

/// Verifies zero-float `Prng` + `Ratio` determinism, exact boundary probabilities,
/// unbiased ranges, `shuffle` multiset preservation, and `weighted_index` distribution.
fn verify_prng_and_ratio(seed: u64, trace: &mut EventTrace) -> Result<u64> {
    let mut a = Prng::from_seed(seed);
    let mut b = Prng::from_seed(seed);
    let mut mix: u64 = 0;

    // 1. Exact determinism across two independent instances.
    for _ in 0..1_000 {
        let va = a.next_u64();
        let vb = b.next_u64();
        ensure!(va == vb, "Prng::next_u64 determinism mismatch");
        ensure!(a.bool() == b.bool(), "Prng::bool determinism mismatch");
        let ia = a.int_inclusive(97);
        let ib = b.int_inclusive(97);
        ensure!(ia == ib && ia <= 97, "Prng::int_inclusive mismatch");
        let ra = a.range_inclusive(10, 42);
        let rb = b.range_inclusive(10, 42);
        ensure!(
            ra == rb && (10..=42).contains(&ra),
            "Prng::range_inclusive mismatch"
        );
        mix = mix.wrapping_mul(6364136223846793005).wrapping_add(va);
    }

    // 2. Exact boundary guarantees for Ratio::zero() and Ratio::new(1, 1).
    let trials = 10_000u64;
    let mut hits_50 = 0u64;
    let mut hits_10 = 0u64;
    for _ in 0..trials {
        ensure!(!a.chance(Ratio::zero()), "Ratio::zero() fired unexpectedly");
        ensure!(
            a.chance(Ratio::new(1, 1)),
            "Ratio::new(1, 1) failed to fire"
        );
        ensure!(
            a.chance(Ratio::new(u64::MAX, u64::MAX)),
            "Ratio::new(u64::MAX, u64::MAX) failed to fire"
        );
        if a.chance(Ratio::percent(50)) {
            hits_50 += 1;
        }
        if a.chance(Ratio::new(1, 10)) {
            hits_10 += 1;
        }
    }
    ensure!(
        (4_500..=5_500).contains(&hits_50),
        "Ratio::percent(50) out of sanity band: {hits_50}/{trials}"
    );
    ensure!(
        (700..=1_300).contains(&hits_10),
        "Ratio::new(1, 10) out of sanity band: {hits_10}/{trials}"
    );

    // 3. Deterministic shuffle & choose preserving exact multiset.
    let mut s1 = [0u32, 1, 2, 3, 4, 5, 6, 7, 8, 9];
    let mut s2 = s1;
    let mut p1 = Prng::from_seed(seed ^ 0xA5A5_5A5A);
    let mut p2 = Prng::from_seed(seed ^ 0xA5A5_5A5A);
    p1.shuffle(&mut s1);
    p2.shuffle(&mut s2);
    ensure!(s1 == s2, "Prng::shuffle determinism mismatch");
    ensure!(
        p1.choose(&s1) == p2.choose(&s2),
        "Prng::choose determinism mismatch"
    );
    let mut sorted = s1;
    sorted.sort_unstable();
    ensure!(
        sorted == [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        "Prng::shuffle corrupted multiset: {s1:?}"
    );

    // 4. weighted_index determinism & zero-weight exclusion.
    let weights = [0u64, 10, 0, 30, 0];
    let mut counts = [0u64; 5];
    for _ in 0..4_000 {
        let i1 = p1.weighted_index(&weights);
        let i2 = p2.weighted_index(&weights);
        ensure!(i1 == i2, "Prng::weighted_index determinism mismatch");
        ensure!(
            weights[i1] > 0,
            "Prng::weighted_index selected zero-weight index {i1}"
        );
        counts[i1] += 1;
    }
    ensure!(
        counts[0] == 0 && counts[2] == 0 && counts[4] == 0,
        "zero-weight entries were selected: {counts:?}"
    );
    ensure!(
        (750..=1_250).contains(&counts[1]) && (2_750..=3_250).contains(&counts[3]),
        "weighted_index distribution out of sanity band: {counts:?}"
    );

    trace.record_actor(
        0,
        0,
        "prng",
        "ratio_verified",
        format!(
            "hits_50={hits_50}/{trials} hits_10={hits_10}/{trials} weighted=({},{})",
            counts[1], counts[3]
        ),
    );
    Ok(mix ^ hits_50.rotate_left(11) ^ hits_10.rotate_left(23) ^ counts[1] ^ counts[3])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BranchSpec {
    Approve,
    RequestChanges,
    Comment,
    Failed,
}

impl BranchSpec {
    fn to_outcome(self, idx: usize) -> ParallelBranchOutcome {
        match self {
            Self::Approve => ParallelBranchOutcome {
                status: "completed".into(),
                duration_ms: 100 + (idx as u64) * 10,
                verdict: Some("approve".into()),
                summary: format!("b{idx} approved"),
                blocker_count: 0,
                nit_count: 1,
                blocker_lines: Vec::new(),
                error: None,
                artifact_path: None,
            },
            Self::RequestChanges => ParallelBranchOutcome {
                status: "completed".into(),
                duration_ms: 120 + (idx as u64) * 10,
                verdict: Some("request_changes".into()),
                summary: format!("b{idx} found blocker"),
                blocker_count: 1,
                nit_count: 0,
                blocker_lines: vec![format!("b{idx}:blocker")],
                error: None,
                artifact_path: None,
            },
            Self::Comment => ParallelBranchOutcome {
                status: "completed".into(),
                duration_ms: 110 + (idx as u64) * 10,
                verdict: Some("comment".into()),
                summary: format!("b{idx} comment"),
                blocker_count: 0,
                nit_count: 2,
                blocker_lines: Vec::new(),
                error: None,
                artifact_path: None,
            },
            Self::Failed => ParallelBranchOutcome {
                status: "failed".into(),
                duration_ms: 50,
                verdict: None,
                summary: String::new(),
                blocker_count: 0,
                nit_count: 0,
                blocker_lines: Vec::new(),
                error: Some(format!("b{idx} crashed")),
                artifact_path: None,
            },
        }
    }
}

fn make_parallel_run(
    run_id: &str,
    policy: ParallelFailurePolicy,
    min_quorum: Option<u32>,
) -> WorkflowRun {
    let branches = vec![
        ParallelBranch {
            id: "b0".into(),
            name: Some("B0".into()),
            bot: None,
            runtime: None,
            instruction: "review 0".into(),
            env: BTreeMap::new(),
        },
        ParallelBranch {
            id: "b1".into(),
            name: Some("B1".into()),
            bot: None,
            runtime: None,
            instruction: "review 1".into(),
            env: BTreeMap::new(),
        },
        ParallelBranch {
            id: "b2".into(),
            name: Some("B2".into()),
            bot: None,
            runtime: None,
            instruction: "review 2".into(),
            env: BTreeMap::new(),
        },
    ];
    let mut steps = BTreeMap::new();
    steps.insert(
        "review_gate".into(),
        WorkflowStep::Parallel {
            mode: ParallelMode::ReadOnly,
            failure_policy: policy,
            min_quorum,
            timeout_seconds: 300,
            publish_draft: false,
            branches,
            next: None,
            on_failure: None,
        },
    );
    let definition = WorkflowDefinition {
        id: "wf-gate".into(),
        name: "Gate Exhaustive".into(),
        scope: WorkflowScope::Project,
        columns: Vec::new(),
        entries: BTreeMap::from([("manual".into(), "review_gate".into())]),
        steps,
        env: BTreeMap::new(),
        workspace: WorkspaceSettings::default(),
        max_steps: 20,
        max_reworks: None,
    };
    WorkflowRun {
        id: run_id.to_owned(),
        project_id: "proj-gate".into(),
        card_id: None,
        workflow_id: "wf-gate".into(),
        definition_revision: 1,
        definition,
        state: "waiting_parallel".into(),
        step: Some("review_gate".into()),
        visit: 1,
        terminal_id: None,
        trigger_event_id: None,
        input_digest: "digest".into(),
        inputs: json!({
            "parallel_state": {
                "started_at": 1000,
                "branches": {
                    "b0": { "status": "running" },
                    "b1": { "status": "running" },
                    "b2": { "status": "running" }
                }
            }
        }),
        outputs: BTreeMap::new(),
        history: Vec::new(),
        error: None,
        created_at: 1000,
        updated_at: 1000,
    }
}

/// Exhaustively enumerates all `3! = 6` concurrent branch arrival permutations across
/// all outcome combinations for `AllowPartial` (`min_quorum = 2`) and `FailFast` workflow gates
/// on the real `canban_workflow_engine::runtime::WorkflowTx::record_parallel_branch_outcome`.
fn verify_workflow_gate_permutations(trace: &mut EventTrace) -> Result<u64> {
    let tmp = tempfile::tempdir()?;
    let mut store = Store::open_with_progress_and_options(
        tmp.path(),
        StoreOptions {
            synchronous_off: true,
            ..Default::default()
        },
        |_, _| {},
    )?;
    let project: canban_types::Project = serde_json::from_value(json!({
        "id": "proj-gate",
        "name": "Gate Exhaustive",
        "directory": tmp.path().to_string_lossy(),
        "workflow": canban_types::Workflow::default(),
        "created_at": 1000,
    }))?;
    store.write_silent(|db| db.save(&project))?;

    let specs = [
        BranchSpec::Approve,
        BranchSpec::RequestChanges,
        BranchSpec::Comment,
        BranchSpec::Failed,
    ];
    let branch_ids = ["b0", "b1", "b2"];

    let mut total_gate_runs: u64 = 0;
    let mut allow_partial_checked: u64 = 0;
    let mut fail_fast_checked: u64 = 0;

    // 1. Exhaustively check ALL 4^3 = 64 branch outcome assignments x ALL 3! = 6 arrival orders
    //    under AllowPartial(min_quorum=2): verify strict order-independence (confluence)!
    let mut g_assign = Gen::new();
    while !g_assign.done() {
        let s0 = specs[g_assign.index(specs.len())];
        let s1 = specs[g_assign.index(specs.len())];
        let s2 = specs[g_assign.index(specs.len())];
        let assigned = [s0, s1, s2];

        let mut canonical: Option<(ParallelBarrierResult, String, Option<Value>)> = None;
        let mut perm_count = 0usize;

        let mut g_perm = Gen::new();
        while !g_perm.done() {
            perm_count += 1;
            let mut order = [0usize, 1, 2];
            g_perm.shuffle(&mut order);

            let (final_res, final_state, final_output) = store.write_silent(|db| {
                let tx = WorkflowTx::at(db, 2_000);
                let mut run =
                    make_parallel_run("run-ap", ParallelFailurePolicy::AllowPartial, Some(2));
                db.save(&run)?;

                let mut last_res = ParallelBarrierResult::Pending;
                for (pos, &b_idx) in order.iter().enumerate() {
                    let res = tx.record_parallel_branch_outcome(
                        None,
                        &mut run,
                        branch_ids[b_idx],
                        assigned[b_idx].to_outcome(b_idx),
                    )?;
                    if pos < 2 {
                        ensure!(
                            res == ParallelBarrierResult::Pending,
                            "AllowPartial gate terminated early at pos {pos}: {res:?}"
                        );
                        ensure!(
                            run.state == "waiting_parallel",
                            "AllowPartial gate left waiting_parallel early: {}",
                            run.state
                        );
                    }
                    last_res = res;
                }
                Ok((
                    last_res,
                    run.state.clone(),
                    run.outputs.get("review_gate").cloned(),
                ))
            })?;

            // Verify exact quorum boundary:
            let completed = assigned
                .iter()
                .filter(|&&s| s != BranchSpec::Failed)
                .count();
            let failed = 3 - completed;
            let expected_res = if completed >= 2 {
                ParallelBarrierResult::Finished {
                    succeeded: true,
                    partial: failed > 0,
                }
            } else {
                ParallelBarrierResult::Finished {
                    succeeded: false,
                    partial: false,
                }
            };
            ensure!(
                final_res == expected_res,
                "AllowPartial(min_quorum=2) mismatch for {assigned:?} order {order:?}: got {final_res:?}, expected {expected_res:?}"
            );

            // Verify strict confluence across all 6 arrival permutations!
            if let Some((ref exp_res, ref exp_state, ref exp_out)) = canonical {
                ensure!(
                    &final_res == exp_res && &final_state == exp_state && &final_output == exp_out,
                    "AllowPartial gate is NOT order-independent for {assigned:?} order {order:?}:\n  got: ({final_res:?}, {final_state}, {final_output:?})\n  exp: ({exp_res:?}, {exp_state}, {exp_out:?})"
                );
            } else {
                canonical = Some((final_res, final_state, final_output));
            }
            total_gate_runs += 1;
            allow_partial_checked += 1;
        }
        ensure!(
            perm_count == 6,
            "expected exactly 3! = 6 permutations, got {perm_count}"
        );
    }

    // 2. Exhaustively check ALL 2^3 = 8 pass/fail assignments x ALL 3! = 6 arrival orders
    //    under FailFast: verify immediate cancellation of exact remaining branches!
    let mut g_ff = Gen::new();
    while !g_ff.done() {
        let assigned = [
            if g_ff.bool() {
                BranchSpec::Failed
            } else {
                BranchSpec::Approve
            },
            if g_ff.bool() {
                BranchSpec::Failed
            } else {
                BranchSpec::RequestChanges
            },
            if g_ff.bool() {
                BranchSpec::Failed
            } else {
                BranchSpec::Approve
            },
        ];
        let mut order = [0usize, 1, 2];
        g_ff.shuffle(&mut order);

        store.write_silent(|db| {
            let tx = WorkflowTx::at(db, 3_000);
            let mut run = make_parallel_run("run-ff", ParallelFailurePolicy::FailFast, None);
            db.save(&run)?;

            let mut cancelled = false;
            for (pos, &b_idx) in order.iter().enumerate() {
                let res = tx.record_parallel_branch_outcome(
                    None,
                    &mut run,
                    branch_ids[b_idx],
                    assigned[b_idx].to_outcome(b_idx),
                )?;
                if assigned[b_idx] == BranchSpec::Failed {
                    let expected_remaining: BTreeSet<String> = order[pos + 1..]
                        .iter()
                        .map(|&idx| branch_ids[idx].to_owned())
                        .collect();
                    match res {
                        ParallelBarrierResult::FailFastCancelled { remaining_branches } => {
                            let actual_remaining: BTreeSet<String> =
                                remaining_branches.into_iter().collect();
                            ensure!(
                                actual_remaining == expected_remaining,
                                "FailFast remaining_branches mismatch for {assigned:?} order {order:?}: got {actual_remaining:?}, expected {expected_remaining:?}"
                            );
                            ensure!(
                                run.state != "waiting_parallel",
                                "FailFast left run in waiting_parallel"
                            );
                        }
                        other => {
                            bail!(
                                "FailFast failed to cancel on failing branch {} for {assigned:?} order {order:?}: got {other:?}",
                                branch_ids[b_idx]
                            );
                        }
                    }
                    cancelled = true;
                    break;
                } else if pos < 2 {
                    ensure!(
                        res == ParallelBarrierResult::Pending,
                        "FailFast non-failing branch at pos {pos} did not return Pending: {res:?}"
                    );
                } else {
                    ensure!(
                        res == ParallelBarrierResult::Finished {
                            succeeded: true,
                            partial: false,
                        },
                        "FailFast all-succeeding run mismatch: {res:?}"
                    );
                }
            }
            let any_failed = assigned.contains(&BranchSpec::Failed);
            ensure!(
                cancelled == any_failed,
                "FailFast cancellation mismatch: cancelled={cancelled} any_failed={any_failed}"
            );
            Ok(())
        })?;
        total_gate_runs += 1;
        fail_fast_checked += 1;
    }

    ensure!(
        allow_partial_checked == 64 * 6 && fail_fast_checked == 8 * 6,
        "unexpected exhaustive gate permutation counts: allow_partial={allow_partial_checked} fail_fast={fail_fast_checked}"
    );

    trace.record_actor(
        0,
        0,
        "exhaustive",
        "gate_fsm",
        format!(
            "total_runs={total_gate_runs} allow_partial={allow_partial_checked} fail_fast={fail_fast_checked}"
        ),
    );
    Ok(total_gate_runs ^ allow_partial_checked.rotate_left(9) ^ fail_fast_checked.rotate_left(17))
}
