//! Unified merge-queue delivery coordinator shared by single-card (`review.rs`) and batch
//! (`merge_batch.rs`) delivery pipelines.
//!
//! Owns the cross-cutting merge-queue invariants:
//! - `WorkflowStep::Deliver` + `run.inputs` configuration resolution (`DeliverConfig`),
//! - Agent readiness / settle-window checks (`card_agent_busy_or_settling`),
//! - Main-checkout lock acquisition + upstream target sync + `DeliveryError::MainCheckoutBusy`
//!   classification (`DeliveryCoordinator::acquire_checkout_and_sync`),
//! - Atomic `queue_pause_reason` / `hold_delivery` / `complete_delivery` transitions with
//!   consistent event emission, and
//! - Post-merge `Card` delivery stamping + upstream push outcome finalization
//!   (`PushOutcome` + `finalize_card_delivery_in_tx`).

use super::*;
use canban_workspaces::review::DeliveryError;

/// Maximum grace window for a connected Agent that already reported `completed` to
/// finish wrapping up its interactive turn before Queue Merge integrates the worktree.
const DELIVERY_AGENT_SETTLE_MS: u64 = 180_000;

const USER_HOLD_DELIVERY_REASON: &str = "Auto-merge held by user; approve or resume to merge";

fn format_queue_waiting_reason(raw_reason: &str) -> String {
    format!("Merge queue waiting: {raw_reason}")
}

fn apply_queue_pause_reason_in_tx(
    db: Db<'_>,
    run: &mut WorkflowRun,
    reason: Option<&str>,
    now_ms: u64,
) -> Result<bool> {
    let prev = run.queue_pause_reason().map(str::to_owned);
    let next = reason.map(str::trim).filter(|s| !s.is_empty());
    if prev.as_deref() == next {
        return Ok(false);
    }
    if let Some(msg) = next {
        run.inputs["queue_pause_reason"] = json!(msg);
    } else if let Some(obj) = run.inputs.as_object_mut() {
        obj.remove("queue_pause_reason");
    }
    run.updated_at = now_ms;
    db.save(run)?;
    Ok(true)
}

pub(crate) fn trimmed_opt(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// Resolved delivery settings for a `WorkflowRun` currently at a `WorkflowStep::Deliver` step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeliverConfig {
    pub(crate) target_branch: Option<String>,
    pub(crate) strategy: MergeStrategy,
    pub(crate) sync_upstream: bool,
    pub(crate) batch_size: u32,
    pub(crate) test_command: Option<String>,
    pub(crate) conflict_bot: Option<String>,
    pub(crate) conflict_runtime: Option<String>,
    pub(crate) max_conflict_attempts: u32,
}

impl DeliverConfig {
    pub(crate) fn from_run(run: &WorkflowRun) -> Self {
        let step = run.step.as_ref().and_then(|k| run.definition.steps.get(k));
        if let Some(WorkflowStep::Deliver {
            bot,
            runtime,
            target_branch,
            strategy,
            sync_upstream,
            batch_size,
            test_command,
            max_conflict_attempts,
            ..
        }) = step
        {
            let conflict_bot = trimmed_opt(bot.as_deref());
            let conflict_runtime = if conflict_bot.is_some() {
                None
            } else {
                trimmed_opt(runtime.as_deref()).filter(|r| !canban_types::is_legacy_role_id(r))
            };
            return Self {
                target_branch: trimmed_opt(run.inputs["target_branch"].as_str())
                    .or_else(|| trimmed_opt(target_branch.as_deref())),
                strategy: run.inputs["strategy"]
                    .as_str()
                    .and_then(MergeStrategy::parse)
                    .unwrap_or(*strategy),
                sync_upstream: run.inputs["sync_upstream"]
                    .as_bool()
                    .unwrap_or(*sync_upstream),
                batch_size: run.inputs["batch_size"]
                    .as_u64()
                    .map(|v| v as u32)
                    .unwrap_or(*batch_size)
                    .clamp(1, 50),
                test_command: trimmed_opt(run.inputs["test_command"].as_str())
                    .or_else(|| trimmed_opt(test_command.as_deref())),
                conflict_bot,
                conflict_runtime,
                max_conflict_attempts: *max_conflict_attempts,
            };
        }

        let strategy = run.inputs["strategy"]
            .as_str()
            .and_then(MergeStrategy::parse)
            .unwrap_or_default();
        Self {
            target_branch: trimmed_opt(run.inputs["target_branch"].as_str()),
            strategy,
            sync_upstream: run.inputs["sync_upstream"].as_bool().unwrap_or(true),
            batch_size: (run.inputs["batch_size"]
                .as_u64()
                .unwrap_or(canban_types::DEFAULT_MERGE_BATCH_SIZE as u64)
                as u32)
                .clamp(1, 50),
            test_command: trimmed_opt(run.inputs["test_command"].as_str()),
            conflict_bot: None,
            conflict_runtime: None,
            max_conflict_attempts: canban_types::DEFAULT_MAX_CONFLICT_ATTEMPTS,
        }
    }

    pub(crate) fn compatible_for_batch(&self, other: &Self) -> bool {
        self.target_branch == other.target_branch
            && self.strategy == other.strategy
            && self.sync_upstream == other.sync_upstream
            && self.test_command == other.test_command
            && self.conflict_bot == other.conflict_bot
            && self.conflict_runtime == other.conflict_runtime
    }
}

/// Returns `true` when `card_id` has an active/pending agent attempt or a connected agent
/// still within [`DELIVERY_AGENT_SETTLE_MS`] of completing its turn.
pub(crate) fn card_agent_busy_or_settling(
    terminals: &[TerminalEntry],
    card_id: &str,
    run_updated_at: u64,
    now_ms: u64,
) -> bool {
    let has_pending_attempts = terminals.iter().filter_map(|t| t.agent.as_ref()).any(|a| {
        a.card_id == card_id
            && (a.pending.is_some()
                || matches!(
                    a.state.as_str(),
                    "queued" | "starting" | "running" | "working" | "unknown"
                ))
    });
    if has_pending_attempts {
        return true;
    }
    terminals.iter().any(|t| {
        let Some(a) = &t.agent else {
            return false;
        };
        if a.card_id != card_id || a.terminal.is_none() || a.agent_stopped() {
            return false;
        }
        if a.connection_state != "connected" {
            return false;
        }
        let anchor = a
            .completed_at
            .max(Some(run_updated_at))
            .unwrap_or(t.created_at);
        now_ms.saturating_sub(anchor) < DELIVERY_AGENT_SETTLE_MS
    })
}

/// Outcome of acquiring the project's main checkout lock and (if configured) syncing upstream.
pub(crate) enum CheckoutAcquireOutcome {
    /// Main checkout lock is held and upstream sync succeeded (or was skipped).
    Acquired(GateGuard),
    /// Delivery cannot proceed in this tick; queue state has already been updated and emitted.
    ShortCircuit { advance_queue: bool, mutated: bool },
}

/// Classified outcome of an optional post-merge upstream push.
pub(crate) enum PushOutcome {
    Synced { remote: String },
    NoRemote,
    LocalOnly,
    Failed { reason: String },
}

impl PushOutcome {
    pub(crate) fn from_result(
        target_branch: &str,
        push_result: Option<Result<Option<String>>>,
    ) -> Self {
        match push_result {
            Some(Ok(Some(remote))) => Self::Synced { remote },
            Some(Ok(None)) => Self::NoRemote,
            None => Self::LocalOnly,
            Some(Err(err)) => Self::Failed {
                reason: format!(
                    "Merged locally into {target_branch}, but syncing upstream failed: {err:#}"
                ),
            },
        }
    }
}

pub(crate) enum DeliveryScope<'a> {
    Single {
        request_key: &'a str,
    },
    Batch {
        batch_id: &'a str,
        short_id: &'a str,
        batch_size: usize,
        verb: &'a str,
        terminal_id: Option<&'a str>,
    },
}

pub(crate) struct CardDeliverySpec<'a> {
    pub(crate) target_branch: &'a str,
    pub(crate) commit: &'a str,
    pub(crate) base_commit: Option<&'a str>,
    pub(crate) strategy: MergeStrategy,
    pub(crate) actor: &'a str,
    pub(crate) scope: DeliveryScope<'a>,
}

/// Records `"Merge queue waiting: {raw_reason}"` on `run` inside an open SQLite write transaction.
pub(crate) fn pause_queue_waiting_in_tx(
    db: Db<'_>,
    run: &mut WorkflowRun,
    raw_reason: &str,
    now_ms: u64,
) -> Result<()> {
    let msg = format_queue_waiting_reason(raw_reason);
    apply_queue_pause_reason_in_tx(db, run, Some(&msg), now_ms)?;
    Ok(())
}

/// Stamps local delivery + resolution metadata onto `card` and applies the post-push workflow
/// transition (`complete_delivery` + `review.merged` on success, or `hold_delivery` +
/// `review.upstream_sync_failed` on push failure).
///
/// Returns `Ok(true)` when delivery completed (`complete_delivery`) and `Ok(false)` when held.
pub(crate) fn finalize_card_delivery_in_tx(
    db: Db<'_>,
    card: &mut Card,
    run: &mut WorkflowRun,
    spec: &CardDeliverySpec<'_>,
    push: &PushOutcome,
    now_ms: u64,
) -> Result<bool> {
    let (request_key, batch_id, terminal_id) = match spec.scope {
        DeliveryScope::Single { request_key } => (request_key.to_owned(), None, None),
        DeliveryScope::Batch {
            batch_id,
            short_id,
            terminal_id,
            ..
        } => (
            format!("batch:{short_id}:{}", card.number),
            Some(batch_id.to_owned()),
            terminal_id,
        ),
    };

    card.delivery_mode = Some(DeliveryMode::Local);
    card.delivery = Some(Delivery {
        target_branch: spec.target_branch.to_owned(),
        commit: spec.commit.to_owned(),
        base_commit: spec.base_commit.map(str::to_owned),
        strategy: Some(spec.strategy),
        batch_id,
        request_key: request_key.clone(),
        merged_at: now_ms,
    });
    card.resolution = Some(CardResolution {
        resolved_at: now_ms,
        kind: "merged".into(),
        reason: None,
        actor: spec.actor.to_owned(),
    });
    card.attention = None;
    card.human_gate = None;
    card.revision += 1;

    if let PushOutcome::Failed { reason } = push {
        let data = match spec.scope {
            DeliveryScope::Single { .. } => json!({
                "commit": spec.commit,
                "target_branch": spec.target_branch,
                "request_key": request_key,
                "workflow_run_id": run.id,
            }),
            DeliveryScope::Batch { batch_id, .. } => json!({
                "commit": spec.commit,
                "base_commit": spec.base_commit,
                "strategy": spec.strategy,
                "target_branch": spec.target_branch,
                "batch_id": batch_id,
                "workflow_run_id": run.id,
            }),
        };
        log(
            db,
            card,
            crate::CardEvent {
                kind: "review.upstream_sync_failed",
                actor: spec.actor,
                message: reason,
                terminal_id,
                data,
            },
            now_ms,
        )?;
        canban_workflow_engine::runtime::WorkflowTx::at(db, now_ms)
            .hold_delivery(card, run, reason)?;
        return Ok(false);
    }

    let synced = matches!(push, PushOutcome::Synced { .. });
    let prefix = match spec.scope {
        DeliveryScope::Single { .. } => "Auto-merged".to_owned(),
        DeliveryScope::Batch {
            batch_size, verb, ..
        } => format!("{verb} batch ({batch_size} card(s))"),
    };
    let msg = match push {
        PushOutcome::Synced { remote } => format!(
            "{prefix} into {} and synced to {remote}/{}",
            spec.target_branch, spec.target_branch
        ),
        PushOutcome::NoRemote => format!("{prefix} into {}", spec.target_branch),
        PushOutcome::LocalOnly => format!(
            "{prefix} into {} (local only, upstream sync disabled)",
            spec.target_branch
        ),
        PushOutcome::Failed { .. } => unreachable!(),
    };
    let mut delivery_out = json!({
        "state": "merged",
        "commit": spec.commit,
        "target_branch": spec.target_branch,
        "synced_upstream": synced,
    });
    let mut merged_data = json!({
        "commit": spec.commit,
        "target_branch": spec.target_branch,
        "synced_upstream": synced,
        "workflow_run_id": run.id,
    });
    match spec.scope {
        DeliveryScope::Single { .. } => {
            merged_data["request_key"] = json!(request_key);
            match push {
                PushOutcome::Synced { remote } => {
                    merged_data["remote"] = json!(remote);
                    delivery_out["remote"] = json!(remote);
                }
                PushOutcome::NoRemote => {
                    merged_data["reason"] = json!("no_remote");
                    delivery_out["reason"] = json!("no_remote");
                }
                PushOutcome::LocalOnly | PushOutcome::Failed { .. } => {}
            }
        }
        DeliveryScope::Batch {
            batch_id,
            batch_size,
            ..
        } => {
            for obj in [&mut merged_data, &mut delivery_out] {
                obj["base_commit"] = json!(spec.base_commit);
                obj["strategy"] = json!(spec.strategy);
                obj["batch_id"] = json!(batch_id);
                obj["batch_size"] = json!(batch_size);
                if let Some(q) = run.inputs["queued_at"].as_u64() {
                    obj["queued_at"] = json!(q);
                }
            }
        }
    }

    log(
        db,
        card,
        crate::CardEvent {
            kind: "review.merged",
            actor: spec.actor,
            message: &msg,
            terminal_id,
            data: merged_data,
        },
        now_ms,
    )?;
    canban_workflow_engine::runtime::WorkflowTx::at(db, now_ms).complete_delivery(
        card,
        run,
        delivery_out,
    )?;
    Ok(true)
}

/// Strategy-agnostic coordinator enforcing merge-queue invariants on [`AppServer`].
pub(crate) struct DeliveryCoordinator<'a> {
    server: &'a AppServer,
}

impl<'a> DeliveryCoordinator<'a> {
    /// Acquires the project's checkout lock and (when `cfg.sync_upstream` and a push remote
    /// exist) syncs the target branch from upstream.
    ///
    /// - If the checkout lock or main checkout is busy, records `"Merge queue waiting: ..."`
    ///   on the head run and returns `ShortCircuit { advance_queue: false, mutated }`.
    /// - If upstream sync fails for any other reason, holds delivery on the head run and
    ///   returns `ShortCircuit { advance_queue: true, mutated }`.
    pub(crate) fn acquire_checkout_and_sync(
        &self,
        project: &Project,
        head_card_id: &str,
        head_run_id: &str,
        cfg: &DeliverConfig,
        holder_action: &str,
    ) -> Result<CheckoutAcquireOutcome> {
        let ops = self.server.ops();
        let holder =
            self.server
                .checkout_holder_label(holder_action, project, cfg.target_branch.as_deref());
        let guard = match self.server.try_lock_checkout(project, holder) {
            Ok(guard) => guard,
            Err(reason) => {
                let mutated = self.pause_queue_waiting(head_card_id, head_run_id, &reason)?;
                return Ok(CheckoutAcquireOutcome::ShortCircuit {
                    advance_queue: false,
                    mutated,
                });
            }
        };
        if cfg.sync_upstream
            && ops.has_push_remote(project)
            && let Err(e) = ops.sync_target(project, cfg.target_branch.as_deref())
        {
            drop(guard);
            if let Some(mutated) = self.pause_if_checkout_busy(&e, head_card_id, head_run_id)? {
                return Ok(CheckoutAcquireOutcome::ShortCircuit {
                    advance_queue: false,
                    mutated,
                });
            }
            let reason = format!("Auto-merge paused (upstream sync): {e:#}");
            let mutated = self.hold_delivery_if_waiting(head_card_id, head_run_id, &reason)?;
            return Ok(CheckoutAcquireOutcome::ShortCircuit {
                advance_queue: true,
                mutated,
            });
        }
        Ok(CheckoutAcquireOutcome::Acquired(guard))
    }

    /// If `err` is [`DeliveryError::MainCheckoutBusy`], records the queue-wait pause reason on
    /// `(card_id, run_id)` and returns `Ok(Some(changed))`; otherwise returns `Ok(None)`.
    pub(crate) fn pause_if_checkout_busy(
        &self,
        err: &anyhow::Error,
        card_id: &str,
        run_id: &str,
    ) -> Result<Option<bool>> {
        if let Some(DeliveryError::MainCheckoutBusy { reason }) =
            err.downcast_ref::<DeliveryError>()
        {
            let changed = self.pause_queue_waiting(card_id, run_id, reason)?;
            return Ok(Some(changed));
        }
        Ok(None)
    }

    pub(crate) fn pause_queue_waiting(
        &self,
        card_id: &str,
        run_id: &str,
        raw_reason: &str,
    ) -> Result<bool> {
        let msg = format_queue_waiting_reason(raw_reason);
        self.set_queue_pause_reason(card_id, run_id, Some(&msg))
    }

    pub(crate) fn clear_queue_pause(&self, card_id: &str, run_id: &str) -> Result<bool> {
        self.set_queue_pause_reason(card_id, run_id, None)
    }

    fn set_queue_pause_reason(
        &self,
        card_id: &str,
        run_id: &str,
        reason: Option<&str>,
    ) -> Result<bool> {
        let changed = self.server.store.lock().unwrap().write(|db| {
            let mut current_run: WorkflowRun = db.get(run_id)?;
            if current_run.state != "waiting_delivery" {
                return Ok(false);
            }
            apply_queue_pause_reason_in_tx(db, &mut current_run, reason, self.server.now_ms())
        })?;
        if changed {
            self.server.emit("review", Some(card_id.to_owned()));
        }
        Ok(changed)
    }

    fn write_if_waiting_delivery(
        &self,
        card_id: &str,
        run_id: &str,
        topic: &'static str,
        apply: impl FnOnce(Db<'_>, &mut Card, &mut WorkflowRun, u64) -> Result<bool>,
    ) -> Result<bool> {
        let mutated = self.server.store.lock().unwrap().write(|db| {
            let mut card: Card = db.get(card_id)?;
            let mut run: WorkflowRun = db.get(run_id)?;
            if run.state != "waiting_delivery" {
                return Ok(false);
            }
            apply(db, &mut card, &mut run, self.server.now_ms())
        })?;
        if mutated {
            self.server.emit(topic, Some(card_id.to_owned()));
        }
        Ok(mutated)
    }

    /// Atomically holds delivery if `run_id` is still `waiting_delivery`, emitting `"review"`.
    pub(crate) fn hold_delivery_if_waiting(
        &self,
        card_id: &str,
        run_id: &str,
        reason: &str,
    ) -> Result<bool> {
        self.write_if_waiting_delivery(card_id, run_id, "review", |db, card, run, now_ms| {
            canban_workflow_engine::runtime::WorkflowTx::at(db, now_ms)
                .hold_delivery(card, run, reason)?;
            Ok(true)
        })
    }

    /// Atomically holds delivery when `run_id` is still `waiting_delivery` and the user has
    /// `card.hold_auto_merge` enabled, emitting `"application"`.
    pub(crate) fn hold_delivery_if_user_held(&self, card_id: &str, run_id: &str) -> Result<bool> {
        self.write_if_waiting_delivery(card_id, run_id, "application", |db, card, run, now_ms| {
            if !card.hold_auto_merge {
                return Ok(false);
            }
            canban_workflow_engine::runtime::WorkflowTx::at(db, now_ms).hold_delivery(
                card,
                run,
                USER_HOLD_DELIVERY_REASON,
            )?;
            Ok(true)
        })
    }
}

impl AppServer {
    pub(crate) fn delivery_coordinator(&self) -> DeliveryCoordinator<'_> {
        DeliveryCoordinator { server: self }
    }
}
