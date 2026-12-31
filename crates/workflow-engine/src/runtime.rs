//! One durable interpreter for converted stage templates and user definitions.
use anyhow::{Context, Result, bail, ensure};
use canban_storage::Db;
use canban_types::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn condition_matches(actual: Option<&Value>, expected: &Value) -> bool {
    let Some(actual) = actual else {
        return expected.is_null();
    };
    if actual == expected {
        return true;
    }
    match (actual, expected) {
        (Value::String(s), Value::Bool(b)) | (Value::Bool(b), Value::String(s)) => {
            (s == "true" && *b) || (s == "false" && !*b)
        }
        (Value::String(s), Value::Number(n)) | (Value::Number(n), Value::String(s)) => {
            *s == n.to_string()
        }
        _ => false,
    }
}

fn merge_env_into_run(run: &mut WorkflowRun, exported_env: &BTreeMap<String, String>) {
    if exported_env.is_empty() {
        return;
    }
    let mut map = run
        .inputs
        .get("env")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    for (k, v) in exported_env {
        map.insert(k.clone(), json!(v));
    }
    run.inputs["env"] = Value::Object(map);
}

/// Transaction-scoped parameters passed to a [`QueueHandler`] when the workflow
/// interpreter needs to enqueue a runtime execution directly (e.g., merge conflict resolution).
pub struct EnqueueDispatch<'a> {
    pub db: Db<'a>,
    pub config: &'a Config,
    pub project: &'a Project,
    pub stage: &'a Stage,
    pub trigger: ExecutionTrigger,
    pub explicit: Option<&'a str>,
    pub context: Option<String>,
    pub now_ms: u64,
}

/// Clock-aware queue callback accepted by [`WorkflowTx::rework_conflict`].
pub trait QueueHandler {
    fn enqueue(
        &mut self,
        card: &mut Card,
        dispatch: EnqueueDispatch<'_>,
    ) -> Result<Option<TerminalEntry>>;
}

impl<F> QueueHandler for F
where
    F: FnMut(&mut Card, EnqueueDispatch<'_>) -> Result<Option<TerminalEntry>>,
{
    fn enqueue(
        &mut self,
        card: &mut Card,
        dispatch: EnqueueDispatch<'_>,
    ) -> Result<Option<TerminalEntry>> {
        self(card, dispatch)
    }
}

/// Specification for starting a new [`WorkflowRun`] (card-bound, adopted, or cardless).
pub struct StartWorkflowSpec<'a> {
    pub flow: WorkflowDefinition,
    pub revision: u64,
    pub entry: &'a str,
    pub event: Option<String>,
    pub legacy: bool,
}

impl<'a> StartWorkflowSpec<'a> {
    pub fn new(flow: WorkflowDefinition, revision: u64, entry: &'a str) -> Self {
        Self {
            flow,
            revision,
            entry,
            event: None,
            legacy: false,
        }
    }

    pub fn from_revision(rev: WorkflowRevision, entry: &'a str, event: Option<String>) -> Self {
        let legacy = rev.workflow_id.starts_with("delivery:");
        Self {
            flow: rev.definition,
            revision: rev.revision,
            entry,
            event,
            legacy,
        }
    }
}

/// Human decision applied to a paused `waiting_approval` or `stale` workflow run.
#[derive(Clone, Copy, Debug)]
pub enum ApprovalDecision<'a> {
    Approve,
    Rework {
        feedback: Option<&'a str>,
        grant_reworks: Option<u32>,
    },
}

impl<'a> ApprovalDecision<'a> {
    pub fn from_flag(rework: bool, feedback: Option<&'a str>) -> Self {
        Self::from_flag_with_grant(rework, feedback, None)
    }

    pub fn from_flag_with_grant(
        rework: bool,
        feedback: Option<&'a str>,
        grant_reworks: Option<u32>,
    ) -> Self {
        if rework {
            Self::Rework {
                feedback,
                grant_reworks,
            }
        } else {
            Self::Approve
        }
    }
}

/// Terminal outcome of a single `WorkflowStep::Parallel` read-only review branch.
#[derive(Clone, Debug)]
pub struct ParallelBranchOutcome {
    pub status: String, // "completed" | "failed" | "timed_out" | "cancelled"
    pub duration_ms: u64,
    pub verdict: Option<String>, // "approve" | "request_changes" | "comment"
    pub summary: String,
    pub blocker_count: u32,
    pub nit_count: u32,
    pub blocker_lines: Vec<String>,
    pub error: Option<String>,
    pub artifact_path: Option<String>,
}

/// Barrier status returned after recording a single parallel branch outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParallelBarrierResult {
    /// Still waiting on other pending/running branches.
    Pending,
    /// `fail_fast` tripped; caller should cancel all remaining in-flight branches.
    FailFastCancelled { remaining_branches: Vec<String> },
    /// Barrier completed (either succeeded or paused at Human Gate / routed to `on_failure`).
    Finished { succeeded: bool, partial: bool },
}

/// Parameters for `WorkflowTx::replay`.
#[derive(Clone, Debug)]
pub struct ReplayRequest<'a> {
    pub step_id: &'a str,
    pub target_stage: Option<&'a str>,
    pub confirm_side_effects: bool,
    pub skip_completed_side_effects: bool,
    pub restored_env: Option<&'a BTreeMap<String, String>>,
}

/// Result of `WorkflowTx::replay`.
#[derive(Clone, Debug)]
pub enum ReplayOutcome {
    RequiresConfirmation { side_effect_steps: Vec<String> },
    Replayed,
}

const MAX_HISTORY_ENTRIES: usize = 64;
const MAX_OUTPUT_PREVIEW_BYTES: usize = 512;

fn push_history(run: &mut WorkflowRun, entry: Value) {
    run.history.push(entry);
    if run.history.len() > MAX_HISTORY_ENTRIES * 2 {
        let drain_count = run.history.len() - MAX_HISTORY_ENTRIES;
        run.history.drain(..drain_count);
    }
}

fn bounded_output_preview(output: &Value) -> (Value, bool) {
    const SCALAR_KEYS: &[&str] = &[
        "verdict",
        "blocker_count",
        "nit_count",
        "exit_code",
        "timed_out",
        "outcome",
        "duration_ms",
        "partial",
        "completed_branches",
        "failed_branches",
        "choice",
    ];
    let Some(obj) = output.as_object() else {
        let encoded = serde_json::to_string(output).unwrap_or_default();
        if encoded.len() <= MAX_OUTPUT_PREVIEW_BYTES {
            return (output.clone(), false);
        }
        return (Value::Null, true);
    };
    let mut preview = serde_json::Map::new();
    let mut truncated = false;
    for key in SCALAR_KEYS {
        if let Some(val) = obj.get(*key)
            && (val.is_boolean() || val.is_number() || val.is_string() || val.is_null())
        {
            preview.insert((*key).to_owned(), val.clone());
        }
    }
    let mut size = serde_json::to_string(&preview).map_or(0, |s| s.len());
    for (k, v) in obj {
        if preview.contains_key(k) || matches!(k.as_str(), "path" | "branches" | "findings") {
            if matches!(k.as_str(), "branches" | "findings") {
                truncated = true;
            }
            continue;
        }
        if v.is_boolean() || v.is_number() || v.is_string() {
            let entry_len = k.len() + serde_json::to_string(v).map_or(0, |s| s.len()) + 6;
            if size + entry_len <= MAX_OUTPUT_PREVIEW_BYTES {
                preview.insert(k.clone(), v.clone());
                size += entry_len;
            } else {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }
    if serde_json::to_string(&preview).map_or(0, |s| s.len()) > MAX_OUTPUT_PREVIEW_BYTES {
        let mut minimal = serde_json::Map::new();
        for key in [
            "verdict",
            "blocker_count",
            "nit_count",
            "exit_code",
            "duration_ms",
        ] {
            if let Some(v) = preview.get(key) {
                minimal.insert(key.to_owned(), v.clone());
            }
        }
        return (Value::Object(minimal), true);
    }
    (Value::Object(preview), truncated)
}

fn last_entered_at(run: &WorkflowRun, step_id: &str) -> Option<u64> {
    run.history
        .iter()
        .rev()
        .find(|h| {
            h["step"].as_str() == Some(step_id)
                && h["visit"].as_u64() == Some(u64::from(run.visit))
                && h["event"].as_str() == Some("entered")
        })
        .and_then(|h| h["at"].as_u64())
}

fn step_is_skipped_side_effect(run: &WorkflowRun, step_id: &str) -> bool {
    run.inputs["skipped_side_effect_steps"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(step_id)))
}

fn collect_downstream_steps(
    def: &WorkflowDefinition,
    start: &str,
) -> std::collections::BTreeSet<String> {
    let mut visited = std::collections::BTreeSet::new();
    let mut stack = vec![start.to_owned()];
    while let Some(cur) = stack.pop() {
        if !visited.insert(cur.clone()) {
            continue;
        }
        if let Some(step) = def.steps.get(&cur) {
            if let Some(next) = step.next() {
                stack.push(next.to_owned());
            }
            if let WorkflowStep::Condition {
                then,
                otherwise,
                then_is_rework,
                otherwise_is_rework,
                ..
            } = step
            {
                if !then_is_rework {
                    stack.push(then.clone());
                }
                if !otherwise_is_rework {
                    stack.push(otherwise.clone());
                }
            }
        }
    }
    visited
}

/// Completed script step payload (`$CANBAN_OUTPUT` + `$CANBAN_ENV`).
pub struct ScriptOutcome<'a> {
    pub output: Value,
    pub exported_env: &'a BTreeMap<String, String>,
}

/// Failed script step payload, including concise summary and detailed rework feedback.
pub struct ScriptFailure<'a> {
    pub outcome: ScriptOutcome<'a>,
    pub summary: &'a str,
    pub detail_feedback: &'a str,
}

/// Git merge-conflict coordinates captured by the delivery pipeline.
pub struct MergeConflict<'a> {
    pub target_branch: &'a str,
    pub target_head: &'a str,
    pub files: &'a [String],
}

/// Transaction-scoped workflow runtime context owning the SQLite transaction handle and
/// deterministic clock timestamp. Encapsulates timeline logging, attention/human-gate
/// escalation, step advancement, and durable run transitions.
#[derive(Clone, Copy)]
pub struct WorkflowTx<'a> {
    db: Db<'a>,
    now_ms: u64,
}

impl<'a> WorkflowTx<'a> {
    pub fn at(db: Db<'a>, now_ms: u64) -> Self {
        Self { db, now_ms }
    }

    pub fn now(db: Db<'a>) -> Self {
        Self { db, now_ms: now() }
    }

    pub fn db(&self) -> Db<'a> {
        self.db
    }

    pub fn now_ms(&self) -> u64 {
        self.now_ms
    }

    fn log_card(
        &self,
        card: &Card,
        kind: &str,
        actor: &str,
        message: &str,
        terminal_id: Option<&str>,
        mut data: Value,
    ) -> Result<()> {
        if let Some(tid) = terminal_id
            && data.get("terminal_id").is_none()
        {
            data["terminal_id"] = json!(tid);
        }
        self.db.append(canban_timeline::event_at(
            &card.project_id,
            &card.id,
            kind,
            actor,
            message,
            data,
            self.now_ms,
        ))?;
        Ok(())
    }

    fn attention(&self, card: &mut Card, message: &str) -> Result<()> {
        card.attention = Some(message.into());
        if card.human_gate.is_none() {
            card.human_gate = Some(HumanGate {
                reason: message.into(),
                terminal_id: None,
                next_stage: None,
            });
        }
        self.db.save(&canban_notifications::attention_at(
            &card.project_id,
            &card.id,
            message,
            self.now_ms,
        ))?;
        Ok(())
    }

    fn record(&self, run: &WorkflowRun, kind: &str, message: &str) -> Result<()> {
        let actor = if matches!(kind, "workflow.approved" | "workflow.rework") {
            "user"
        } else {
            "system"
        };
        let mut data =
            json!({"workflow_run_id":run.id,"step":run.step,"visit":run.visit,"state":run.state});
        if kind == "workflow.rework" {
            data["decision"] = json!("rework");
        } else if kind == "workflow.approved" {
            data["decision"] = json!("approved");
        }
        if let Some(card_id) = &run.card_id {
            let card: Card = self.db.get(card_id)?;
            self.log_card(
                &card,
                kind,
                actor,
                message,
                run.terminal_id.as_deref(),
                data,
            )
        } else {
            if let Some(tid) = run.terminal_id.as_deref() {
                data["terminal_id"] = json!(tid);
            }
            self.db.append(canban_timeline::event_at(
                &run.project_id,
                "",
                kind,
                actor,
                message,
                data,
                self.now_ms,
            ))?;
            Ok(())
        }
    }

    fn advance_step(&self, run: &mut WorkflowRun, to: Option<String>) {
        if let Some(step) = &run.step {
            let entered_at = last_entered_at(run, step);
            let duration_ms = entered_at.map(|ts| self.now_ms.saturating_sub(ts));
            let (output_preview, output_truncated) = run
                .outputs
                .get(step)
                .map(bounded_output_preview)
                .unwrap_or((Value::Null, false));
            let mut entry = json!({
                "step": step,
                "visit": run.visit,
                "event": "completed",
                "outcome": "completed",
                "at": self.now_ms,
            });
            if let Some(ts) = entered_at {
                entry["entered_at"] = json!(ts);
            }
            if let Some(dur) = duration_ms {
                entry["duration_ms"] = json!(dur);
            }
            if !output_preview.is_null() {
                entry["output_preview"] = output_preview;
                entry["output_truncated"] = json!(output_truncated);
            }
            push_history(run, entry);
        }
        run.step = to;
        run.terminal_id = None;
        run.error = None;
        run.state = "running".into();
        run.visit += 1;
        run.updated_at = self.now_ms;
    }

    /// Evaluates whether a guarded rework transition at `step_id` is within `max_reworks` budget.
    /// Returns `Ok(Some((attempt, limit)))` when under budget (incrementing persisted counters),
    /// or `Ok(None)` when budget is exhausted (persisting `circuit_breaker` and pausing in
    /// `waiting_approval`).
    fn try_guarded_rework(
        &self,
        card: Option<&mut Card>,
        run: &mut WorkflowRun,
        step_id: &str,
        step_limit: u32,
        rework_target: &str,
        forward_target: Option<&str>,
    ) -> Result<Option<(u32, u32)>> {
        let mut counts = run
            .inputs
            .get("rework_counts")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut steps_map = counts
            .get("steps")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let step_count = steps_map.get(step_id).and_then(Value::as_u64).unwrap_or(0) as u32;
        let total_count = counts.get("total").and_then(Value::as_u64).unwrap_or(0) as u32;
        let total_bonus = counts
            .get("total_bonus")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        let effective_total_limit = run
            .definition
            .max_reworks
            .map(|l| l.saturating_add(total_bonus));

        let step_exhausted = step_count >= step_limit;
        let total_exhausted = effective_total_limit.is_some_and(|l| total_count >= l);
        if !step_exhausted && !total_exhausted {
            let next_step = step_count + 1;
            let next_total = total_count + 1;
            steps_map.insert(step_id.to_owned(), json!(next_step));
            counts.insert("steps".into(), Value::Object(steps_map));
            counts.insert("total".into(), json!(next_total));
            counts.insert("total_bonus".into(), json!(total_bonus));
            counts.remove("circuit_breaker");
            run.inputs["rework_counts"] = Value::Object(counts);
            return Ok(Some((next_step, step_limit)));
        }

        let (disp_count, disp_limit) = if step_exhausted {
            (step_count, step_limit)
        } else {
            (total_count, effective_total_limit.unwrap_or(step_limit))
        };
        let breaker = CircuitBreakerState {
            step: step_id.to_owned(),
            target: rework_target.to_owned(),
            forward_target: forward_target.map(str::to_owned),
            step_count,
            step_limit,
            total_count,
            total_limit: effective_total_limit,
            tripped_at: self.now_ms,
        };
        counts.insert("steps".into(), Value::Object(steps_map));
        counts.insert("total".into(), json!(total_count));
        counts.insert("total_bonus".into(), json!(total_bonus));
        counts.insert("circuit_breaker".into(), serde_json::to_value(&breaker)?);
        run.inputs["rework_counts"] = Value::Object(counts);

        let reason = format!("Rework limit ({disp_count}/{disp_limit})");
        if let Some(c) = card {
            self.attention(c, &reason)?;
            c.human_gate = Some(HumanGate {
                reason: reason.clone(),
                terminal_id: run.terminal_id.clone(),
                next_stage: None,
            });
            c.revision += 1;
            run.input_digest = card_digest(self.db, c);
            self.db.save(c)?;
        }
        run.state = "waiting_approval".into();
        run.error = Some(reason.clone());
        run.updated_at = self.now_ms;
        push_history(
            run,
            json!({
                "step": step_id,
                "visit": run.visit,
                "event": "circuit_breaker_tripped",
                "outcome": "circuit_broken",
                "rework_attempt": [disp_count, disp_limit],
                "at": self.now_ms,
            }),
        );
        self.db.save(run)?;
        self.record(run, "workflow.circuit_breaker_tripped", &reason)?;
        Ok(None)
    }

    fn stop_active_run(&self, run: &mut WorkflowRun, state: &str) -> Result<()> {
        run.state = state.into();
        run.updated_at = self.now_ms;
        for mut entry in self.db.list::<TerminalEntry>()? {
            let mut changed = false;
            if let Some(a) = &mut entry.agent {
                if a.workflow_run_id.as_deref() == Some(&run.id) && a.state == "queued" {
                    a.state = "cancelled".into();
                    changed = true;
                }
                if a.pending
                    .as_ref()
                    .is_some_and(|p| p.workflow_run_id.as_deref() == Some(&run.id))
                {
                    a.pending = None;
                    changed = true;
                }
            }
            if changed {
                self.db.save(&entry)?;
            }
        }
        self.db.save(run)?;
        self.record(run, "workflow.stopped", state)?;
        Ok(())
    }

    pub fn stop_card(&self, card: &str, state: &str) -> Result<()> {
        for mut run in self
            .db
            .list::<WorkflowRun>()?
            .into_iter()
            .filter(|r| r.card_id.as_deref() == Some(card) && r.active())
        {
            canban_types::dst_mark!("workflow.run_stopped");
            self.stop_active_run(&mut run, state)?;
        }
        Ok(())
    }

    /// Stops a single active `WorkflowRun` (card-bound or cardless) by ID.
    pub fn stop_run(&self, run_id: &str, state: &str) -> Result<()> {
        let mut run: WorkflowRun = self.db.get(run_id)?;
        if !run.active() {
            return Ok(());
        }
        canban_types::dst_mark!("workflow.run_stopped");
        self.stop_active_run(&mut run, state)
    }

    fn init_card_run(
        &self,
        card: &Card,
        spec: StartWorkflowSpec<'_>,
        adopted: bool,
    ) -> Result<WorkflowRun> {
        ensure!(card.active(), "Restore the Card before starting a workflow");
        ensure!(
            !card.resolved(),
            "Resolved Cards do not start new workflows"
        );
        ensure!(
            card.human_gate.is_none(),
            "Resolve the existing human decision first"
        );
        ensure!(
            !self
                .db
                .list::<WorkflowRun>()?
                .iter()
                .any(|r| r.card_id.as_deref() == Some(card.id.as_str()) && r.active()),
            "Card already has an active workflow"
        );
        let step = if let Some(s) = spec.flow.entries.get(spec.entry) {
            s.clone()
        } else if spec.flow.steps.contains_key(spec.entry) {
            spec.entry.to_owned()
        } else {
            bail!("Unknown workflow entry")
        };
        let inputs = build_run_inputs(self.db, card, spec.legacy, adopted, spec.event.as_deref());
        let run = WorkflowRun {
            id: id(),
            project_id: card.project_id.clone(),
            card_id: Some(card.id.clone()),
            workflow_id: spec.flow.id.clone(),
            definition_revision: spec.revision,
            definition: spec.flow,
            state: "running".into(),
            step: Some(step),
            visit: 1,
            terminal_id: None,
            trigger_event_id: spec.event,
            input_digest: card_digest(self.db, card),
            inputs,
            outputs: BTreeMap::new(),
            history: Vec::new(),
            error: None,
            created_at: self.now_ms,
            updated_at: self.now_ms,
        };
        self.db.save(&run)?;
        canban_types::dst_assert!(
            run.step
                .as_ref()
                .is_some_and(|s| run.definition.steps.contains_key(s))
                && self
                    .db
                    .list::<WorkflowRun>()
                    .map(|runs| {
                        runs.iter()
                            .filter(|r| {
                                r.card_id.as_deref() == Some(card.id.as_str()) && r.active()
                            })
                            .count()
                            == 1
                    })
                    .unwrap_or(true),
            "workflow init_card_run invariant violated: card {} must have exactly 1 active run with valid step {:?}",
            card.id,
            run.step
        );
        self.record(&run, "workflow.started", spec.entry)?;
        canban_types::dst_mark!("workflow.run_started");
        Ok(run)
    }

    pub fn start(&self, card: &mut Card, spec: StartWorkflowSpec<'_>) -> Result<WorkflowRun> {
        let mut run = self.init_card_run(card, spec, false)?;
        self.drive(card, &mut run)?;
        Ok(run)
    }

    /// Starts `spec.entry` by claiming the first `Agent` step reached directly for the caller's
    /// Card Terminal or already-running Agent terminal (evaluating leading `Condition` / `Notify`
    /// steps without enqueuing a duplicate Agent run). If the entry path pauses or finishes
    /// at a non-`Agent` step (`Approval`, `Deliver`, `Admit`, `Complete`), it drives normally.
    pub fn start_adopted(
        &self,
        card: &mut Card,
        spec: StartWorkflowSpec<'_>,
        mut adopted_terminal: Option<&mut TerminalEntry>,
    ) -> Result<WorkflowRun> {
        let legacy = spec.legacy;
        let mut run = self.init_card_run(card, spec, true)?;
        let mut claimed = false;
        while run.state == "running" {
            if run.visit > run.definition.max_steps {
                break;
            }
            let Some(key) = run.step.clone() else {
                break;
            };
            let Some(step) = run.definition.steps.get(&key).cloned() else {
                break;
            };
            match step {
                WorkflowStep::Condition {
                    pointer,
                    equals,
                    then,
                    otherwise,
                    ..
                } => {
                    let entered =
                        json!({"step":key,"visit":run.visit,"at":self.now_ms,"event":"entered"});
                    push_history(&mut run, entered);
                    let mut card_val = serde_json::to_value(&*card)?;
                    if let Some(obj) = card_val.as_object_mut() {
                        obj.insert("source_trust".into(), json!(card.trust_level()));
                    }
                    let context =
                        json!({"inputs":run.inputs,"outputs":run.outputs,"card":card_val});
                    self.advance_step(
                        &mut run,
                        Some(if condition_matches(context.pointer(&pointer), &equals) {
                            then
                        } else {
                            otherwise
                        }),
                    );
                }
                WorkflowStep::Notify { message, next: to } => {
                    run.history.push(
                        json!({"step":key,"visit":run.visit,"at":self.now_ms,"event":"entered"}),
                    );
                    self.db.save(&canban_notifications::attention_at(
                        &card.project_id,
                        &card.id,
                        &message,
                        self.now_ms,
                    ))?;
                    self.record(&run, "workflow.notified", &message)?;
                    self.advance_step(&mut run, to);
                }
                WorkflowStep::Admit { next: to, .. } => {
                    // An already-live session holds its terminal; bypass capacity admission.
                    run.history.push(
                        json!({"step":key,"visit":run.visit,"at":self.now_ms,"event":"entered"}),
                    );
                    self.advance_step(&mut run, to);
                }
                WorkflowStep::Agent {
                    next: continuation, ..
                } => {
                    run.history.push(
                        json!({"step":key,"visit":run.visit,"at":self.now_ms,"event":"entered"}),
                    );
                    let step_ref = format!("{key}:{}", run.visit);
                    if let Some(entry_ref) = adopted_terminal.take() {
                        let entry_id = entry_ref.id.clone();
                        if let Some(agent) = &mut entry_ref.agent {
                            if matches!(
                                agent.state.as_str(),
                                "completed" | "backlog" | "blocked" | "failed"
                            ) {
                                agent.number = agent.number.saturating_add(1).max(1);
                                agent.state = "running".into();
                                agent.error = None;
                                agent.completed_at = None;
                                agent.completion_turn = None;
                                agent.turn_ended_at = None;
                                agent.close_requested_at = None;
                                agent.close_state.clear();
                                agent.lifecycle.close_reason.clear();
                                agent.lifecycle.interactive_followup = false;
                            }
                            let comment_id = match &agent.trigger {
                                ExecutionTrigger::Comment { comment_id } => {
                                    Some(comment_id.clone())
                                }
                                _ => None,
                            };
                            if agent.trigger.is_comment() {
                                agent.trigger = ExecutionTrigger::Interactive;
                            }
                            for mut q in self.db.list::<Question>()? {
                                let matches_adopted = Some(q.comment_id.as_str())
                                    == comment_id.as_deref()
                                    || q.terminal_id.as_deref() == Some(entry_id.as_str());
                                if q.card_id == card.id
                                    && q.profile_id == agent.profile.id
                                    && matches_adopted
                                    && matches!(
                                        q.state.as_str(),
                                        "pending" | "delivering" | "delivered"
                                    )
                                {
                                    q.state = "replied".into();
                                    self.db.save(&q)?;
                                }
                            }
                            agent.workflow_run_id = Some(run.id.clone());
                            agent.workflow_step = Some(step_ref);
                            agent.stage = card.stage.clone();
                            agent.updated_at = self.now_ms;
                            if legacy {
                                let following = run.definition.steps[&key]
                                    .next()
                                    .and_then(|n| run.definition.steps.get(n));
                                agent.require_human_review =
                                    matches!(following, Some(WorkflowStep::Approval { .. }));
                                let movement = match following {
                                    Some(WorkflowStep::Approval { next, .. }) => {
                                        next.as_ref().and_then(|n| run.definition.steps.get(n))
                                    }
                                    other => other,
                                };
                                agent.on_completed = match movement {
                                    Some(WorkflowStep::Move { column, .. }) => Some(column.clone()),
                                    _ => None,
                                };
                            }
                        }
                        self.db.save(entry_ref)?;
                        run.terminal_id = Some(entry_ref.id.clone());
                    }
                    run.state = "waiting_agent".into();
                    run.inputs["title"] = json!(card.title);
                    run.inputs["body"] = json!(card.body);
                    run.input_digest = card_digest(self.db, card);
                    run.inputs["pending_next"] = json!(continuation);
                    run.updated_at = self.now_ms;
                    self.db.save(&run)?;
                    self.db.save(card)?;
                    claimed = true;
                    break;
                }
                _ => break,
            }
        }
        if !claimed {
            self.drive(card, &mut run)?;
        }
        Ok(run)
    }

    fn drive(&self, card: &mut Card, run: &mut WorkflowRun) -> Result<()> {
        while run.state == "running" {
            if let Some(removed) = run.inputs["stop_after_step"].as_str()
                && run.step.as_deref() != Some(removed)
            {
                run.step = None;
                run.state = "cancelled".into();
                self.record(run, "workflow.stopped", "Step removed from workflow")?;
                break;
            }
            if run.visit > run.definition.max_steps {
                run.state = "failed".into();
                run.error = Some("Workflow execution limit reached".into());
                self.attention(card, run.error.as_deref().unwrap())?;
                break;
            }
            let Some(key) = run.step.clone() else {
                run.state = "completed".into();
                break;
            };
            let step = run
                .definition
                .steps
                .get(&key)
                .context("Workflow step not found")?
                .clone();
            run.history
                .push(json!({"step":key,"visit":run.visit,"at":self.now_ms,"event":"entered"}));
            match step {
                WorkflowStep::Agent {
                    bot,
                    runtime,
                    instruction,
                    next: continuation,
                    ..
                } => {
                    let rework_label = match run.inputs["rework_origin"].as_str() {
                        Some("merge_conflict") => "Merge conflict to resolve before delivery",
                        Some("script_failure") => "Workflow script failure to fix",
                        Some("review_rework") => "Adversarial review blockers to fix",
                        _ => "Human rework feedback for this visit",
                    };
                    let rework_note = run.inputs["rework_feedback"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| format!("\n\n{rework_label}:\n{}", s.trim()))
                        .unwrap_or_default();
                    if run.inputs.get("rework_feedback").is_some() {
                        run.inputs["rework_feedback"] = Value::Null;
                        run.inputs["rework_origin"] = Value::Null;
                    }
                    let prior_steps = if run.outputs.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "\n\nEarlier workflow step outputs:\n{}",
                            serde_json::to_string(&run.outputs)?
                        )
                    };
                    let trigger_note = trigger_event_note(&run.inputs);
                    let full_instruction =
                        format!("{instruction}{rework_note}{trigger_note}{prior_steps}");
                    if let Some(obj) = run.inputs.as_object_mut() {
                        obj.remove("bot_dispatch");
                    }
                    run.terminal_id = None;
                    run.state = "waiting_agent".into();
                    run.inputs["title"] = json!(card.title);
                    run.inputs["body"] = json!(card.body);
                    run.input_digest = card_digest(self.db, card);
                    run.inputs["pending_next"] = json!(continuation);
                    run.inputs["pending_agent"] = json!({
                        "step": key,
                        "visit": run.visit,
                        "bot": bot,
                        "runtime": runtime,
                        "instruction": full_instruction,
                    });
                    self.record(
                        run,
                        "workflow.agent_queued",
                        &format!("Queued agent step {key}"),
                    )?;
                }
                WorkflowStep::Script { next: to, .. } => {
                    run.error = None;
                    if let Some(obj) = run.inputs.as_object_mut() {
                        obj.remove("script_terminal");
                    }
                    run.inputs["pending_next"] = json!(to);
                    run.inputs["script_started_at"] = json!(self.now_ms);
                    run.input_digest = card_digest(self.db, card);
                    run.state = "waiting_script".into();
                    self.record(
                        run,
                        "workflow.script_started",
                        &format!("Running script {key}"),
                    )?;
                }
                WorkflowStep::Move { column, next: to } => {
                    ensure!(
                        card.human_gate.is_none(),
                        "Human decision blocks automatic movement"
                    );
                    if card.stage != column {
                        let from = card.stage.clone();
                        card.stage = column;
                        card.board_order = None;
                        card.revision += 1;
                        canban_kanban::order::place(self.db, card, None)?;
                        self.db.save(card)?;
                        self.log_card(
                            card,
                            "card.stage_changed",
                            "system",
                            &format!("{} → {}", from, card.stage),
                            run.terminal_id.as_deref(),
                            json!({"from":from,"to":card.stage,"entry_id":id(),"reason":"workflow_completed","workflow_run_id":run.id,"step":key}),
                        )?;
                    }
                    self.advance_step(run, to);
                }
                WorkflowStep::Approval { title, .. } => {
                    self.attention(card, &title)?;
                    card.human_gate = Some(HumanGate {
                        reason: title.clone(),
                        terminal_id: run.terminal_id.clone(),
                        next_stage: run.definition.steps[&key].next().and_then(|k| {
                            match &run.definition.steps[k] {
                                WorkflowStep::Move { column, .. } => Some(column.clone()),
                                _ => None,
                            }
                        }),
                    });
                    card.revision += 1;
                    self.db.save(card)?;
                    run.state = "waiting_approval".into();
                    self.record(run, "workflow.waiting_for_human", &title)?;
                }
                WorkflowStep::Deliver {
                    target_branch,
                    strategy,
                    sync_upstream,
                    batch_size,
                    test_command,
                    next: to,
                    ..
                } => {
                    if card.hold_auto_merge {
                        let title = "Auto-merge held by user; approve or resume to merge";
                        self.attention(card, title)?;
                        card.human_gate = Some(HumanGate {
                            reason: title.into(),
                            terminal_id: run.terminal_id.clone(),
                            next_stage: None,
                        });
                        card.revision += 1;
                        self.db.save(card)?;
                        if let Some(obj) = run.inputs.as_object_mut() {
                            obj.remove("queued_at");
                            obj.remove("queue_pause_reason");
                        }
                        run.state = "waiting_approval".into();
                        self.record(run, "workflow.waiting_for_human", title)?;
                    } else {
                        if run.inputs["queued_at"].as_u64().is_none() {
                            run.inputs["queued_at"] =
                                json!(self.next_merge_queued_at(&card.project_id)?);
                        }
                        if let Some(obj) = run.inputs.as_object_mut() {
                            obj.remove("queue_pause_reason");
                        }
                        run.inputs["pending_next"] = json!(to);
                        run.inputs["target_branch"] = json!(target_branch);
                        run.inputs["strategy"] = json!(strategy);
                        run.inputs["sync_upstream"] = json!(sync_upstream);
                        run.inputs["batch_size"] = json!(batch_size);
                        run.inputs["test_command"] = json!(test_command);
                        run.state = "waiting_delivery".into();
                    }
                }
                WorkflowStep::Condition {
                    pointer,
                    equals,
                    then,
                    otherwise,
                    max_reworks,
                    then_is_rework,
                    otherwise_is_rework,
                } => {
                    let mut card_val = serde_json::to_value(&*card)?;
                    if let Some(obj) = card_val.as_object_mut() {
                        obj.insert("source_trust".into(), json!(card.trust_level()));
                    }
                    let context =
                        json!({"inputs":run.inputs,"outputs":run.outputs,"card":card_val});
                    let actual = context.pointer(&pointer).cloned().unwrap_or(Value::Null);
                    let matched = condition_matches(context.pointer(&pointer), &equals);
                    let chosen = if matched {
                        then.clone()
                    } else {
                        otherwise.clone()
                    };
                    let is_rework =
                        (matched && then_is_rework) || (!matched && otherwise_is_rework);
                    let forward_target = if matched {
                        otherwise.as_str()
                    } else {
                        then.as_str()
                    };
                    let branch_decision = json!({
                        "pointer": pointer,
                        "actual": actual,
                        "expected": equals,
                        "matched": matched,
                        "chosen": chosen,
                        "is_rework": is_rework,
                    });
                    if is_rework {
                        let step_limit = max_reworks.or(run.definition.max_reworks).unwrap_or(1);
                        let Some((attempt, limit)) = self.try_guarded_rework(
                            Some(card),
                            run,
                            &key,
                            step_limit,
                            &chosen,
                            Some(forward_target),
                        )?
                        else {
                            break;
                        };
                        push_history(
                            run,
                            json!({
                                "step": key,
                                "visit": run.visit,
                                "event": "completed",
                                "outcome": "reworked",
                                "duration_ms": 0,
                                "rework_attempt": [attempt, limit],
                                "branch_decision": branch_decision,
                                "at": self.now_ms,
                            }),
                        );
                        self.record(
                            run,
                            "workflow.rework_triggered",
                            &format!("Rework {attempt}/{limit} → {chosen}"),
                        )?;
                        run.step = Some(chosen);
                        run.terminal_id = None;
                        run.error = None;
                        run.state = "running".into();
                        run.visit += 1;
                        run.updated_at = self.now_ms;
                    } else {
                        push_history(
                            run,
                            json!({
                                "step": key,
                                "visit": run.visit,
                                "event": "completed",
                                "outcome": "completed",
                                "duration_ms": 0,
                                "branch_decision": branch_decision,
                                "at": self.now_ms,
                            }),
                        );
                        run.step = Some(chosen);
                        run.terminal_id = None;
                        run.error = None;
                        run.state = "running".into();
                        run.visit += 1;
                        run.updated_at = self.now_ms;
                    }
                }
                WorkflowStep::Parallel {
                    branches, next: to, ..
                } => {
                    let mut branch_map = serde_json::Map::new();
                    for b in &branches {
                        branch_map.insert(
                            b.id.clone(),
                            json!({
                                "status": "pending",
                                "retry_count": 0,
                            }),
                        );
                    }
                    run.inputs["pending_next"] = json!(to);
                    run.inputs["parallel_state"] = json!({
                        "step": key,
                        "visit": run.visit,
                        "started_at": self.now_ms,
                        "branches": branch_map,
                    });
                    run.input_digest = card_digest(self.db, card);
                    run.terminal_id = None;
                    run.error = None;
                    run.state = "waiting_parallel".into();
                    self.record(
                        run,
                        "workflow.parallel_started",
                        &format!("Parallel review ({} branches)", branches.len()),
                    )?;
                }
                WorkflowStep::Notify { message, next: to } => {
                    if !step_is_skipped_side_effect(run, &key) {
                        self.db.save(&canban_notifications::attention_at(
                            &card.project_id,
                            &card.id,
                            &message,
                            self.now_ms,
                        ))?;
                        self.record(run, "workflow.notified", &message)?;
                    }
                    self.advance_step(run, to);
                }
                WorkflowStep::Admit { next: to, .. } => {
                    // The AppServer admission pump releases runs in Board order.
                    run.inputs["pending_next"] = json!(to);
                    run.state = "waiting_capacity".into();
                }
                ref bot_post @ WorkflowStep::BotPost {
                    ref message,
                    next: ref to,
                    ..
                } => {
                    if !step_is_skipped_side_effect(run, &key) {
                        queue_bot_post(run, &key, bot_post, self.now_ms);
                        self.record(run, "workflow.bot_post", message)?;
                    }
                    self.advance_step(run, to.clone());
                }
                ref bot_ask @ WorkflowStep::BotAsk { ref title, .. } => {
                    enter_bot_ask(run, &key, bot_ask, self.now_ms);
                    self.record(run, "workflow.waiting_bot_ask", title)?;
                }
                WorkflowStep::Complete => {
                    run.history.push(
                        json!({"step":key,"visit":run.visit,"event":"completed","at":self.now_ms}),
                    );
                    run.step = None;
                    run.state = "completed".into();
                }
            }
        }
        run.updated_at = self.now_ms;
        canban_types::dst_assert!(
            run.state != "waiting_approval" || card.human_gate.is_some(),
            "workflow drive invariant violated: run {} for card {} is waiting_approval without human_gate",
            run.id,
            card.id
        );
        canban_types::dst_assert!(
            !run.active()
                || run
                    .step
                    .as_ref()
                    .is_some_and(|s| run.definition.steps.contains_key(s)),
            "workflow drive invariant violated: active run {} (state={}) has invalid step {:?}",
            run.id,
            run.state,
            run.step
        );
        self.db.save(run)?;
        self.db.save(card)?;
        if run.state == "completed" {
            self.record(run, "workflow.completed", "Workflow completed")?;
        }
        Ok(())
    }

    pub fn reported(
        &self,
        card: &mut Card,
        terminal: Option<&TerminalEntry>,
        report: &Report,
    ) -> Result<()> {
        let agent = terminal.and_then(|t| t.agent.as_ref());
        let run_opt: Option<WorkflowRun> = if let Some(a) = agent
            && let Some(id) = &a.workflow_run_id
        {
            Some(self.db.get(id)?)
        } else if let Some(id) = &report.workflow_run_id {
            Some(self.db.get(id)?)
        } else {
            self.db.list::<WorkflowRun>()?.into_iter().find(|r| {
                r.card_id.as_deref() == Some(card.id.as_str())
                    && r.active()
                    && matches!(r.state.as_str(), "waiting_agent" | "blocked")
            })
        };
        let Some(mut run) = run_opt else {
            return Ok(());
        };
        if !run.active() {
            return Ok(());
        }
        if let (Some(run_tid), Some(t)) = (&run.terminal_id, terminal)
            && run_tid != &t.id
        {
            return Ok(());
        }
        let term_id = terminal
            .map(|t| t.id.clone())
            .or_else(|| report.terminal_id.clone());
        let run_num = agent.map(|a| a.number);
        let on_done = agent.and_then(|a| a.on_completed.clone());
        if report.state != "completed" {
            if report.state == "backlog" {
                if let Some(key) = run.step.clone() {
                    run.outputs.insert(
                        key.clone(),
                        json!({"report_id":report.id,"path":report.path,"message":report.message,"terminal_id":term_id,"run_number":run_num,"state":"backlog"}),
                    );
                    run.history.push(json!({"step":key,"visit":run.visit,"event":"returned_to_backlog","report_id":report.id,"at":self.now_ms}));
                }
                run.state = "cancelled".into();
                run.updated_at = self.now_ms;
                self.db.save(&run)?;
            } else if matches!(report.state.as_str(), "blocked" | "failed") {
                if run.step_is_deliver()
                    && let Some(obj) = run.inputs.as_object_mut()
                {
                    obj.remove("queued_at");
                    obj.remove("queue_pause_reason");
                }
                run.state = "blocked".into();
                run.error = Some(report.message.clone());
                self.db.save(&run)?;
            }
            return Ok(());
        }
        if card.archived_at.is_some() || card.removed_at.is_some() {
            run.state = "cancelled".into();
            self.db.save(&run)?;
            return Ok(());
        }
        if card_digest(self.db, card) != run.input_digest {
            run.state = "stale".into();
            run.error = Some("Task content changed; rework or stop this workflow".into());
            self.attention(card, run.error.as_deref().unwrap())?;
            self.db.save(&run)?;
            self.record(&run, "workflow.stale", "Input changed")?;
            return Ok(());
        }
        let key = run.step.clone().context("Missing Agent step")?;
        if matches!(
            run.definition.steps.get(&key),
            Some(WorkflowStep::Deliver { .. })
        ) {
            run.outputs.insert(
                key.clone(),
                json!({"report_id":report.id,"path":report.path,"message":report.message,"terminal_id":term_id,"run_number":run_num,"state":"conflict_resolved"}),
            );
            run.history.push(
                json!({"step":key,"visit":run.visit,"event":"conflict_resolved","report_id":report.id,"at":self.now_ms}),
            );
            let to = run.definition.steps[&key].next().map(str::to_owned);
            if let Some(gate) = &mut card.human_gate {
                if gate.terminal_id.is_none() {
                    gate.terminal_id = term_id.clone();
                }
                gate.next_stage = on_done;
                if let Some(obj) = run.inputs.as_object_mut() {
                    obj.remove("queued_at");
                    obj.remove("queue_pause_reason");
                }
                run.state = "blocked".into();
                run.inputs["pending_next"] = json!(to);
                self.db.save(&run)?;
                return Ok(());
            }
            run.visit += 1;
            run.terminal_id = term_id;
            run.error = None;
            run.state = "running".into();
            return self.drive(card, &mut run);
        }
        if let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("pending_agent");
            obj.remove("bot_dispatch");
        }
        run.outputs.insert(key.clone(),json!({"report_id":report.id,"path":report.path,"message":report.message,"terminal_id":term_id,"run_number":run_num}));
        run.history.push(
            json!({"step":key,"visit":run.visit,"event":"completed","report_id":report.id,"at":self.now_ms}),
        );
        let to = run.definition.steps[&key].next().map(str::to_owned);
        // A previously reported block must still be approved even if the Agent later completes.
        if let Some(gate) = &mut card.human_gate {
            if gate.terminal_id.is_none() {
                gate.terminal_id = term_id.clone();
            }
            gate.next_stage = on_done;
            run.state = "blocked".into();
            run.inputs["pending_next"] = json!(to);
            self.db.save(&run)?;
            return Ok(());
        }
        self.advance_step(&mut run, to);
        // Keep the completing terminal as decision context when the next node is approval or delivery.
        if run.step.as_ref().is_some_and(|k| {
            matches!(
                run.definition.steps[k],
                WorkflowStep::Approval { .. } | WorkflowStep::Deliver { .. }
            )
        }) {
            run.terminal_id = term_id;
        }
        self.drive(card, &mut run)
    }

    /// Compatibility callers (Review/merge) resolve the same run, never a stage executor.
    pub fn advance(&self, card: &mut Card, terminal: Option<&TerminalEntry>) -> Result<()> {
        let agent = terminal.and_then(|t| t.agent.as_ref());
        let run_opt: Option<WorkflowRun> = if let Some(a) = agent
            && let Some(id) = &a.workflow_run_id
        {
            Some(self.db.get(id)?)
        } else {
            self.db
                .list::<WorkflowRun>()?
                .into_iter()
                .find(|r| r.card_id.as_deref() == Some(card.id.as_str()) && r.active())
        };
        if let Some(mut run) = run_opt {
            if !run.active() {
                return Ok(());
            }
            canban_types::dst_mark!("workflow.step_advanced");
            if run.state == "waiting_approval" {
                return self.approve(card, &mut run, ApprovalDecision::Approve);
            }
            if run.state == "blocked" && agent.is_none_or(|a| a.state == "completed") {
                ensure!(
                    card_digest(self.db, card) == run.input_digest,
                    "Task changed; request rework instead"
                );
                if run.step_is_deliver() {
                    if let Some(obj) = run.inputs.as_object_mut() {
                        obj.remove("queue_pause_reason");
                    }
                    run.inputs["queued_at"] = json!(self.next_merge_queued_at(&card.project_id)?);
                    run.visit += 1;
                    run.error = None;
                    run.state = "running".into();
                    return self.drive(card, &mut run);
                }
                let to = run.inputs["pending_next"].as_str().map(str::to_owned);
                self.advance_step(&mut run, to);
                return self.drive(card, &mut run);
            }
        }
        Ok(())
    }

    pub fn approve(
        &self,
        card: &mut Card,
        run: &mut WorkflowRun,
        decision: ApprovalDecision<'_>,
    ) -> Result<()> {
        ensure!(
            matches!(run.state.as_str(), "waiting_approval" | "stale"),
            "Workflow is not awaiting a decision"
        );
        let (rework, feedback, grant_reworks) = match decision {
            ApprovalDecision::Approve => (false, None, None),
            ApprovalDecision::Rework {
                feedback,
                grant_reworks,
            } => (true, feedback, grant_reworks),
        };
        let key = run.step.clone().context("No pending step")?;
        let active_breaker = run.circuit_breaker();
        if let Some(breaker) = active_breaker {
            let clean_feedback = feedback.map(str::trim).filter(|s| !s.is_empty());
            let mut counts = run
                .inputs
                .get("rework_counts")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            counts.remove("circuit_breaker");
            if rework {
                let grant = grant_reworks
                    .unwrap_or(1)
                    .clamp(1, breaker.step_limit.max(1));
                let mut steps_map = counts
                    .get("steps")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let reset_step_count = breaker.step_limit.saturating_sub(grant);
                steps_map.insert(breaker.step.clone(), json!(reset_step_count));
                counts.insert("steps".into(), Value::Object(steps_map));
                if let Some(total_lim) = breaker.total_limit
                    && breaker.total_count >= total_lim
                {
                    let bonus = counts
                        .get("total_bonus")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u32;
                    counts.insert("total_bonus".into(), json!(bonus.saturating_add(grant)));
                }
                run.inputs["rework_counts"] = Value::Object(counts);
                if let Some(note) = clean_feedback {
                    run.inputs["rework_feedback"] = json!(note);
                    run.inputs["rework_origin"] = Value::Null;
                }
                push_history(
                    run,
                    json!({
                        "step": key,
                        "visit": run.visit,
                        "decision": "rework_granted",
                        "grant_reworks": grant,
                        "feedback": clean_feedback,
                        "at": self.now_ms,
                    }),
                );
                card.human_gate = None;
                card.attention = None;
                card.revision += 1;
                run.input_digest = card_digest(self.db, card);
                run.step = Some(breaker.target.clone());
                run.terminal_id = None;
                run.error = None;
                run.state = "running".into();
                run.visit += 1;
                run.updated_at = self.now_ms;
                self.record(
                    run,
                    "workflow.rework",
                    clean_feedback.unwrap_or("Human granted additional rework"),
                )?;
                return self.drive(card, run);
            } else {
                // Override & continue along forward_target (or retry script when script breaker).
                let is_script = matches!(&run.definition.steps[&key], WorkflowStep::Script { .. });
                if is_script {
                    let mut steps_map = counts
                        .get("steps")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    steps_map.insert(breaker.step.clone(), json!(0));
                    counts.insert("steps".into(), Value::Object(steps_map));
                    run.inputs["rework_counts"] = Value::Object(counts);
                    if let Some(obj) = run.inputs.as_object_mut() {
                        obj.remove("script_terminal");
                        obj.remove("rework_feedback");
                        obj.remove("rework_origin");
                    }
                    push_history(
                        run,
                        json!({
                            "step": key,
                            "visit": run.visit,
                            "decision": "retry",
                            "at": self.now_ms,
                        }),
                    );
                    card.human_gate = None;
                    card.attention = None;
                    card.revision += 1;
                    run.error = None;
                    run.input_digest = card_digest(self.db, card);
                    run.step = Some(key.clone());
                    run.terminal_id = None;
                    run.state = "running".into();
                    run.visit += 1;
                    run.updated_at = self.now_ms;
                    self.record(run, "workflow.approved", "Retrying script")?;
                    return self.drive(card, run);
                }
                run.inputs["rework_counts"] = Value::Object(counts);
                push_history(
                    run,
                    json!({
                        "step": key,
                        "visit": run.visit,
                        "decision": "circuit_breaker_override",
                        "at": self.now_ms,
                    }),
                );
                card.human_gate = None;
                card.attention = None;
                card.revision += 1;
                run.input_digest = card_digest(self.db, card);
                let forward = breaker
                    .forward_target
                    .or_else(|| run.definition.steps[&key].next().map(str::to_owned));
                self.advance_step(run, forward);
                self.record(run, "workflow.approved", "Circuit breaker overridden")?;
                return self.drive(card, run);
            }
        }
        let is_script = matches!(&run.definition.steps[&key], WorkflowStep::Script { .. });
        let is_parallel = matches!(&run.definition.steps[&key], WorkflowStep::Parallel { .. });
        let to = if rework {
            match &run.definition.steps[&key] {
                WorkflowStep::Approval {
                    rework: Some(to), ..
                }
                | WorkflowStep::Deliver {
                    rework: Some(to), ..
                } => Some(to.clone()),
                WorkflowStep::Script {
                    on_failure: Some(to),
                    ..
                }
                | WorkflowStep::Parallel {
                    on_failure: Some(to),
                    ..
                } => Some(to.clone()),
                WorkflowStep::Agent { .. } if run.state == "stale" => Some(key.clone()),
                _ => bail!("No rework path configured"),
            }
        } else {
            let skip_digest = matches!(
                &run.definition.steps[&key],
                WorkflowStep::Script { .. }
                    | WorkflowStep::Deliver { .. }
                    | WorkflowStep::Parallel { .. }
            );
            ensure!(
                skip_digest || card_digest(self.db, card) == run.input_digest,
                "Approval is stale; request changes instead"
            );
            ensure!(
                run.state == "waiting_approval",
                "Stale work cannot be approved"
            );
            if is_parallel {
                card.human_gate = None;
                card.attention = None;
                card.revision += 1;
                run.error = None;
                run.input_digest = card_digest(self.db, card);
                let next_step = run.definition.steps[&key].next().map(str::to_owned);
                self.advance_step(run, next_step);
                self.record(run, "workflow.approved", "Human approved parallel step")?;
                return self.drive(card, run);
            }
            if let WorkflowStep::Deliver {
                target_branch,
                strategy,
                sync_upstream,
                max_conflict_attempts,
                next: to,
                ..
            } = &run.definition.steps[&key]
            {
                run.history.push(json!({"step":key,"visit":run.visit,"decision":"approved","outputs":run.outputs,"at":self.now_ms}));
                card.human_gate = None;
                card.attention = None;
                card.hold_auto_merge = false;
                card.revision += 1;
                run.input_digest = card_digest(self.db, card);
                if let Some(obj) = run.inputs.as_object_mut() {
                    obj.remove("queue_pause_reason");
                }
                if *max_conflict_attempts > 0
                    && run.inputs["conflict_attempts"].as_u64().unwrap_or(0)
                        >= u64::from(*max_conflict_attempts)
                {
                    run.inputs["conflict_attempts"] = json!(max_conflict_attempts - 1);
                }
                run.inputs["queued_at"] = json!(self.next_merge_queued_at(&card.project_id)?);
                run.inputs["pending_next"] = json!(to);
                run.inputs["target_branch"] = json!(target_branch);
                run.inputs["strategy"] = json!(strategy);
                run.inputs["sync_upstream"] = json!(sync_upstream);
                run.state = "waiting_delivery".into();
                run.updated_at = self.now_ms;
                self.db.save(run)?;
                self.db.save(card)?;
                self.record(run, "workflow.approved", "Human approved delivery")?;
                return Ok(());
            }
            if is_script {
                if let Some(obj) = run.inputs.as_object_mut() {
                    obj.remove("script_terminal");
                    obj.remove("rework_feedback");
                    obj.remove("rework_origin");
                }
                let mut failures = run
                    .inputs
                    .get("script_failures")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                failures.insert(key.clone(), json!(0));
                run.inputs["script_failures"] = Value::Object(failures);
                run.history.push(json!({"step":key,"visit":run.visit,"decision":"retry","outputs":run.outputs,"at":self.now_ms}));
                card.human_gate = None;
                card.attention = None;
                card.revision += 1;
                run.error = None;
                run.input_digest = card_digest(self.db, card);
                run.step = Some(key.clone());
                run.terminal_id = None;
                run.state = "running".into();
                run.visit += 1;
                run.updated_at = self.now_ms;
                self.record(run, "workflow.approved", "Retrying script")?;
                return self.drive(card, run);
            }
            run.definition.steps[&key].next().map(str::to_owned)
        };
        let clean_feedback = feedback.map(str::trim).filter(|s| !s.is_empty());
        if rework {
            if is_script {
                if let Some(obj) = run.inputs.as_object_mut() {
                    obj.remove("script_terminal");
                }
                let mut failures = run
                    .inputs
                    .get("script_failures")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                failures.insert(key.clone(), json!(0));
                run.inputs["script_failures"] = Value::Object(failures);
                run.inputs["rework_origin"] = json!("script_failure");
                if let Some(note) = clean_feedback {
                    run.inputs["rework_feedback"] = json!(note);
                } else if run.inputs["rework_feedback"]
                    .as_str()
                    .is_none_or(|s| s.trim().is_empty())
                    && let Some(out) = run.outputs.get(&key)
                {
                    let summary = out["summary"].as_str().unwrap_or("Script failed");
                    let log_path = out["path"].as_str().unwrap_or("");
                    let note = if log_path.is_empty() {
                        summary.to_owned()
                    } else {
                        format!("{summary}\nLog: {log_path}")
                    };
                    run.inputs["rework_feedback"] = json!(note);
                }
            } else if let Some(note) = clean_feedback {
                run.inputs["rework_feedback"] = json!(note);
                run.inputs["rework_origin"] = Value::Null;
            }
        }
        if rework && let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("queued_at");
            obj.remove("queue_pause_reason");
        }
        run.history.push(json!({"step":key,"visit":run.visit,"decision":if rework{"rework"}else{"approved"},"feedback":clean_feedback,"outputs":run.outputs,"at":self.now_ms}));
        card.human_gate = None;
        card.attention = None;
        card.revision += 1;
        run.input_digest = card_digest(self.db, card);
        self.advance_step(run, to);
        self.record(
            run,
            if rework {
                "workflow.rework"
            } else {
                "workflow.approved"
            },
            if rework {
                clean_feedback.unwrap_or("Changes requested")
            } else {
                "Human approved"
            },
        )?;
        self.drive(card, run)
    }

    pub fn complete_delivery(
        &self,
        card: &mut Card,
        run: &mut WorkflowRun,
        mut output: Value,
    ) -> Result<()> {
        let key = run.step.clone().context("Missing Deliver step")?;
        let queued_at = run.inputs["queued_at"].as_u64();
        if let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("queued_at");
            obj.remove("queue_pause_reason");
        }
        if let Some(q) = queued_at
            && let Some(out_obj) = output.as_object_mut()
        {
            out_obj.entry("queued_at".to_owned()).or_insert(json!(q));
        }
        run.outputs.insert(key, output);
        let to = run.inputs["pending_next"].as_str().map(str::to_owned);
        self.advance_step(run, to);
        self.drive(card, run)
    }

    fn finish_script_step(
        &self,
        run: &mut WorkflowRun,
        mut outcome: ScriptOutcome<'_>,
    ) -> Result<Option<String>> {
        ensure!(
            run.state == "waiting_script",
            "Workflow is not running a script"
        );
        let key = run.step.clone().context("Missing Script step")?;
        ensure!(
            matches!(
                run.definition.steps.get(&key),
                Some(WorkflowStep::Script { .. })
            ),
            "Current step is not a Script step"
        );
        let duration_ms = run
            .inputs
            .get("script_started_at")
            .and_then(Value::as_u64)
            .map(|started| self.now_ms.saturating_sub(started));
        if let (Some(dur), Some(obj)) = (duration_ms, outcome.output.as_object_mut()) {
            obj.insert("duration_ms".into(), json!(dur));
        }
        merge_env_into_run(run, outcome.exported_env);
        if let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("script_started_at");
            obj.remove("script_terminal");
        }
        let (preview, truncated) = bounded_output_preview(&outcome.output);
        push_history(
            run,
            json!({
                "step": key,
                "visit": run.visit,
                "event": "completed",
                "outcome": "completed",
                "duration_ms": duration_ms,
                "exit_code": outcome.output["exit_code"],
                "path": outcome.output["path"],
                "output_preview": preview,
                "output_truncated": truncated,
                "at": self.now_ms,
            }),
        );
        run.outputs.insert(key, outcome.output);
        Ok(run.inputs["pending_next"].as_str().map(str::to_owned))
    }

    fn record_script_failure(
        &self,
        run: &mut WorkflowRun,
        card: Option<&Card>,
        failure: &mut ScriptFailure<'_>,
    ) -> Result<Option<String>> {
        ensure!(
            run.state == "waiting_script",
            "Workflow is not running a script"
        );
        let key = run.step.clone().context("Missing Script step")?;
        let (on_failure, step_max_reworks) = match run.definition.steps.get(&key) {
            Some(WorkflowStep::Script {
                on_failure,
                max_reworks,
                ..
            }) => (on_failure.clone(), *max_reworks),
            _ => bail!("Current step is not a Script step"),
        };
        let duration_ms = run
            .inputs
            .get("script_started_at")
            .and_then(Value::as_u64)
            .map(|started| self.now_ms.saturating_sub(started));
        if let (Some(dur), Some(obj)) = (duration_ms, failure.outcome.output.as_object_mut()) {
            obj.insert("duration_ms".into(), json!(dur));
        }
        merge_env_into_run(run, failure.outcome.exported_env);
        if let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("script_started_at");
            obj.remove("script_terminal");
        }
        let (preview, truncated) = bounded_output_preview(&failure.outcome.output);
        push_history(
            run,
            json!({
                "step": key,
                "visit": run.visit,
                "event": "failed",
                "outcome": "failed",
                "duration_ms": duration_ms,
                "output_preview": preview,
                "output_truncated": truncated,
                "at": self.now_ms,
            }),
        );
        run.outputs
            .insert(key.clone(), failure.outcome.output.clone());
        let event_data = json!({
            "workflow_run_id": run.id,
            "step": key,
            "path": failure.outcome.output["path"],
            "exit_code": failure.outcome.output["exit_code"],
            "timed_out": failure.outcome.output["timed_out"],
        });
        if let Some(card) = card {
            self.log_card(
                card,
                "workflow.script_failed",
                "system",
                failure.summary,
                None,
                event_data,
            )?;
        } else {
            self.db.append(canban_timeline::event_at(
                &run.project_id,
                "",
                "workflow.script_failed",
                "system",
                failure.summary,
                event_data,
                self.now_ms,
            ))?;
        }

        let limit = step_max_reworks.or(run.definition.max_reworks).unwrap_or(1);
        let mut failures = run
            .inputs
            .get("script_failures")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let prior = failures.get(&key).and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        failures.insert(key.clone(), json!(prior + 1));
        run.inputs["script_failures"] = Value::Object(failures);

        if let Some(target) = on_failure {
            let mut counts = run
                .inputs
                .get("rework_counts")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut steps_map = counts
                .get("steps")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let step_count = steps_map
                .get(&key)
                .and_then(Value::as_u64)
                .unwrap_or(u64::from(prior)) as u32;
            let total_count = counts.get("total").and_then(Value::as_u64).unwrap_or(0) as u32;
            let total_bonus = counts
                .get("total_bonus")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            let effective_total_limit = run
                .definition
                .max_reworks
                .map(|l| l.saturating_add(total_bonus));
            if step_count < limit && effective_total_limit.is_none_or(|l| total_count < l) {
                steps_map.insert(key, json!(step_count + 1));
                counts.insert("steps".into(), Value::Object(steps_map));
                counts.insert("total".into(), json!(total_count + 1));
                counts.insert("total_bonus".into(), json!(total_bonus));
                run.inputs["rework_counts"] = Value::Object(counts);
                run.inputs["rework_origin"] = json!("script_failure");
                run.inputs["rework_feedback"] = json!(failure.detail_feedback);
                run.step = Some(target.clone());
                run.terminal_id = None;
                run.error = None;
                run.state = "running".into();
                run.visit += 1;
                run.updated_at = self.now_ms;
                return Ok(Some(target));
            }
        }
        Ok(None)
    }

    /// Records successful (or `continue_on_error`) completion of the active `Script` step,
    /// persists `$CANBAN_ENV` and `$CANBAN_OUTPUT` into run context, and continues execution.
    pub fn complete_script(
        &self,
        card: &mut Card,
        run: &mut WorkflowRun,
        outcome: ScriptOutcome<'_>,
    ) -> Result<()> {
        let to = self.finish_script_step(run, outcome)?;
        self.advance_step(run, to);
        self.drive(card, run)
    }

    /// Records failure of the active `Script` step: jumps back to `on_failure` at most once per
    /// run when configured, or pauses in `waiting_approval` for human intervention on repeat or
    /// unconfigured failure.
    pub fn fail_script(
        &self,
        card: &mut Card,
        run: &mut WorkflowRun,
        mut failure: ScriptFailure<'_>,
    ) -> Result<()> {
        if self
            .record_script_failure(run, Some(card), &mut failure)?
            .is_some()
        {
            return self.drive(card, run);
        }
        self.attention(card, failure.summary)?;
        card.human_gate = Some(HumanGate {
            reason: failure.summary.into(),
            terminal_id: run.terminal_id.clone(),
            next_stage: None,
        });
        card.revision += 1;
        run.state = "waiting_approval".into();
        run.error = Some(failure.summary.into());
        run.inputs["rework_feedback"] = json!(failure.detail_feedback);
        run.input_digest = card_digest(self.db, card);
        run.updated_at = self.now_ms;
        self.db.save(run)?;
        self.db.save(card)?;
        self.record(run, "workflow.waiting_for_human", failure.summary)?;
        Ok(())
    }

    /// Releases a run waiting at an `admit` gate. The caller (admission pump) decides
    /// capacity and Board order; this only records the decision and continues.
    pub fn admit(&self, card: &mut Card, run: &mut WorkflowRun) -> Result<()> {
        ensure!(
            run.state == "waiting_capacity",
            "Workflow is not waiting for capacity"
        );
        let key = run.step.clone().context("Missing Admit step")?;
        let Some(WorkflowStep::Admit {
            max_ready,
            next: to,
            ..
        }) = run.definition.steps.get(&key).cloned()
        else {
            bail!("Current step is not an Admit gate");
        };
        if max_ready.is_some() {
            run.inputs["ready_gate"] = json!({"step": key, "column": card.stage});
        }
        self.record(run, "workflow.admitted", "Capacity available")?;
        self.advance_step(run, to);
        self.drive(card, run)
    }

    /// Dispatches a delivery merge conflict directly to the Deliver step's conflict
    /// target (`bot` or `runtime`, falling back to the host default ACP runtime) so it resolves the
    /// conflict in the Card worktree while keeping the run at the `Deliver` step.
    /// Returns `false` (caller should hold for a human) when the attempt budget is
    /// spent or the conflict Agent cannot be queued.
    pub fn rework_conflict(
        &self,
        config: &Config,
        card: &mut Card,
        run: &mut WorkflowRun,
        conflict: &MergeConflict<'_>,
        mut queue: impl QueueHandler,
    ) -> Result<bool> {
        if run.state != "waiting_delivery" {
            return Ok(false);
        }
        let key = run.step.clone().context("Missing Deliver step")?;
        let Some(WorkflowStep::Deliver {
            bot,
            runtime,
            strategy,
            next: continuation,
            rework,
            max_conflict_attempts,
            ..
        }) = run.definition.steps.get(&key).cloned()
        else {
            return Ok(false);
        };
        let attempts = run.inputs["conflict_attempts"].as_u64().unwrap_or(0) as u32;
        if attempts >= max_conflict_attempts {
            return Ok(false);
        }
        let target_branch = conflict.target_branch;
        let target_head = conflict.target_head;
        let files = conflict.files;
        let is_disabled = |id: &str| config.runtimes.iter().any(|r| r.id == id && !r.enabled);
        let resolve_runtime_candidate = |id: &str| -> Option<(String, Option<RuntimeConfig>)> {
            let trimmed = id.trim();
            if trimmed.is_empty()
                || canban_types::is_legacy_role_id(trimmed)
                || is_disabled(trimmed)
            {
                return None;
            }
            if config
                .runtimes
                .iter()
                .any(|r| r.id == trimmed && r.enabled && !r.is_identity())
            {
                return Some((trimmed.to_owned(), None));
            }
            canban_runtimes::resolve_engine(config, trimmed, None)
                .ok()
                .map(|resolved| (resolved.id.clone(), Some(resolved)))
        };

        let mut conflict_bot_name: Option<String> = None;
        let mut conflict_bot_id: Option<String> = None;
        let resolved_target: Option<(String, Option<RuntimeConfig>)> =
            if let Some(bot_ref) = bot.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let bot_opt = self.db.list_bots().ok().and_then(|bots| {
                    bots.into_iter().find(|b| {
                        b.enabled && (b.id == bot_ref || b.slug.eq_ignore_ascii_case(bot_ref))
                    })
                });
                let Some(matched_bot) = bot_opt else {
                    return Ok(false);
                };
                let display = matched_bot.name.trim();
                conflict_bot_name = Some(if display.is_empty() {
                    matched_bot.slug.clone()
                } else {
                    display.to_owned()
                });
                conflict_bot_id = Some(matched_bot.id.clone());
                resolve_runtime_candidate(&matched_bot.acp_agent)
                    .or_else(|| {
                        config
                            .default_acp_agent
                            .as_deref()
                            .and_then(resolve_runtime_candidate)
                    })
                    .or_else(|| {
                        config
                            .runtimes
                            .iter()
                            .find(|r| r.enabled && !r.is_identity())
                            .map(|r| (r.id.clone(), None))
                    })
            } else {
                runtime
                    .as_deref()
                    .and_then(resolve_runtime_candidate)
                    .or_else(|| {
                        config
                            .default_acp_agent
                            .as_deref()
                            .and_then(resolve_runtime_candidate)
                    })
                    .or_else(|| {
                        rework.as_ref().and_then(|to| {
                            run.definition
                                .steps
                                .get(to)
                                .and_then(WorkflowStep::agent_runtime)
                                .and_then(resolve_runtime_candidate)
                        })
                    })
                    .or_else(|| {
                        config
                            .runtimes
                            .iter()
                            .find(|r| r.enabled && !r.is_identity())
                            .map(|r| (r.id.clone(), None))
                    })
            };

        let mut effective_config_owned: Option<Config> = None;
        let conflict_profile = match resolved_target {
            Some((id, Some(resolved_rt))) => {
                let mut cloned = config.clone();
                cloned.runtimes.push(resolved_rt);
                effective_config_owned = Some(cloned);
                Some(id)
            }
            Some((id, None)) => Some(id),
            None => None,
        };
        let enqueue_config = effective_config_owned.as_ref().unwrap_or(config);
        let files_summary = if files.is_empty() {
            "(inspect `git status` in the Card worktree)".to_owned()
        } else {
            files.join(", ")
        };
        let resolution_steps = match strategy {
            MergeStrategy::Rebase => format!(
                "The worktree may already be mid-rebase onto `{target_branch}` ({target_head}). \
                 Resolve every conflict while preserving both this Card's intent and the target branch changes, \
                 stage resolved files, and run `GIT_EDITOR=true git rebase --continue` until the rebase completes \
                 (if no rebase is in progress, run `GIT_EDITOR=true git rebase {target_branch}`). \
                 Keep clean, semantic commit messages rather than raw SHA merge commits, and run the relevant builds and tests."
            ),
            MergeStrategy::Squash | MergeStrategy::Merge => format!(
                "The worktree may have an in-progress merge of `{target_branch}` ({target_head}). \
                 Resolve every conflict while preserving both this Card's intent and the target branch changes, \
                 run the relevant builds and tests, and commit the resolved worktree with a semantic message \
                 such as `git commit -m \"chore(merge): integrate {target_branch} into card #{}\"` \
                 (if no merge is in progress, run `git merge --no-commit --no-ff {target_branch}` first).",
                card.number
            ),
        };
        let instruction = format!(
            "Merge conflict to resolve before delivery ({strategy_name} strategy):\n\
             Queue merge found conflicts integrating `{target_branch}` ({target_head}) into this Card worktree.\n\
             Conflicted files: {files_summary}\n\
             {resolution_steps} \
             Do not push; Queue merge will retry delivery automatically after you report `--state completed` (or report `--state blocked` if human judgment is required).",
            strategy_name = strategy.as_str(),
        );
        let project: Project = self.db.get(&card.project_id)?;
        let stage = Stage {
            id: card.stage.clone(),
            name: card.stage.clone(),
            execute: true,
            profile: conflict_profile,
            instruction,
            on_completed: None,
            require_human_review: false,
        };
        let Some(mut entry) = queue.enqueue(
            card,
            EnqueueDispatch {
                db: self.db,
                config: enqueue_config,
                project: &project,
                stage: &stage,
                trigger: ExecutionTrigger::Workflow,
                explicit: None,
                context: None,
                now_ms: self.now_ms,
            },
        )?
        else {
            return Ok(false);
        };
        run.visit += 1;
        let step_ref = format!("{key}:{}", run.visit);
        let mut agent_id = String::new();
        if let Some(agent) = &mut entry.agent {
            if let Some(p) = &mut agent.pending {
                p.workflow_run_id = Some(run.id.clone());
                p.workflow_step = Some(step_ref.clone());
                agent_id = p.profile.id.clone();
            } else {
                agent.workflow_run_id = Some(run.id.clone());
                agent.workflow_step = Some(step_ref.clone());
                agent_id = agent.profile.id.clone();
            }
        }
        self.db.save(&entry)?;
        self.db.conn.execute(
            "UPDATE events SET data=json_set(data,'$.data.workflow_run_id',?2,'$.data.workflow_step',?3,'$.data.origin','workflow') WHERE json_extract(data,'$.data.terminal_id')=?1 AND json_extract(data,'$.kind')='execution.queued'",
            [entry.id.as_str(), run.id.as_str(), step_ref.as_str()],
        )?;
        if let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("queue_pause_reason");
        }
        run.inputs["conflict_attempts"] = json!(attempts + 1);
        run.inputs["title"] = json!(card.title);
        run.inputs["body"] = json!(card.body);
        run.inputs["pending_next"] = json!(continuation);
        let mut out_val = json!({"state":"conflict","target_branch":target_branch,"target_head":target_head,"files":files,"conflict_round":attempts + 1,"profile_id":agent_id});
        if let Some(bid) = &conflict_bot_id {
            out_val["bot_id"] = json!(bid);
        }
        run.outputs.insert(key.clone(), out_val);
        let mut hist_val = json!({"step":key,"visit":run.visit,"decision":"merge_conflict","profile_id":agent_id,"files":files,"at":self.now_ms});
        if let Some(bid) = &conflict_bot_id {
            hist_val["bot_id"] = json!(bid);
        }
        run.history.push(hist_val);
        card.human_gate = None;
        card.attention = None;
        card.revision += 1;
        run.terminal_id = Some(entry.id.clone());
        run.state = "waiting_agent".into();
        run.error = None;
        run.input_digest = card_digest(self.db, card);
        run.updated_at = self.now_ms;
        let conflict_who = if let Some(bot_name) = conflict_bot_name {
            bot_name
        } else if let Some(rt_name) = canban_runtimes::display_name(&agent_id) {
            rt_name.to_owned()
        } else if !agent_id.trim().is_empty() && !canban_types::is_legacy_role_id(&agent_id) {
            agent_id.clone()
        } else {
            "Merge Agent".to_owned()
        };
        let mut ev_data = json!({"workflow_run_id":run.id,"target_branch":target_branch,"target_head":target_head,"files":files,"conflict_round":attempts + 1,"profile_id":agent_id});
        if let Some(bid) = &conflict_bot_id {
            ev_data["bot_id"] = json!(bid);
        }
        self.log_card(
            card,
            "review.merge_conflict",
            "system",
            &format!(
                "Merge conflict with {target_branch}; {conflict_who} will resolve it (round {}/{max_conflict_attempts})",
                attempts + 1
            ),
            Some(&entry.id),
            ev_data,
        )?;
        self.db.save(run)?;
        self.db.save(card)?;
        canban_types::dst_mark!("workflow.conflict_rework_dispatched");
        Ok(true)
    }

    pub fn hold_delivery(
        &self,
        card: &mut Card,
        run: &mut WorkflowRun,
        reason: &str,
    ) -> Result<()> {
        canban_types::dst_mark!("workflow.delivery_held");
        self.attention(card, reason)?;
        card.human_gate = Some(HumanGate {
            reason: reason.into(),
            terminal_id: run.terminal_id.clone(),
            next_stage: None,
        });
        card.revision += 1;
        if let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("queued_at");
            obj.remove("queue_pause_reason");
        }
        run.state = "waiting_approval".into();
        run.updated_at = self.now_ms;
        self.db.save(run)?;
        self.db.save(card)?;
        self.record(run, "workflow.waiting_for_human", reason)?;
        Ok(())
    }

    /// Computes a strictly increasing `queued_at` ticket for a Project's FIFO merge queue
    /// so newly queued or retried deliveries always join behind existing queued/active entries.
    pub fn next_merge_queued_at(&self, project_id: &str) -> Result<u64> {
        let max_existing = self
            .db
            .list::<WorkflowRun>()?
            .into_iter()
            .filter(|r| r.project_id == project_id && r.active() && r.step_is_deliver())
            .filter_map(|r| r.inputs["queued_at"].as_u64())
            .max()
            .unwrap_or(0);
        Ok(self.now_ms.max(max_existing.saturating_add(1)))
    }

    /// Re-queues a failed, blocked, or stopped `Deliver` workflow run at the tail of its
    /// Project's FIFO merge queue (`waiting_delivery`) rather than bypassing active queue members
    /// or re-launching a conflict agent out of order.
    pub fn requeue_delivery(&self, card: &mut Card, run: &mut WorkflowRun) -> Result<()> {
        ensure!(run.active(), "Workflow already ended");
        let key = run.step.clone().context("Missing Deliver step")?;
        let WorkflowStep::Deliver {
            target_branch,
            strategy,
            sync_upstream,
            batch_size,
            test_command,
            max_conflict_attempts,
            next: to,
            ..
        } = run
            .definition
            .steps
            .get(&key)
            .cloned()
            .context("Current step is not Deliver")?
        else {
            bail!("Current step is not Deliver");
        };
        ensure!(
            matches!(
                run.state.as_str(),
                "failed" | "blocked" | "waiting_agent" | "waiting_batch"
            ),
            "Delivery is not retryable from state {}",
            run.state
        );
        if run.state == "waiting_batch" {
            let active_batch = self.db.list::<MergeBatch>()?.into_iter().any(|b| {
                b.active()
                    && b.items
                        .iter()
                        .any(|item| !item.evicted && item.workflow_run_id == run.id)
            });
            ensure!(
                !active_batch,
                "Card is currently owned by an active merge batch"
            );
        }
        let mut handled_terminal = false;
        let mut refund_attempt = true;
        if let Some(tid) = &run.terminal_id
            && let Ok(mut entry) = self.db.get::<TerminalEntry>(tid)
            && let Some(agent) = &mut entry.agent
        {
            ensure!(
                !matches!(
                    agent.state.as_str(),
                    "queued" | "starting" | "running" | "working"
                ),
                "End the running Agent before retrying auto-merge"
            );
            ensure!(
                !(agent.state == "completed" && run.state != "blocked"),
                "Completed conflict Agent is awaiting automatic delivery"
            );
            ensure!(
                agent.terminal.is_none()
                    || agent.observed.as_ref().is_some_and(|v| matches!(
                        v["state"].as_str(),
                        Some("finished" | "missing")
                    )),
                "End the running Agent before retrying auto-merge"
            );
            handled_terminal = true;
            if matches!(agent.state.as_str(), "completed" | "backlog") {
                refund_attempt = false;
            }
            let mut entry_changed = false;
            if matches!(agent.state.as_str(), "blocked" | "needs_report" | "unknown")
                || !agent.finished()
            {
                agent.state = "cancelled".into();
                entry_changed = true;
            }
            if agent.pending.is_some() {
                agent.pending = None;
                entry_changed = true;
            }
            if entry_changed {
                agent.updated_at = self.now_ms;
                self.db.save(&entry)?;
            }
        }
        if run.state == "waiting_agent" && !handled_terminal {
            bail!("End the running Agent before retrying auto-merge");
        }
        if refund_attempt && max_conflict_attempts > 0 {
            let attempts = run.inputs["conflict_attempts"].as_u64().unwrap_or(0);
            if attempts > 0 {
                let refunded = (attempts - 1).min(u64::from(max_conflict_attempts - 1));
                run.inputs["conflict_attempts"] = json!(refunded);
            }
        }
        card.hold_auto_merge = false;
        card.human_gate = None;
        card.attention = None;
        card.revision += 1;
        run.input_digest = card_digest(self.db, card);
        if let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("queue_pause_reason");
        }
        run.inputs["queued_at"] = json!(self.next_merge_queued_at(&card.project_id)?);
        run.inputs["pending_next"] = json!(to);
        run.inputs["target_branch"] = json!(target_branch);
        run.inputs["strategy"] = json!(strategy);
        run.inputs["sync_upstream"] = json!(sync_upstream);
        run.inputs["batch_size"] = json!(batch_size);
        run.inputs["test_command"] = json!(test_command);
        run.terminal_id = None;
        run.error = None;
        run.state = "waiting_delivery".into();
        run.updated_at = self.now_ms;
        run.history.push(json!({
            "step": key,
            "visit": run.visit,
            "decision": "retry_queued",
            "at": self.now_ms
        }));
        self.db.save(run)?;
        self.db.save(card)?;
        self.record(run, "workflow.delivery_requeued", "Queued for auto-merge")?;
        Ok(())
    }

    /// Starts a cardless `WorkflowRun` (`card_id: None`) for a repo-level event or schedule trigger,
    /// advancing through synchronous steps (`Condition`, `Notify`, `Complete`) until it pauses at
    /// `Script` (`waiting_script`) or `Agent` (`waiting_agent`), completes, or fails.
    pub fn start_cardless(
        &self,
        project_id: &str,
        spec: StartWorkflowSpec<'_>,
    ) -> Result<WorkflowRun> {
        let step = if let Some(s) = spec.flow.entries.get(spec.entry) {
            s.clone()
        } else if spec.flow.steps.contains_key(spec.entry) {
            spec.entry.to_owned()
        } else {
            bail!("Unknown workflow entry")
        };
        let inputs = build_cardless_inputs(self.db, spec.event.as_deref());
        let input_digest = canban_context::digest(&serde_json::to_vec(&inputs).unwrap_or_default());
        let mut run = WorkflowRun {
            id: id(),
            project_id: project_id.to_owned(),
            card_id: None,
            workflow_id: spec.flow.id.clone(),
            definition_revision: spec.revision,
            definition: spec.flow,
            state: "running".into(),
            step: Some(step),
            visit: 1,
            terminal_id: None,
            trigger_event_id: spec.event,
            input_digest,
            inputs,
            outputs: BTreeMap::new(),
            history: Vec::new(),
            error: None,
            created_at: self.now_ms,
            updated_at: self.now_ms,
        };
        self.db.save(&run)?;
        self.record(&run, "workflow.started", spec.entry)?;
        self.drive_cardless(&mut run)?;
        Ok(run)
    }

    /// Advances a cardless `WorkflowRun` through `Script`, `Condition`, `Agent`, `Notify`, and
    /// `Complete` steps. Card-only steps (`Move`, `Approval`, `Deliver`, `Admit`) fail with a clear
    /// error.
    pub fn drive_cardless(&self, run: &mut WorkflowRun) -> Result<()> {
        ensure!(
            run.card_id.is_none(),
            "drive_cardless requires a cardless WorkflowRun"
        );
        while run.state == "running" {
            if let Some(removed) = run.inputs["stop_after_step"].as_str()
                && run.step.as_deref() != Some(removed)
            {
                run.step = None;
                run.state = "cancelled".into();
                self.record(run, "workflow.stopped", "Step removed from workflow")?;
                break;
            }
            if run.visit > run.definition.max_steps {
                run.state = "failed".into();
                run.error = Some("Workflow execution limit reached".into());
                break;
            }
            let Some(key) = run.step.clone() else {
                run.state = "completed".into();
                break;
            };
            let step = run
                .definition
                .steps
                .get(&key)
                .context("Workflow step not found")?
                .clone();
            run.history
                .push(json!({"step":key,"visit":run.visit,"at":self.now_ms,"event":"entered"}));
            match step {
                WorkflowStep::Script { next: to, .. } => {
                    run.error = None;
                    if let Some(obj) = run.inputs.as_object_mut() {
                        obj.remove("script_terminal");
                    }
                    run.inputs["pending_next"] = json!(to);
                    run.inputs["script_started_at"] = json!(self.now_ms);
                    run.state = "waiting_script".into();
                    self.record(
                        run,
                        "workflow.script_started",
                        &format!("Running script {key}"),
                    )?;
                }
                WorkflowStep::Condition {
                    pointer,
                    equals,
                    then,
                    otherwise,
                    max_reworks,
                    then_is_rework,
                    otherwise_is_rework,
                } => {
                    let context =
                        json!({"inputs":run.inputs,"outputs":run.outputs,"card":Value::Null});
                    let actual = context.pointer(&pointer).cloned().unwrap_or(Value::Null);
                    let matched = condition_matches(context.pointer(&pointer), &equals);
                    let chosen = if matched {
                        then.clone()
                    } else {
                        otherwise.clone()
                    };
                    let is_rework =
                        (matched && then_is_rework) || (!matched && otherwise_is_rework);
                    let forward_target = if matched {
                        otherwise.as_str()
                    } else {
                        then.as_str()
                    };
                    let branch_decision = json!({
                        "pointer": pointer,
                        "actual": actual,
                        "expected": equals,
                        "matched": matched,
                        "chosen": chosen,
                        "is_rework": is_rework,
                    });
                    if is_rework {
                        let step_limit = max_reworks.or(run.definition.max_reworks).unwrap_or(1);
                        let Some((attempt, limit)) = self.try_guarded_rework(
                            None,
                            run,
                            &key,
                            step_limit,
                            &chosen,
                            Some(forward_target),
                        )?
                        else {
                            break;
                        };
                        push_history(
                            run,
                            json!({
                                "step": key,
                                "visit": run.visit,
                                "event": "completed",
                                "outcome": "reworked",
                                "duration_ms": 0,
                                "rework_attempt": [attempt, limit],
                                "branch_decision": branch_decision,
                                "at": self.now_ms,
                            }),
                        );
                        self.record(
                            run,
                            "workflow.rework_triggered",
                            &format!("Rework {attempt}/{limit} → {chosen}"),
                        )?;
                    } else {
                        push_history(
                            run,
                            json!({
                                "step": key,
                                "visit": run.visit,
                                "event": "completed",
                                "outcome": "completed",
                                "duration_ms": 0,
                                "branch_decision": branch_decision,
                                "at": self.now_ms,
                            }),
                        );
                    }
                    run.step = Some(chosen);
                    run.terminal_id = None;
                    run.error = None;
                    run.state = "running".into();
                    run.visit += 1;
                    run.updated_at = self.now_ms;
                }
                WorkflowStep::Parallel {
                    branches, next: to, ..
                } => {
                    let mut branch_map = serde_json::Map::new();
                    for b in &branches {
                        branch_map.insert(
                            b.id.clone(),
                            json!({
                                "status": "pending",
                                "retry_count": 0,
                            }),
                        );
                    }
                    run.inputs["pending_next"] = json!(to);
                    run.inputs["parallel_state"] = json!({
                        "step": key,
                        "visit": run.visit,
                        "started_at": self.now_ms,
                        "branches": branch_map,
                    });
                    run.terminal_id = None;
                    run.error = None;
                    run.state = "waiting_parallel".into();
                    self.record(
                        run,
                        "workflow.parallel_started",
                        &format!("Parallel review ({} branches)", branches.len()),
                    )?;
                }
                WorkflowStep::Agent {
                    bot,
                    runtime,
                    instruction,
                    next: continuation,
                    ..
                } => {
                    let rework_label = match run.inputs["rework_origin"].as_str() {
                        Some("script_failure") => "Workflow script failure to fix",
                        _ => "Feedback for this visit",
                    };
                    let rework_note = run.inputs["rework_feedback"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| format!("\n\n{rework_label}:\n{}", s.trim()))
                        .unwrap_or_default();
                    if run.inputs.get("rework_feedback").is_some() {
                        run.inputs["rework_feedback"] = Value::Null;
                        run.inputs["rework_origin"] = Value::Null;
                    }
                    let prior_steps = if run.outputs.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "\n\nEarlier workflow step outputs:\n{}",
                            serde_json::to_string(&run.outputs)?
                        )
                    };
                    let trigger_note = trigger_event_note(&run.inputs);
                    let full_instruction =
                        format!("{instruction}{rework_note}{trigger_note}{prior_steps}");
                    if let Some(obj) = run.inputs.as_object_mut() {
                        obj.remove("agent_terminal");
                    }
                    run.inputs["pending_next"] = json!(continuation);
                    run.inputs["pending_agent"] = json!({
                        "bot": bot,
                        "runtime": runtime,
                        "instruction": full_instruction,
                    });
                    run.state = "waiting_agent".into();
                    self.record(
                        run,
                        "workflow.agent_queued",
                        &format!("Queued cardless agent step {key}"),
                    )?;
                }
                WorkflowStep::Notify { message, next: to } => {
                    if !step_is_skipped_side_effect(run, &key) {
                        self.db.save(&canban_notifications::attention_at(
                            &run.project_id,
                            "",
                            &message,
                            self.now_ms,
                        ))?;
                        self.record(run, "workflow.notified", &message)?;
                    }
                    self.advance_step(run, to);
                }
                ref bot_post @ WorkflowStep::BotPost {
                    ref message,
                    next: ref to,
                    ..
                } => {
                    if !step_is_skipped_side_effect(run, &key) {
                        queue_bot_post(run, &key, bot_post, self.now_ms);
                        self.record(run, "workflow.bot_post", message)?;
                    }
                    self.advance_step(run, to.clone());
                }
                ref bot_ask @ WorkflowStep::BotAsk { ref title, .. } => {
                    enter_bot_ask(run, &key, bot_ask, self.now_ms);
                    self.record(run, "workflow.waiting_bot_ask", title)?;
                }
                WorkflowStep::Complete => {
                    run.history.push(
                        json!({"step":key,"visit":run.visit,"event":"completed","at":self.now_ms}),
                    );
                    run.step = None;
                    run.state = "completed".into();
                }
                other => {
                    let kind = match other {
                        WorkflowStep::Move { .. } => "card.move",
                        WorkflowStep::Approval { .. } => "approval",
                        WorkflowStep::Deliver { .. } => "deliver",
                        WorkflowStep::Admit { .. } => "admit",
                        _ => "step",
                    };
                    let err = format!(
                        "Step `{key}` ({kind}) requires a Card and cannot run in a cardless workflow"
                    );
                    run.state = "failed".into();
                    run.error = Some(err.clone());
                    run.updated_at = self.now_ms;
                    self.db.save(run)?;
                    self.record(run, "workflow.failed", &err)?;
                    bail!("{err}");
                }
            }
        }
        run.updated_at = self.now_ms;
        self.db.save(run)?;
        if run.state == "completed" {
            self.record(run, "workflow.completed", "Workflow completed")?;
        }
        Ok(())
    }

    /// Resolves an active `waiting_bot_ask` run with `choice`, populates `/outputs/<step_id>/choice`,
    /// and resumes `next` (automatically driving forward for cardless runs).
    pub fn resolve_bot_ask(&self, run: &mut WorkflowRun, choice: &str) -> Result<()> {
        ensure!(
            run.state == "waiting_bot_ask",
            "Workflow run {} is not waiting for bot.ask (state={})",
            run.id,
            run.state
        );
        let key = run
            .step
            .clone()
            .context("Workflow run is missing active step for bot.ask")?;
        let (options, next) = match run.definition.steps.get(&key) {
            Some(WorkflowStep::BotAsk { options, next, .. }) => (options.clone(), next.clone()),
            _ => bail!("Active step `{key}` is not a bot.ask step"),
        };
        let trimmed = choice.trim();
        ensure!(
            !trimmed.is_empty() && options.iter().any(|o| o.id == trimmed),
            "Invalid bot.ask choice `{choice}` for step `{key}`"
        );
        run.outputs.insert(
            key.clone(),
            json!({
                "choice": trimmed,
                "timed_out": false,
                "resolved_at": self.now_ms,
            }),
        );
        if let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("pending_bot_ask");
        }
        self.record(
            run,
            "workflow.bot_ask_resolved",
            &format!("BotAsk `{key}` answered with `{trimmed}`"),
        )?;
        self.advance_step(run, next);
        if run.is_cardless() {
            self.drive_cardless(run)?;
        } else {
            self.db.save(run)?;
        }
        Ok(())
    }

    /// Records the terminal outcome of one branch in an active `WorkflowStep::Parallel` step
    /// (`state == "waiting_parallel"`), evaluates `fail_fast` vs `allow_partial` + `min_quorum`,
    /// aggregates deterministic `$CANBAN_OUTPUT` and conservative verdict lattice at barrier
    /// completion, and advances or pauses the run.
    pub fn record_parallel_branch_outcome(
        &self,
        mut card: Option<&mut Card>,
        run: &mut WorkflowRun,
        branch_id: &str,
        outcome: ParallelBranchOutcome,
    ) -> Result<ParallelBarrierResult> {
        ensure!(
            run.state == "waiting_parallel",
            "Workflow run {} is not waiting on a parallel step (state={})",
            run.id,
            run.state
        );
        let key = run.step.clone().context("Missing Parallel step")?;
        let WorkflowStep::Parallel {
            failure_policy,
            min_quorum,
            branches,
            next: continuation,
            on_failure,
            ..
        } = run
            .definition
            .steps
            .get(&key)
            .cloned()
            .context("Current step is not Parallel")?
        else {
            bail!("Current step is not Parallel");
        };
        ensure!(
            branches.iter().any(|b| b.id == branch_id),
            "Unknown parallel branch `{branch_id}` at step `{key}`"
        );

        let mut pstate = run
            .inputs
            .get("parallel_state")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut bmap = pstate
            .get("branches")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let prev_retry = bmap
            .get(branch_id)
            .and_then(|v| v["retry_count"].as_u64())
            .unwrap_or(0);
        bmap.insert(
            branch_id.to_owned(),
            json!({
                "status": outcome.status,
                "duration_ms": outcome.duration_ms,
                "verdict": outcome.verdict,
                "summary": outcome.summary,
                "blocker_count": outcome.blocker_count,
                "nit_count": outcome.nit_count,
                "blocker_lines": outcome.blocker_lines,
                "error": outcome.error,
                "artifact_path": outcome.artifact_path,
                "finished_at": self.now_ms,
                "retry_count": prev_retry,
            }),
        );

        let is_failure = matches!(
            outcome.status.as_str(),
            "failed" | "timed_out" | "cancelled"
        );
        if is_failure && failure_policy == ParallelFailurePolicy::FailFast {
            let mut remaining = Vec::new();
            for b in &branches {
                if b.id == branch_id {
                    continue;
                }
                let st = bmap
                    .get(&b.id)
                    .and_then(|v| v["status"].as_str())
                    .unwrap_or("pending");
                if matches!(st, "pending" | "running") {
                    remaining.push(b.id.clone());
                    bmap.insert(
                        b.id.clone(),
                        json!({
                            "status": "cancelled",
                            "finished_at": self.now_ms,
                            "error": "Cancelled by fail_fast",
                        }),
                    );
                }
            }
            pstate.insert("branches".into(), Value::Object(bmap));
            run.inputs["parallel_state"] = Value::Object(pstate);
            let err_msg = outcome
                .error
                .clone()
                .unwrap_or_else(|| format!("Parallel branch `{branch_id}` failed"));
            self.finish_parallel_failure(card.as_deref_mut(), run, &key, &err_msg, on_failure)?;
            return Ok(ParallelBarrierResult::FailFastCancelled {
                remaining_branches: remaining,
            });
        }

        // Check if every branch is in a terminal state.
        let all_terminal = branches.iter().all(|b| {
            matches!(
                bmap.get(&b.id).and_then(|v| v["status"].as_str()),
                Some("completed" | "failed" | "timed_out" | "cancelled")
            )
        });
        pstate.insert("branches".into(), Value::Object(bmap.clone()));
        run.inputs["parallel_state"] = Value::Object(pstate.clone());
        if !all_terminal {
            run.updated_at = self.now_ms;
            self.db.save(run)?;
            return Ok(ParallelBarrierResult::Pending);
        }

        // Aggregate deterministically in branch declaration order (order-independent of completion).
        let mut completed_count: u32 = 0;
        let mut failed_count: u32 = 0;
        let mut total_blockers: u32 = 0;
        let mut total_nits: u32 = 0;
        let mut any_request_changes = false;
        let mut all_approve = true;
        let mut all_blocker_lines: Vec<String> = Vec::new();
        let mut branches_out = serde_json::Map::new();
        let mut first_err: Option<String> = None;

        for b in &branches {
            let entry = bmap.get(&b.id).cloned().unwrap_or(Value::Null);
            let st = entry["status"].as_str().unwrap_or("failed");
            if st == "completed" {
                completed_count += 1;
                let verdict = entry["verdict"].as_str().unwrap_or("comment");
                let bc = entry["blocker_count"].as_u64().unwrap_or(0) as u32;
                let nc = entry["nit_count"].as_u64().unwrap_or(0) as u32;
                total_blockers = total_blockers.saturating_add(bc);
                total_nits = total_nits.saturating_add(nc);
                if verdict == "request_changes" || bc > 0 {
                    any_request_changes = true;
                }
                if verdict != "approve" {
                    all_approve = false;
                }
                if let Some(lines) = entry["blocker_lines"].as_array() {
                    for l in lines.iter().filter_map(Value::as_str) {
                        all_blocker_lines.push(l.to_owned());
                    }
                }
                branches_out.insert(
                    b.id.clone(),
                    json!({
                        "status": "completed",
                        "verdict": verdict,
                        "duration_ms": entry["duration_ms"].as_u64().unwrap_or(0),
                        "blocker_count": bc,
                        "nit_count": nc,
                        "summary": entry["summary"].as_str().unwrap_or(""),
                        "artifact_path": entry["artifact_path"],
                    }),
                );
            } else {
                failed_count += 1;
                all_approve = false;
                if first_err.is_none() {
                    first_err = entry["error"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| Some(format!("Parallel branch `{}` {st}", b.id)));
                }
                branches_out.insert(
                    b.id.clone(),
                    json!({
                        "status": st,
                        "duration_ms": entry["duration_ms"].as_u64().unwrap_or(0),
                        "error": entry["error"],
                    }),
                );
            }
        }

        let required_quorum = min_quorum.unwrap_or(match failure_policy {
            ParallelFailurePolicy::FailFast => branches.len() as u32,
            ParallelFailurePolicy::AllowPartial => 1,
        });
        if completed_count < required_quorum {
            let reason = first_err.unwrap_or_else(|| {
                format!("Parallel review quorum not met ({completed_count}/{required_quorum})")
            });
            self.finish_parallel_failure(card.as_deref_mut(), run, &key, &reason, on_failure)?;
            return Ok(ParallelBarrierResult::Finished {
                succeeded: false,
                partial: false,
            });
        }

        let agg_verdict = if any_request_changes || total_blockers > 0 {
            "request_changes"
        } else if all_approve && completed_count > 0 {
            "approve"
        } else {
            "comment"
        };
        let partial = failed_count > 0;
        let started_at = pstate["started_at"].as_u64().unwrap_or(self.now_ms);
        let total_duration_ms = self.now_ms.saturating_sub(started_at);
        let summary = format!(
            "{total_blockers} blocker(s), {total_nits} nit(s) across {completed_count} reviewer(s)"
        );
        let output = json!({
            "verdict": agg_verdict,
            "blocker_count": total_blockers,
            "nit_count": total_nits,
            "completed_branches": completed_count,
            "failed_branches": failed_count,
            "partial": partial,
            "duration_ms": total_duration_ms,
            "summary": summary,
            "branches": branches_out,
        });
        run.outputs.insert(key.clone(), output.clone());
        if agg_verdict == "request_changes" && !all_blocker_lines.is_empty() {
            all_blocker_lines.sort();
            all_blocker_lines.dedup();
            run.inputs["rework_origin"] = json!("review_rework");
            run.inputs["rework_feedback"] = json!(all_blocker_lines.join("\n"));
        }
        let (preview, truncated) = bounded_output_preview(&output);
        push_history(
            run,
            json!({
                "step": key,
                "visit": run.visit,
                "event": "completed",
                "outcome": "completed",
                "entered_at": started_at,
                "duration_ms": total_duration_ms,
                "output_preview": preview,
                "output_truncated": truncated,
                "at": self.now_ms,
            }),
        );
        run.step = continuation;
        run.terminal_id = None;
        run.error = None;
        run.state = "running".into();
        run.visit += 1;
        run.updated_at = self.now_ms;
        if let Some(c) = card {
            self.drive(c, run)?;
        } else {
            self.drive_cardless(run)?;
        }
        Ok(ParallelBarrierResult::Finished {
            succeeded: true,
            partial,
        })
    }

    fn finish_parallel_failure(
        &self,
        card: Option<&mut Card>,
        run: &mut WorkflowRun,
        key: &str,
        reason: &str,
        on_failure: Option<String>,
    ) -> Result<()> {
        push_history(
            run,
            json!({
                "step": key,
                "visit": run.visit,
                "event": "failed",
                "outcome": "failed",
                "error": reason,
                "at": self.now_ms,
            }),
        );
        if let Some(target) = on_failure {
            run.step = Some(target);
            run.terminal_id = None;
            run.error = None;
            run.state = "running".into();
            run.visit += 1;
            run.updated_at = self.now_ms;
            if let Some(c) = card {
                return self.drive(c, run);
            }
            return self.drive_cardless(run);
        }
        if let Some(c) = card {
            self.attention(c, reason)?;
            c.human_gate = Some(HumanGate {
                reason: reason.to_owned(),
                terminal_id: None,
                next_stage: None,
            });
            c.revision += 1;
            run.input_digest = card_digest(self.db, c);
            self.db.save(c)?;
        }
        run.state = "waiting_approval".into();
        run.error = Some(reason.to_owned());
        run.updated_at = self.now_ms;
        self.db.save(run)?;
        self.record(run, "workflow.waiting_for_human", reason)?;
        Ok(())
    }

    /// Safely replays a paused/failed/cancelled `WorkflowRun` from `req.step_id` without
    /// double-executing external/delivery side effects.
    pub fn replay(
        &self,
        mut card: Option<&mut Card>,
        run: &mut WorkflowRun,
        req: ReplayRequest<'_>,
    ) -> Result<ReplayOutcome> {
        ensure!(
            matches!(
                run.state.as_str(),
                "failed" | "blocked" | "waiting_approval" | "stale" | "cancelled"
            ),
            "Stop the active step before replaying (current state: {})",
            run.state
        );
        let step = run
            .definition
            .steps
            .get(req.step_id)
            .with_context(|| format!("Unknown step `{}` in workflow definition", req.step_id))?
            .clone();
        let was_visited = run
            .history
            .iter()
            .any(|h| h["step"].as_str() == Some(req.step_id))
            || run.step.as_deref() == Some(req.step_id)
            || run.outputs.contains_key(req.step_id);
        ensure!(
            was_visited,
            "Step `{}` has not been visited in this run yet",
            req.step_id
        );

        // Hard-block replay on already-merged delivery or any active MergeBatch referencing the card.
        if let Some(c) = card.as_deref() {
            if matches!(step, WorkflowStep::Deliver { .. }) && c.delivery.is_some() {
                bail!("Cannot replay an already-merged delivery step");
            }
            let in_active_batch = self.db.list::<MergeBatch>()?.into_iter().any(|b| {
                b.active()
                    && b.items
                        .iter()
                        .any(|item| !item.evicted && item.card_id == c.id)
            });
            ensure!(
                !in_active_batch,
                "Cannot replay while Task is in an active merge batch"
            );
        }

        // Direct replay of an external-side-effect step requires explicit confirmation.
        if matches!(
            step,
            WorkflowStep::Notify { .. }
                | WorkflowStep::BotPost { .. }
                | WorkflowStep::BotAsk { .. }
        ) && !req.confirm_side_effects
        {
            return Ok(ReplayOutcome::RequiresConfirmation {
                side_effect_steps: vec![req.step_id.to_owned()],
            });
        }

        // Collect downstream steps and mark previously completed Notify/BotPost steps as skipped
        // when `skip_completed_side_effects` is enabled.
        let downstream = collect_downstream_steps(&run.definition, req.step_id);
        if req.skip_completed_side_effects {
            let mut skipped = Vec::new();
            for ds in &downstream {
                if ds == req.step_id {
                    continue;
                }
                if matches!(
                    run.definition.steps.get(ds),
                    Some(WorkflowStep::Notify { .. } | WorkflowStep::BotPost { .. })
                ) && run
                    .history
                    .iter()
                    .any(|h| h["step"].as_str() == Some(ds.as_str()) && h["event"] == "completed")
                {
                    skipped.push(json!(ds));
                }
            }
            run.inputs["skipped_side_effect_steps"] = Value::Array(skipped);
        } else if let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("skipped_side_effect_steps");
        }

        // Clear outputs for replayed step and downstream steps.
        for ds in &downstream {
            run.outputs.remove(ds);
        }

        // Restore pre-step `$CANBAN_ENV` snapshot when supplied by server-private store.
        if let Some(env_map) = req.restored_env {
            let mut map = serde_json::Map::new();
            for (k, v) in env_map {
                map.insert(k.clone(), json!(v));
            }
            run.inputs["env"] = Value::Object(map);
        }

        // Clear transient wait/gate state and circuit breaker.
        if let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("script_terminal");
            obj.remove("script_started_at");
            obj.remove("parallel_state");
            obj.remove("pending_agent");
            obj.remove("bot_dispatch");
            obj.remove("queued_at");
            obj.remove("queue_pause_reason");
        }
        if let Some(counts) = run
            .inputs
            .get_mut("rework_counts")
            .and_then(Value::as_object_mut)
        {
            counts.remove("circuit_breaker");
        }

        // Atomic Board column re-sync if the replayed step belongs to an earlier stage.
        if let Some(c) = card.as_deref_mut() {
            c.human_gate = None;
            c.attention = None;
            if let Some(target_stage) = req.target_stage.filter(|s| !s.trim().is_empty())
                && c.stage != target_stage
            {
                let from = c.stage.clone();
                c.stage = target_stage.to_owned();
                c.board_order = None;
                canban_kanban::order::place(self.db, c, None)?;
                self.log_card(
                    c,
                    "card.stage_changed",
                    "system",
                    &format!("{from} → {target_stage}"),
                    None,
                    json!({
                        "from": from,
                        "to": target_stage,
                        "entry_id": id(),
                        "origin": "workflow",
                        "reason": "workflow_replay",
                        "workflow_run_id": run.id,
                        "step": req.step_id,
                    }),
                )?;
            }
            c.revision += 1;
            run.input_digest = card_digest(self.db, c);
            self.db.save(c)?;
        }

        let prev_visit = run.visit;
        run.visit = run.visit.saturating_add(1);
        push_history(
            run,
            json!({
                "step": req.step_id,
                "visit": run.visit,
                "from_visit": prev_visit,
                "event": "replayed",
                "at": self.now_ms,
            }),
        );
        run.step = Some(req.step_id.to_owned());
        run.terminal_id = None;
        run.error = None;
        run.state = "running".into();
        run.updated_at = self.now_ms;
        self.record(
            run,
            "workflow.replayed",
            &format!("Replayed {}", req.step_id),
        )?;

        if let Some(c) = card {
            self.drive(c, run)?;
        } else {
            self.drive_cardless(run)?;
        }
        Ok(ReplayOutcome::Replayed)
    }

    /// Resolves a card-bound `waiting_bot_ask` run and immediately drives the card workflow forward.
    pub fn resolve_bot_ask_card(
        &self,
        card: &mut Card,
        run: &mut WorkflowRun,
        choice: &str,
    ) -> Result<()> {
        ensure!(
            run.card_id.as_deref() == Some(card.id.as_str()),
            "resolve_bot_ask_card requires a WorkflowRun bound to card {}",
            card.id
        );
        self.resolve_bot_ask(run, choice)?;
        if run.state == "running" {
            self.drive(card, run)?;
        }
        Ok(())
    }

    /// Handles timeout expiration for an active `waiting_bot_ask` run:
    /// 1. If `default_choice` is set, populates `/outputs/<step_id>/choice` and resumes `next`.
    /// 2. Else if `on_timeout` is set, jumps to `on_timeout`.
    /// 3. Else fails the run cleanly.
    pub fn timeout_bot_ask(&self, run: &mut WorkflowRun) -> Result<()> {
        ensure!(
            run.state == "waiting_bot_ask",
            "Workflow run {} is not waiting for bot.ask (state={})",
            run.id,
            run.state
        );
        let key = run
            .step
            .clone()
            .context("Workflow run is missing active step for bot.ask")?;
        let (default_choice, on_timeout, next) = match run.definition.steps.get(&key) {
            Some(WorkflowStep::BotAsk {
                default_choice,
                on_timeout,
                next,
                ..
            }) => (default_choice.clone(), on_timeout.clone(), next.clone()),
            _ => bail!("Active step `{key}` is not a bot.ask step"),
        };
        if let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("pending_bot_ask");
        }
        if let Some(choice) = default_choice {
            run.outputs.insert(
                key.clone(),
                json!({
                    "choice": choice,
                    "timed_out": true,
                    "resolved_at": self.now_ms,
                }),
            );
            self.record(
                run,
                "workflow.bot_ask_timed_out",
                &format!("BotAsk `{key}` timed out; using default choice `{choice}`"),
            )?;
            self.advance_step(run, next);
            if run.is_cardless() {
                self.drive_cardless(run)?;
            } else {
                self.db.save(run)?;
            }
        } else if let Some(timeout_step) = on_timeout {
            run.outputs.insert(
                key.clone(),
                json!({
                    "choice": Value::Null,
                    "timed_out": true,
                    "resolved_at": self.now_ms,
                }),
            );
            self.record(
                run,
                "workflow.bot_ask_timed_out",
                &format!("BotAsk `{key}` timed out; jumping to `{timeout_step}`"),
            )?;
            self.advance_step(run, Some(timeout_step));
            if run.is_cardless() {
                self.drive_cardless(run)?;
            } else {
                self.db.save(run)?;
            }
        } else {
            run.outputs.insert(
                key.clone(),
                json!({
                    "choice": Value::Null,
                    "timed_out": true,
                    "resolved_at": self.now_ms,
                }),
            );
            let err = format!("BotAsk step `{key}` timed out");
            run.state = "failed".into();
            run.error = Some(err.clone());
            run.updated_at = self.now_ms;
            self.db.save(run)?;
            self.record(run, "workflow.failed", &err)?;
        }
        Ok(())
    }

    /// Handles timeout expiration for a card-bound `waiting_bot_ask` run and drives forward if resumed.
    pub fn timeout_bot_ask_card(&self, card: &mut Card, run: &mut WorkflowRun) -> Result<()> {
        ensure!(
            run.card_id.as_deref() == Some(card.id.as_str()),
            "timeout_bot_ask_card requires a WorkflowRun bound to card {}",
            card.id
        );
        self.timeout_bot_ask(run)?;
        if run.state == "running" {
            self.drive(card, run)?;
        }
        Ok(())
    }

    /// Records successful (or `continue_on_error`) completion of the active `Script` step in a
    /// cardless `WorkflowRun`, merges `$CANBAN_ENV` and `$CANBAN_OUTPUT`, and drives forward.
    pub fn complete_cardless_script(
        &self,
        run: &mut WorkflowRun,
        outcome: ScriptOutcome<'_>,
    ) -> Result<()> {
        ensure!(
            run.card_id.is_none(),
            "complete_cardless_script requires a cardless WorkflowRun"
        );
        let to = self.finish_script_step(run, outcome)?;
        self.advance_step(run, to);
        self.drive_cardless(run)
    }

    /// Records failure of the active `Script` step in a cardless `WorkflowRun`: jumps to `on_failure`
    /// at most once per run when configured, or marks the run `failed` otherwise.
    pub fn fail_cardless_script(
        &self,
        run: &mut WorkflowRun,
        mut failure: ScriptFailure<'_>,
    ) -> Result<()> {
        ensure!(
            run.card_id.is_none(),
            "fail_cardless_script requires a cardless WorkflowRun"
        );
        if self
            .record_script_failure(run, None, &mut failure)?
            .is_some()
        {
            return self.drive_cardless(run);
        }
        run.state = "failed".into();
        run.error = Some(failure.summary.into());
        run.inputs["rework_feedback"] = json!(failure.detail_feedback);
        run.updated_at = self.now_ms;
        self.db.save(run)?;
        self.record(run, "workflow.failed", failure.summary)?;
        Ok(())
    }

    /// Records completion (or non-completed termination) of the active `Agent` step in a cardless
    /// `WorkflowRun` and drives forward when `report_state == "completed"`.
    pub fn complete_cardless_agent(
        &self,
        run: &mut WorkflowRun,
        output: Value,
        report_state: &str,
    ) -> Result<()> {
        ensure!(
            run.card_id.is_none(),
            "complete_cardless_agent requires a cardless WorkflowRun"
        );
        ensure!(
            matches!(run.state.as_str(), "waiting_agent" | "running"),
            "Workflow is not awaiting an Agent step"
        );
        let key = run.step.clone().context("Missing Agent step")?;
        ensure!(
            matches!(
                run.definition.steps.get(&key),
                Some(WorkflowStep::Agent { .. })
            ),
            "Current step is not an Agent step"
        );
        if let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("pending_agent");
            obj.remove("agent_terminal");
        }
        run.outputs.insert(key.clone(), output.clone());
        if report_state != "completed" {
            run.history.push(json!({
                "step": key,
                "visit": run.visit,
                "event": report_state,
                "outputs": output,
                "at": self.now_ms
            }));
            run.state = if report_state == "backlog" {
                "cancelled".into()
            } else {
                report_state.into()
            };
            run.error = output["message"].as_str().map(str::to_owned);
            run.updated_at = self.now_ms;
            self.db.save(run)?;
            return Ok(());
        }
        let to = run.inputs["pending_next"].as_str().map(str::to_owned);
        self.advance_step(run, to);
        self.drive_cardless(run)
    }

    pub fn reconcile(&self) -> Result<()> {
        for mut run in self
            .db
            .list::<WorkflowRun>()?
            .into_iter()
            .filter(|r| r.active())
        {
            if let Some(card_id) = &run.card_id {
                let card: Card = self.db.get(card_id)?;
                if !card.active() {
                    self.stop_card(&card.id, "cancelled")?;
                    continue;
                }
            }
            if let Some(id) = &run.terminal_id
                && let Ok(entry) = self.db.get::<TerminalEntry>(id)
                && let Some(agent) = &entry.agent
            {
                if matches!(run.state.as_str(), "waiting_agent" | "failed")
                    && agent.pending.is_none()
                    && matches!(agent.state.as_str(), "failed" | "unknown" | "needs_report")
                {
                    let next_state = if agent.state == "failed" {
                        "failed"
                    } else {
                        "waiting_agent"
                    };
                    let next_error = Some(format!(
                        "Execution {}: inspect or explicitly retry",
                        agent.state
                    ));
                    let mut changed = run.state != next_state || run.error != next_error;
                    if next_state == "failed"
                        && run.step_is_deliver()
                        && let Some(obj) = run.inputs.as_object_mut()
                    {
                        if obj.remove("queued_at").is_some() {
                            changed = true;
                        }
                        if obj.remove("queue_pause_reason").is_some() {
                            changed = true;
                        }
                    }
                    if changed {
                        run.state = next_state.into();
                        run.error = next_error;
                        self.db.save(&run)?;
                    }
                } else if run.state == "failed"
                    && (agent.state == "queued" || agent.pending.is_some())
                {
                    run.state = "waiting_agent".into();
                    run.error = None;
                    self.db.save(&run)?;
                }
            }
        }
        Ok(())
    }
}

pub fn latest(db: Db<'_>, id: &str) -> Result<WorkflowRevision> {
    db.list::<WorkflowRevision>()?
        .into_iter()
        .filter(|w| w.workflow_id == id)
        .max_by_key(|w| w.revision)
        .context("Workflow not found")
}

pub fn card_digest(db: Db<'_>, card: &Card) -> String {
    let source = card.github_issue().and_then(|r| {
        let key = format!(
            "github.com:{}:{}:{}",
            r.repository_id,
            if card.is_github_pr() { "pr" } else { "issue" },
            r.number
        );
        db.conn
            .query_row(
                "SELECT data FROM source_observations WHERE id=?1",
                [key],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .map(|v| json!([v["title"], v["body"], v["head"]]))
    });
    canban_context::digest(
        &serde_json::to_vec(&json!([card.title, card.body, card.content, source])).unwrap(),
    )
}

pub fn initialize(db: Db<'_>, config: &Config) -> Result<()> {
    let _ = (db, config);
    Ok(())
}

fn build_run_inputs(
    db: Db<'_>,
    card: &Card,
    legacy: bool,
    adopted: bool,
    event_id: Option<&str>,
) -> Value {
    let mut inputs = json!({
        "title": card.title,
        "body": card.body,
        "content": card.content,
        "legacy": legacy,
    });
    if adopted {
        inputs["adopted"] = json!(true);
    }
    if let Some(eid) = event_id
        && let Ok(ev) = db.get::<Event>(eid)
    {
        inputs["trigger_event"] = json!({
            "id": ev.id,
            "kind": ev.kind,
            "actor": ev.actor,
            "message": ev.message,
            "data": ev.data,
        });
    }
    inputs
}

fn build_cardless_inputs(db: Db<'_>, event_id: Option<&str>) -> Value {
    let mut inputs = json!({
        "cardless": true,
    });
    if let Some(eid) = event_id
        && let Ok(ev) = db.get::<Event>(eid)
    {
        inputs["trigger_event"] = json!({
            "id": ev.id,
            "kind": ev.kind,
            "actor": ev.actor,
            "message": ev.message,
            "data": ev.data,
        });
    }
    inputs
}

fn trigger_event_note(inputs: &Value) -> String {
    let Some(ev) = inputs.get("trigger_event").filter(|v| v.is_object()) else {
        return String::new();
    };
    let kind = ev["kind"].as_str().unwrap_or("");
    if !matches!(kind, "github.pr.ci_failed" | "github.pr.ci_succeeded") {
        return String::new();
    }
    let data = &ev["data"];
    let number = data["number"].as_u64().unwrap_or(0);
    let url = data["url"].as_str().unwrap_or("");
    let checks_url = data["checks_url"].as_str().unwrap_or("");
    let sha = data["head_sha"].as_str().unwrap_or("");
    let short_sha: String = sha.chars().take(10).collect();
    let mut lines = vec![format!(
        "Triggered by `{kind}` on PR #{number} ({short_sha}): {}",
        ev["message"].as_str().unwrap_or("")
    )];
    if !url.is_empty() {
        lines.push(format!("- PR: {url}"));
    }
    if !checks_url.is_empty() {
        lines.push(format!("- Checks: {checks_url}"));
    }
    if let Some(failed) = data["failed_checks"].as_array() {
        for item in failed.iter().take(10) {
            let name = item["name"].as_str().unwrap_or("check");
            let conclusion = item["conclusion"].as_str().unwrap_or("failure");
            if let Some(check_url) = item["url"].as_str().filter(|u| !u.is_empty()) {
                lines.push(format!(
                    "- Failed check `{name}` ({conclusion}): {check_url}"
                ));
            } else {
                lines.push(format!("- Failed check `{name}` ({conclusion})"));
            }
        }
    }
    format!("\n\n{}", lines.join("\n"))
}

fn queue_bot_post(run: &mut WorkflowRun, step_id: &str, step: &WorkflowStep, now_ms: u64) {
    let WorkflowStep::BotPost {
        bot,
        message,
        title,
        embed,
        ..
    } = step
    else {
        return;
    };
    let entry = json!({
        "step": step_id,
        "visit": run.visit,
        "bot": bot,
        "title": title,
        "message": message,
        "embed": embed,
        "created_at": now_ms,
    });
    if !run.inputs["pending_bot_posts"].is_array() {
        run.inputs["pending_bot_posts"] = json!([]);
    }
    if let Some(arr) = run.inputs["pending_bot_posts"].as_array_mut() {
        arr.push(entry);
    }
    run.outputs.insert(
        step_id.to_owned(),
        json!({
            "bot": bot,
            "title": title,
            "message": message,
            "embed": embed,
            "posted_at": now_ms,
        }),
    );
}

fn enter_bot_ask(run: &mut WorkflowRun, step_id: &str, step: &WorkflowStep, now_ms: u64) {
    let WorkflowStep::BotAsk {
        bot,
        title,
        message,
        options,
        timeout_seconds,
        on_timeout,
        default_choice,
        next,
    } = step
    else {
        return;
    };
    let expires_at = timeout_seconds.map(|s| now_ms.saturating_add(s.saturating_mul(1000)));
    run.inputs["pending_next"] = json!(next);
    run.inputs["pending_bot_ask"] = json!({
        "step": step_id,
        "visit": run.visit,
        "bot": bot,
        "title": title,
        "message": message,
        "options": options,
        "timeout_seconds": timeout_seconds,
        "expires_at": expires_at,
        "on_timeout": on_timeout,
        "default_choice": default_choice,
        "created_at": now_ms,
    });
    run.state = "waiting_bot_ask".into();
}

#[cfg(test)]
mod cardless_runtime_tests {
    use super::*;
    use canban_storage::Store;

    fn temp_store() -> (Store, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("canban-wf-cardless-{}", id()));
        let store = Store::open(&dir).unwrap();
        (store, dir)
    }

    fn seed_project(store: &mut Store) -> Project {
        let project = Project {
            id: "proj-1".into(),
            name: "Demo".into(),
            directory: "/tmp/demo".into(),
            github: None,
            detected_github: None,
            github_disconnected: false,
            delivery_mode: DeliveryMode::default(),
            agent_overrides: BTreeMap::new(),
            tags: Vec::new(),
            workflow: Workflow::default(),
            target_branch: None,
            autopilot_card_cap: None,
            created_at: now(),
        };
        store.write(|db| db.save(&project)).unwrap();
        project
    }

    #[test]
    fn cardless_run_rejects_card_only_steps_with_clear_error() {
        let (mut store, dir) = temp_store();
        let project = seed_project(&mut store);
        for (name, step) in [
            (
                "card.move",
                WorkflowStep::Move {
                    column: "develop".into(),
                    next: None,
                },
            ),
            (
                "approval",
                WorkflowStep::Approval {
                    title: "Approve".into(),
                    next: None,
                    rework: None,
                },
            ),
            (
                "deliver",
                WorkflowStep::Deliver {
                    bot: None,
                    runtime: None,
                    target_branch: None,
                    strategy: MergeStrategy::Rebase,
                    sync_upstream: true,
                    batch_size: DEFAULT_MERGE_BATCH_SIZE,
                    test_command: None,
                    next: None,
                    rework: None,
                    max_conflict_attempts: DEFAULT_MAX_CONFLICT_ATTEMPTS,
                },
            ),
            (
                "admit",
                WorkflowStep::Admit {
                    agent_slot: true,
                    max_ready: None,
                    next: None,
                },
            ),
        ] {
            let mut entries = BTreeMap::new();
            entries.insert("main".into(), "s1".into());
            let mut steps = BTreeMap::new();
            steps.insert("s1".into(), step);
            let flow = WorkflowDefinition {
                id: format!("wf-{name}"),
                name: "Test".into(),
                scope: WorkflowScope::Project,
                columns: Vec::new(),
                entries,
                steps,
                env: BTreeMap::new(),
                workspace: WorkspaceSettings::default(),
                max_steps: 20,
                max_reworks: None,
            };
            let err = store
                .write(|db| {
                    WorkflowTx::now(db)
                        .start_cardless(&project.id, StartWorkflowSpec::new(flow, 1, "main"))
                })
                .unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains(name) && msg.contains("requires a Card"),
                "unexpected error for {name}: {msg}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
