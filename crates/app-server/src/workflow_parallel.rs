//! Workflow `parallel` read-only fan-out orchestration and server-private `$CANBAN_ENV` snapshots.
//!
//! All read-only ACP execution, 4-layer enforcement (`SandboxStrength`, `ReadOnlyPermissionGuard`,
//! `WorktreeFingerprint`, `review_readonly` MCP toolset), transactional finding staging, bounded
//! `<= 64 KiB` artifact persistence, and `review.draft.merge_findings` commits are delegated
//! directly to the shared [`crate::review_runner`] module (zero duplication with Card #214).

use crate::AppServer;
use crate::review_runner::{
    ReadOnlyReviewOutcome, ReadOnlyReviewRequest, ReviewTarget, ReviewTrigger,
};
use anyhow::{Context, Result, ensure};
use canban_types::*;
use canban_workflow_engine::runtime as engine;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const MAX_ENV_SNAPSHOTS_PER_RUN: usize = 16;

/// Active in-flight parallel branch handle tracked by `AppServer`.
pub(crate) struct ActiveParallelBranch {
    pub run_id: String,
    pub step_id: String,
    pub visit: u32,
    pub branch_id: String,
    pub card_id: Option<String>,
    pub started_at: u64,
    pub timeout_ms: u64,
    pub cancelled: Arc<AtomicBool>,
}

fn sanitize_path_token(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn branch_outcome_from_review(
    outcome: ReadOnlyReviewOutcome,
    duration_ms: u64,
) -> engine::ParallelBranchOutcome {
    let mut blocker_count: u32 = 0;
    let mut nit_count: u32 = 0;
    let mut blocker_lines = Vec::new();
    for f in &outcome.findings {
        if f.severity == ReviewSeverity::Blocker {
            blocker_count = blocker_count.saturating_add(1);
            let start = f.start_line;
            let end = f.end_line.unwrap_or(start);
            let loc = if end > start {
                format!("{}:{start}-{end}", f.path)
            } else if start > 0 {
                format!("{}:{start}", f.path)
            } else {
                f.path.clone()
            };
            let body = f.body.trim();
            if !body.is_empty() {
                blocker_lines.push(format!("{loc} [{}]: {body}", outcome.author));
            }
        } else {
            nit_count = nit_count.saturating_add(1);
        }
    }
    let eff_verdict = if blocker_count > 0 {
        "request_changes".to_owned()
    } else {
        outcome.verdict
    };
    engine::ParallelBranchOutcome {
        status: "completed".into(),
        duration_ms,
        verdict: Some(eff_verdict),
        summary: outcome.summary,
        blocker_count,
        nit_count,
        blocker_lines,
        error: None,
        artifact_path: outcome.artifact_path,
    }
}

fn resolve_branch_review_target(
    db: canban_storage::Db<'_>,
    config: &Config,
    project: Option<&Project>,
    branch: &ParallelBranch,
) -> Result<ReviewTarget> {
    if let Some(bot_ref) = branch
        .bot
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let bot = crate::sessions::find_bot_by_target(db, bot_ref)?
            .with_context(|| format!("Unknown bot @{bot_ref}"))?;
        ensure!(bot.enabled, "Bot '{}' is disabled", bot.name);
        return Ok(ReviewTarget::Bot { bot_id: bot.id });
    }
    let rt = canban_scheduler::select_in_project(
        config,
        project,
        branch
            .runtime
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    )?;
    Ok(ReviewTarget::Runtime {
        runtime_id: rt.id,
        model: rt.model,
        reasoning_effort: rt.effort,
    })
}

impl AppServer {
    /// Saves a server-private `0600` pre-step `$CANBAN_ENV` snapshot on disk (never inside
    /// `WorkflowRun.inputs` or `Snapshot`), redacting any value matching active Vault secrets.
    pub(crate) fn save_private_step_env_snapshot(
        &self,
        run_id: &str,
        project_id: &str,
        step_id: &str,
        env_map: &BTreeMap<String, String>,
    ) -> Result<()> {
        let secrets = self
            .decrypted_secrets_for_project(project_id)
            .unwrap_or_default();
        let secret_vals: Vec<&str> = secrets
            .values()
            .map(String::as_str)
            .filter(|v| !v.is_empty())
            .collect();
        let mut sanitized = BTreeMap::new();
        for (k, v) in env_map {
            let contains_secret = secret_vals.iter().any(|sv| v == *sv || v.contains(sv));
            if !contains_secret {
                sanitized.insert(k.clone(), v.clone());
            }
        }
        let dir = self
            .home
            .join("runs")
            .join(sanitize_path_token(run_id))
            .join("env_snapshots");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.json", sanitize_path_token(step_id)));
        let bytes = serde_json::to_vec(&sanitized)?;
        std::fs::write(&path, bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let mut entries: Vec<(u128, PathBuf)> = rd
                .flatten()
                .map(|e| {
                    let p = e.path();
                    let mtime = e
                        .metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    (mtime, p)
                })
                .collect();
            if entries.len() > MAX_ENV_SNAPSHOTS_PER_RUN {
                entries.sort_by_key(|(ts, _)| *ts);
                let remove_n = entries.len() - MAX_ENV_SNAPSHOTS_PER_RUN;
                for (_, p) in entries.into_iter().take(remove_n) {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
        Ok(())
    }

    /// Loads a previously saved server-private `$CANBAN_ENV` snapshot for `workflow.replay`.
    pub(crate) fn load_private_step_env_snapshot(
        &self,
        run_id: &str,
        step_id: &str,
    ) -> Option<BTreeMap<String, String>> {
        let path = self
            .home
            .join("runs")
            .join(sanitize_path_token(run_id))
            .join("env_snapshots")
            .join(format!("{}.json", sanitize_path_token(step_id)));
        let raw = std::fs::read(&path).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    fn decrypted_secrets_for_project(&self, project_id: &str) -> Result<BTreeMap<String, String>> {
        let mut out = BTreeMap::new();
        let store = self.store.lock().unwrap();
        let db = store.db();
        for (scope, target) in [
            (canban_storage::env::SCOPE_GLOBAL, ""),
            (canban_storage::env::SCOPE_PROJECT, project_id),
        ] {
            if let Ok(entries) =
                canban_storage::env::list_decrypted_scope(db.conn, &self.home, scope, target)
            {
                for (key, (val, _)) in entries {
                    out.insert(key, val.as_str().to_owned());
                }
            }
        }
        Ok(out)
    }

    /// Reconciles interrupted `waiting_parallel` runs after a server restart:
    /// preserves all `completed` branches untouched, resets interrupted `running` branches to
    /// `pending` once (`retry_count == 0 -> 1`) or marks them `failed` if already retried once.
    pub(crate) fn reconcile_interrupted_parallel_branches(&self) -> Result<usize> {
        let now_ms = self.now_ms();
        let active_keys: std::collections::BTreeSet<(String, String, u32, String)> = {
            let guard = self.workers.active_parallel_branches.lock().unwrap();
            guard
                .values()
                .map(|b| {
                    (
                        b.run_id.clone(),
                        b.step_id.clone(),
                        b.visit,
                        b.branch_id.clone(),
                    )
                })
                .collect()
        };
        let mut reconciled = 0usize;
        let failed_branches: Vec<(String, Option<String>, String)> =
            self.store.lock().unwrap().write(|db| {
                let mut to_fail = Vec::new();
                for mut run in db.list::<WorkflowRun>()? {
                    if !run.active() || run.state != "waiting_parallel" {
                        continue;
                    }
                    let Some(step_id) = run.step.clone() else {
                        continue;
                    };
                    let Some(pstate) = run
                        .inputs
                        .get_mut("parallel_state")
                        .and_then(Value::as_object_mut)
                    else {
                        continue;
                    };
                    let Some(bmap) = pstate.get_mut("branches").and_then(Value::as_object_mut)
                    else {
                        continue;
                    };
                    let mut changed = false;
                    for (branch_id, bval) in bmap.iter_mut() {
                        if bval["status"].as_str() != Some("running") {
                            continue;
                        }
                        if active_keys.contains(&(
                            run.id.clone(),
                            step_id.clone(),
                            run.visit,
                            branch_id.clone(),
                        )) {
                            continue;
                        }
                        let retries = bval["retry_count"].as_u64().unwrap_or(0);
                        if retries == 0 {
                            bval["status"] = json!("pending");
                            bval["retry_count"] = json!(1);
                            changed = true;
                            reconciled += 1;
                        } else {
                            to_fail.push((run.id.clone(), run.card_id.clone(), branch_id.clone()));
                        }
                    }
                    if changed {
                        run.updated_at = now_ms;
                        db.save(&run)?;
                    }
                }
                Ok(to_fail)
            })?;

        for (run_id, card_id, branch_id) in failed_branches {
            let _ = self.store.lock().unwrap().write(|db| {
                let mut run: WorkflowRun = db.get(&run_id)?;
                if !run.active() || run.state != "waiting_parallel" {
                    return Ok(());
                }
                let mut card_opt = card_id.as_deref().and_then(|cid| db.get::<Card>(cid).ok());
                let outcome = engine::ParallelBranchOutcome {
                    status: "failed".into(),
                    duration_ms: 0,
                    verdict: None,
                    summary: String::new(),
                    blocker_count: 0,
                    nit_count: 0,
                    blocker_lines: Vec::new(),
                    error: Some("Interrupted by host restart".into()),
                    artifact_path: None,
                };
                let _ = engine::WorkflowTx::at(db, now_ms).record_parallel_branch_outcome(
                    card_opt.as_mut(),
                    &mut run,
                    &branch_id,
                    outcome,
                )?;
                reconciled += 1;
                Ok(())
            });
        }
        Ok(reconciled)
    }

    /// Cancels all in-flight parallel branch tasks belonging to `run_id`.
    pub(crate) fn cancel_parallel_branches_for_run(&self, run_id: &str) -> bool {
        let mut cancel_cards = Vec::new();
        let any = {
            let mut guard = self.workers.active_parallel_branches.lock().unwrap();
            let mut found = false;
            for branch in guard.values() {
                if branch.run_id == run_id {
                    branch.cancelled.store(true, Ordering::SeqCst);
                    if let Some(cid) = &branch.card_id {
                        cancel_cards.push(cid.clone());
                    }
                    found = true;
                }
            }
            guard.retain(|_, b| b.run_id != run_id);
            found
        };
        for cid in cancel_cards {
            let _ = self.cancel_readonly_review(&cid, None);
        }
        any
    }

    /// Pumps active `waiting_parallel` runs:
    /// 1. Enforces deterministic `Clock`-driven branch timeouts.
    /// 2. Incrementally dispatches `pending` branches in declaration order up to
    ///    `scheduler.max_agents - active_now` (zero deadlock even at `max_agents == 1`),
    ///    delegating execution to [`AppServer::execute_readonly_review`].
    pub(crate) fn pump_workflow_parallel_steps(&self) -> Result<bool> {
        let Some(server_arc) = self.self_weak.get().and_then(std::sync::Weak::upgrade) else {
            return Ok(false);
        };
        let Some(rt_handle) = self.workers.runtime_handle.lock().unwrap().clone() else {
            return Ok(false);
        };
        let now_ms = self.now_ms();

        // 1. Enforce clock-driven timeouts on active parallel branches.
        let timed_out: Vec<(String, Option<String>, String, u64)> = {
            let mut guard = self.workers.active_parallel_branches.lock().unwrap();
            let mut expired = Vec::new();
            guard.retain(|_, b| {
                let elapsed = now_ms.saturating_sub(b.started_at);
                if elapsed >= b.timeout_ms {
                    b.cancelled.store(true, Ordering::SeqCst);
                    expired.push((
                        b.run_id.clone(),
                        b.card_id.clone(),
                        b.branch_id.clone(),
                        elapsed,
                    ));
                    false
                } else {
                    true
                }
            });
            expired
        };
        for (run_id, card_id, branch_id, elapsed) in timed_out {
            if let Some(cid) = card_id {
                let _ = self.cancel_readonly_review(&cid, None);
            }
            let _ = self.settle_parallel_branch(
                &run_id,
                &branch_id,
                engine::ParallelBranchOutcome {
                    status: "timed_out".into(),
                    duration_ms: elapsed,
                    verdict: None,
                    summary: String::new(),
                    blocker_count: 0,
                    nit_count: 0,
                    blocker_lines: Vec::new(),
                    error: Some(format!("Parallel branch `{branch_id}` timed out")),
                    artifact_path: None,
                },
            );
        }

        // 2. Dispatch pending branches incrementally respecting `scheduler.max_agents`.
        struct PendingBranchDispatch {
            run_id: String,
            card_id: String,
            step_id: String,
            visit: u32,
            branch: ParallelBranch,
            target: ReviewTarget,
            timeout_ms: u64,
            publish_draft: bool,
        }

        let config = self.config();
        let max_agents = config.scheduler.max_agents.max(1);
        let in_flight_parallel = self.workers.active_parallel_branches.lock().unwrap().len();

        let dispatches: Vec<PendingBranchDispatch> = self.store.lock().unwrap().write(|db| {
            let active_now = canban_scheduler::active_count_at(&db.admission_snapshot()?, now_ms)
                + in_flight_parallel;
            let mut out = Vec::new();
            for mut run in db.list::<WorkflowRun>()? {
                if active_now + out.len() >= max_agents {
                    break;
                }
                if !run.active() || run.state != "waiting_parallel" {
                    continue;
                }
                let Some(step_id) = run.step.clone() else {
                    continue;
                };
                let Some(card_id) = run.card_id.clone() else {
                    continue;
                };
                let Some(WorkflowStep::Parallel {
                    branches,
                    timeout_seconds,
                    publish_draft,
                    ..
                }) = run.definition.steps.get(&step_id).cloned()
                else {
                    continue;
                };
                let project = db.get::<Project>(&run.project_id).ok();

                let mut changed = false;
                for branch in &branches {
                    if active_now + out.len() >= max_agents {
                        break;
                    }
                    let status = run.inputs["parallel_state"]["branches"][&branch.id]["status"]
                        .as_str()
                        .unwrap_or("pending");
                    if status != "pending" {
                        continue;
                    }
                    let target =
                        resolve_branch_review_target(db, &config, project.as_ref(), branch)?;
                    run.inputs["parallel_state"]["branches"][&branch.id]["status"] =
                        json!("running");
                    run.inputs["parallel_state"]["branches"][&branch.id]["started_at"] =
                        json!(now_ms);
                    changed = true;
                    out.push(PendingBranchDispatch {
                        run_id: run.id.clone(),
                        card_id: card_id.clone(),
                        step_id: step_id.clone(),
                        visit: run.visit,
                        branch: branch.clone(),
                        target,
                        timeout_ms: timeout_seconds.saturating_mul(1_000),
                        publish_draft,
                    });
                }
                if changed {
                    run.updated_at = now_ms;
                    db.save(&run)?;
                }
            }
            canban_types::dst_assert!(
                out.is_empty() || active_now + out.len() <= max_agents,
                "parallel branch dispatch exceeded max_agents: active_now={active_now}, dispatched={}, max_agents={max_agents}",
                out.len()
            );
            Ok(out)
        })?;

        if dispatches.is_empty() {
            return Ok(false);
        }

        for item in dispatches {
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let key = format!(
                "{}:{}:{}:{}",
                item.run_id, item.step_id, item.visit, item.branch.id
            );
            {
                let mut guard = self.workers.active_parallel_branches.lock().unwrap();
                guard.insert(
                    key.clone(),
                    ActiveParallelBranch {
                        run_id: item.run_id.clone(),
                        step_id: item.step_id.clone(),
                        visit: item.visit,
                        branch_id: item.branch.id.clone(),
                        card_id: Some(item.card_id.clone()),
                        started_at: now_ms,
                        timeout_ms: item.timeout_ms,
                        cancelled: cancel_flag.clone(),
                    },
                );
            }
            let srv = server_arc.clone();
            rt_handle.spawn(async move {
                let started = srv.now_ms();
                let req = ReadOnlyReviewRequest {
                    card_id: item.card_id.clone(),
                    target: item.target,
                    trigger: ReviewTrigger::WorkflowParallel {
                        workflow_run_id: item.run_id.clone(),
                        step_key: item.step_id.clone(),
                        branch_id: item.branch.id.clone(),
                        visit: item.visit,
                    },
                    focus: Some(item.branch.instruction.clone()),
                    timeout_ms: item.timeout_ms,
                    merge_into_draft: item.publish_draft,
                    replace_scope: "reviewer_id".to_owned(),
                    persist_artifact: true,
                };
                let run_res = srv.execute_readonly_review(req).await;
                {
                    let mut guard = srv.workers.active_parallel_branches.lock().unwrap();
                    guard.remove(&key);
                }
                if cancel_flag.load(Ordering::SeqCst) {
                    return;
                }
                let duration_ms = srv.now_ms().saturating_sub(started);
                let outcome = match run_res {
                    Ok(review_outcome) => branch_outcome_from_review(review_outcome, duration_ms),
                    Err(err) => engine::ParallelBranchOutcome {
                        status: "failed".into(),
                        duration_ms,
                        verdict: None,
                        summary: String::new(),
                        blocker_count: 0,
                        nit_count: 0,
                        blocker_lines: Vec::new(),
                        error: Some(err.to_string()),
                        artifact_path: None,
                    },
                };
                let _ = srv.settle_parallel_branch(&item.run_id, &item.branch.id, outcome);
                let _ = srv.pump_workflow_bot_outputs();
                let _ = srv.pump_workflow_parallel_steps();
                let _ = srv.pump_workflow_agent_steps();
                srv.request_deliveries();
                srv.request_scripts();
            });
        }
        Ok(true)
    }

    fn settle_parallel_branch(
        &self,
        run_id: &str,
        branch_id: &str,
        outcome: engine::ParallelBranchOutcome,
    ) -> Result<()> {
        let now_ms = self.now_ms();
        let barrier = self.store.lock().unwrap().write(|db| {
            let mut run: WorkflowRun = db.get(run_id)?;
            if !run.active() || run.state != "waiting_parallel" {
                return Ok(engine::ParallelBarrierResult::Pending);
            }
            let mut card_opt = run
                .card_id
                .as_deref()
                .and_then(|cid| db.get::<Card>(cid).ok());
            engine::WorkflowTx::at(db, now_ms).record_parallel_branch_outcome(
                card_opt.as_mut(),
                &mut run,
                branch_id,
                outcome,
            )
        })?;

        if let engine::ParallelBarrierResult::FailFastCancelled { .. } = barrier {
            self.cancel_parallel_branches_for_run(run_id);
        }
        self.emit("workflow", Some(run_id.to_owned()));
        Ok(())
    }
}
