//! Scheduled-run idle terminal reclamation status and wake deadlines.
use super::*;

pub(super) const COMPLETED_IDLE_RECLAIM_MS: u64 = 30_000;
pub(super) const SHORT_RECLAIM_WARNING_MS: u64 = 15_000;
pub(super) const LONG_RECLAIM_WARNING_MS: u64 = 30_000;

pub(super) fn reclaim_warning_window_ms(delay_ms: u64) -> u64 {
    if delay_ms <= 60_000 {
        SHORT_RECLAIM_WARNING_MS.min(delay_ms)
    } else {
        LONG_RECLAIM_WARNING_MS.min(delay_ms)
    }
}

impl AppServer {
    pub(super) fn compute_reclaim_status(
        &self,
        snapshot: &Snapshot,
        at: u64,
    ) -> Vec<TerminalReclaimStatus> {
        let idle_minutes = self.config().scheduler.idle_minutes;
        let mut out = Vec::new();
        for run in &snapshot.scheduled_runs {
            if run.creates_card {
                continue;
            }
            let Some(tid) = run.terminal_id.as_deref() else {
                continue;
            };
            let Some(rt) = snapshot
                .terminals
                .iter()
                .find(|t| t.id == tid)
                .and_then(|t| t.runtime.as_ref())
            else {
                continue;
            };
            if rt.state == "finished" {
                continue;
            }
            let auto_reclaiming = run.close_requested_at.is_some() || rt.state == "closing";
            let paused = !auto_reclaiming && self.presence.is_protected(tid, None, at);
            let track = self.presence.get_scheduled_track(tid);
            let interactive_followup = track.as_ref().is_some_and(|t| t.interactive_followup);
            let (deadline_at, reclaiming_soon) = if !auto_reclaiming
                && !paused
                && matches!(run.state.as_str(), "completed" | "failed")
                && idle_minutes > 0
                && !matches!(
                    rt.agent_status.as_deref(),
                    Some("working" | "running" | "blocked")
                ) {
                let last_viewed = self.presence.last_viewed_at(tid, None, at);
                let delay_ms = if interactive_followup {
                    Some(idle_minutes.saturating_mul(60_000))
                } else if last_viewed > 0 {
                    Some(COMPLETED_IDLE_RECLAIM_MS)
                } else {
                    None
                };
                if let Some(delay_ms) = delay_ms {
                    let anchor = track
                        .as_ref()
                        .and_then(|t| t.idle_since)
                        .unwrap_or(0)
                        .max(last_viewed)
                        .max(run.completed_at.unwrap_or(0));
                    if anchor > 0 {
                        let deadline = anchor.saturating_add(delay_ms);
                        let warn_window = reclaim_warning_window_ms(delay_ms);
                        (Some(deadline), at >= deadline.saturating_sub(warn_window))
                    } else {
                        (None, false)
                    }
                } else {
                    (None, false)
                }
            } else {
                (None, false)
            };
            out.push(TerminalReclaimStatus {
                terminal_id: tid.to_owned(),
                paused,
                reclaiming_soon,
                auto_reclaiming,
                interactive_followup,
                deadline_at,
            });
        }
        out
    }

    pub(super) fn populate_reclaim_status(&self, snapshot: &mut Snapshot) {
        let at = self.now_ms();
        self.presence.prune_expired(at);
        snapshot.reclaim_status = self.compute_reclaim_status(snapshot, at);
    }

    pub(super) fn reclaim_wake_deadline(&self, snapshot: &Snapshot, at: u64) -> Option<u64> {
        self.presence.prune_expired(at);
        let mut earliest = self.presence.next_expiry(at);
        let mut consider = |ts: u64| {
            earliest = Some(earliest.map_or(ts, |cur| cur.min(ts)));
        };
        let idle_minutes = self.config().scheduler.idle_minutes;
        if idle_minutes == 0 {
            return earliest;
        }
        for run in &snapshot.scheduled_runs {
            if run.creates_card
                || !matches!(run.state.as_str(), "completed" | "failed")
                || run.close_requested_at.is_some()
            {
                continue;
            }
            let Some(tid) = run.terminal_id.as_deref() else {
                continue;
            };
            let Some(rt) = snapshot
                .terminals
                .iter()
                .find(|t| t.id == tid)
                .and_then(|t| t.runtime.as_ref())
            else {
                continue;
            };
            if rt.state == "finished"
                || rt.state == "closing"
                || matches!(
                    rt.agent_status.as_deref(),
                    Some("working" | "running" | "blocked")
                )
            {
                continue;
            }
            if self.presence.is_protected(tid, None, at) {
                continue;
            }
            let last_viewed = self.presence.last_viewed_at(tid, None, at);
            let track = self.presence.get_scheduled_track(tid);
            let interactive_followup = track.as_ref().is_some_and(|t| t.interactive_followup);
            let delay_ms = if interactive_followup {
                Some(idle_minutes.saturating_mul(60_000))
            } else if last_viewed > 0 {
                Some(COMPLETED_IDLE_RECLAIM_MS)
            } else {
                None
            };
            if let Some(delay_ms) = delay_ms {
                let anchor = track
                    .as_ref()
                    .and_then(|t| t.idle_since)
                    .unwrap_or(0)
                    .max(last_viewed)
                    .max(run.completed_at.unwrap_or(0));
                if anchor > 0 {
                    let deadline = anchor.saturating_add(delay_ms);
                    let warn_at = deadline.saturating_sub(reclaim_warning_window_ms(delay_ms));
                    if at < warn_at {
                        consider(warn_at.saturating_add(1));
                    } else if at < deadline {
                        consider(deadline.saturating_add(1));
                    } else {
                        consider(at.saturating_add(5_000));
                    }
                }
            }
        }
        earliest
    }
}
