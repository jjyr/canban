//! Bot Autopilot kernel: per-project autonomous execution state machine,
//! deterministic `event_journal` cursor + trailing-edge debounce coalescing,
//! kernel-enforced circuit breakers, control RPCs, and MCP checkpoint/control helpers.

use crate::acp_runtime::{AutopilotTurnHook, InheritedTurnHooks, SessionTurnRequest};
use crate::bots::{canonical_bot_id, ensure_autopilot_thread};
use crate::{AppServer, events};
use anyhow::{Context, Result, bail, ensure};
use canban_bots::{
    BotScope, ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, EmbedField,
    MAIN_BOT_ID, ResourceRef, RichEmbed, SourceTrust,
};
use canban_storage::Db;
use canban_types::{
    AUTOPILOT_DEFAULT_MAX_WAKEUPS, AUTOPILOT_GOAL_MAX_CHARS, AUTOPILOT_PENDING_SUMMARY_LIMIT,
    AUTOPILOT_SUMMARY_MAX_CHARS, AutopilotPauseReason, AutopilotStatus, Card, Event,
    PendingActionStatus, Project, ProjectAutopilot, TerminalEntry, WorkflowRun,
    autopilot_thread_id, effective_autopilot_card_cap,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const AUTOPILOT_DEBOUNCE_MS: u64 = 3_000;
pub(crate) const AUTOPILOT_MAX_DEBOUNCE_WAIT_MS: u64 = 15_000;
pub(crate) const AUTOPILOT_MAX_CONSECUTIVE_FAILURES: u32 = 3;
pub(crate) const AUTOPILOT_MAX_CONSECUTIVE_IDLE_TURNS: u32 = 2;

const HIGH_SIGNAL_EVENTS: &[&str] = &[
    "review.merged",
    "card.resolved",
    "card.reopened",
    "review.merge_failed",
    "review.merge_conflict",
    "review.batch_test_failed",
    "review.upstream_sync_failed",
    "review.batch_evicted",
    "workflow.failed",
    "workflow.completed",
    "workflow.waiting_for_human",
    "workflow.approved",
    "workflow.circuit_breaker_tripped",
    "workflow.stopped",
    "github.pr_merged",
    "github.pr_delivered",
];

#[derive(Clone, Debug, Default)]
pub(crate) struct ProjectBoardStats {
    pub actionable_count: usize,
    pub active_card_ids: Vec<String>,
    pub waiting_human_count: usize,
}

pub(crate) fn sanitize_single_line(raw: &str, max_chars: usize) -> Option<String> {
    const WORD_BOUNDARY_WINDOW_CHARS: usize = 24;

    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || max_chars == 0 {
        return None;
    }
    if collapsed.chars().count() <= max_chars {
        return Some(collapsed);
    }
    if max_chars == 1 {
        return Some("…".to_owned());
    }

    let body_budget = max_chars - 1;
    let cut_byte = collapsed
        .char_indices()
        .nth(body_budget)
        .map_or(collapsed.len(), |(idx, _)| idx);
    let prefix = &collapsed[..cut_byte];
    let next_is_boundary = collapsed[cut_byte..].starts_with(' ');

    let truncated = if next_is_boundary || prefix.ends_with(' ') {
        prefix.trim_end()
    } else if let Some(last_space) = prefix.rfind(' ')
        && last_space > 0
        && prefix[last_space..].chars().count() <= WORD_BOUNDARY_WINDOW_CHARS
    {
        prefix[..last_space].trim_end()
    } else {
        prefix
    };

    let mut out = String::with_capacity(truncated.len() + '…'.len_utf8());
    out.push_str(truncated);
    out.push('…');
    Some(out)
}

fn is_high_signal_event(kind: &str) -> bool {
    if kind == "card.updated" || kind.starts_with("autopilot.") {
        return false;
    }
    HIGH_SIGNAL_EVENTS.contains(&kind)
}

fn is_shipped_event(kind: &str) -> bool {
    matches!(
        kind,
        "review.merged" | "card.resolved" | "github.pr_merged" | "github.pr_delivered"
    )
}

fn is_failure_event(kind: &str) -> bool {
    matches!(
        kind,
        "review.merge_failed"
            | "review.merge_conflict"
            | "review.batch_test_failed"
            | "review.batch_evicted"
            | "workflow.failed"
            | "workflow.circuit_breaker_tripped"
    )
}

pub(crate) fn project_board_stats(
    db: Db<'_>,
    project_id: &str,
    active_card_threads: &BTreeSet<String>,
) -> Result<ProjectBoardStats> {
    let cards: Vec<Card> = db
        .list::<Card>()?
        .into_iter()
        .filter(|c| c.project_id == project_id && c.removed_at.is_none() && c.archived_at.is_none())
        .collect();
    let card_ids: BTreeSet<&str> = cards.iter().map(|c| c.id.as_str()).collect();

    let mut actionable_count = 0usize;
    let mut active_set = BTreeSet::new();
    let mut waiting_human_set = BTreeSet::new();

    for card in &cards {
        if card.resolved_at().is_none() && card.stage != "done" {
            actionable_count += 1;
        }
        if active_card_threads.contains(&format!("thread:card:{}", card.id)) {
            active_set.insert(card.id.clone());
        }
    }

    for run in db.list::<WorkflowRun>()? {
        if run.project_id != project_id || !run.active() || run.state == "failed" {
            continue;
        }
        if let Some(cid) = run.card_id.as_deref()
            && card_ids.contains(cid)
        {
            if run.state == "waiting_human" {
                waiting_human_set.insert(cid.to_owned());
            } else {
                active_set.insert(cid.to_owned());
            }
        }
    }

    for term in db.list::<TerminalEntry>()? {
        if let Some(cid) = term.origin_card_id.as_deref()
            && card_ids.contains(cid)
            && term
                .runtime
                .as_ref()
                .is_some_and(|rt| rt.state == "running")
        {
            active_set.insert(cid.to_owned());
        }
    }

    for action in db.list_pending_actions(Some(PendingActionStatus::Open), 200)? {
        if action.scope_id.as_deref() == Some(project_id)
            && let Some(cid) = action.thread_id.strip_prefix("thread:card:")
            && card_ids.contains(cid)
        {
            waiting_human_set.insert(cid.to_owned());
        }
    }

    // Cards actively running are not blocked waiting for human.
    for cid in &active_set {
        waiting_human_set.remove(cid);
    }

    Ok(ProjectBoardStats {
        actionable_count,
        active_card_ids: active_set.into_iter().collect(),
        waiting_human_count: waiting_human_set.len(),
    })
}

/// Pure kernel circuit-breaker evaluation (shared by `pump_autopilots` and `AutopilotTurnHook`).
pub(crate) fn evaluate_circuit_breakers(
    ap: &ProjectAutopilot,
    stats: &ProjectBoardStats,
) -> Option<(AutopilotPauseReason, String)> {
    if stats.actionable_count == 0 && stats.active_card_ids.is_empty() {
        if ap.shipped_count > 0 {
            return Some((
                AutopilotPauseReason::GoalComplete,
                format!("Completed {} task(s); queue is empty", ap.shipped_count),
            ));
        }
        return Some((
            AutopilotPauseReason::QueueEmpty,
            "No actionable cards remaining".to_owned(),
        ));
    }
    if let Some(cap) = ap.card_cap
        && ap.shipped_count >= cap
    {
        return Some((
            AutopilotPauseReason::CardCapReached,
            format!("Reached task limit ({}/{})", ap.shipped_count, cap),
        ));
    }
    if ap.wakeup_count >= ap.max_wakeups {
        return Some((
            AutopilotPauseReason::MaxWakeupsReached,
            format!(
                "Reached cycle limit ({}/{})",
                ap.wakeup_count, ap.max_wakeups
            ),
        ));
    }
    if ap.consecutive_failures >= AUTOPILOT_MAX_CONSECUTIVE_FAILURES {
        return Some((
            AutopilotPauseReason::ConsecutiveFailures,
            format!(
                "Paused after {} consecutive failures",
                ap.consecutive_failures
            ),
        ));
    }
    if ap.consecutive_idle_turns >= AUTOPILOT_MAX_CONSECUTIVE_IDLE_TURNS
        && stats.active_card_ids.is_empty()
    {
        return Some((
            AutopilotPauseReason::IdleNoProgress,
            "Paused after consecutive idle cycles with no active tasks".to_owned(),
        ));
    }
    if stats.active_card_ids.is_empty()
        && stats.waiting_human_count > 0
        && stats.waiting_human_count >= stats.actionable_count
    {
        return Some((
            AutopilotPauseReason::WaitingForHuman,
            format!(
                "{} task(s) waiting for human approval",
                stats.waiting_human_count
            ),
        ));
    }
    None
}

pub(crate) fn build_autopilot_rich_embed(project_name: &str, ap: &ProjectAutopilot) -> RichEmbed {
    let cap_text = match ap.card_cap {
        Some(cap) => format!("{}/{cap}", ap.shipped_count),
        None => format!("{} shipped", ap.shipped_count),
    };
    let subtitle = match ap.status {
        AutopilotStatus::Paused => ap
            .pause_summary
            .clone()
            .or_else(|| ap.pause_reason.map(|r| r.label().to_owned())),
        AutopilotStatus::Running | AutopilotStatus::Draining => ap.goal.clone(),
        AutopilotStatus::Off => None,
    };
    let mut fields = vec![EmbedField {
        label: "Progress".to_owned(),
        value: cap_text,
    }];
    if !ap.active_card_ids.is_empty() {
        fields.push(EmbedField {
            label: "Active".to_owned(),
            value: format!("{}", ap.active_card_ids.len()),
        });
    }
    if let Some(reason) = ap.pause_reason {
        fields.push(EmbedField {
            label: "Reason".to_owned(),
            value: reason.label().to_owned(),
        });
    }
    RichEmbed {
        kind: "autopilot".to_owned(),
        title: format!("Autopilot · {project_name}"),
        subtitle,
        status: Some(ap.status.as_str().to_owned()),
        resource_ref: Some(ResourceRef::new(
            "autopilot",
            ap.project_id.clone(),
            Some(ap.project_id.clone()),
        )),
        fields,
        payload: json!({
            "project_id": ap.project_id,
            "thread_id": ap.thread_id,
            "status": ap.status.as_str(),
            "goal": ap.goal,
            "shipped_count": ap.shipped_count,
            "card_cap": ap.card_cap,
            "active_count": ap.active_card_ids.len(),
            "pause_reason": ap.pause_reason,
            "pause_summary": ap.pause_summary,
        }),
    }
}

/// Startup reconciliation called inside `reconcile_startup_db`.
/// - `Paused` and `Off` are never auto-woken.
/// - `Draining` with 0 active card runs settles cleanly to `Off`.
/// - `Running` retains its persisted `event_cursor` and never spawns duplicate runs.
pub(crate) fn reconcile_startup_autopilots(db: Db<'_>, now_ms: u64) -> Result<usize> {
    let empty_threads = BTreeSet::new();
    let mut reconciled = 0usize;
    for mut ap in db.list_project_autopilots()? {
        match ap.status {
            AutopilotStatus::Off | AutopilotStatus::Paused => {
                if ap.pending_wakeup_at.is_some() || ap.pending_first_event_at.is_some() {
                    ap.pending_wakeup_at = None;
                    ap.pending_first_event_at = None;
                    ap.pending_event_summary.clear();
                    ap.updated_at = now_ms;
                    db.upsert_project_autopilot(&ap)?;
                    reconciled += 1;
                }
            }
            AutopilotStatus::Draining => {
                let stats = project_board_stats(db, &ap.project_id, &empty_threads)?;
                ap.active_card_ids = stats.active_card_ids;
                ap.pending_wakeup_at = None;
                ap.pending_first_event_at = None;
                ap.pending_event_summary.clear();
                if ap.active_card_ids.is_empty() {
                    ap.status = AutopilotStatus::Off;
                    ap.revision += 1;
                }
                ap.updated_at = now_ms;
                db.upsert_project_autopilot(&ap)?;
                reconciled += 1;
            }
            AutopilotStatus::Running => {
                let stats = project_board_stats(db, &ap.project_id, &empty_threads)?;
                ap.active_card_ids = stats.active_card_ids;
                ap.updated_at = now_ms;
                db.upsert_project_autopilot(&ap)?;
            }
        }
    }
    Ok(reconciled)
}

/// Auto-pauses any active autopilot bound to a bot that was disabled or deleted.
pub(crate) fn pause_autopilots_for_unavailable_bot(
    db: Db<'_>,
    bot_id: &str,
    now_ms: u64,
) -> Result<usize> {
    let mut paused = 0usize;
    for mut ap in db.list_project_autopilots()? {
        if ap.bot_id == bot_id && ap.status.is_active() {
            ap.status = AutopilotStatus::Paused;
            ap.pause_reason = Some(AutopilotPauseReason::BotUnavailable);
            ap.pause_summary = Some(format!("Bound bot '{bot_id}' is unavailable"));
            ap.pause_acknowledged = false;
            ap.pending_wakeup_at = None;
            ap.pending_first_event_at = None;
            ap.pending_event_summary.clear();
            ap.revision += 1;
            ap.updated_at = now_ms;
            db.upsert_project_autopilot(&ap)?;
            paused += 1;
        }
    }
    Ok(paused)
}

fn validate_autopilot_bot(db: Db<'_>, bot_id: &str) -> Result<String> {
    let canonical = canonical_bot_id(bot_id).to_owned();
    let bot = db
        .get_bot(&canonical)?
        .with_context(|| format!("Bot '{canonical}' not found"))?;
    ensure!(
        bot.scope != BotScope::Project,
        "Project-scoped bots are retired; bind Autopilot to a Global or Specialist bot"
    );
    ensure!(bot.enabled, "Bot '{canonical}' is disabled");
    Ok(bot.id)
}

fn event_project_id(
    db: Db<'_>,
    ev: &Event,
    card_project_cache: &mut BTreeMap<String, Option<String>>,
) -> Option<String> {
    if let Some(pid) = ev.data.get("project_id").and_then(Value::as_str)
        && !pid.is_empty()
    {
        return Some(pid.to_owned());
    }
    let cid = ev.card_id.as_str();
    if cid.is_empty() {
        return None;
    }
    if let Some(cached) = card_project_cache.get(cid) {
        return cached.clone();
    }
    let resolved = db.get::<Card>(cid).ok().map(|c| c.project_id);
    card_project_cache.insert(cid.to_owned(), resolved.clone());
    resolved
}

fn format_event_summary_line(ev: &Event) -> String {
    let base = if ev.card_id.is_empty() {
        format!("{}: {}", ev.kind, ev.message)
    } else {
        format!("{} ({}): {}", ev.kind, ev.card_id, ev.message)
    };
    sanitize_single_line(&base, AUTOPILOT_SUMMARY_MAX_CHARS).unwrap_or_else(|| ev.kind.clone())
}

fn build_wakeup_prompt(
    ap: &ProjectAutopilot,
    project_name: &str,
    stats: &ProjectBoardStats,
    events: &[String],
) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "[Autopilot Cycle {}/{} · Project: {} ({})]",
        ap.wakeup_count, ap.max_wakeups, project_name, ap.project_id
    ));
    if let Some(goal) = ap.goal.as_deref() {
        lines.push(format!("Goal: {goal}"));
    }
    let cap_str = match ap.card_cap {
        Some(cap) => format!("{}/{} shipped", ap.shipped_count, cap),
        None => format!("{} shipped (unlimited)", ap.shipped_count),
    };
    lines.push(format!(
        "Board: {} actionable, {} active, {} waiting approval | Progress: {}",
        stats.actionable_count,
        stats.active_card_ids.len(),
        stats.waiting_human_count,
        cap_str
    ));
    if !events.is_empty() {
        lines.push("Recent events:".to_owned());
        for line in events {
            lines.push(format!("- {line}"));
        }
    }
    lines.push(
        "Advance the project queue using Canban tools. Call `canban_autopilot_checkpoint` with `action: \"wait\"` if active tasks are running or `action: \"pause\"` when done or blocked."
            .to_owned(),
    );
    lines.join("\n")
}

struct DueAutopilotWakeup {
    project_id: String,
    bot_id: String,
    thread_id: String,
    prompt_text: String,
    trigger_message_id: String,
    active_cards_before: Vec<String>,
}

impl AppServer {
    pub(super) fn autopilot_call(&self, method: &str, p: Value) -> Result<Value> {
        match method {
            "autopilot.status" => self.autopilot_status_rpc(p),
            "autopilot.start" => self.autopilot_start_rpc(p),
            "autopilot.pause" => self.autopilot_pause_rpc(p),
            "autopilot.drain" => self.autopilot_drain_rpc(p),
            "autopilot.resume" => self.autopilot_resume_rpc(p),
            "autopilot.stop" => self.autopilot_stop_rpc(p),
            "autopilot.update" => self.autopilot_update_rpc(p),
            _ => bail!("Unknown autopilot method '{method}'"),
        }
    }

    fn autopilot_status_rpc(&self, p: Value) -> Result<Value> {
        let store = self.store.lock().unwrap();
        let db = store.db();
        if let Some(raw_pid) = p.get("project_id").and_then(Value::as_str) {
            let pid = super::resolve_project_id(db, raw_pid)?;
            let ap = db.get_project_autopilot(&pid)?;
            Ok(json!({ "autopilot": ap }))
        } else {
            let all = db.list_project_autopilots()?;
            Ok(json!({ "autopilots": all }))
        }
    }

    fn check_expected_revision(p: &Value, current: u64) -> Result<()> {
        if let Some(expected) = p.get("expected_revision").and_then(Value::as_u64) {
            ensure!(
                current == expected,
                "Autopilot revision conflict (expected {expected}, actual {current})"
            );
        }
        Ok(())
    }

    fn autopilot_start_rpc(&self, p: Value) -> Result<Value> {
        let now_ms = self.now_ms();
        let global_cap = self.config().scheduler.autopilot_card_cap;
        let run_cap_override = p.get("card_cap").and_then(Value::as_u64).map(|v| v as u32);
        let requested_bot = p
            .get("bot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let goal = p
            .get("goal")
            .and_then(Value::as_str)
            .and_then(|s| sanitize_single_line(s, AUTOPILOT_GOAL_MAX_CHARS));
        let max_wakeups = p
            .get("max_wakeups")
            .and_then(Value::as_u64)
            .map(|v| (v as u32).max(1));

        let ap = self.store.lock().unwrap().write(|db| {
            let raw_pid = p
                .get("project_id")
                .and_then(Value::as_str)
                .context("project_id is required")?;
            let pid = super::resolve_project_id(db, raw_pid)?;
            let project: Project = db.get(&pid)?;
            let existing = db.get_project_autopilot(&pid)?;
            let cur_rev = existing.as_ref().map_or(0, |a| a.revision);
            Self::check_expected_revision(&p, cur_rev)?;

            let bot_id_raw = requested_bot
                .or_else(|| existing.as_ref().map(|a| a.bot_id.as_str()))
                .unwrap_or(MAIN_BOT_ID);
            let bot_id = validate_autopilot_bot(db, bot_id_raw)?;
            let thread_id = autopilot_thread_id(&pid);
            let _ = ensure_autopilot_thread(db, &pid, &bot_id, now_ms)?;

            let effective_cap = effective_autopilot_card_cap(
                global_cap,
                project.autopilot_card_cap,
                run_cap_override,
            );
            let highwater = events::highwater(db)?;
            let stats = project_board_stats(db, &pid, &BTreeSet::new())?;

            let next = ProjectAutopilot {
                project_id: pid.clone(),
                bot_id,
                thread_id,
                status: AutopilotStatus::Running,
                goal,
                card_cap: effective_cap,
                max_wakeups: max_wakeups.unwrap_or(AUTOPILOT_DEFAULT_MAX_WAKEUPS),
                shipped_count: 0,
                wakeup_count: 0,
                consecutive_failures: 0,
                consecutive_idle_turns: 0,
                active_card_ids: stats.active_card_ids,
                pause_reason: None,
                pause_summary: None,
                pause_acknowledged: false,
                event_cursor: highwater,
                pending_wakeup_at: Some(now_ms),
                pending_first_event_at: Some(now_ms),
                pending_event_summary: vec!["Autopilot started".to_owned()],
                revision: cur_rev + 1,
                started_at: Some(now_ms),
                updated_at: now_ms,
            };
            db.upsert_project_autopilot(&next)?;
            Ok(next)
        })?;
        self.emit("autopilot", None);
        self.emit("chat", None);
        self.wake_runtime();
        Ok(json!({ "autopilot": ap, "revision": ap.revision }))
    }

    fn autopilot_pause_rpc(&self, p: Value) -> Result<Value> {
        let now_ms = self.now_ms();
        let summary = p
            .get("summary")
            .and_then(Value::as_str)
            .and_then(|s| sanitize_single_line(s, AUTOPILOT_SUMMARY_MAX_CHARS));
        let ap = self.store.lock().unwrap().write(|db| {
            let raw_pid = p
                .get("project_id")
                .and_then(Value::as_str)
                .context("project_id is required")?;
            let pid = super::resolve_project_id(db, raw_pid)?;
            let mut ap = db
                .get_project_autopilot(&pid)?
                .context("Autopilot not configured for project")?;
            Self::check_expected_revision(&p, ap.revision)?;
            ap.status = AutopilotStatus::Paused;
            ap.pause_reason = Some(AutopilotPauseReason::UserPaused);
            ap.pause_summary = summary.or_else(|| Some("Paused by user".to_owned()));
            ap.pause_acknowledged = false;
            ap.pending_wakeup_at = None;
            ap.pending_first_event_at = None;
            ap.pending_event_summary.clear();
            ap.revision += 1;
            ap.updated_at = now_ms;
            db.upsert_project_autopilot(&ap)?;
            Ok(ap)
        })?;
        self.emit("autopilot", None);
        Ok(json!({ "autopilot": ap, "revision": ap.revision }))
    }

    fn autopilot_drain_rpc(&self, p: Value) -> Result<Value> {
        let now_ms = self.now_ms();
        let active_threads = self.acp_runtime.active_thread_ids();
        let ap = self.store.lock().unwrap().write(|db| {
            let raw_pid = p
                .get("project_id")
                .and_then(Value::as_str)
                .context("project_id is required")?;
            let pid = super::resolve_project_id(db, raw_pid)?;
            let mut ap = db
                .get_project_autopilot(&pid)?
                .context("Autopilot not configured for project")?;
            Self::check_expected_revision(&p, ap.revision)?;
            let stats = project_board_stats(db, &pid, &active_threads)?;
            ap.active_card_ids = stats.active_card_ids;
            ap.pending_wakeup_at = None;
            ap.pending_first_event_at = None;
            ap.pending_event_summary.clear();
            if ap.active_card_ids.is_empty() && !active_threads.contains(&ap.thread_id) {
                ap.status = AutopilotStatus::Off;
            } else {
                ap.status = AutopilotStatus::Draining;
            }
            ap.revision += 1;
            ap.updated_at = now_ms;
            db.upsert_project_autopilot(&ap)?;
            Ok(ap)
        })?;
        self.emit("autopilot", None);
        Ok(json!({ "autopilot": ap, "revision": ap.revision }))
    }

    fn autopilot_resume_rpc(&self, p: Value) -> Result<Value> {
        let now_ms = self.now_ms();
        let ap = self.store.lock().unwrap().write(|db| {
            let raw_pid = p
                .get("project_id")
                .and_then(Value::as_str)
                .context("project_id is required")?;
            let pid = super::resolve_project_id(db, raw_pid)?;
            let mut ap = db
                .get_project_autopilot(&pid)?
                .context("Autopilot not configured for project")?;
            Self::check_expected_revision(&p, ap.revision)?;
            let bot_id = validate_autopilot_bot(db, &ap.bot_id)?;
            ap.bot_id = bot_id;
            let _ = ensure_autopilot_thread(db, &pid, &ap.bot_id, now_ms)?;
            ap.status = AutopilotStatus::Running;
            ap.consecutive_failures = 0;
            ap.consecutive_idle_turns = 0;
            ap.pause_reason = None;
            ap.pause_summary = None;
            ap.pause_acknowledged = false;
            ap.event_cursor = events::highwater(db)?;
            ap.pending_wakeup_at = Some(now_ms);
            ap.pending_first_event_at = Some(now_ms);
            ap.pending_event_summary = vec!["Autopilot resumed".to_owned()];
            ap.revision += 1;
            ap.updated_at = now_ms;
            db.upsert_project_autopilot(&ap)?;
            Ok(ap)
        })?;
        self.emit("autopilot", None);
        self.wake_runtime();
        Ok(json!({ "autopilot": ap, "revision": ap.revision }))
    }

    fn autopilot_stop_rpc(&self, p: Value) -> Result<Value> {
        let now_ms = self.now_ms();
        let ap = self.store.lock().unwrap().write(|db| {
            let raw_pid = p
                .get("project_id")
                .and_then(Value::as_str)
                .context("project_id is required")?;
            let pid = super::resolve_project_id(db, raw_pid)?;
            let mut ap = db
                .get_project_autopilot(&pid)?
                .context("Autopilot not configured for project")?;
            Self::check_expected_revision(&p, ap.revision)?;
            ap.status = AutopilotStatus::Off;
            ap.pause_reason = None;
            ap.pause_summary = None;
            ap.pause_acknowledged = true;
            ap.pending_wakeup_at = None;
            ap.pending_first_event_at = None;
            ap.pending_event_summary.clear();
            ap.revision += 1;
            ap.updated_at = now_ms;
            db.upsert_project_autopilot(&ap)?;
            Ok(ap)
        })?;
        self.emit("autopilot", None);
        Ok(json!({ "autopilot": ap, "revision": ap.revision }))
    }

    fn autopilot_update_rpc(&self, p: Value) -> Result<Value> {
        let now_ms = self.now_ms();
        let global_cap = self.config().scheduler.autopilot_card_cap;
        let ap = self.store.lock().unwrap().write(|db| {
            let raw_pid = p
                .get("project_id")
                .and_then(Value::as_str)
                .context("project_id is required")?;
            let pid = super::resolve_project_id(db, raw_pid)?;
            let project: Project = db.get(&pid)?;
            let mut ap = db
                .get_project_autopilot(&pid)?
                .context("Autopilot not configured for project")?;
            Self::check_expected_revision(&p, ap.revision)?;

            if let Some(raw_bot) = p.get("bot_id").and_then(Value::as_str) {
                let bot_id = validate_autopilot_bot(db, raw_bot)?;
                ap.bot_id = bot_id.clone();
                let _ = ensure_autopilot_thread(db, &pid, &bot_id, now_ms)?;
            }
            if let Some(goal_val) = p.get("goal") {
                ap.goal = goal_val
                    .as_str()
                    .and_then(|s| sanitize_single_line(s, AUTOPILOT_GOAL_MAX_CHARS));
            }
            if let Some(cap_val) = p.get("card_cap") {
                if cap_val.is_null() {
                    ap.card_cap =
                        effective_autopilot_card_cap(global_cap, project.autopilot_card_cap, None);
                } else if let Some(n) = cap_val.as_u64() {
                    ap.card_cap = effective_autopilot_card_cap(
                        global_cap,
                        project.autopilot_card_cap,
                        Some(n as u32),
                    );
                }
            }
            if let Some(mw) = p.get("max_wakeups").and_then(Value::as_u64) {
                ap.max_wakeups = (mw as u32).max(1);
            }
            if let Some(ack) = p.get("pause_acknowledged").and_then(Value::as_bool) {
                ap.pause_acknowledged = ack;
            }
            ap.revision += 1;
            ap.updated_at = now_ms;
            db.upsert_project_autopilot(&ap)?;
            Ok(ap)
        })?;
        self.emit("autopilot", None);
        Ok(json!({ "autopilot": ap, "revision": ap.revision }))
    }

    /// MCP `canban_autopilot_checkpoint`: validates real running tasks before allowing `"wait"`.
    pub(super) fn autopilot_checkpoint_rpc(&self, p: Value) -> Result<Value> {
        let now_ms = self.now_ms();
        let action = p
            .get("action")
            .and_then(Value::as_str)
            .context("action ('wait' | 'pause') is required")?;
        ensure!(
            matches!(action, "wait" | "pause"),
            "action must be 'wait' or 'pause'"
        );
        let summary = p
            .get("summary")
            .and_then(Value::as_str)
            .and_then(|s| sanitize_single_line(s, AUTOPILOT_SUMMARY_MAX_CHARS));
        let reason_str = p.get("reason").and_then(Value::as_str);
        let active_threads = self.acp_runtime.active_thread_ids();

        let (ap, rejected_wait) = self.store.lock().unwrap().write(|db| {
            let raw_pid = p
                .get("project_id")
                .and_then(Value::as_str)
                .context("project_id is required")?;
            let pid = super::resolve_project_id(db, raw_pid)?;
            let mut ap = db
                .get_project_autopilot(&pid)?
                .context("Autopilot not configured for project")?;
            let stats = project_board_stats(db, &pid, &active_threads)?;
            ap.active_card_ids = stats.active_card_ids.clone();

            let mut rejected_wait = false;
            if action == "wait" {
                if stats.active_card_ids.is_empty() {
                    // Kernel rejects fake liveness when zero tasks are actually running.
                    rejected_wait = true;
                    ap.status = AutopilotStatus::Paused;
                    ap.pause_reason = Some(AutopilotPauseReason::IdleNoProgress);
                    ap.pause_summary = Some(
                        summary.unwrap_or_else(|| "No active tasks running; paused".to_owned()),
                    );
                    ap.pause_acknowledged = false;
                    ap.pending_wakeup_at = None;
                    ap.pending_first_event_at = None;
                    ap.pending_event_summary.clear();
                } else {
                    ap.consecutive_idle_turns = 0;
                }
            } else {
                let pause_reason = match reason_str {
                    Some("goal_complete") => AutopilotPauseReason::GoalComplete,
                    Some("waiting_for_human") => AutopilotPauseReason::WaitingForHuman,
                    Some("queue_empty") => AutopilotPauseReason::QueueEmpty,
                    _ => AutopilotPauseReason::AgentRequested,
                };
                ap.status = AutopilotStatus::Paused;
                ap.pause_reason = Some(pause_reason);
                ap.pause_summary = summary.or_else(|| Some(pause_reason.label().to_owned()));
                ap.pause_acknowledged = false;
                ap.pending_wakeup_at = None;
                ap.pending_first_event_at = None;
                ap.pending_event_summary.clear();
            }
            ap.revision += 1;
            ap.updated_at = now_ms;
            db.upsert_project_autopilot(&ap)?;
            Ok((ap, rejected_wait))
        })?;
        self.emit("autopilot", None);
        Ok(json!({
            "autopilot": ap,
            "revision": ap.revision,
            "wait_rejected_no_active_tasks": rejected_wait,
        }))
    }

    /// Called when a human sends or steers a message in `thread:autopilot:<project_id>`.
    /// Absorbs buffered pending events; NEVER auto-transitions `Paused` or `Off` to `Running`.
    pub(crate) fn on_autopilot_thread_human_message(&self, thread_id: &str) {
        let Some(project_id) = thread_id.strip_prefix(canban_types::AUTOPILOT_THREAD_PREFIX) else {
            return;
        };
        let now_ms = self.now_ms();
        let changed = self
            .store
            .lock()
            .unwrap()
            .write(|db| {
                let Some(mut ap) = db.get_project_autopilot(project_id)? else {
                    return Ok(false);
                };
                if ap.pending_wakeup_at.is_none() && ap.pending_event_summary.is_empty() {
                    return Ok(false);
                }
                ap.pending_wakeup_at = None;
                ap.pending_first_event_at = None;
                ap.pending_event_summary.clear();
                ap.event_cursor = events::highwater(db)?;
                ap.revision += 1;
                ap.updated_at = now_ms;
                db.upsert_project_autopilot(&ap)?;
                Ok(true)
            })
            .unwrap_or(false);
        if changed {
            self.emit("autopilot", None);
        }
    }

    /// Post-turn hook executed when an Autopilot Bot turn completes or fails.
    pub(crate) fn apply_autopilot_turn_outcome(
        &self,
        hook: &AutopilotTurnHook,
        status: ChatMessageStatus,
        error: Option<String>,
    ) {
        let now_ms = self.now_ms();
        let active_threads = self.acp_runtime.active_thread_ids();
        let changed = self
            .store
            .lock()
            .unwrap()
            .write(|db| {
                let Some(mut ap) = db.get_project_autopilot(&hook.project_id)? else {
                    return Ok(false);
                };
                let stats = project_board_stats(db, &hook.project_id, &active_threads)?;
                ap.active_card_ids = stats.active_card_ids.clone();

                if ap.status == AutopilotStatus::Draining {
                    if stats.active_card_ids.is_empty() {
                        ap.status = AutopilotStatus::Off;
                    }
                    ap.revision += 1;
                    ap.updated_at = now_ms;
                    db.upsert_project_autopilot(&ap)?;
                    return Ok(true);
                }

                if ap.status != AutopilotStatus::Running {
                    ap.updated_at = now_ms;
                    db.upsert_project_autopilot(&ap)?;
                    return Ok(false);
                }

                if status == ChatMessageStatus::Interrupted {
                    ap.updated_at = now_ms;
                    db.upsert_project_autopilot(&ap)?;
                    return Ok(false);
                }

                if status == ChatMessageStatus::Failed {
                    ap.consecutive_failures += 1;
                    if ap.consecutive_failures >= AUTOPILOT_MAX_CONSECUTIVE_FAILURES {
                        ap.status = AutopilotStatus::Paused;
                        ap.pause_reason = Some(AutopilotPauseReason::ConsecutiveFailures);
                        ap.pause_summary = error
                            .as_deref()
                            .and_then(|s| sanitize_single_line(s, AUTOPILOT_SUMMARY_MAX_CHARS))
                            .or_else(|| {
                                Some(format!(
                                    "Paused after {} consecutive failures",
                                    ap.consecutive_failures
                                ))
                            });
                        ap.pause_acknowledged = false;
                        ap.pending_wakeup_at = None;
                        ap.pending_first_event_at = None;
                        ap.pending_event_summary.clear();
                    }
                } else {
                    let before_set: BTreeSet<&str> = hook
                        .active_cards_before
                        .iter()
                        .map(String::as_str)
                        .collect();
                    let dispatched_new = stats
                        .active_card_ids
                        .iter()
                        .any(|cid| !before_set.contains(cid.as_str()));
                    if !dispatched_new && stats.active_card_ids.is_empty() {
                        ap.consecutive_idle_turns += 1;
                    } else {
                        ap.consecutive_idle_turns = 0;
                    }
                    if let Some((reason, summary)) = evaluate_circuit_breakers(&ap, &stats) {
                        ap.status = AutopilotStatus::Paused;
                        ap.pause_reason = Some(reason);
                        ap.pause_summary = Some(summary);
                        ap.pause_acknowledged = false;
                        ap.pending_wakeup_at = None;
                        ap.pending_first_event_at = None;
                        ap.pending_event_summary.clear();
                    }
                }
                ap.revision += 1;
                ap.updated_at = now_ms;
                db.upsert_project_autopilot(&ap)?;
                Ok(true)
            })
            .unwrap_or(false);
        if changed {
            self.emit("autopilot", None);
        }
    }

    /// Deterministic event-driven pump invoked from `AppServer::tick()`.
    pub(super) fn pump_autopilots(&self) -> Result<()> {
        let now_ms = self.now_ms();
        let active_threads = self.acp_runtime.active_thread_ids();
        let mut due_wakeups = Vec::new();
        let mut state_changed = false;
        let mut chat_deltas: Vec<(String, ChatMessage)> = Vec::new();

        self.store.lock().unwrap().write(|db| {
            let autopilots = db.list_project_autopilots()?;
            let min_cursor = autopilots
                .iter()
                .filter(|ap| ap.status.is_active())
                .map(|ap| ap.event_cursor)
                .min();
            let Some(min_cursor) = min_cursor else {
                return Ok(());
            };

            let journal_rows = events::page(db, min_cursor, 200)?;
            let mut card_project_cache = BTreeMap::new();

            for mut ap in autopilots {
                if !ap.status.is_active() {
                    continue;
                }
                let Ok(project) = db.get::<Project>(&ap.project_id) else {
                    continue;
                };
                let mut cursor_dirty = false;
                let mut visible_dirty = false;

                // 1. Advance `event_cursor` and coalesce high-signal events.
                for row in &journal_rows {
                    if row.offset <= ap.event_cursor {
                        continue;
                    }
                    ap.event_cursor = row.offset;
                    cursor_dirty = true;
                    if !is_high_signal_event(&row.event.kind) {
                        continue;
                    }
                    let Some(ev_pid) = event_project_id(db, &row.event, &mut card_project_cache)
                    else {
                        continue;
                    };
                    if ev_pid != ap.project_id {
                        continue;
                    }
                    visible_dirty = true;
                    if is_shipped_event(&row.event.kind) {
                        ap.shipped_count += 1;
                        ap.consecutive_failures = 0;
                    } else if is_failure_event(&row.event.kind) {
                        ap.consecutive_failures += 1;
                    }
                    if ap.status == AutopilotStatus::Running {
                        let first = ap.pending_first_event_at.unwrap_or(now_ms);
                        ap.pending_first_event_at = Some(first);
                        let deadline = (now_ms.saturating_add(AUTOPILOT_DEBOUNCE_MS))
                            .min(first.saturating_add(AUTOPILOT_MAX_DEBOUNCE_WAIT_MS));
                        ap.pending_wakeup_at = Some(deadline);
                        if ap.pending_event_summary.len() < AUTOPILOT_PENDING_SUMMARY_LIMIT {
                            ap.pending_event_summary
                                .push(format_event_summary_line(&row.event));
                        }
                    }
                }

                // 2. Refresh live active cards for board stats.
                let stats = project_board_stats(db, &ap.project_id, &active_threads)?;
                if ap.active_card_ids != stats.active_card_ids {
                    ap.active_card_ids = stats.active_card_ids.clone();
                    visible_dirty = true;
                }

                // 3. Draining settles cleanly to Off once no cards or autopilot turn remain.
                if ap.status == AutopilotStatus::Draining {
                    if stats.active_card_ids.is_empty() && !active_threads.contains(&ap.thread_id) {
                        ap.status = AutopilotStatus::Off;
                        ap.pending_wakeup_at = None;
                        ap.pending_first_event_at = None;
                        ap.pending_event_summary.clear();
                        ap.revision += 1;
                        ap.updated_at = now_ms;
                        db.upsert_project_autopilot(&ap)?;
                        state_changed = true;
                    } else if visible_dirty {
                        ap.revision += 1;
                        ap.updated_at = now_ms;
                        db.upsert_project_autopilot(&ap)?;
                        state_changed = true;
                    } else if cursor_dirty {
                        db.upsert_project_autopilot(&ap)?;
                    }
                    continue;
                }

                // 4. Fire debounced wakeup when deadline reached and no turn is active.
                if ap.pending_wakeup_at.is_some_and(|at| now_ms >= at)
                    && !active_threads.contains(&ap.thread_id)
                {
                    if validate_autopilot_bot(db, &ap.bot_id).is_err() {
                        ap.status = AutopilotStatus::Paused;
                        ap.pause_reason = Some(AutopilotPauseReason::BotUnavailable);
                        ap.pause_summary =
                            Some(format!("Bound bot '{}' is unavailable", ap.bot_id));
                        ap.pause_acknowledged = false;
                        ap.pending_wakeup_at = None;
                        ap.pending_first_event_at = None;
                        ap.pending_event_summary.clear();
                        ap.revision += 1;
                        ap.updated_at = now_ms;
                        db.upsert_project_autopilot(&ap)?;
                        state_changed = true;
                        continue;
                    }

                    if let Some((reason, summary)) = evaluate_circuit_breakers(&ap, &stats) {
                        ap.status = AutopilotStatus::Paused;
                        ap.pause_reason = Some(reason);
                        ap.pause_summary = Some(summary);
                        ap.pause_acknowledged = false;
                        ap.pending_wakeup_at = None;
                        ap.pending_first_event_at = None;
                        ap.pending_event_summary.clear();
                        ap.revision += 1;
                        ap.updated_at = now_ms;
                        db.upsert_project_autopilot(&ap)?;
                        state_changed = true;
                        continue;
                    }

                    let coalesced = std::mem::take(&mut ap.pending_event_summary);
                    ap.pending_wakeup_at = None;
                    ap.pending_first_event_at = None;
                    ap.wakeup_count += 1;
                    ap.revision += 1;
                    ap.updated_at = now_ms;
                    let _ = ensure_autopilot_thread(db, &ap.project_id, &ap.bot_id, now_ms)?;

                    let prompt_text = build_wakeup_prompt(&ap, &project.name, &stats, &coalesced);
                    let divider_text = format!("Cycle {} / {}", ap.wakeup_count, ap.max_wakeups);
                    let trigger_id = self.next_id();
                    let trigger_msg = ChatMessage {
                        id: trigger_id.clone(),
                        thread_id: ap.thread_id.clone(),
                        sequence: 0,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::System,
                        sender_id: "autopilot".to_owned(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::Text { text: divider_text }],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms,
                        updated_at: now_ms,
                    };
                    let (persisted, _) = db.append_chat_message(&trigger_msg)?;
                    db.upsert_project_autopilot(&ap)?;
                    chat_deltas.push((ap.thread_id.clone(), persisted));
                    due_wakeups.push(DueAutopilotWakeup {
                        project_id: ap.project_id.clone(),
                        bot_id: ap.bot_id.clone(),
                        thread_id: ap.thread_id.clone(),
                        prompt_text,
                        trigger_message_id: trigger_id,
                        active_cards_before: stats.active_card_ids,
                    });
                    state_changed = true;
                } else if visible_dirty {
                    ap.revision += 1;
                    ap.updated_at = now_ms;
                    db.upsert_project_autopilot(&ap)?;
                    state_changed = true;
                } else if cursor_dirty {
                    db.upsert_project_autopilot(&ap)?;
                }
            }
            Ok(())
        })?;

        for (tid, msg) in chat_deltas {
            self.emit_chat_delta(&tid, &msg);
        }
        if state_changed {
            self.emit("autopilot", None);
        }

        if !due_wakeups.is_empty()
            && let Some(server_arc) = self.self_weak.get().and_then(std::sync::Weak::upgrade)
        {
            for wakeup in due_wakeups {
                let hook = AutopilotTurnHook {
                    project_id: wakeup.project_id,
                    active_cards_before: wakeup.active_cards_before,
                };
                let hooks = InheritedTurnHooks {
                    autopilot: Some(hook.clone()),
                    ..Default::default()
                };
                if let Err(err) = server_arc.spawn_session_turn_with_hooks(
                    SessionTurnRequest {
                        thread_id: wakeup.thread_id,
                        prompt_text: wakeup.prompt_text,
                        prompt_blocks: Vec::new(),
                        bot_id: Some(wakeup.bot_id),
                        profile_id: None,
                        cwd: None,
                        source_trust: SourceTrust::TrustedOwner,
                        force_new_context: false,
                        extra_system_prompt: None,
                        workflow_run_id: None,
                        workflow_step_key: None,
                        workflow_visit: None,
                        card_id: None,
                        merge_batch_id: None,
                        trigger_message_id: Some(wakeup.trigger_message_id),
                        client_request_key: None,
                    },
                    hooks,
                ) {
                    self.apply_autopilot_turn_outcome(
                        &hook,
                        ChatMessageStatus::Failed,
                        Some(err.to_string()),
                    );
                }
            }
        }

        Ok(())
    }
}
