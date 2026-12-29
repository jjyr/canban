//! Batch merge-queue integration, merge-agent session dispatch, and `batch.report` handling.

use super::*;
use canban_types::{
    Delivery, DeliveryMode, MergeBatch, MergeBatchItem, MergeStrategy, TerminalRuntime,
    WorkflowStep,
};
use canban_workspaces::{batch::BatchIntegrationOutcome, review::DeliveryError};

pub(super) enum BatchSelection {
    Empty,
    HoldQueue,
    Single(String),
    Batch { run_ids: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DeliverConfig {
    target_branch: Option<String>,
    strategy: MergeStrategy,
    sync_upstream: bool,
    batch_size: u32,
    test_command: Option<String>,
    conflict_bot: Option<String>,
    conflict_runtime: Option<String>,
    max_conflict_attempts: u32,
}

fn trimmed_opt(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

fn merge_actor_display(db: Db<'_>, target: &str) -> String {
    let clean = target.trim().trim_start_matches('@');
    if !clean.is_empty()
        && let Ok(Some(bot)) = crate::sessions::find_bot_by_target(db, clean)
    {
        return bot.name;
    }
    "Merge Agent".to_owned()
}

fn deliver_config(run: &WorkflowRun) -> DeliverConfig {
    let step = run
        .step
        .as_ref()
        .and_then(|k| run.definition.steps.get(k))
        .cloned();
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
        return DeliverConfig {
            target_branch: trimmed_opt(target_branch.as_deref()),
            strategy,
            sync_upstream,
            batch_size: batch_size.clamp(1, 50),
            test_command: trimmed_opt(test_command.as_deref()),
            conflict_bot,
            conflict_runtime,
            max_conflict_attempts,
        };
    }

    let strategy = run.inputs["strategy"]
        .as_str()
        .and_then(|s| serde_json::from_value::<MergeStrategy>(json!(s)).ok())
        .unwrap_or_default();
    DeliverConfig {
        target_branch: trimmed_opt(run.inputs["target_branch"].as_str()),
        strategy,
        sync_upstream: run.inputs["sync_upstream"].as_bool().unwrap_or(true),
        batch_size: (run.inputs["batch_size"]
            .as_u64()
            .unwrap_or(canban_types::DEFAULT_MERGE_BATCH_SIZE as u64) as u32)
            .clamp(1, 50),
        test_command: trimmed_opt(run.inputs["test_command"].as_str()),
        conflict_bot: None,
        conflict_runtime: None,
        max_conflict_attempts: canban_types::DEFAULT_MAX_CONFLICT_ATTEMPTS,
    }
}

fn card_agent_busy_or_settling(
    terminals: &[TerminalEntry],
    card_id: &str,
    run_updated_at: u64,
    now_ms: u64,
) -> (bool, bool) {
    let has_pending_attempts = terminals.iter().filter_map(|t| t.agent.as_ref()).any(|a| {
        a.card_id == card_id
            && (a.pending.is_some()
                || matches!(
                    a.state.as_str(),
                    "queued" | "starting" | "running" | "working" | "unknown"
                ))
    });
    let settling_agent = terminals.iter().any(|t| {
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
        now_ms.saturating_sub(anchor) < AppServer::DELIVERY_AGENT_SETTLE_MS
    });
    (has_pending_attempts, settling_agent)
}

fn same_batch_config(a: &DeliverConfig, b: &DeliverConfig) -> bool {
    a.target_branch == b.target_branch
        && a.strategy == b.strategy
        && a.sync_upstream == b.sync_upstream
        && a.test_command == b.test_command
        && a.conflict_bot == b.conflict_bot
        && a.conflict_runtime == b.conflict_runtime
}

fn delete_batch_row(db: Db<'_>, batch_id: &str) -> Result<()> {
    db.conn
        .execute("DELETE FROM merge_batches WHERE id=?1", params![batch_id])?;
    Ok(())
}

fn clear_batch_inputs(run: &mut WorkflowRun) {
    if let Some(obj) = run.inputs.as_object_mut() {
        obj.remove("batch_id");
        obj.remove("batch_thread_id");
        obj.remove("queued_at");
        obj.remove("queue_pause_reason");
    }
}

fn merge_batch_thread_id(batch_id: &str) -> String {
    format!("thread:merge_batch:{batch_id}")
}

fn merge_batch_thread_title(batch: &MergeBatch) -> String {
    let nums = batch
        .items
        .iter()
        .filter(|i| !i.evicted)
        .map(|i| format!("#{}", i.card_number))
        .collect::<Vec<_>>()
        .join(", ");
    if nums.is_empty() {
        format!("Merge batch ({})", batch.short_id())
    } else {
        format!("Merge batch ({nums})")
    }
}

fn render_batch_prompt(
    project: &Project,
    batch: &MergeBatch,
    cards: &std::collections::BTreeMap<String, Card>,
) -> String {
    let short_id = batch.short_id();
    let strategy = serde_json::to_value(batch.strategy)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "rebase".into());
    let failure_summary = match batch.failure_kind.as_deref() {
        Some("conflict") => {
            let num = batch.conflict_card_number.unwrap_or(0);
            let files = if batch.conflict_files.is_empty() {
                "inspect `git status` in the batch worktree".to_owned()
            } else {
                batch.conflict_files.join(", ")
            };
            format!(
                "Merge/cherry-pick conflict while integrating Card #{num}. Unmerged files: {files}"
            )
        }
        Some("test_failure") => {
            let cmd = batch.test_command.as_deref().unwrap_or("(test command)");
            let tail = batch
                .test_output
                .as_deref()
                .unwrap_or("(no output captured)");
            format!(
                "Batch verification command `{cmd}` failed after integrating all Cards cleanly:\n```\n{tail}\n```"
            )
        }
        _ => batch
            .error
            .clone()
            .unwrap_or_else(|| "Resolve batch integration issue before completing.".into()),
    };
    let mut manifest = String::new();
    for (idx, item) in batch.items.iter().enumerate() {
        let title = cards
            .get(&item.card_id)
            .map(|c| c.title.as_str())
            .unwrap_or("");
        let status = if item.integrated_commit.is_some() {
            "integrated"
        } else if batch.conflict_card_number == Some(item.card_number) {
            "conflict (currently checked out / in-progress here)"
        } else {
            "pending integration"
        };
        manifest.push_str(&format!(
            "{}. Card #{} — {} (branch `{}`, ref `refs/canban/batch/{short_id}/card-{}`, status: {})\n",
            idx + 1,
            item.card_number,
            title,
            item.branch,
            item.card_number,
            status
        ));
    }
    let test_command_section = match batch.test_command.as_deref() {
        Some(cmd) => format!(
            "\n## Batch Test Command (must pass before reporting `completed`)\n```sh\n{cmd}\n```\nCanban will re-run this exact command once when you report `completed`.\n"
        ),
        None => String::new(),
    };
    canban_context::render_template(
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../prompts/runtime/merge_batch.txt"
        ))
        .trim_end(),
        &[
            ("project_name", &project.name),
            ("batch_id", &batch.id),
            ("short_id", short_id),
            ("target_branch", &batch.target_branch),
            ("strategy", &strategy),
            ("worktree", &batch.worktree),
            ("failure_summary", &failure_summary),
            ("cards_manifest", manifest.trim_end()),
            ("test_command_section", &test_command_section),
        ],
    )
}

enum BatchFinalizeMode<'a> {
    AutoMerged,
    Resolved { actor: &'a str },
}

impl<'a> BatchFinalizeMode<'a> {
    fn deletes_transient_row(&self) -> bool {
        matches!(self, Self::AutoMerged)
    }

    fn verb(&self) -> &'static str {
        match self {
            Self::AutoMerged => "Auto-merged",
            Self::Resolved { .. } => "Resolved & merged",
        }
    }

    fn actor(&self) -> &'a str {
        match self {
            Self::AutoMerged => "system",
            Self::Resolved { actor } => actor,
        }
    }
}

impl AppServer {
    /// Selects either a single-card delivery (for held/no-worktree/single-without-tests) or a
    /// compatible FIFO batch of up to `batch_size` `waiting_delivery` runs for `project_id`.
    pub(super) fn collect_compatible_batch(&self, project_id: &str) -> Result<BatchSelection> {
        let store = self.store.lock().unwrap();
        let db = store.db();
        if db
            .list::<MergeBatch>()?
            .into_iter()
            .any(|b| b.project_id == project_id && b.active())
        {
            return Ok(BatchSelection::HoldQueue);
        }
        let cards: Vec<Card> = db.list()?;
        let runs: Vec<WorkflowRun> = db.list()?;
        let queue = canban_types::project_merge_queue(&runs, &cards, project_id);
        let Some(head) = queue.first().copied() else {
            return Ok(BatchSelection::Empty);
        };
        if head.state != "waiting_delivery" {
            return Ok(BatchSelection::HoldQueue);
        }
        let project: Project = db.get(project_id)?;
        let cards_by_id: std::collections::BTreeMap<&str, &Card> =
            cards.iter().map(|c| (c.id.as_str(), c)).collect();
        let terminals: Vec<TerminalEntry> = db.list()?;
        let now_ms = self.now_ms();
        let Some(head_card) = head
            .card_id
            .as_deref()
            .and_then(|cid| cards_by_id.get(cid).copied())
        else {
            return Ok(BatchSelection::Single(head.id.clone()));
        };
        let (head_pending, head_settling) =
            card_agent_busy_or_settling(&terminals, &head_card.id, head.updated_at, now_ms);
        let ops = self.ops();
        let head_cfg = deliver_config(head);
        if !head_card.active()
            || head_card.hold_auto_merge
            || head_card.worktree.is_none()
            || head_pending
            || head_settling
            || !ops.card_worktree_ready_for_batch(&project, head_card)
            || (head_cfg.batch_size == 1 && head_cfg.test_command.is_none())
        {
            return Ok(BatchSelection::Single(head.id.clone()));
        }

        let mut selected = vec![head.id.clone()];
        for run in queue.iter().copied().skip(1) {
            if selected.len() >= head_cfg.batch_size as usize {
                break;
            }
            if run.state != "waiting_delivery" {
                break;
            }
            let Some(card) = run
                .card_id
                .as_deref()
                .and_then(|cid| cards_by_id.get(cid).copied())
            else {
                break;
            };
            if !card.active()
                || card.hold_auto_merge
                || card.worktree.is_none()
                || !ops.card_worktree_ready_for_batch(&project, card)
            {
                break;
            }
            let (pending, settling) =
                card_agent_busy_or_settling(&terminals, &card.id, run.updated_at, now_ms);
            if pending || settling {
                break;
            }
            if !same_batch_config(&head_cfg, &deliver_config(run)) {
                break;
            }
            selected.push(run.id.clone());
        }

        if selected.len() == 1 && head_cfg.test_command.is_none() {
            return Ok(BatchSelection::Single(head.id.clone()));
        }
        Ok(BatchSelection::Batch { run_ids: selected })
    }

    /// Executes one batch delivery cycle for `run_ids` in `project_id`.
    /// Returns `Ok((advance_queue, mutated))`: `advance_queue` is `true` when the queue can
    /// continue advancing, `false` when the queue head is paused or handed off to the Merge Agent;
    /// `mutated` is `true` when DB state changed.
    pub(super) fn execute_batch_delivery(
        &self,
        project_id: &str,
        run_ids: &[String],
    ) -> Result<(bool, bool)> {
        let config = self.config();
        let (project, candidates) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let project: Project = db.get(project_id)?;
            let mut items = Vec::with_capacity(run_ids.len());
            for rid in run_ids {
                let Ok(run) = db.get::<WorkflowRun>(rid) else {
                    continue;
                };
                if run.state != "waiting_delivery" {
                    continue;
                }
                let Some(card_id) = run.card_id.as_deref() else {
                    continue;
                };
                let Ok(card) = db.get::<Card>(card_id) else {
                    continue;
                };
                if !card.active() || card.hold_auto_merge || card.worktree.is_none() {
                    continue;
                }
                items.push((card, run));
            }
            (project, items)
        };
        if candidates.is_empty() {
            return Ok((true, false));
        }
        let card_ids: Vec<String> = candidates.iter().map(|(c, _)| c.id.clone()).collect();
        let _merging = self.track_merging_many(&card_ids);
        let cfg = deliver_config(&candidates[0].1);
        let head_card_id = candidates[0].0.id.clone();
        let head_run_id = candidates[0].1.id.clone();
        let ops = self.ops();

        let mut committed_any = false;
        for (card, _) in &candidates {
            if ops
                .commit_card_worktree_if_dirty(
                    &project,
                    card,
                    &format!("Canban #{}: {}", card.number, card.title),
                )?
                .is_some()
            {
                committed_any = true;
            }
        }
        if committed_any {
            self.git_changed();
        }

        let (resolved_branch, target_head) = {
            let sync_holder = self.checkout_holder_label(
                "Batch code delivery sync",
                &project,
                cfg.target_branch.as_deref(),
            );
            let _checkout_gate = match self.try_lock_checkout(&project, sync_holder) {
                Ok(guard) => guard,
                Err(reason) => {
                    let changed = self.set_queue_pause_reason(
                        &head_card_id,
                        &head_run_id,
                        Some(&format!("Merge queue waiting: {reason}")),
                    )?;
                    return Ok((false, changed));
                }
            };
            if cfg.sync_upstream
                && ops.has_push_remote(&project)
                && let Err(e) = ops.sync_target(&project, cfg.target_branch.as_deref())
            {
                drop(_checkout_gate);
                if let Some(DeliveryError::MainCheckoutBusy { reason }) =
                    e.downcast_ref::<DeliveryError>()
                {
                    let changed = self.set_queue_pause_reason(
                        &head_card_id,
                        &head_run_id,
                        Some(&format!("Merge queue waiting: {reason}")),
                    )?;
                    return Ok((false, changed));
                }
                let reason = format!("Auto-merge paused (upstream sync): {e:#}");
                let mutated = self.store.lock().unwrap().write(|db| {
                    let mut current_card: Card = db.get(&head_card_id)?;
                    let mut current_run: WorkflowRun = db.get(&head_run_id)?;
                    if current_run.state == "waiting_delivery" {
                        canban_workflow_engine::runtime::WorkflowTx::at(db, self.now_ms())
                            .hold_delivery(&mut current_card, &mut current_run, &reason)?;
                        return Ok(true);
                    }
                    Ok(false)
                })?;
                if mutated {
                    self.emit("review", Some(head_card_id));
                }
                return Ok((true, mutated));
            }

            match ops.check_main_checkout_ready(&project, cfg.target_branch.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    drop(_checkout_gate);
                    if let Some(DeliveryError::MainCheckoutBusy { reason }) =
                        e.downcast_ref::<DeliveryError>()
                    {
                        let changed = self.set_queue_pause_reason(
                            &head_card_id,
                            &head_run_id,
                            Some(&format!("Merge queue waiting: {reason}")),
                        )?;
                        return Ok((false, changed));
                    }
                    return Err(e);
                }
            }
        };
        for (card, run) in &candidates {
            self.set_queue_pause_reason(&card.id, &run.id, None)?;
        }

        let short_id = self.next_id();
        let batch_id = format!("merge-queue:{project_id}:{short_id}");
        let worktree_path =
            canban_workspaces::batch::merge_queue_worktree_path(&self.home, &project);
        let started_at = self.now_ms();
        let placeholder_items: Vec<MergeBatchItem> = candidates
            .iter()
            .map(|(card, run)| MergeBatchItem {
                card_id: card.id.clone(),
                card_number: card.number,
                workflow_run_id: run.id.clone(),
                branch: card.branch.clone().unwrap_or_default(),
                worktree: card.worktree.clone().unwrap_or_default(),
                base_head: String::new(),
                pre_commit: None,
                integrated_commit: None,
                evicted: false,
            })
            .collect();
        let default_acp_agent =
            crate::bots::resolve_default_acp_agent(&config, self.platform.exec_runner.as_ref());
        let batch_target_id = cfg
            .conflict_bot
            .clone()
            .or_else(|| cfg.conflict_runtime.clone())
            .unwrap_or(default_acp_agent);
        let mut batch = MergeBatch {
            id: batch_id.clone(),
            project_id: project_id.to_owned(),
            profile_id: batch_target_id,
            provider_session_id: None,
            thread_id: None,
            target_branch: resolved_branch.clone(),
            target_head: target_head.clone(),
            strategy: cfg.strategy,
            sync_upstream: cfg.sync_upstream,
            test_command: cfg.test_command.clone(),
            worktree: worktree_path.to_string_lossy().into_owned(),
            state: "integrating".into(),
            failure_kind: None,
            conflict_card_number: None,
            conflict_files: Vec::new(),
            test_output: None,
            items: placeholder_items,
            prompt: String::new(),
            error: None,
            queued_at: None,
            started_at: None,
            crash_retry_count: 0,
            created_at: started_at,
            updated_at: started_at,
        };
        self.store.lock().unwrap().write(|db| db.save(&batch))?;
        self.emit("review", None);

        let cards_with_runs: Vec<(Card, String)> = candidates
            .iter()
            .map(|(card, run)| (card.clone(), run.id.clone()))
            .collect();
        let integration = ops.integrate_batch(
            &self.home,
            &project,
            &resolved_branch,
            &target_head,
            cfg.strategy,
            &cards_with_runs,
        );
        let outcome = match integration {
            Ok(outcome) => outcome,
            Err(err) => {
                let _ = self
                    .store
                    .lock()
                    .unwrap()
                    .write(|db| delete_batch_row(db, &batch_id));
                self.emit("review", None);
                return Err(err);
            }
        };

        match outcome {
            BatchIntegrationOutcome::Clean {
                worktree,
                target_branch,
                target_head,
                head_sha,
                items,
            } => {
                batch.worktree = worktree.to_string_lossy().into_owned();
                batch.items = items.clone();
                batch.updated_at = self.now_ms();
                if let Some(cmd) = cfg.test_command.as_deref() {
                    batch.state = "testing".into();
                    self.store.lock().unwrap().write(|db| db.save(&batch))?;
                    self.emit("review", None);
                    if let Some(hook) = self.sim.on_batch_tests_hook.lock().unwrap().clone() {
                        hook(&project.id, &worktree);
                    }
                    let log_path = self
                        .home
                        .join("terminals")
                        .join(&batch_id)
                        .join("batch-test.log");
                    let test_outcome = match ops.run_batch_tests(&worktree, cmd, &log_path) {
                        Ok(outcome) => outcome,
                        Err(err) => {
                            let _ = self
                                .store
                                .lock()
                                .unwrap()
                                .write(|db| delete_batch_row(db, &batch_id));
                            self.emit("review", None);
                            return Err(err);
                        }
                    };
                    if !test_outcome.passed {
                        batch.failure_kind = Some("test_failure".into());
                        batch.test_output = Some(test_outcome.tail);
                        let advance =
                            self.handoff_failed_batch(&project, &cfg, &mut batch, &candidates)?;
                        return Ok((advance, true));
                    }
                }

                let push_result = {
                    let ff_holder = self.checkout_holder_label(
                        &format!("Batch code delivery ({})", batch.short_id()),
                        &project,
                        Some(&target_branch),
                    );
                    let _checkout_gate = self.lock_checkout(&project, ff_holder);
                    match ops.fast_forward_target(&project, &target_branch, &target_head, &head_sha)
                    {
                        Ok(()) => {}
                        Err(err) => {
                            drop(_checkout_gate);
                            let _ = self
                                .store
                                .lock()
                                .unwrap()
                                .write(|db| delete_batch_row(db, &batch_id));
                            match err.downcast_ref::<DeliveryError>() {
                                Some(DeliveryError::TargetAdvanced) => {
                                    let now_ms = self.now_ms();
                                    self.store.lock().unwrap().write(|db| {
                                        for (card, run) in &candidates {
                                            if let Ok(c) = db.get::<Card>(&card.id) {
                                                log(db, &c, crate::CardEvent { kind: "review.merge_retry", actor: "system", message: "Target branch advanced during batch delivery; retrying", terminal_id: None, data: json!({"target_branch":target_branch,"batch_id":batch_id,"workflow_run_id":run.id}) }, now_ms)?;
                                            }
                                        }
                                        Ok(())
                                    })?;
                                    self.emit("review", None);
                                    return Ok((true, true));
                                }
                                Some(DeliveryError::MainCheckoutBusy { reason }) => {
                                    let changed = self.set_queue_pause_reason(
                                        &head_card_id,
                                        &head_run_id,
                                        Some(&format!("Merge queue waiting: {reason}")),
                                    )?;
                                    self.emit("review", None);
                                    return Ok((false, changed));
                                }
                                _ => return Err(err),
                            }
                        }
                    }

                    if cfg.sync_upstream {
                        Some(ops.push_target_branch(&project, &target_branch))
                    } else {
                        None
                    }
                };
                if matches!(&push_result, Some(Ok(Some(_))))
                    && let Err(err) =
                        self.check_failpoint(canban_types::FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE)
                {
                    let _ = self
                        .store
                        .lock()
                        .unwrap()
                        .write(|db| delete_batch_row(db, &batch_id));
                    self.emit("review", None);
                    return Err(err);
                }
                if let Err(err) = self.finalize_clean_batch(
                    &mut batch,
                    &head_sha,
                    push_result,
                    BatchFinalizeMode::AutoMerged,
                ) {
                    let _ = self
                        .store
                        .lock()
                        .unwrap()
                        .write(|db| delete_batch_row(db, &batch_id));
                    self.emit("review", None);
                    return Err(err);
                }
                Ok((true, true))
            }
            BatchIntegrationOutcome::Conflict {
                worktree,
                items,
                conflict_card_number,
                conflict_files,
                ..
            } => {
                batch.worktree = worktree.to_string_lossy().into_owned();
                batch.items = items;
                batch.failure_kind = Some("conflict".into());
                batch.conflict_card_number = Some(conflict_card_number);
                batch.conflict_files = conflict_files;
                let advance = self.handoff_failed_batch(&project, &cfg, &mut batch, &candidates)?;
                Ok((advance, true))
            }
        }
    }

    fn handoff_failed_batch(
        &self,
        project: &Project,
        cfg: &DeliverConfig,
        batch: &mut MergeBatch,
        candidates: &[(Card, WorkflowRun)],
    ) -> Result<bool> {
        let config = self.config();
        let ops = self.ops();
        let is_conflict = batch.failure_kind.as_deref() == Some("conflict");

        let offending = if is_conflict {
            let num = batch.conflict_card_number.unwrap_or(0);
            candidates
                .iter()
                .find(|(c, _)| c.number == num)
                .unwrap_or(&candidates[0])
        } else {
            &candidates[0]
        };
        let attempts_used = offending.1.inputs["conflict_attempts"]
            .as_u64()
            .unwrap_or(0) as u32;
        let target_res: Result<()> = (|| {
            if let Some(ref bot_ref) = cfg.conflict_bot {
                let bot = {
                    let store = self.store.lock().unwrap();
                    crate::sessions::find_bot_by_target(store.db(), bot_ref)?
                }
                .with_context(|| format!("Bot not found: {bot_ref}"))?;
                ensure!(bot.enabled, "Bot '{}' is disabled", bot.name);
                return Ok(());
            }
            let rt_id = cfg.conflict_runtime.clone().unwrap_or_else(|| {
                crate::bots::resolve_default_acp_agent(&config, self.platform.exec_runner.as_ref())
            });
            if let Some(disabled_rt) = config
                .runtimes
                .iter()
                .find(|r| r.id == rt_id && !r.is_identity() && !r.enabled)
            {
                bail!(
                    "Runtime '{}' is disabled; enable it in Settings before dispatching",
                    disabled_rt.id
                );
            }
            if config
                .runtimes
                .iter()
                .any(|r| r.id == rt_id && !r.is_identity())
            {
                canban_scheduler::select_in_project(&config, Some(project), Some(&rt_id))?;
            } else {
                canban_runtimes::resolve_engine(&config, &rt_id, Some(&self.home))?;
            }
            Ok(())
        })();
        let budget_exhausted = attempts_used >= cfg.max_conflict_attempts;

        if target_res.is_err() || budget_exhausted {
            let _ = ops.ensure_merge_queue_worktree(&self.home, project, &batch.target_head);
            let reason = match target_res {
                Err(err) => format!("Auto-merge paused: {err}"),
                Ok(_) if is_conflict => format!(
                    "Merge conflict with {} in batch after {} automatic attempt(s); resolve manually before merging",
                    batch.target_branch, cfg.max_conflict_attempts
                ),
                Ok(_) => format!(
                    "Batch tests failed after {} automatic attempt(s); review and fix before merging",
                    cfg.max_conflict_attempts
                ),
            };
            let offending_card_id = offending.0.id.clone();
            let offending_run_id = offending.1.id.clone();
            self.store.lock().unwrap().write(|db| {
                delete_batch_row(db, &batch.id)?;
                let mut card: Card = db.get(&offending_card_id)?;
                let mut run: WorkflowRun = db.get(&offending_run_id)?;
                if run.state == "waiting_delivery" {
                    let now_ms = self.now_ms();
                    canban_workflow_engine::runtime::WorkflowTx::at(db, now_ms)
                        .hold_delivery(&mut card, &mut run, &reason)?;
                    log(
                        db,
                        &card,
                        crate::CardEvent {
                            kind: if is_conflict {
                                "review.merge_conflict"
                            } else {
                                "review.batch_test_failed"
                            },
                            actor: "system",
                            message: &reason,
                            terminal_id: None,
                            data: json!({"batch_id":batch.id,"workflow_run_id":run.id}),
                        },
                        now_ms,
                    )?;
                }
                Ok(())
            })?;
            self.emit("review", Some(offending_card_id));
            return Ok(true);
        }

        let card_heads: Vec<(u64, String)> = batch
            .items
            .iter()
            .map(|i| (i.card_number, i.base_head.clone()))
            .collect();
        ops.write_batch_refs(project, batch.short_id(), &batch.target_head, &card_heads)?;

        let card_map: std::collections::BTreeMap<String, Card> = candidates
            .iter()
            .map(|(c, _)| (c.id.clone(), c.clone()))
            .collect();
        let queued_now = self.now_ms();
        batch.prompt = render_batch_prompt(project, batch, &card_map);
        batch.state = "queued".into();
        batch.queued_at = Some(queued_now);
        batch.updated_at = queued_now;

        let offending_num = offending.0.number;
        let step_key_fallback = "deliver".to_owned();
        let thread_id = merge_batch_thread_id(&batch.id);
        let thread_title = merge_batch_thread_title(batch);
        batch.thread_id = Some(thread_id.clone());
        let failure_kind = batch.failure_kind.clone().unwrap_or_default();
        self.store.lock().unwrap().write(|db| {
            let now_ms = self.now_ms();
            db.save(batch)?;
            if db.get_chat_thread(&thread_id)?.is_none() {
                let thread = canban_bots::ChatThread {
                    id: thread_id.clone(),
                    owner: canban_bots::ThreadOwner::Resource(canban_bots::ResourceRef::new(
                        "merge_batch",
                        batch.id.clone(),
                        Some(project.id.clone()),
                    )),
                    scope_id: Some(project.id.clone()),
                    bot_id: None,
                    title: thread_title.clone(),
                    acp_agent: None,
                    acp_model: None,
                    reasoning_effort: None,
                    orchestrator: None,
                    pinned: false,
                    last_message_at: now_ms,
                    last_sequence: 0,
                    archived: false,
                    external_channel: None,
                    selected_worktree_path: None,
                    created_at: now_ms,
                };
                db.save_chat_thread(&thread)?;
            }
            for (card, _) in candidates {
                let current_card: Card = db.get(&card.id)?;
                let mut current_run: WorkflowRun = db.get(
                    &batch
                        .items
                        .iter()
                        .find(|i| i.card_id == card.id)
                        .unwrap()
                        .workflow_run_id,
                )?;
                if current_run.state != "waiting_delivery" {
                    continue;
                }
                if !is_conflict || card.number == offending_num {
                    let prev = current_run.inputs["conflict_attempts"]
                        .as_u64()
                        .unwrap_or(0);
                    current_run.inputs["conflict_attempts"] = json!(prev + 1);
                }
                current_run.state = "waiting_batch".into();
                current_run.terminal_id = None;
                current_run.inputs["batch_id"] = json!(batch.id);
                current_run.inputs["batch_thread_id"] = json!(thread_id);
                current_run.updated_at = now_ms;
                let step_key = current_run
                    .step
                    .clone()
                    .unwrap_or_else(|| step_key_fallback.clone());
                current_run.history.push(json!({
                    "step": step_key,
                    "visit": current_run.visit,
                    "decision": if is_conflict { "merge_conflict" } else { "batch_test_failure" },
                    "profile_id": batch.profile_id,
                    "batch_id": batch.id,
                    "thread_id": thread_id,
                    "at": now_ms,
                }));
                db.save(&current_run)?;
                let display_label = merge_actor_display(db, &batch.profile_id);
                let msg = if is_conflict {
                    format!(
                        "Batch merge conflict on Card #{offending_num}; {display_label} queued in _merge_queue"
                    )
                } else {
                    format!(
                        "Batch test verification failed; {display_label} queued in _merge_queue"
                    )
                };
                log(db, &current_card, crate::CardEvent { kind: if is_conflict {
                        "review.merge_conflict"
                    } else {
                        "review.batch_test_failed"
                    }, actor: "system", message: &msg, terminal_id: None, data: json!({
                        "batch_id": batch.id,
                        "thread_id": thread_id,
                        "failure_kind": failure_kind,
                        "conflict_card_number": batch.conflict_card_number,
                        "conflict_files": batch.conflict_files,
                    }) }, now_ms)?;
            }
            Ok(())
        })?;
        self.emit("chat", None);
        self.emit("review", None);
        let _ = self.pump_merge_batches();
        self.wake_runtime();
        Ok(false)
    }

    fn finalize_clean_batch(
        &self,
        batch: &mut MergeBatch,
        head_sha: &str,
        push_result: Option<Result<Option<String>>>,
        mode: BatchFinalizeMode<'_>,
    ) -> Result<()> {
        let delete_transient_row = mode.deletes_transient_row();
        let is_auto_merged = matches!(mode, BatchFinalizeMode::AutoMerged);
        let verb = mode.verb();
        let actor = mode.actor();
        let short_id = batch.short_id().to_owned();
        let batch_id = batch.id.clone();
        let target_branch = batch.target_branch.clone();
        let batch_target_head = batch.target_head.clone();
        let batch_strategy = batch.strategy;
        let active_items: Vec<MergeBatchItem> =
            batch.items.iter().filter(|i| !i.evicted).cloned().collect();
        let batch_size = active_items.len();

        let (push_ok, remote_name, push_err_msg) = match push_result {
            Some(Ok(Some(remote))) => (true, Some(remote), None),
            Some(Ok(None)) => (true, None, Some("no_remote".to_owned())),
            Some(Err(err)) => (
                false,
                None,
                Some(format!(
                    "Merged locally into {target_branch}, but syncing upstream failed: {err:#}"
                )),
            ),
            None => (true, None, None),
        };

        let mut merged_cards = Vec::new();
        self.store.lock().unwrap().write(|db| {
            let now_ms = self.now_ms();
            if delete_transient_row {
                delete_batch_row(db, &batch_id)?;
            } else {
                batch.state = "completed".into();
                batch.updated_at = now_ms;
                db.save(batch)?;
            }
            for item in &active_items {
                let mut card: Card = db.get(&item.card_id)?;
                let mut run: WorkflowRun = db.get(&item.workflow_run_id)?;
                if !matches!(run.state.as_str(), "waiting_delivery" | "waiting_batch") {
                    continue;
                }
                let resolved_at = now_ms;
                // Clean `AutoMerged` batches have a contiguous, unmodified per-card commit chain
                // (`pre_commit -> integrated_commit`). After AI conflict/test resolution (`Resolved`),
                // pre-agent per-card SHAs may be rewritten or orphaned, so stamp the ancestor-verified
                // batch range (`batch.target_head -> resolved_head`).
                let (item_base_commit, item_commit) = if is_auto_merged {
                    (
                        item.pre_commit.clone(),
                        item.integrated_commit
                            .clone()
                            .unwrap_or_else(|| head_sha.to_owned()),
                    )
                } else {
                    (Some(batch_target_head.clone()), head_sha.to_owned())
                };
                card.delivery_mode = Some(DeliveryMode::Local);
                card.delivery = Some(Delivery {
                    target_branch: target_branch.clone(),
                    commit: item_commit.clone(),
                    base_commit: item_base_commit.clone(),
                    strategy: Some(batch_strategy),
                    batch_id: Some(batch_id.clone()),
                    request_key: format!("batch:{short_id}:{}", card.number),
                    merged_at: resolved_at,
                });
                card.resolution = Some(CardResolution {
                    resolved_at,
                    kind: "merged".into(),
                    reason: None,
                    actor: actor.into(),
                });
                card.attention = None;
                card.human_gate = None;
                card.revision += 1;
                clear_batch_inputs(&mut run);
                if !push_ok {
                    let reason = push_err_msg.clone().unwrap_or_default();
                    db.save(&card)?;
                    log(db, &card, crate::CardEvent { kind: "review.upstream_sync_failed", actor, message: &reason, terminal_id: if delete_transient_row { None } else { Some(batch_id.as_str()) }, data: json!({"commit":item_commit,"base_commit":item_base_commit,"strategy":batch_strategy,"target_branch":target_branch,"batch_id":batch_id,"workflow_run_id":run.id}) }, resolved_at)?;
                    canban_workflow_engine::runtime::WorkflowTx::at(db, resolved_at)
                        .hold_delivery(&mut card, &mut run, &reason)?;
                } else {
                    let synced = remote_name.is_some();
                    let msg = match (&remote_name, push_err_msg.as_deref()) {
                        (Some(r), _) => format!(
                            "{verb} batch ({batch_size} card(s)) into {target_branch} and synced to {r}/{target_branch}"
                        ),
                        (None, Some("no_remote")) => {
                            format!("{verb} batch ({batch_size} card(s)) into {target_branch}")
                        }
                        _ => format!(
                            "{verb} batch ({batch_size} card(s)) into {target_branch} (local only, upstream sync disabled)"
                        ),
                    };
                    let queued_at = run.inputs["queued_at"].as_u64();
                    let mut merged_data = json!({"commit":item_commit,"base_commit":item_base_commit,"strategy":batch_strategy,"target_branch":target_branch,"synced_upstream":synced,"batch_id":batch_id,"batch_size":batch_size,"workflow_run_id":run.id});
                    let mut delivery_out = json!({"state":"merged","commit":item_commit,"base_commit":item_base_commit,"strategy":batch_strategy,"target_branch":target_branch,"synced_upstream":synced,"batch_id":batch_id,"batch_size":batch_size});
                    if let Some(q) = queued_at {
                        merged_data["queued_at"] = json!(q);
                        delivery_out["queued_at"] = json!(q);
                    }
                    log(db, &card, crate::CardEvent { kind: "review.merged", actor, message: &msg, terminal_id: if delete_transient_row { None } else { Some(batch_id.as_str()) }, data: merged_data }, resolved_at)?;
                    canban_workflow_engine::runtime::WorkflowTx::at(db, resolved_at)
                        .complete_delivery(&mut card, &mut run, delivery_out)?;
                    merged_cards.push(card.id.clone());
                }
            }
            Ok(())
        })?;

        for cid in merged_cards {
            let _ = self.try_auto_archive_resolved(&cid);
        }
        self.git_changed();
        self.request_scripts();
        self.emit("review", None);
        self.wake_runtime();
        Ok(())
    }

    /// Launches the oldest queued `MergeBatch` as an ACP conversation turn in
    /// `<home>/worktrees/<ns>/_merge_queue` when a global scheduler slot is available.
    pub(super) fn pump_merge_batches(&self) -> Result<()> {
        let Some(server_arc) = self.self_weak.get().and_then(std::sync::Weak::upgrade) else {
            return Ok(());
        };
        if self.workers.runtime_handle.lock().unwrap().is_none() {
            return Ok(());
        }
        let config = self.config();
        let snap = self.snapshot()?;
        if canban_scheduler::active_count_at(&snap, self.now_ms()) >= config.scheduler.max_agents {
            return Ok(());
        }
        let next = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let mut queued: Vec<MergeBatch> = db
                .list::<MergeBatch>()?
                .into_iter()
                .filter(|b| b.state == "queued")
                .collect();
            queued.sort_by_key(|b| b.created_at);
            queued.into_iter().find(|b| {
                let tid = b
                    .thread_id
                    .clone()
                    .unwrap_or_else(|| merge_batch_thread_id(&b.id));
                !self.acp_runtime.has_active_turn(&tid)
            })
        };
        let Some(candidate) = next else {
            return Ok(());
        };

        std::fs::create_dir_all(&self.home)?;
        std::fs::create_dir_all(&candidate.worktree)?;

        let started_ms = self.now_ms();
        let prepared = self.store.lock().unwrap().write_topic("chat", |db| {
            let Ok(mut batch) = db.get::<MergeBatch>(&candidate.id) else {
                return Ok(None);
            };
            if batch.state != "queued" {
                return Ok(None);
            }
            let project: Project = db.get(&batch.project_id)?;
            let thread_id = batch
                .thread_id
                .clone()
                .unwrap_or_else(|| merge_batch_thread_id(&batch.id));
            batch.thread_id = Some(thread_id.clone());
            if self.acp_runtime.has_active_turn(&thread_id) {
                return Ok(None);
            }
            if db.get_chat_thread(&thread_id)?.is_none() {
                let thread = canban_bots::ChatThread {
                    id: thread_id.clone(),
                    owner: canban_bots::ThreadOwner::Resource(canban_bots::ResourceRef::new(
                        "merge_batch",
                        batch.id.clone(),
                        Some(project.id.clone()),
                    )),
                    scope_id: Some(project.id.clone()),
                    bot_id: None,
                    title: merge_batch_thread_title(&batch),
                    acp_agent: None,
                    acp_model: None,
                    reasoning_effort: None,
                    orchestrator: None,
                    pinned: false,
                    last_message_at: started_ms,
                    last_sequence: 0,
                    archived: false,
                    external_channel: None,
                    selected_worktree_path: None,
                    created_at: started_ms,
                };
                db.save_chat_thread(&thread)?;
            }

            let raw_target = batch.profile_id.trim().trim_start_matches('@');
            let matched_bot = (!raw_target.is_empty())
                .then(|| {
                    crate::sessions::find_bot_by_target(db, raw_target)
                        .ok()
                        .flatten()
                })
                .flatten();
            let (bot_id_opt, profile_id_opt) = if let Some(ref bot) = matched_bot {
                ensure!(bot.enabled, "Bot '{}' is disabled", bot.name);
                (Some(bot.id.clone()), None)
            } else {
                let effective_rt = if raw_target.is_empty()
                    || canban_types::is_legacy_role_id(raw_target)
                {
                    crate::bots::resolve_default_acp_agent(&config, self.platform.exec_runner.as_ref())
                } else {
                    raw_target.to_owned()
                };
                if let Some(disabled_rt) = config
                    .runtimes
                    .iter()
                    .find(|r| r.id == effective_rt && !r.is_identity() && !r.enabled)
                {
                    bail!(
                        "Runtime '{}' is disabled; enable it in Settings before dispatching",
                        disabled_rt.id
                    );
                }
                if config
                    .runtimes
                    .iter()
                    .any(|r| r.id == effective_rt && !r.is_identity())
                {
                    let _ = canban_scheduler::select_in_project(
                        &config,
                        Some(&project),
                        Some(&effective_rt),
                    )?;
                } else {
                    let _ = canban_runtimes::resolve_engine(
                        &config,
                        &effective_rt,
                        Some(&self.home),
                    )?;
                }
                (None, Some(effective_rt))
            };

            let has_prior_session = db.latest_acp_session_for_thread(&thread_id)?.is_some();
            let last_msg = db
                .list_recent_chat_messages(&thread_id, 1)?
                .into_iter()
                .last();
            let resume_key_prefix = format!("merge_batch:{}:resume:", batch.id);
            let (prompt_text, saved_msg, saved_created) = if has_prior_session {
                let resume_prompt = format!(
                    "Server restarted while resolving merge batch `{}`. Inspect `{}` and continue resolving the batch, then report the outcome via `canban batch report`.",
                    batch.short_id(),
                    batch.worktree,
                );
                if let Some(existing) = last_msg
                    && existing.sender_kind == canban_bots::ChatSenderKind::System
                    && existing
                        .client_request_key
                        .as_deref()
                        .is_some_and(|k| k.starts_with(&resume_key_prefix))
                {
                    // Reuse an un-dispatched resume message (e.g. after `is_busy` re-queue or a
                    // crash before `spawn_session_turn` started) without ever falling back to the
                    // already-delivered initial `merge_batch:{id}` trigger message.
                    (resume_prompt, existing, false)
                } else {
                    let msg = canban_bots::ChatMessage {
                        id: format!("msg-{}", self.platform.id_gen.next_id()),
                        thread_id: thread_id.clone(),
                        sequence: 0,
                        client_request_key: Some(format!(
                            "{resume_key_prefix}{}",
                            self.platform.id_gen.next_id()
                        )),
                        sender_kind: canban_bots::ChatSenderKind::System,
                        sender_id: format!("merge_batch:{}", batch.id),
                        profile_id: profile_id_opt.clone(),
                        external_sender: None,
                        parts: vec![canban_bots::ChatContentPart::Text {
                            text: resume_prompt.clone(),
                        }],
                        status: canban_bots::ChatMessageStatus::Completed,
                        created_at: started_ms,
                        updated_at: started_ms,
                    };
                    let (saved, created) = db.append_chat_message(&msg)?;
                    (resume_prompt, saved, created)
                }
            } else {
                let msg = canban_bots::ChatMessage {
                    id: format!("msg-{}", self.platform.id_gen.next_id()),
                    thread_id: thread_id.clone(),
                    sequence: 0,
                    client_request_key: Some(format!("merge_batch:{}", batch.id)),
                    sender_kind: canban_bots::ChatSenderKind::System,
                    sender_id: format!("merge_batch:{}", batch.id),
                    profile_id: profile_id_opt.clone(),
                    external_sender: None,
                    parts: vec![canban_bots::ChatContentPart::Text {
                        text: batch.prompt.clone(),
                    }],
                    status: canban_bots::ChatMessageStatus::Completed,
                    created_at: started_ms,
                    updated_at: started_ms,
                };
                let (saved, created) = db.append_chat_message(&msg)?;
                (batch.prompt.clone(), saved, created)
            };
            batch.state = "running".into();
            batch.started_at = Some(started_ms);
            batch.error = None;
            batch.updated_at = started_ms;
            db.save(&batch)?;
            Ok(Some((
                batch,
                thread_id,
                bot_id_opt,
                profile_id_opt,
                prompt_text,
                saved_msg,
                saved_created,
            )))
        })?;

        let Some((
            mut batch,
            thread_id,
            bot_id_opt,
            profile_id_opt,
            prompt_text,
            saved_msg,
            saved_created,
        )) = prepared
        else {
            return Ok(());
        };
        if saved_created {
            self.emit_chat_delta(&thread_id, &saved_msg);
        }

        let spawn_res = server_arc.spawn_session_turn(crate::acp_runtime::SessionTurnRequest {
            thread_id: thread_id.clone(),
            prompt_text,
            prompt_blocks: Vec::new(),
            bot_id: bot_id_opt,
            profile_id: profile_id_opt,
            cwd: Some(batch.worktree.clone()),
            source_trust: canban_bots::SourceTrust::TrustedOwner,
            force_new_context: false,
            extra_system_prompt: None,
            workflow_run_id: None,
            workflow_step_key: None,
            workflow_visit: None,
            card_id: None,
            merge_batch_id: Some(batch.id.clone()),
            trigger_message_id: Some(saved_msg.id.clone()),
            client_request_key: saved_msg.client_request_key.clone(),
        });
        match spawn_res {
            Ok(_) => {
                self.emit("chat", None);
                self.emit("review", None);
            }
            Err(err) => {
                let err_msg = err.to_string();
                let is_busy = err_msg.contains("already has an active agent turn")
                    || err_msg.contains("Agent concurrency budget reached");
                let fail_now = self.now_ms();
                if is_busy {
                    let _ = self.store.lock().unwrap().write(|db| {
                        if let Ok(mut cur) = db.get::<MergeBatch>(&batch.id)
                            && cur.state == "running"
                        {
                            cur.state = "queued".into();
                            cur.started_at = None;
                            cur.updated_at = fail_now;
                            db.save(&cur)?;
                        }
                        Ok(())
                    });
                } else {
                    let ops = self.ops();
                    if let Ok(project) = self
                        .store
                        .lock()
                        .unwrap()
                        .db()
                        .get::<Project>(&batch.project_id)
                    {
                        ops.cleanup_batch_refs(&project, batch.short_id());
                    }
                    batch.state = "failed".into();
                    batch.error = Some(err_msg.clone());
                    batch.updated_at = fail_now;
                    let _ =
                        self.fail_batch_runs(&mut batch, "system", "execution.failed", &err_msg);
                    self.request_deliveries();
                    self.emit("review", None);
                }
            }
        }
        Ok(())
    }

    /// Marks any legacy PTY-backed `running` merge batch whose merge agent terminal exited without
    /// calling `batch.report` as `failed`. ACP-backed batches (`thread_id.is_some()`) are handled
    /// directly by `MergeBatchTurnHook`.
    pub(super) fn reconcile_merge_batches(&self) -> Result<()> {
        let exited: Vec<(MergeBatch, TerminalEntry)> = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let mut out = Vec::new();
            for b in db.list::<MergeBatch>()? {
                if b.state == "running"
                    && b.thread_id.is_none()
                    && let Ok(t) = db.get::<TerminalEntry>(&b.id)
                    && t.runtime
                        .as_ref()
                        .is_some_and(|r| r.state == "finished" || r.connection == "replaced")
                {
                    out.push((b, t));
                }
            }
            out
        };
        if exited.is_empty() {
            return Ok(());
        }
        let ops = self.ops();
        for (mut batch, term) in exited {
            if let Ok(project) = self
                .store
                .lock()
                .unwrap()
                .db()
                .get::<Project>(&batch.project_id)
            {
                ops.cleanup_batch_refs(&project, batch.short_id());
            }
            let replaced = term
                .runtime
                .as_ref()
                .is_some_and(|r| r.connection == "replaced");
            let display_label = {
                let store = self.store.lock().unwrap();
                merge_actor_display(store.db(), &batch.profile_id)
            };
            let reason = if replaced {
                format!(
                    "{display_label} terminal lost after Herdr restart without calling `canban batch report`"
                )
            } else {
                format!("{display_label} exited without calling `canban batch report`")
            };
            batch.state = "failed".into();
            batch.error = Some(reason.clone());
            batch.updated_at = self.now_ms();
            self.fail_batch_runs(&mut batch, "system", "execution.failed", &reason)?;
        }
        self.request_deliveries();
        self.emit("review", None);
        Ok(())
    }

    /// Maximum automatic re-queues for a `MergeBatch` whose Merge Agent ACP child process
    /// crashes unexpectedly before failing the batch permanently.
    pub(crate) const MAX_MERGE_BATCH_CRASH_RETRIES: u32 = 3;

    /// Handles an active `MergeBatch` when its Merge Agent ACP turn completes, is interrupted,
    /// or fails while `batch.state == "running"` without having called `batch.report`.
    ///
    /// When `unexpected_exit` is `true` (unexpected ACP child crash / EOF / transport failure,
    /// NOT normal completion or explicit user cancellation), automatically re-queues the batch
    /// (`state = "queued"`, `started_at = None`, `crash_retry_count += 1`) up to
    /// [`Self::MAX_MERGE_BATCH_CRASH_RETRIES`] so transient crashes self-heal without infinite
    /// retry loops.
    pub(crate) fn apply_merge_batch_turn_outcome(
        &self,
        hook: &crate::acp_runtime::MergeBatchTurnHook,
        msg_status: canban_bots::ChatMessageStatus,
        error: Option<String>,
        unexpected_exit: bool,
    ) {
        let batch_opt = {
            let store = self.store.lock().unwrap();
            store.db().get::<MergeBatch>(&hook.batch_id).ok()
        };
        let Some(mut batch) = batch_opt else {
            return;
        };
        if batch.state != "running" {
            return;
        }
        let display_label = {
            let store = self.store.lock().unwrap();
            merge_actor_display(store.db(), &batch.profile_id)
        };
        let reason = error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if msg_status == canban_bots::ChatMessageStatus::Interrupted {
                    format!(
                        "{display_label} turn interrupted without calling `canban batch report`"
                    )
                } else {
                    format!("{display_label} finished without calling `canban batch report`")
                }
            });
        if unexpected_exit
            && msg_status == canban_bots::ChatMessageStatus::Failed
            && batch.crash_retry_count < Self::MAX_MERGE_BATCH_CRASH_RETRIES
        {
            let now_ms = self.now_ms();
            batch.crash_retry_count = batch.crash_retry_count.saturating_add(1);
            batch.state = "queued".into();
            batch.started_at = None;
            batch.queued_at = Some(now_ms);
            batch.error = Some(format!(
                "Transient {display_label} agent runtime crash (retry {}/{}): {reason}",
                batch.crash_retry_count,
                Self::MAX_MERGE_BATCH_CRASH_RETRIES
            ));
            batch.updated_at = now_ms;
            let _ = self.store.lock().unwrap().write(|db| db.save(&batch));
            self.request_deliveries();
            self.emit("review", None);
            self.wake_runtime();
            return;
        }
        let ops = self.ops();
        if let Ok(project) = self
            .store
            .lock()
            .unwrap()
            .db()
            .get::<Project>(&batch.project_id)
        {
            ops.cleanup_batch_refs(&project, batch.short_id());
        }
        let final_reason =
            if unexpected_exit && batch.crash_retry_count >= Self::MAX_MERGE_BATCH_CRASH_RETRIES {
                format!(
                    "{display_label} exceeded crash retry limit ({}/{}): {reason}",
                    batch.crash_retry_count,
                    Self::MAX_MERGE_BATCH_CRASH_RETRIES
                )
            } else {
                reason
            };
        batch.state = "failed".into();
        batch.error = Some(final_reason.clone());
        batch.updated_at = self.now_ms();
        let _ = self.fail_batch_runs(&mut batch, "system", "execution.failed", &final_reason);
        self.request_deliveries();
        self.emit("review", None);
    }

    fn fail_batch_runs(
        &self,
        batch: &mut MergeBatch,
        actor: &str,
        event_kind: &str,
        reason: &str,
    ) -> Result<()> {
        self.store.lock().unwrap().write(|db| {
            let now_ms = self.now_ms();
            db.save(batch)?;
            for item in batch.items.iter().filter(|i| !i.evicted) {
                let Ok(mut card) = db.get::<Card>(&item.card_id) else {
                    continue;
                };
                let Ok(mut run) = db.get::<WorkflowRun>(&item.workflow_run_id) else {
                    continue;
                };
                if run.state != "waiting_batch" {
                    continue;
                }
                if event_kind == "execution.failed" {
                    run.state = "failed".into();
                    run.error = Some(reason.to_owned());
                    clear_batch_inputs(&mut run);
                    run.updated_at = now_ms;
                    card.attention = Some(reason.to_owned());
                    card.human_gate = Some(HumanGate {
                        reason: reason.to_owned(),
                        terminal_id: batch.thread_id.is_none().then(|| batch.id.clone()),
                        next_stage: None,
                    });
                    card.revision += 1;
                    db.save(&run)?;
                    db.save(&card)?;
                    db.save(&canban_notifications::attention_at(
                        &card.project_id,
                        &card.id,
                        reason,
                        now_ms,
                    ))?;
                } else {
                    canban_workflow_engine::runtime::WorkflowTx::at(db, now_ms)
                        .hold_delivery(&mut card, &mut run, reason)?;
                }
                log(
                    db,
                    &card,
                    crate::CardEvent {
                        kind: event_kind,
                        actor,
                        message: reason,
                        terminal_id: Some(batch.id.as_str()),
                        data: json!({"batch_id":batch.id,"workflow_run_id":run.id}),
                    },
                    now_ms,
                )?;
            }
            Ok(())
        })
    }

    /// Retries Deliver queue entries that previously belonged to a `merge-queue:` batch.
    pub(super) fn retry_merge_batch_runs(
        &self,
        db: Db<'_>,
        p: &Value,
        entry: &TerminalEntry,
    ) -> Result<Value> {
        ensure!(
            p["execution"].is_null(),
            "Retry requires an explicit user decision"
        );
        let batch = db.get::<MergeBatch>(&entry.id)?;
        ensure!(!batch.active(), "Merge batch is still active");
        let target_card = p["card_id"]
            .as_str()
            .and_then(|s| (!s.trim().is_empty()).then_some(s.trim().to_owned()));
        let mut retried = 0usize;
        let now_ms = self.now_ms();
        for item in &batch.items {
            if target_card
                .as_deref()
                .is_some_and(|cid| cid != item.card_id)
            {
                continue;
            }
            let Ok(mut card) = db.get::<Card>(&item.card_id) else {
                continue;
            };
            if card.archived_at.is_some() {
                continue;
            }
            let Ok(mut run) = db.get::<WorkflowRun>(&item.workflow_run_id) else {
                continue;
            };
            if !run.active() || !run.step_is_deliver() {
                continue;
            }
            let wf_tx = canban_workflow_engine::runtime::WorkflowTx::at(db, now_ms);
            if run.state == "waiting_approval" {
                wf_tx.approve(
                    &mut card,
                    &mut run,
                    canban_workflow_engine::runtime::ApprovalDecision::Approve,
                )?;
            } else {
                wf_tx.requeue_delivery(&mut card, &mut run)?;
            }
            log(
                db,
                &card,
                crate::CardEvent {
                    kind: "execution.retry_queued",
                    actor: "user",
                    message: "Queued in merge queue",
                    terminal_id: Some(entry.id.as_str()),
                    data: json!({"terminal_id":entry.id,"workflow_run_id":run.id,"queued_for_delivery":true}),
                },
                now_ms,
            )?;
            retried += 1;
        }
        ensure!(retried > 0, "No retryable Cards found in merge batch");
        Ok(serde_json::to_value(entry)?)
    }

    fn close_batch_session(&self, batch: &MergeBatch) {
        if let Some(ref thread_id) = batch.thread_id {
            let _ = self.cancel_acp_turn(thread_id);
            self.evict_live_session(thread_id);
        } else {
            self.close_batch_terminal(&batch.id);
        }
    }

    fn close_batch_terminal(&self, batch_id: &str) {
        let entry_opt = {
            let store = self.store.lock().unwrap();
            store.db().get::<TerminalEntry>(batch_id).ok()
        };
        let Some(mut entry) = entry_opt else {
            return;
        };
        let kill_target = entry.runtime.as_ref().and_then(|r| {
            if r.state != "finished" {
                r.core_id.clone().zip(r.terminal.clone())
            } else {
                None
            }
        });
        if let Some((core, terminal)) = kill_target {
            let client = self.herdr_client();
            if self.verified_core_id().ok().as_deref() == Some(core.as_str()) {
                let _ = client.call("terminal.kill", json!({"terminal": terminal}));
            }
        }
        let _ = self.store.lock().unwrap().write(|db| {
            let mut current: TerminalEntry = db.get(batch_id)?;
            if let Some(r) = &mut current.runtime {
                r.state = "finished".into();
            } else {
                current.runtime = Some(TerminalRuntime {
                    core_id: None,
                    terminal: None,
                    state: "finished".into(),
                    connection: "connected".into(),
                    error: None,
                    agent_status: None,
                    agent_turn: None,
                    observed_agent: None,
                    waiting: None,
                    command: None,
                });
            }
            entry = current.clone();
            db.save(&current)
        });
        self.emit("terminals", None);
    }

    pub(super) fn resolve_batch_for_params(&self, db: Db<'_>, p: &Value) -> Result<MergeBatch> {
        if let Some(bid) = trimmed_opt(p["batch_id"].as_str())
            .or_else(|| trimmed_opt(p["batch"].as_str()))
            .or_else(|| {
                trimmed_opt(p["terminal_id"].as_str()).filter(|s| s.starts_with("merge-queue:"))
            })
        {
            if let Ok(b) = db.get::<MergeBatch>(&bid) {
                return Ok(b);
            }
            if let Some(b) = db
                .list::<MergeBatch>()?
                .into_iter()
                .find(|b| b.short_id() == bid)
            {
                return Ok(b);
            }
            bail!("Merge batch not found: {bid}");
        }
        let project_id = trimmed_opt(p["project_id"].as_str())
            .map(|raw| super::resolve_project_id(db, &raw))
            .transpose()?;
        let cwd = trimmed_opt(p["cwd"].as_str());
        let mut active: Vec<MergeBatch> = db
            .list::<MergeBatch>()?
            .into_iter()
            .filter(|b| b.active())
            .filter(|b| project_id.as_deref().is_none_or(|pid| b.project_id == pid))
            .filter(|b| {
                cwd.as_deref()
                    .is_none_or(|c| super::path_within(&b.worktree, c))
            })
            .collect();
        active.sort_by_key(|b| b.created_at);
        ensure!(
            !active.is_empty(),
            "No active merge batch matches the provided scope"
        );
        ensure!(
            active.len() == 1,
            "Multiple active merge batches found; pass --batch"
        );
        Ok(active.pop().unwrap())
    }

    /// `batch.bind`: captures a provider session ID onto an active `MergeBatch`.
    pub(super) fn batch_bind(&self, p: Value) -> Result<Value> {
        let session = strp(&p, "session_id")?;
        ensure!(
            !session.is_empty() && session.len() < 512,
            "Invalid provider session ID"
        );
        self.mutate("batch.bind", &p, |db| {
            let mut batch = self.resolve_batch_for_params(db, &p)?;
            batch.provider_session_id = Some(session.to_owned());
            batch.updated_at = self.now_ms();
            db.save(&batch)?;
            Ok(json!({
                "bound": true,
                "batch_id": batch.id,
                "session_id": session,
            }))
        })
    }

    /// `batch.report`: handles `working | completed | blocked | failed` outcomes (and optional
    /// `--evict` card numbers) from the batch Merge Agent session.
    pub(super) fn batch_report(&self, p: Value) -> Result<Value> {
        let state = strp(&p, "state")?;
        ensure!(
            matches!(state, "working" | "completed" | "blocked" | "failed"),
            "invalid_report: batch.report supports working | completed | blocked | failed"
        );
        let key = strp(&p, "request_key")?;
        let fingerprint = canban_context::digest(&serde_json::to_vec(&p)?);
        let message = p["message"].as_str().unwrap_or("").trim().to_owned();

        let (batch, project) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            if let Some(old) = db
                .list::<Report>()?
                .into_iter()
                .find(|r| r.request_key == key)
            {
                ensure!(old.fingerprint == fingerprint, "request_key_conflict");
                return Ok(json!({"accepted":true,"duplicate":true}));
            }
            let batch = self.resolve_batch_for_params(db, &p)?;
            let project: Project = db.get(&batch.project_id)?;
            (batch, project)
        };
        ensure!(
            batch.active(),
            "Merge batch {} is already {}",
            batch.short_id(),
            batch.state
        );

        let evict_tokens: Vec<String> = p["evict"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| {
                        v.as_str()
                            .map(|s| s.trim().trim_start_matches('#').to_owned())
                            .or_else(|| v.as_u64().map(|n| n.to_string()))
                    })
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let report_id = self.next_id();
        let report_path = if let Some(body) = p["body"].as_str() {
            let path = self
                .home
                .join("terminals")
                .join(&batch.id)
                .join("reports")
                .join(format!("{report_id}.md"));
            canban_context::atomic_with_durability(
                &path,
                body.as_bytes(),
                self.platform.fs_durability,
            )?;
            Some(canban_context::relative(&self.home, &path)?)
        } else {
            None
        };
        let raw_actor_id = p["profile_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&batch.profile_id);
        let display_label = {
            let store = self.store.lock().unwrap();
            merge_actor_display(store.db(), raw_actor_id)
        };
        let actor = if canban_types::is_legacy_role_id(raw_actor_id) {
            "agent:merge_agent".to_owned()
        } else {
            format!("agent:{raw_actor_id}")
        };

        if state == "working" {
            let primary_card = batch
                .items
                .first()
                .map(|i| i.card_id.clone())
                .unwrap_or_default();
            self.store.lock().unwrap().write(|db| {
                let now_ms = self.now_ms();
                db.save(&Report {
                    id: report_id,
                    terminal_id: Some(batch.id.clone()),
                    workflow_run_id: None,
                    actor: actor.clone(),
                    project_id: batch.project_id.clone(),
                    card_id: primary_card,
                    state: state.into(),
                    message: message.clone(),
                    path: report_path.clone(),
                    request_key: key.into(),
                    fingerprint,
                    created_at: now_ms,
                })?;
                for item in &batch.items {
                    if let Ok(card) = db.get::<Card>(&item.card_id) {
                        log(db, &card, crate::CardEvent { kind: "execution.reported", actor: &actor, message: &format!("working: {message}"), terminal_id: Some(batch.id.as_str()), data: json!({"batch_id":batch.id,"state":"working","path":report_path}) }, now_ms)?;
                    }
                }
                Ok(())
            })?;
            return Ok(json!({
                "accepted": true,
                "duplicate": false,
                "recorded_state": "working",
                "batch_id": batch.id,
            }));
        }

        let mut updated_batch = batch.clone();
        for tok in &evict_tokens {
            let mut matched = false;
            for item in &mut updated_batch.items {
                if item.card_id == *tok || item.card_number.to_string() == *tok {
                    item.evicted = true;
                    matched = true;
                }
            }
            ensure!(
                matched,
                "Card `{tok}` is not part of batch {}",
                batch.short_id()
            );
        }

        let ops = self.ops();
        if state == "completed" {
            let card_ids: Vec<String> = updated_batch
                .items
                .iter()
                .filter(|i| !i.evicted)
                .map(|i| i.card_id.clone())
                .collect();
            let _merging = self.track_merging_many(&card_ids);
            let remaining: Vec<MergeBatchItem> = updated_batch
                .items
                .iter()
                .filter(|i| !i.evicted)
                .cloned()
                .collect();

            if remaining.is_empty() {
                let _ = ops.ensure_merge_queue_worktree(
                    &self.home,
                    &project,
                    &updated_batch.target_head,
                );
                ops.cleanup_batch_refs(&project, updated_batch.short_id());
                updated_batch.state = "completed".into();
                updated_batch.updated_at = self.now_ms();
                let evict_reason = if message.is_empty() {
                    format!("Evicted from merge batch by {display_label}")
                } else {
                    format!("Evicted from merge batch by {display_label}: {message}")
                };
                self.hold_evicted_batch_items(&mut updated_batch, &actor, &evict_reason, true)?;
                self.save_batch_report_record(Report {
                    id: report_id,
                    terminal_id: Some(updated_batch.id.clone()),
                    workflow_run_id: None,
                    actor: actor.clone(),
                    project_id: updated_batch.project_id.clone(),
                    card_id: updated_batch
                        .items
                        .first()
                        .map(|i| i.card_id.clone())
                        .unwrap_or_default(),
                    state: state.to_owned(),
                    message: message.clone(),
                    path: report_path,
                    request_key: key.to_owned(),
                    fingerprint,
                    created_at: self.now_ms(),
                })?;
                self.close_batch_session(&updated_batch);
                self.request_deliveries();
                self.emit("review", None);
                return Ok(json!({
                    "accepted": true,
                    "duplicate": false,
                    "recorded_state": "completed",
                    "batch_id": updated_batch.id,
                    "delivered": 0,
                    "evicted": updated_batch.items.len(),
                }));
            }

            let resolved_head = ops.verify_clean_batch_worktree(
                Path::new(&updated_batch.worktree),
                &updated_batch.target_head,
            )?;
            if let Some(cmd) = updated_batch.test_command.as_deref() {
                let log_path = self
                    .home
                    .join("terminals")
                    .join(&updated_batch.id)
                    .join("batch-test.log");
                let test_outcome =
                    ops.run_batch_tests(Path::new(&updated_batch.worktree), cmd, &log_path)?;
                if !test_outcome.passed {
                    bail!(
                        "Batch test command `{cmd}` failed (exit {:?}):\n{}",
                        test_outcome.exit_code,
                        test_outcome.tail
                    );
                }
            }
            let push_result = {
                let holder = self.checkout_holder_label(
                    &format!("Batch code delivery ({})", updated_batch.short_id()),
                    &project,
                    Some(&updated_batch.target_branch),
                );
                let _checkout_gate = self.lock_checkout(&project, holder);
                let ff_res = ops.fast_forward_target(
                    &project,
                    &updated_batch.target_branch,
                    &updated_batch.target_head,
                    &resolved_head,
                );
                if let Err(err) = ff_res {
                    let already_at_resolved_head = matches!(
                        err.downcast_ref::<DeliveryError>(),
                        Some(DeliveryError::TargetAdvanced)
                    ) && ops
                        .check_main_checkout_ready(&project, Some(&updated_batch.target_branch))
                        .is_ok_and(|(_, cur_head)| cur_head == resolved_head);
                    if !already_at_resolved_head {
                        return Err(err);
                    }
                }
                if updated_batch.sync_upstream {
                    Some(ops.push_target_branch(&project, &updated_batch.target_branch))
                } else {
                    None
                }
            };
            if matches!(&push_result, Some(Ok(Some(_)))) {
                self.check_failpoint(canban_types::FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE)?;
            }
            ops.cleanup_batch_refs(&project, updated_batch.short_id());

            let evict_reason = if message.is_empty() {
                format!("Evicted from merge batch by {display_label}")
            } else {
                format!("Evicted from merge batch by {display_label}: {message}")
            };
            let evicted_count = updated_batch.items.iter().filter(|i| i.evicted).count();
            if evicted_count > 0 {
                self.hold_evicted_batch_items(&mut updated_batch, &actor, &evict_reason, false)?;
            }
            self.finalize_clean_batch(
                &mut updated_batch,
                &resolved_head,
                push_result,
                BatchFinalizeMode::Resolved { actor: &actor },
            )?;
            self.save_batch_report_record(Report {
                id: report_id,
                terminal_id: Some(updated_batch.id.clone()),
                workflow_run_id: None,
                actor: actor.clone(),
                project_id: updated_batch.project_id.clone(),
                card_id: updated_batch
                    .items
                    .first()
                    .map(|i| i.card_id.clone())
                    .unwrap_or_default(),
                state: state.to_owned(),
                message: message.clone(),
                path: report_path,
                request_key: key.to_owned(),
                fingerprint,
                created_at: self.now_ms(),
            })?;
            self.close_batch_session(&updated_batch);
            self.request_deliveries();
            return Ok(json!({
                "accepted": true,
                "duplicate": false,
                "recorded_state": "completed",
                "batch_id": updated_batch.id,
                "commit": resolved_head,
                "delivered": remaining.len(),
                "evicted": evicted_count,
            }));
        }

        // state is "blocked" | "failed"
        let _ = ops.ensure_merge_queue_worktree(&self.home, &project, &updated_batch.target_head);
        ops.cleanup_batch_refs(&project, updated_batch.short_id());
        let reason = if message.is_empty() {
            format!("Batch merge {state} (reported by {display_label})")
        } else {
            format!("{display_label}: {message}")
        };
        updated_batch.state = state.into();
        updated_batch.error = Some(reason.clone());
        updated_batch.updated_at = self.now_ms();
        self.fail_batch_runs(&mut updated_batch, &actor, "execution.reported", &reason)?;
        self.save_batch_report_record(Report {
            id: report_id,
            terminal_id: Some(updated_batch.id.clone()),
            workflow_run_id: None,
            actor: actor.clone(),
            project_id: updated_batch.project_id.clone(),
            card_id: updated_batch
                .items
                .first()
                .map(|i| i.card_id.clone())
                .unwrap_or_default(),
            state: state.to_owned(),
            message: message.clone(),
            path: report_path,
            request_key: key.to_owned(),
            fingerprint,
            created_at: self.now_ms(),
        })?;
        self.close_batch_session(&updated_batch);
        self.request_deliveries();
        self.emit("review", None);
        Ok(json!({
            "accepted": true,
            "duplicate": false,
            "recorded_state": state,
            "batch_id": updated_batch.id,
        }))
    }

    fn hold_evicted_batch_items(
        &self,
        batch: &mut MergeBatch,
        actor: &str,
        reason: &str,
        save_batch: bool,
    ) -> Result<()> {
        self.store.lock().unwrap().write(|db| {
            let now_ms = self.now_ms();
            if save_batch {
                db.save(batch)?;
            }
            for item in batch.items.iter().filter(|i| i.evicted) {
                let mut card: Card = db.get(&item.card_id)?;
                let mut run: WorkflowRun = db.get(&item.workflow_run_id)?;
                if run.state == "waiting_batch" {
                    canban_workflow_engine::runtime::WorkflowTx::at(db, now_ms)
                        .hold_delivery(&mut card, &mut run, reason)?;
                    log(
                        db,
                        &card,
                        crate::CardEvent {
                            kind: "review.batch_evicted",
                            actor,
                            message: reason,
                            terminal_id: Some(batch.id.as_str()),
                            data: json!({"batch_id":batch.id,"workflow_run_id":run.id}),
                        },
                        now_ms,
                    )?;
                }
            }
            Ok(())
        })
    }

    fn save_batch_report_record(&self, report: Report) -> Result<()> {
        self.store.lock().unwrap().write(|db| db.save(&report))
    }

    /// Cancels an active `MergeBatch` when its ACP conversation thread is archived or deleted.
    pub(super) fn cancel_batch_from_thread_close(&self, thread_id: &str) -> Result<bool> {
        let now_ms = self.now_ms();
        let cancelled = self.store.lock().unwrap().write(|db| {
            let mut batch_opt = thread_id
                .strip_prefix("thread:merge_batch:")
                .and_then(|bid| db.get::<MergeBatch>(bid).ok());
            if batch_opt.is_none() {
                batch_opt = db
                    .list::<MergeBatch>()?
                    .into_iter()
                    .find(|b| b.thread_id.as_deref() == Some(thread_id));
            }
            let Some(mut batch) = batch_opt else {
                return Ok(false);
            };
            if !batch.active() {
                return Ok(false);
            }
            batch.state = "cancelled".into();
            batch.error = Some("Merge batch conversation closed by user".into());
            batch.updated_at = now_ms;
            db.save(&batch)?;
            if let Ok(project) = db.get::<Project>(&batch.project_id) {
                let ops = self.ops();
                let _ = ops.ensure_merge_queue_worktree(&self.home, &project, &batch.target_head);
                ops.cleanup_batch_refs(&project, batch.short_id());
            }
            for batch_item in batch.items.iter().filter(|i| !i.evicted) {
                let Ok(mut card) = db.get::<Card>(&batch_item.card_id) else {
                    continue;
                };
                let Ok(mut run) = db.get::<WorkflowRun>(&batch_item.workflow_run_id) else {
                    continue;
                };
                if run.state == "waiting_batch" {
                    canban_workflow_engine::runtime::WorkflowTx::at(db, now_ms).hold_delivery(
                        &mut card,
                        &mut run,
                        "Merge batch conversation closed by user; resume or retry to queue again",
                    )?;
                    log(db, &card, crate::CardEvent { kind: "execution.close_requested", actor: "user", message: "Merge batch conversation closed by user", terminal_id: None, data: json!({"batch_id":batch.id,"thread_id":thread_id,"workflow_run_id":run.id}) }, now_ms)?;
                }
            }
            Ok(true)
        })?;
        if cancelled {
            let _ = self.cancel_acp_turn(thread_id);
            self.evict_live_session(thread_id);
            self.request_deliveries();
            self.emit("review", None);
        }
        Ok(cancelled)
    }

    /// Cancels an active `MergeBatch` when its `merge-queue:` terminal is manually closed.
    pub(super) fn cancel_batch_from_terminal_close(
        &self,
        db: Db<'_>,
        batch: &mut MergeBatch,
        item: &mut TerminalEntry,
    ) -> Result<()> {
        if batch.state == "queued" {
            item.runtime = Some(TerminalRuntime {
                core_id: None,
                terminal: None,
                state: "finished".into(),
                connection: "connected".into(),
                error: None,
                agent_status: None,
                agent_turn: None,
                observed_agent: None,
                waiting: None,
                command: None,
            });
            db.save(item)?;
        }
        let now_ms = self.now_ms();
        batch.state = "cancelled".into();
        batch.error = Some("Merge batch terminal closed by user".into());
        batch.updated_at = now_ms;
        db.save(batch)?;
        if let Ok(project) = db.get::<Project>(&batch.project_id) {
            let ops = self.ops();
            let _ = ops.ensure_merge_queue_worktree(&self.home, &project, &batch.target_head);
            ops.cleanup_batch_refs(&project, batch.short_id());
        }
        for batch_item in batch.items.iter().filter(|i| !i.evicted) {
            let Ok(mut card) = db.get::<Card>(&batch_item.card_id) else {
                continue;
            };
            let Ok(mut run) = db.get::<WorkflowRun>(&batch_item.workflow_run_id) else {
                continue;
            };
            if run.state == "waiting_batch" {
                canban_workflow_engine::runtime::WorkflowTx::at(db, now_ms).hold_delivery(
                    &mut card,
                    &mut run,
                    "Merge batch terminal closed by user; resume or retry to queue again",
                )?;
                log(
                    db,
                    &card,
                    crate::CardEvent {
                        kind: "execution.close_requested",
                        actor: "user",
                        message: "Merge batch terminal closed by user",
                        terminal_id: Some(batch.id.as_str()),
                        data: json!({"batch_id":batch.id,"workflow_run_id":run.id}),
                    },
                    now_ms,
                )?;
            }
        }
        Ok(())
    }
}
