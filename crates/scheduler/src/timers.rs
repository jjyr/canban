//! Schedule timer due-evaluation, sleep-skip policy, and overlap admission.
use canban_types::cron::parse_schedule;
use canban_types::{
    Bot, BotSchedule, PendingAction, ResourceRef, ScheduleOverlap, ScheduleState, ScheduledRun,
    Snapshot,
};

/// Maximum delay (2 minutes) within which an on-time runtime wakeup fires the scheduled tick.
/// Ticks older than this window (e.g. machine slept or daemon was offline) advance directly to
/// the next future tick without replaying missed historical runs.
pub const SCHEDULE_LATE_GRACE_MS: u64 = 120_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScheduleAction {
    /// Advance `next_run_at` without triggering a run (e.g. initialized or slept past grace window).
    AdvanceOnly {
        schedule_id: String,
        next_run_at: Option<u64>,
        clear_queued: bool,
    },
    /// Record a skipped run (`overlap: skip` while an earlier run is still active) and advance `next_run_at`.
    SkipOverlap {
        schedule_id: String,
        scheduled_at: u64,
        next_run_at: Option<u64>,
    },
    /// Queue one pending trigger (`overlap: queue` while an earlier run is still active) and advance `next_run_at`.
    QueueOverlap {
        schedule_id: String,
        next_run_at: Option<u64>,
    },
    /// Fire a scheduled run now (either due tick or draining `queued_triggers` after prior run ended).
    Trigger {
        schedule_id: String,
        scheduled_at: u64,
        next_run_at: Option<u64>,
        consume_queued: bool,
    },
}

/// Overdue open `PendingAction` selected for timeout handling by the scheduler pump.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingActionTimeout {
    pub action_id: String,
    pub kind: String,
    pub thread_id: String,
    pub expires_at: u64,
    pub resource_ref: Option<ResourceRef>,
}

/// Evaluates open `PendingAction` records against `now_ms` and returns all overdue timeouts
/// in deterministic `(expires_at, action_id)` order.
pub fn evaluate_pending_action_timeouts_at(
    snapshot: &Snapshot,
    now_ms: u64,
) -> Vec<PendingActionTimeout> {
    let mut overdue: Vec<PendingActionTimeout> = snapshot
        .pending_actions
        .iter()
        .filter_map(|action| {
            if !action.status.is_open() {
                return None;
            }
            let expires_at = action.expires_at?;
            if expires_at > now_ms {
                return None;
            }
            Some(PendingActionTimeout {
                action_id: action.id.clone(),
                kind: action.kind.clone(),
                thread_id: action.thread_id.clone(),
                expires_at,
                resource_ref: action.resource_ref.clone(),
            })
        })
        .collect();
    overdue.sort_by(|a, b| (a.expires_at, &a.action_id).cmp(&(b.expires_at, &b.action_id)));
    overdue
}

/// True when `schedule` currently has an in-flight execution (either a Cardless `ScheduledRun`
/// or an active Card `WorkflowRun` started by this schedule).
pub fn schedule_has_active_run(snapshot: &Snapshot, schedule_id: &str) -> bool {
    for run in snapshot
        .scheduled_runs
        .iter()
        .filter(|r| r.schedule_id == schedule_id)
    {
        if !run.creates_card && (run.active() || run.state == "waiting_bot_ask") {
            return true;
        }
        if run.creates_card
            && let Some(wf_run_id) = &run.workflow_run_id
            && snapshot
                .workflow_runs
                .iter()
                .any(|w| &w.id == wf_run_id && w.active())
        {
            return true;
        }
    }
    false
}

/// Computes the next future run timestamp strictly after `now_ms` for `(cron, timezone)`.
pub fn compute_next_run_at(cron: &str, timezone: Option<&str>, now_ms: u64) -> Option<u64> {
    let (sched, tz) = parse_schedule(cron, timezone).ok()?;
    sched.next_after_ms(now_ms, tz)
}

/// Evaluates all `ScheduleState` records against `now_ms` and returns deterministic actions.
pub fn evaluate_schedules(snapshot: &Snapshot, now_ms: u64) -> Vec<ScheduleAction> {
    let mut actions = Vec::new();
    for state in &snapshot.schedule_states {
        if !state.enabled {
            continue;
        }
        let active = schedule_has_active_run(snapshot, &state.id);

        // Drain a queued overlap trigger as soon as the previous run finishes.
        if !active && state.queued_triggers > 0 {
            let next_after = state
                .next_run_at
                .filter(|&t| t > now_ms)
                .or_else(|| compute_next_run_at(&state.cron, state.timezone.as_deref(), now_ms));
            actions.push(ScheduleAction::Trigger {
                schedule_id: state.id.clone(),
                scheduled_at: now_ms,
                next_run_at: next_after,
                consume_queued: true,
            });
            continue;
        }

        let Some(due_at) = state.next_run_at else {
            let next = compute_next_run_at(&state.cron, state.timezone.as_deref(), now_ms);
            if next.is_some() {
                actions.push(ScheduleAction::AdvanceOnly {
                    schedule_id: state.id.clone(),
                    next_run_at: next,
                    clear_queued: false,
                });
            }
            continue;
        };

        if now_ms < due_at {
            continue;
        }

        let next_after = compute_next_run_at(&state.cron, state.timezone.as_deref(), now_ms);
        if now_ms.saturating_sub(due_at) > SCHEDULE_LATE_GRACE_MS {
            // Machine slept or daemon was offline past the grace window: skip missed ticks cleanly.
            actions.push(ScheduleAction::AdvanceOnly {
                schedule_id: state.id.clone(),
                next_run_at: next_after,
                clear_queued: false,
            });
            continue;
        }

        if active {
            match state.overlap {
                ScheduleOverlap::Skip => actions.push(ScheduleAction::SkipOverlap {
                    schedule_id: state.id.clone(),
                    scheduled_at: due_at,
                    next_run_at: next_after,
                }),
                ScheduleOverlap::Queue => actions.push(ScheduleAction::QueueOverlap {
                    schedule_id: state.id.clone(),
                    next_run_at: next_after,
                }),
                ScheduleOverlap::Allow => actions.push(ScheduleAction::Trigger {
                    schedule_id: state.id.clone(),
                    scheduled_at: due_at,
                    next_run_at: next_after,
                    consume_queued: false,
                }),
            }
        } else {
            actions.push(ScheduleAction::Trigger {
                schedule_id: state.id.clone(),
                scheduled_at: due_at,
                next_run_at: next_after,
                consume_queued: false,
            });
        }
    }
    actions
}

/// Deterministic timer action for a first-class [`BotSchedule`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BotScheduleAction {
    /// Advance `next_run_at` without waking the Bot (e.g. initialized, slept past grace window, or Bot disabled).
    AdvanceOnly {
        schedule_id: String,
        next_run_at: Option<u64>,
        last_status: Option<String>,
    },
    /// Fire a due Bot schedule now and advance `next_run_at`.
    Trigger {
        schedule_id: String,
        bot_id: String,
        scheduled_at: u64,
        next_run_at: Option<u64>,
    },
}

/// Evaluates all [`BotSchedule`] records in `snapshot` against `now_ms` and returns deterministic actions.
pub fn evaluate_bot_schedules(snapshot: &Snapshot, now_ms: u64) -> Vec<BotScheduleAction> {
    evaluate_bot_schedules_slice(&snapshot.bot_schedules, &snapshot.bots, now_ms)
}

/// Evaluates an uncapped slice of [`BotSchedule`] records against `bots` and `now_ms`.
pub fn evaluate_bot_schedules_slice(
    schedules: &[BotSchedule],
    bots: &[Bot],
    now_ms: u64,
) -> Vec<BotScheduleAction> {
    let mut actions = Vec::new();
    for sched in schedules {
        if !sched.enabled {
            continue;
        }
        let bot_enabled = bots
            .iter()
            .find(|b| b.id == sched.bot_id)
            .is_some_and(|b| b.enabled);
        let Some(due_at) = sched.next_run_at else {
            let next = compute_next_run_at(&sched.cron, sched.timezone.as_deref(), now_ms);
            if next.is_some() {
                actions.push(BotScheduleAction::AdvanceOnly {
                    schedule_id: sched.id.clone(),
                    next_run_at: next,
                    last_status: None,
                });
            }
            continue;
        };
        if now_ms < due_at {
            continue;
        }
        let next_after = compute_next_run_at(&sched.cron, sched.timezone.as_deref(), now_ms);
        if !bot_enabled {
            actions.push(BotScheduleAction::AdvanceOnly {
                schedule_id: sched.id.clone(),
                next_run_at: next_after,
                last_status: Some("skipped_bot_disabled".to_owned()),
            });
            continue;
        }
        if now_ms.saturating_sub(due_at) > SCHEDULE_LATE_GRACE_MS {
            actions.push(BotScheduleAction::AdvanceOnly {
                schedule_id: sched.id.clone(),
                next_run_at: next_after,
                last_status: Some("skipped_late".to_owned()),
            });
            continue;
        }
        actions.push(BotScheduleAction::Trigger {
            schedule_id: sched.id.clone(),
            bot_id: sched.bot_id.clone(),
            scheduled_at: due_at,
            next_run_at: next_after,
        });
    }
    actions
}

/// Earliest `next_run_at` among enabled [`BotSchedule`] records whose owning Bot is enabled.
pub fn next_bot_schedule_deadline(schedules: &[BotSchedule], bots: &[Bot]) -> Option<u64> {
    schedules
        .iter()
        .filter(|s| s.enabled)
        .filter(|s| bots.iter().any(|b| b.id == s.bot_id && b.enabled))
        .filter_map(|s| s.next_run_at)
        .min()
}

/// Earliest `next_run_at` among enabled `ScheduleState` records.
pub fn next_schedule_deadline(states: &[ScheduleState]) -> Option<u64> {
    states
        .iter()
        .filter(|s| s.enabled)
        .filter_map(|s| {
            if s.queued_triggers > 0 {
                Some(0)
            } else {
                s.next_run_at
            }
        })
        .min()
}

/// Earliest `expires_at` among open `PendingAction` records.
pub fn next_pending_action_deadline(actions: &[PendingAction]) -> Option<u64> {
    actions
        .iter()
        .filter(|a| a.status.is_open())
        .filter_map(|a| a.expires_at)
        .min()
}

/// Earliest wakeup deadline across enabled schedules, Bot schedules, and open `PendingAction` expirations.
pub fn next_timer_deadline(snapshot: &Snapshot) -> Option<u64> {
    [
        next_schedule_deadline(&snapshot.schedule_states),
        next_bot_schedule_deadline(&snapshot.bot_schedules, &snapshot.bots),
        next_pending_action_deadline(&snapshot.pending_actions),
    ]
    .into_iter()
    .flatten()
    .min()
}

/// Next queued Cardless `ScheduledRun` eligible for execution or Agent slot admission.
/// Script-starting runs (`terminal_id.is_none()`) execute without consuming an Agent slot.
pub fn next_scheduled_run(snapshot: &Snapshot, max_agents: usize) -> Option<ScheduledRun> {
    next_scheduled_run_at(snapshot, max_agents, canban_types::now())
}

/// Pure clock-injected variant of [`next_scheduled_run`].
pub fn next_scheduled_run_at(
    snapshot: &Snapshot,
    max_agents: usize,
    now_ms: u64,
) -> Option<ScheduledRun> {
    if let Some(script_run) = snapshot
        .scheduled_runs
        .iter()
        .filter(|r| !r.creates_card && r.state == "queued" && r.terminal_id.is_none())
        .min_by_key(|r| (r.scheduled_at, r.number))
    {
        return Some(script_run.clone());
    }
    if crate::active_count_at(snapshot, now_ms) >= max_agents {
        return None;
    }
    snapshot
        .scheduled_runs
        .iter()
        .filter(|r| !r.creates_card && r.state == "queued" && r.terminal_id.is_some())
        .min_by_key(|r| (r.scheduled_at, r.number))
        .cloned()
}
