//! Shared Card activity labels, including retained historical Note events.
use canban_ui_kit::tokens::*;
use canban_ui_kit::*;
use nsh_core::prelude::*;
/// Compact elapsed runtime label (`42s`, `1m`, `30m`, `1h10m`, `2h`, `1d2h`, `2d`).
pub fn compact_duration(elapsed_ms: u64) -> String {
    let total_secs = elapsed_ms / 1000;
    if total_secs < 60 {
        return format!("{total_secs}s");
    }
    let total_mins = total_secs / 60;
    if total_mins < 60 {
        return format!("{total_mins}m");
    }
    let total_hours = total_mins / 60;
    let mins = total_mins % 60;
    if total_hours < 24 {
        return if mins == 0 {
            format!("{total_hours}h")
        } else {
            format!("{total_hours}h{mins}m")
        };
    }
    let days = total_hours / 24;
    let hours = total_hours % 24;
    if hours == 0 {
        format!("{days}d")
    } else {
        format!("{days}d{hours}h")
    }
}

/// Start timestamp (ms) of a running Card-role Agent execution, returning `None` if unavailable/sentinel.
pub fn agent_started_at(
    _snapshot: &canban_types::Snapshot,
    entry: &canban_types::TerminalEntry,
) -> Option<u64> {
    let agent = entry.agent.as_ref()?;
    if let Some(ts) = agent.started_at.filter(|&t| t > 1_000_000_000_000) {
        return Some(ts);
    }
    if agent.updated_at > 1_000_000_000_000 {
        Some(agent.updated_at)
    } else if entry.created_at > 1_000_000_000_000 {
        Some(entry.created_at)
    } else {
        None
    }
}

/// Elapsed duration (ms) for a step on a `WorkflowRun`, when timestamps exist.
pub fn workflow_step_elapsed(
    run: &canban_types::WorkflowRun,
    step_id: &str,
    now_ms: u64,
    active_agent_started_at: Option<u64>,
) -> Option<u64> {
    let is_current = run.step.as_deref() == Some(step_id) && run.active();
    let target_visit = if is_current {
        Some(u64::from(run.visit))
    } else {
        run.history
            .iter()
            .rev()
            .find(|h| {
                h["step"].as_str() == Some(step_id)
                    && matches!(
                        h["event"].as_str(),
                        Some("completed" | "conflict_resolved" | "returned_to_backlog")
                    )
            })
            .and_then(|h| h["visit"].as_u64())
    };
    let start_ts = if is_current
        && matches!(
            run.definition.steps.get(step_id),
            Some(canban_types::WorkflowStep::Deliver { .. })
        )
        && matches!(run.state.as_str(), "waiting_agent" | "running")
        && run.inputs["conflict_attempts"].as_u64().unwrap_or(0) > 0
    {
        run.history
            .iter()
            .rev()
            .find(|h| {
                h["step"].as_str() == Some(step_id)
                    && (target_visit.is_none() || h["visit"].as_u64() == target_visit)
                    && h["decision"].as_str() == Some("merge_conflict")
            })
            .and_then(|h| h["at"].as_u64())
            .filter(|&t| t > 1_000_000_000_000)
            .or_else(|| active_agent_started_at.filter(|&t| t > 1_000_000_000_000))
    } else {
        None
    }
    .or_else(|| {
        run.history
            .iter()
            .rev()
            .find(|h| {
                h["step"].as_str() == Some(step_id)
                    && (target_visit.is_none() || h["visit"].as_u64() == target_visit)
                    && h["event"].as_str() == Some("entered")
            })
            .and_then(|h| h["at"].as_u64())
            .filter(|&t| t > 1_000_000_000_000)
    })
    .or_else(|| {
        is_current
            .then(|| {
                run.inputs["script_terminal"]["started_at"]
                    .as_u64()
                    .or_else(|| run.inputs["script_started_at"].as_u64())
            })
            .flatten()
            .filter(|&t| t > 1_000_000_000_000)
    })
    .or_else(|| {
        is_current
            .then_some(active_agent_started_at)
            .flatten()
            .filter(|&t| t > 1_000_000_000_000)
    })
    .or_else(|| (is_current && run.updated_at > 1_000_000_000_000).then_some(run.updated_at))?;

    if is_current {
        Some(now_ms.saturating_sub(start_ts))
    } else {
        let end_ts = run
            .history
            .iter()
            .rev()
            .find(|h| {
                h["step"].as_str() == Some(step_id)
                    && (target_visit.is_none() || h["visit"].as_u64() == target_visit)
                    && matches!(
                        h["event"].as_str(),
                        Some("completed" | "conflict_resolved" | "returned_to_backlog")
                    )
            })
            .and_then(|h| h["at"].as_u64())
            .filter(|&t| t > 1_000_000_000_000)?;
        Some(end_ts.saturating_sub(start_ts))
    }
}

thread_local! {
    static FIXED_NOW_MS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Overrides the relative-age clock on the current UI thread for deterministic rendering.
pub fn set_fixed_now_ms(now: Option<u64>) {
    FIXED_NOW_MS.with(|cell| cell.set(now));
}

#[cfg(target_arch = "wasm32")]
fn wall_now_ms() -> u64 {
    FIXED_NOW_MS
        .with(std::cell::Cell::get)
        .unwrap_or_else(|| nsh_core::time::unix_ms().max(0.0) as u64)
}

#[cfg(not(target_arch = "wasm32"))]
fn wall_now_ms() -> u64 {
    FIXED_NOW_MS
        .with(std::cell::Cell::get)
        .unwrap_or_else(canban_types::now)
}

pub fn age(time: u64) -> String {
    let seconds = wall_now_ms().saturating_sub(time) / 1000;
    match seconds {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", seconds / 60),
        3600..=86399 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86400),
    }
}
pub fn activity_header(actor: String, kind: &str, time: u64) -> impl IntoElement {
    let title = match kind {
        "comment.created" => "Comment",
        "comment.updated" => "Comment edited",
        "comment.deleted" => "Comment deleted",
        "comment.replied" => "Agent reply",
        "card.created" => "Card created",
        "card.updated" => "Task updated",
        "card.stage_changed" => "Stage changed",
        "workspace.prepared" => "Workspace prepared",
        "workflow.waiting_for_human" => "Human review required",
        "workflow.approved" => "Workflow approved",
        "workflow.rework" => "Changes requested",
        "workflow.script_started" => "Script started",
        "workflow.script_completed" => "Script completed",
        "workflow.script_failed" => "Script failed",
        "workflow.delivery_requeued" => "Auto-merge queued",
        "card.auto_merge_held" => "Auto-merge held",
        "card.auto_merge_resumed" => "Auto-merge resumed",
        "review.merge_started" | "github.pr_merge_started" => "Merge started",
        "review.merged" | "github.pr_merged" | "github.pr_delivered" => "Merged",
        "review.merge_failed" | "github.pr_merge_attention" => "Merge failed",
        "github.pr_linked" => "PR linked",
        "github.pr.ci_succeeded" => "CI passed",
        "github.pr.ci_failed" => "CI failed",
        "github.pr.updated" => "PR updated",
        "github.pr.commented" => "PR comment",
        "github.pr.reviewed" => "PR review",
        "github.pr.state_changed" => "PR state",
        "review.batch_test_failed" => "Batch test failed",
        "review.batch_evicted" => "Evicted from batch",
        "card.resolved" => "Card resolved",
        "card.reopened" => "Card reopened",
        "card.archived" => "Card archived",
        "card.restored" => "Card restored",
        "execution.queued" => "Queued",
        "execution.started" => "Agent started",
        "execution.reported" => "Result submitted",
        "execution.failed" => "Execution failed",
        "execution.missing" => "Terminal record unavailable",
        "execution.input_required" => "Agent input required",
        "execution.input_resolved" => "Agent input resolved",
        "execution.idle_close_requested" => "Closing idle Agent",
        "execution.idle_closed" => "Idle Agent closed",
        "execution.idle_close_failed" => "Idle exit needs inspection",
        "card.context_updated" => "Context updated",
        "note.created" => "Note created",
        "note.updated" => "Note updated",
        "note.renamed" => "Note renamed",
        "note.referenced" => "New backlink",
        "note.unreferenced" => "Backlink removed",
        "note.card_linked" => "Card linked",
        "note.card_unlinked" => "Card unlinked",
        _ => "Activity",
    };
    view()
        .flex_row()
        .flex_wrap()
        .justify_between()
        .gap_2()
        .child(label(format!("{actor} · {title}")).font_weight(FontWeight::MEDIUM))
        .child(muted(age(time)))
}
pub fn empty(title: &str, description: &str) -> impl IntoElement {
    view()
        .p_4()
        .gap_2()
        .bg(INSET)
        .rounded(px(RADIUS))
        .child(label(title.to_owned()))
        .child(muted(description.to_owned()))
}

/// Whether a Card is actively merging right now (not merely waiting behind another Card or paused).
pub fn is_merging(snapshot: &canban_types::Snapshot, card: &canban_types::Card) -> bool {
    is_merging_indexed(snapshot, card, snapshot.merge_queue_status(&card.id))
}
pub(crate) type QueueStatus<'a> = Option<(usize, usize, &'a canban_types::WorkflowRun)>;
pub(crate) fn is_merging_indexed(
    snapshot: &canban_types::Snapshot,
    card: &canban_types::Card,
    queue: QueueStatus<'_>,
) -> bool {
    if !card.active() || card.resolved() {
        return false;
    }
    if snapshot.merging_cards.iter().any(|id| id == &card.id)
        || snapshot.active_merge_batch_for_card(&card.id).is_some()
    {
        return true;
    }
    if card.hold_auto_merge {
        return false;
    }
    if let Some((pos, _, head)) = queue {
        return pos == 1 && head.state == "waiting_delivery" && head.queue_pause_reason().is_none();
    }
    snapshot.workflow_runs.iter().any(|r| {
        r.card_id.as_deref() == Some(card.id.as_str())
            && r.state == "waiting_delivery"
            && r.queue_pause_reason().is_none()
    })
}

fn terminal_agent_retryable(
    snapshot: &canban_types::Snapshot,
    card_id: &str,
    terminal_id: Option<&str>,
) -> bool {
    let Some(tid) = terminal_id else {
        return false;
    };
    snapshot
        .terminals
        .iter()
        .find(|t| t.id == tid)
        .and_then(|t| t.agent.as_ref())
        .filter(|a| a.card_id == card_id)
        .is_some_and(|a| {
            let core_replaced = a.connection_state == "replaced";
            let stopped = core_replaced
                || a.terminal.is_none()
                || a.observed
                    .as_ref()
                    .is_some_and(|v| matches!(v["state"].as_str(), Some("finished" | "missing")));
            stopped
                && (core_replaced
                    || matches!(
                        a.state.as_str(),
                        "failed" | "blocked" | "needs_report" | "missing" | "unknown"
                    ))
        })
}

/// Concise English attention reason when a Task has a merge failure, merge conflict,
/// workflow failure, blocked gate, or interrupted delivery that requires human action.
pub fn task_needs_attention(
    snapshot: &canban_types::Snapshot,
    card: &canban_types::Card,
) -> Option<String> {
    if !card.active() || card.resolved() {
        return None;
    }

    if let Some((batch, _, _)) = snapshot.active_merge_batch_for_card(&card.id)
        && let Some(kind) = batch.failure_kind.as_deref()
    {
        return Some(if kind == "conflict" {
            "Merge conflict — needs attention".to_owned()
        } else {
            "Auto-merge failed — needs attention".to_owned()
        });
    }

    for run in snapshot
        .workflow_runs
        .iter()
        .filter(|r| r.card_id.as_deref() == Some(card.id.as_str()) && r.active())
    {
        let is_deliver = run.step_is_deliver();
        let active_agent_retryable =
            terminal_agent_retryable(snapshot, &card.id, run.terminal_id.as_deref());
        let deliver_retryable = is_deliver
            && (matches!(run.state.as_str(), "failed" | "blocked")
                || (run.state == "waiting_agent"
                    && (run.error.is_some() || active_agent_retryable)));
        let agent_retryable = !is_deliver
            && active_agent_retryable
            && matches!(run.state.as_str(), "waiting_agent" | "running" | "blocked");

        if is_deliver {
            let conflict_exhausted = run
                .step
                .as_deref()
                .and_then(|k| run.definition.steps.get(k))
                .is_some_and(|st| match st {
                    canban_types::WorkflowStep::Deliver {
                        max_conflict_attempts,
                        ..
                    } => {
                        *max_conflict_attempts > 0
                            && run.inputs["conflict_attempts"].as_u64().unwrap_or(0)
                                >= u64::from(*max_conflict_attempts)
                    }
                    _ => false,
                });
            let mentions_conflict = run
                .error
                .as_deref()
                .is_some_and(|e| e.to_ascii_lowercase().contains("conflict"))
                || card
                    .attention
                    .as_deref()
                    .is_some_and(|a| a.to_ascii_lowercase().contains("conflict"));
            if conflict_exhausted
                || ((deliver_retryable || matches!(run.state.as_str(), "failed" | "blocked"))
                    && mentions_conflict)
            {
                return Some("Merge conflict — needs attention".to_owned());
            }
            if deliver_retryable || run.state == "failed" {
                return Some("Auto-merge failed — needs attention".to_owned());
            }
            if run.state == "waiting_delivery" && run.queue_pause_reason().is_some() {
                return Some("Auto-merge paused — needs attention".to_owned());
            }
            if run.state == "stale" {
                return Some("Auto-merge stalled — needs attention".to_owned());
            }
        } else {
            if run.state == "failed" || agent_retryable {
                return Some("Workflow failed — needs attention".to_owned());
            }
            if run.state == "blocked" {
                return Some("Blocked — needs attention".to_owned());
            }
            if run.state == "stale" {
                return Some("Workflow stalled — needs attention".to_owned());
            }
            if run.state == "waiting_approval" {
                return Some("Review required — needs attention".to_owned());
            }
        }
    }

    if let Some(att) = card
        .attention
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let lower = att.to_ascii_lowercase();
        if lower.contains("conflict") {
            return Some("Merge conflict — needs attention".to_owned());
        }
        if lower.contains("merge") || lower.contains("deliver") {
            return Some("Auto-merge failed — needs attention".to_owned());
        }
        return Some("Needs attention".to_owned());
    }

    if card.human_gate.is_some() {
        return Some(if card.stage == "review" {
            "Review required — needs attention".to_owned()
        } else {
            "Blocked — needs attention".to_owned()
        });
    }

    let mut latest = std::collections::BTreeMap::new();
    for attempt in snapshot
        .terminals
        .iter()
        .filter_map(|t| t.agent.as_ref())
        .filter(|a| a.card_id == card.id && a.stage == card.stage)
    {
        let previous: Option<&&canban_types::AgentRun> = latest.get(&attempt.profile.id);
        if previous.is_none_or(|a| a.updated_at <= attempt.updated_at) {
            latest.insert(attempt.profile.id.clone(), attempt);
        }
    }
    if latest.values().any(|a| a.state == "failed") {
        return Some("Workflow failed — needs attention".to_owned());
    }

    None
}

/// Semantic icon tint for a `task_needs_attention` tooltip string.
pub fn task_attention_color(reason: &str) -> ThemeColor {
    let lower = reason.to_ascii_lowercase();
    if lower.contains("failed") || lower.contains("conflict") {
        DANGER
    } else {
        ATTENTION
    }
}

/// Compact warning icon with tooltip and accessible label for Tasks requiring human action.
pub fn task_attention_icon_with_placement(reason: String, size: f32, placement: Placement) -> View {
    let color = task_attention_color(&reason);
    let a11y = reason.clone();
    view()
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .justify_center()
        .tooltip(hint_tooltip(reason).placement(placement))
        .label(a11y)
        .child(
            icon_tinted(Icon::TriangleAlert, color)
                .w(px(size))
                .h(px(size)),
        )
}

/// Compact warning icon with default top tooltip placement.
pub fn task_attention_icon(reason: String, size: f32) -> View {
    task_attention_icon_with_placement(reason, size, Placement::Top)
}

/// Semantic status descriptors `(label, tone, live)` for a Card on the Board.
pub fn card_status_specs(
    snapshot: &canban_types::Snapshot,
    card: &canban_types::Card,
    ui_merging: bool,
) -> Vec<(String, Tone, bool)> {
    card_status_specs_indexed(
        snapshot,
        card,
        ui_merging,
        snapshot.merge_queue_status(&card.id),
    )
}
pub(crate) fn card_status_specs_indexed(
    snapshot: &canban_types::Snapshot,
    card: &canban_types::Card,
    ui_merging: bool,
    queue: QueueStatus<'_>,
) -> Vec<(String, Tone, bool)> {
    let mut specs = Vec::new();
    let merging = is_merging_indexed(snapshot, card, queue)
        || card.active() && !card.resolved() && ui_merging;
    if card.resolved() {
        specs.push(("Resolved".into(), Tone::Success, false));
    } else if card.active()
        && let Some((batch, _, _)) = snapshot.active_merge_batch_for_card(&card.id)
    {
        let label_text = match batch.state.as_str() {
            "integrating" => "Merging".to_owned(),
            "testing" => "Testing batch".to_owned(),
            "queued" => "Batch queued".to_owned(),
            "running" => {
                let actor =
                    crate::sessions::bot_or_runtime_label(&snapshot.bots, &batch.profile_id);
                if actor == "Task Agent" {
                    "Merging".to_owned()
                } else {
                    format!("Merging ({actor})")
                }
            }
            _ => "Merging".to_owned(),
        };
        specs.push((label_text, Tone::Info, true));
    } else if merging {
        specs.push(("Merging".into(), Tone::Info, true));
    } else if card.active()
        && snapshot.workflow_runs.iter().any(|r| {
            r.card_id.as_deref() == Some(card.id.as_str())
                && r.active()
                && r.state == "waiting_script"
        })
    {
        specs.push(("Running script".into(), Tone::Info, true));
    } else if card.active()
        && !card.hold_auto_merge
        && let Some((pos, _, head)) = queue
    {
        if pos == 1 {
            if head.state == "waiting_delivery" && head.queue_pause_reason().is_some() {
                specs.push(("Queue waiting".into(), Tone::Attention, false));
            }
        } else {
            specs.push((format!("Queue #{pos}"), Tone::Info, false));
        }
    }
    if card.human_gate.is_some() || card.attention.is_some() {
        specs.push((
            if card.hold_auto_merge && !card.resolved() {
                "Merge held".into()
            } else if card.human_gate.is_some() && card.stage == "review" {
                "Needs review".into()
            } else {
                "Needs attention".into()
            },
            Tone::Attention,
            false,
        ));
    } else if card.hold_auto_merge && !card.resolved() {
        specs.push(("Merge held".into(), Tone::Neutral, false));
    }
    let mut latest = std::collections::BTreeMap::new();
    for attempt in snapshot
        .terminals
        .iter()
        .filter_map(|t| t.agent.as_ref())
        .filter(|a| a.card_id == card.id && a.stage == card.stage)
    {
        let previous: Option<&&canban_types::AgentRun> = latest.get(&attempt.profile.id);
        if previous.is_none_or(|a| a.updated_at <= attempt.updated_at) {
            latest.insert(attempt.profile.id.clone(), attempt);
        }
    }
    for attempt in latest.values().filter(|a| a.state == "failed") {
        let actor = crate::sessions::bot_or_runtime_label(&snapshot.bots, &attempt.profile.id);
        specs.push((format!("{actor} failed"), Tone::Danger, false));
    }
    specs
}

/// Quiet Cards have no placeholder status; delivery, human gates and failed
/// Agents remain visible as compact chips.
pub fn card_status(
    snapshot: &canban_types::Snapshot,
    card: &canban_types::Card,
) -> Vec<AnyElement> {
    card_status_with_merging(snapshot, card, false)
}

pub fn card_status_with_merging(
    snapshot: &canban_types::Snapshot,
    card: &canban_types::Card,
    ui_merging: bool,
) -> Vec<AnyElement> {
    card_status_specs(snapshot, card, ui_merging)
        .into_iter()
        .map(|(text, tone, live)| {
            let key = format!("status:{live}:{text}");
            if live {
                live_status(text, tone).key(key).into_element()
            } else {
                status(text, tone).key(key).into_element()
            }
        })
        .collect()
}

/// Agents currently active in Herdr (`Working`, `Starting`, or `Blocked`) for this Card:
/// newest live terminal per profile. Once Herdr settles to `Idle` or `Done`, the live
/// pill stops pulsing so Board cards reflect real terminal execution.
pub fn running_agents(
    snapshot: &canban_types::Snapshot,
    card: &canban_types::Card,
) -> Vec<canban_types::TerminalEntry> {
    let mut profiles = std::collections::BTreeSet::new();
    let mut running: Vec<_> = snapshot
        .terminals
        .iter()
        .filter(|t| {
            t.agent.as_ref().is_some_and(|a| a.card_id == card.id)
                && matches!(
                    t.herdr_status(),
                    canban_types::HerdrStatus::Working
                        | canban_types::HerdrStatus::Starting
                        | canban_types::HerdrStatus::Blocked
                )
        })
        .collect();
    running.sort_by_key(|t| std::cmp::Reverse(t.agent.as_ref().map(|a| a.updated_at).unwrap_or(0)));
    running
        .into_iter()
        .filter(|t| {
            t.agent
                .as_ref()
                .is_some_and(|a| profiles.insert(a.profile.id.clone()))
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn running_agents_keep_the_newest_live_request_per_profile() {
        let mut snapshot = canban_types::Snapshot::default();
        let card: canban_types::Card = serde_json::from_value(serde_json::json!({"id":"c","project_id":"p","number":1,"title":"T","body":"","stage":"develop","revision":1,"created_at":1})).unwrap();
        let make = |num: u64, id: &str, card_id: &str, profile: &str, state: &str, at: u64| {
            let mut a = canban_scheduler::AgentRunSpec::new(
                "p",
                card_id,
                "develop",
                "interactive",
                canban_types::Config::default().runtimes[0].clone(),
                "task",
            )
            .build();
            a.state = state.into();
            a.updated_at = at;
            a.profile.id = profile.into();
            canban_types::TerminalEntry {
                id: id.into(),
                conversation_id: Some(id.into()),
                number: num,
                name: None,
                origin_card_id: Some(card_id.into()),
                agent_engine: None,
                runtime: None,
                agent: Some(a),
                created_at: at,
            }
        };
        snapshot.terminals = vec![
            make(1, "old", "c", "developer", "running", 1),
            make(2, "new", "c", "developer", "working", 2),
            make(3, "done", "c", "reviewer", "completed", 3),
            make(4, "rev", "c", "reviewer", "starting", 1),
            make(5, "other", "elsewhere", "tester", "running", 5),
        ];
        let ids: Vec<_> = running_agents(&snapshot, &card)
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, vec!["new", "rev"]);

        // Once Herdr observes the newest run as `idle` or `done` (even while internal DB state
        // is still `"running"`), `running_agents` stops treating it as actively executing.
        let new_agent = snapshot.terminals[1].agent.as_mut().unwrap();
        new_agent.terminal = Some("pty-new".into());
        new_agent.connection_state = "connected".into();
        new_agent.observed =
            Some(serde_json::json!({"state": "live", "turn": 1, "status": {"state": "done"}}));
        let ids_after_done: Vec<_> = running_agents(&snapshot, &card)
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids_after_done, vec!["old", "rev"]);
    }

    #[test]
    fn card_status_projects_merging_indicator_for_queue_and_active_merges() {
        let mut snapshot = canban_types::Snapshot::default();
        let mut card: canban_types::Card = serde_json::from_value(serde_json::json!({
            "id": "c",
            "project_id": "p",
            "number": 26,
            "title": "Show merging indicator on Board",
            "body": "",
            "stage": "review",
            "revision": 1,
            "created_at": 1
        }))
        .unwrap();

        // Quiet unmerged Card has no placeholder status.
        assert!(card_status_specs(&snapshot, &card, false).is_empty());

        // UI-initiated merge (e.g. quick merge preview/merge in flight) shows live Merging.
        assert_eq!(
            card_status_specs(&snapshot, &card, true),
            vec![("Merging".into(), Tone::Info, true)]
        );

        // AppServer active merge (`merging_cards`) shows live Merging without a workflow run.
        snapshot.merging_cards = vec!["c".into()];
        assert!(is_merging(&snapshot, &card));
        assert_eq!(
            card_status_specs(&snapshot, &card, false),
            vec![("Merging".into(), Tone::Info, true)]
        );
        snapshot.merging_cards.clear();

        // Workflow Queue Merge (`waiting_delivery`) shows live Merging.
        let run: canban_types::WorkflowRun = serde_json::from_value(serde_json::json!({
            "id": "run-1",
            "project_id": "p",
            "card_id": "c",
            "workflow_id": "delivery",
            "definition_revision": 1,
            "definition": {
                "id": "delivery",
                "name": "Delivery",
                "entries": {"review": "deliver"},
                "steps": {
                    "deliver": {
                        "type": "deliver",
                        "sync_upstream": true,
                        "max_conflict_attempts": 3,
                        "next": "done"
                    },
                    "done": {"type": "complete"}
                }
            },
            "state": "waiting_delivery",
            "step": "deliver",
            "visit": 1,
            "terminal_id": null,
            "trigger_event_id": null,
            "input_digest": "d",
            "inputs": {},
            "outputs": {},
            "history": [],
            "error": null,
            "created_at": 0,
            "updated_at": 0
        }))
        .unwrap();
        snapshot.cards = vec![card.clone()];
        snapshot.workflow_runs = vec![run.clone()];
        assert!(is_merging(&snapshot, &card));
        assert_eq!(
            card_status_specs(&snapshot, &card, false),
            vec![("Merging".into(), Tone::Info, true)]
        );

        // Transient main-checkout wait at queue head shows Queue waiting rather than live Merging.
        snapshot.workflow_runs[0].inputs = serde_json::json!({"queued_at": 10, "queue_pause_reason": "Main repository checkout (/repo) has uncommitted local changes"});
        assert!(!is_merging(&snapshot, &card));
        assert_eq!(
            card_status_specs(&snapshot, &card, false),
            vec![("Queue waiting".into(), Tone::Attention, false)]
        );
        snapshot.workflow_runs[0].inputs = serde_json::json!({"queued_at": 10});

        // A second Card queued behind the head shows its FIFO queue position (`Queue #2`) without claiming Merging.
        let card2: canban_types::Card = serde_json::from_value(serde_json::json!({
            "id": "c2",
            "project_id": "p",
            "number": 27,
            "title": "Second in queue",
            "body": "",
            "stage": "review",
            "revision": 1,
            "created_at": 2
        }))
        .unwrap();
        let mut run2 = snapshot.workflow_runs[0].clone();
        run2.id = "run-2".into();
        run2.card_id = Some("c2".into());
        run2.inputs = serde_json::json!({"queued_at": 20});
        snapshot.cards.push(card2.clone());
        snapshot.workflow_runs.push(run2.clone());
        assert!(!is_merging(&snapshot, &card2));
        assert_eq!(
            card_status_specs(&snapshot, &card2, false),
            vec![("Queue #2".into(), Tone::Info, false)]
        );
        // Retried failed delivery behind an active head-of-line merge conflict shows `Queue #2` and not `Merging`.
        snapshot.workflow_runs[0].state = "waiting_agent".into();
        snapshot.workflow_runs[0].inputs =
            serde_json::json!({"queued_at": 150, "conflict_attempts": 1});
        snapshot.workflow_runs[1].inputs = serde_json::json!({"queued_at": 250});
        assert!(!is_merging(&snapshot, &card2));
        assert_eq!(
            card_status_specs(&snapshot, &card2, false),
            vec![("Queue #2".into(), Tone::Info, false)]
        );
        snapshot.workflow_runs[0].state = "waiting_delivery".into();
        snapshot.workflow_runs[0].inputs = serde_json::json!({"queued_at": 10});
        snapshot.cards.truncate(1);
        snapshot.workflow_runs.truncate(1);

        // Holding auto-merge suppresses `waiting_delivery` Merging in favor of Merge held.
        card.hold_auto_merge = true;
        snapshot.cards[0] = card.clone();
        assert!(!is_merging(&snapshot, &card));
        assert_eq!(
            card_status_specs(&snapshot, &card, false),
            vec![("Merge held".into(), Tone::Neutral, false)]
        );
        card.hold_auto_merge = false;
        snapshot.cards[0] = card.clone();

        // Paused workflow (`waiting_approval`) does not claim Merging.
        snapshot.workflow_runs[0].state = "waiting_approval".into();
        assert!(!is_merging(&snapshot, &card));
        assert!(card_status_specs(&snapshot, &card, false).is_empty());

        // Once resolved/merged, Resolved takes precedence over any transient merging marker.
        snapshot.merging_cards = vec!["c".into()];
        card.delivery = Some(canban_types::Delivery {
            target_branch: "main".into(),
            commit: "abc1234".into(),
            base_commit: None,
            strategy: None,
            batch_id: None,
            request_key: "k".into(),
            merged_at: 2,
        });
        assert!(!is_merging(&snapshot, &card));
        assert_eq!(
            card_status_specs(&snapshot, &card, true),
            vec![("Resolved".into(), Tone::Success, false)]
        );

        // Archived Cards never report as merging.
        card.delivery = None;
        card.archived_at = Some(3);
        assert!(!is_merging(&snapshot, &card));
        assert!(card_status_specs(&snapshot, &card, true).is_empty());
    }

    #[test]
    fn compact_duration_formats_seconds_minutes_hours_and_days() {
        assert_eq!(compact_duration(0), "0s");
        assert_eq!(compact_duration(42_500), "42s");
        assert_eq!(compact_duration(59_999), "59s");
        assert_eq!(compact_duration(60_000), "1m");
        assert_eq!(compact_duration(30 * 60_000), "30m");
        assert_eq!(compact_duration(60 * 60_000), "1h");
        assert_eq!(compact_duration(70 * 60_000), "1h10m");
        assert_eq!(compact_duration(2 * 3_600_000), "2h");
        assert_eq!(compact_duration(26 * 3_600_000 + 15 * 60_000), "1d2h");
        assert_eq!(compact_duration(48 * 3_600_000), "2d");
    }

    #[test]
    fn agent_and_workflow_step_elapsed_resolve_start_and_completion_timestamps() {
        let t0 = 1_760_000_000_000_u64;
        let snapshot = canban_types::Snapshot::default();
        let mut attempt = canban_scheduler::AgentRunSpec::new(
            "p",
            "c",
            "develop",
            "workflow",
            canban_types::Config::default().runtimes[0].clone(),
            "task",
        )
        .number(2)
        .build();
        attempt.state = "running".into();
        attempt.updated_at = t0 + 10_000;
        let mut entry = canban_types::TerminalEntry {
            id: "c:developer".into(),
            conversation_id: Some("c:developer".into()),
            number: 1,
            name: None,
            origin_card_id: Some("c".into()),
            agent_engine: None,
            runtime: None,
            agent: Some(attempt),
            created_at: t0,
        };
        // Without explicit `started_at`, falls back to `agent.updated_at` / `entry.created_at`.
        assert_eq!(agent_started_at(&snapshot, &entry), Some(t0 + 10_000));

        // Explicit `started_at` on `AgentRun` (backfilled by AppServer) takes precedence.
        entry.agent.as_mut().unwrap().started_at = Some(t0 + 2_000);
        assert_eq!(agent_started_at(&snapshot, &entry), Some(t0 + 2_000));

        // Workflow step elapsed covers completed steps, active steps, and merge-conflict rounds.
        let mut run: canban_types::WorkflowRun = serde_json::from_value(serde_json::json!({
            "id": "run-1",
            "project_id": "p",
            "card_id": "c",
            "workflow_id": "delivery",
            "definition_revision": 1,
            "definition": {
                "id": "delivery",
                "name": "Development",
                "entries": {"backlog": "agent:plan"},
                "steps": {
                    "agent:plan": {"type": "agent", "instruction": "Plan", "next": "agent:develop"},
                    "agent:develop": {"type": "agent", "instruction": "Dev", "next": "deliver:review"},
                    "deliver:review": {"type": "deliver", "sync_upstream": true, "max_conflict_attempts": 3, "next": "done"},
                    "done": {"type": "complete"}
                }
            },
            "state": "waiting_agent",
            "step": "agent:develop",
            "visit": 2,
            "terminal_id": "c:developer",
            "trigger_event_id": null,
            "input_digest": "d",
            "inputs": {},
            "outputs": {"agent:plan": {"state": "completed"}},
            "history": [
                {"step": "agent:plan", "visit": 1, "event": "entered", "at": t0},
                {"step": "agent:plan", "visit": 1, "event": "completed", "at": t0 + 4 * 60_000},
                {"step": "agent:develop", "visit": 2, "event": "entered", "at": t0 + 4 * 60_000}
            ],
            "error": null,
            "created_at": t0,
            "updated_at": t0 + 4 * 60_000
        }))
        .unwrap();

        let now_ms = t0 + 74 * 60_000;
        assert_eq!(
            workflow_step_elapsed(&run, "agent:plan", now_ms, None),
            Some(4 * 60_000)
        );
        assert_eq!(
            workflow_step_elapsed(&run, "agent:develop", now_ms, Some(t0 + 4 * 60_000)),
            Some(70 * 60_000)
        );
        assert_eq!(
            workflow_step_elapsed(&run, "deliver:review", now_ms, None),
            None
        );

        // Merge-conflict round on `deliver` uses the `merge_conflict` dispatch timestamp rather than initial queue entry.
        run.step = Some("deliver:review".into());
        run.visit = 4;
        run.inputs = serde_json::json!({"conflict_attempts": 1});
        run.history.push(serde_json::json!({"step": "agent:develop", "visit": 2, "event": "completed", "at": t0 + 30 * 60_000}));
        run.history.push(serde_json::json!({"step": "deliver:review", "visit": 3, "event": "entered", "at": t0 + 30 * 60_000}));
        run.history.push(serde_json::json!({"step": "deliver:review", "visit": 4, "decision": "merge_conflict", "at": t0 + 71 * 60_000}));
        assert_eq!(
            workflow_step_elapsed(&run, "deliver:review", now_ms, Some(t0 + 71 * 60_000)),
            Some(3 * 60_000)
        );
    }

    #[test]
    fn batch_merge_queue_status_specs_reflect_phases_and_queue_position() {
        let t0 = 1_760_000_000_000_u64;
        let mut snapshot = canban_types::Snapshot::default();
        let batch_card: canban_types::Card = serde_json::from_value(serde_json::json!({
            "id": "c-batch",
            "project_id": "p",
            "number": 9,
            "title": "Batch item",
            "body": "",
            "stage": "review",
            "revision": 1,
            "created_at": t0
        }))
        .unwrap();
        let behind_card: canban_types::Card = serde_json::from_value(serde_json::json!({
            "id": "c-behind",
            "project_id": "p",
            "number": 10,
            "title": "Queued behind batch",
            "body": "",
            "stage": "review",
            "revision": 1,
            "created_at": t0
        }))
        .unwrap();
        let run_template: canban_types::WorkflowRun = serde_json::from_value(serde_json::json!({
            "id": "run-batch",
            "project_id": "p",
            "card_id": "c-batch",
            "workflow_id": "delivery",
            "definition_revision": 1,
            "definition": {
                "id": "delivery",
                "name": "Development",
                "entries": {"review": "deliver:review"},
                "steps": {
                    "deliver:review": {"type": "deliver", "next": "done"},
                    "done": {"type": "complete"}
                }
            },
            "state": "waiting_batch",
            "step": "deliver:review",
            "visit": 1,
            "input_digest": "d",
            "inputs": {"queued_at": t0},
            "outputs": {},
            "history": [],
            "created_at": t0,
            "updated_at": t0
        }))
        .unwrap();
        let b_run = run_template.clone();
        let mut q_run = run_template;
        q_run.id = "run-behind".into();
        q_run.card_id = Some(behind_card.id.clone());
        q_run.state = "waiting_delivery".into();
        q_run.inputs = serde_json::json!({"queued_at": t0 + 100});
        let b_run_id = b_run.id.clone();
        let make_batch = |state: &str| canban_types::MergeBatch {
            id: "merge-queue:p:12345678".into(),
            project_id: "p".into(),
            profile_id: "merger".into(),
            provider_session_id: None,
            thread_id: None,
            target_branch: "main".into(),
            target_head: "deadbeef".into(),
            strategy: canban_types::MergeStrategy::Rebase,
            sync_upstream: true,
            test_command: Some("cargo test".into()),
            worktree: "/tmp/_merge_queue".into(),
            state: state.into(),
            failure_kind: None,
            conflict_card_number: None,
            conflict_files: Vec::new(),
            test_output: None,
            items: vec![canban_types::MergeBatchItem {
                card_id: batch_card.id.clone(),
                card_number: batch_card.number,
                workflow_run_id: b_run_id.clone(),
                branch: "feat/9".into(),
                worktree: "/tmp/wt-9".into(),
                base_head: "cafe".into(),
                pre_commit: None,
                integrated_commit: None,
                evicted: false,
            }],
            prompt: "Resolve".into(),
            error: None,
            queued_at: None,
            started_at: None,
            crash_retry_count: 0,
            created_at: t0,
            updated_at: t0,
        };
        snapshot.cards.push(batch_card.clone());
        snapshot.cards.push(behind_card.clone());
        snapshot.workflow_runs = vec![b_run, q_run];
        for (state, expected) in [
            ("integrating", "Merging"),
            ("testing", "Testing batch"),
            ("queued", "Batch queued"),
            ("running", "Merging"),
        ] {
            snapshot.merge_batches = vec![make_batch(state)];
            assert!(is_merging(&snapshot, &batch_card));
            assert_eq!(
                card_status_specs(&snapshot, &batch_card, false),
                vec![(expected.into(), Tone::Info, true)]
            );
        }
        assert_eq!(
            card_status_specs(&snapshot, &behind_card, false),
            vec![("Queue #2".into(), Tone::Info, false)]
        );
    }
}
