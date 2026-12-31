//! Domain-owned Runtime, Herdr, Scheduler, Workflow, GitHub Polling, Timeline Parity,
//! and Snapshot Boundedness oracle.

use anyhow::{Context, Result, bail, ensure};
use canban_types::{
    Card, Clock, ExecutionTrigger, HostConnectionState, Snapshot, SyncItemState, TerminalEntry,
    WorkflowRun, WorkflowStep,
};
use rusqlite::Connection;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::Ordering,
};

use super::{
    StepSnapshotCache, entity_belongs_to_host, normalize_client_host_id, strip_host_prefix,
};
use crate::world::SimWorld;

/// Owns Herdr protection/slot-release state and GitHub polling/backoff baselines, and verifies
/// runtime, scheduler, workflow, post-bounce recovery, reboot, and snapshot boundedness invariants.
#[derive(Default)]
pub struct RuntimeWorkflowOracle {
    /// Terminals currently marked as protected (viewer active / working / human gate).
    /// Maps `(host_name, herdr_terminal_addr)` -> expected max `sent_inputs` count while protected.
    protected_terminals: BTreeMap<(String, String), usize>,
    /// Bound `(host_name, terminal_id, attempt_number)` agent runs observed with a verified
    /// slot-releasing status (`"idle" | "done" | "blocked" | "error"`). Once an attempt releases
    /// its scheduler admission slot, the scheduler may legitimately admit new runs up to
    /// `max_agents`; if that same attempt later flips to `"unknown"` (Herdr offline/stale) or
    /// resumes `"working"`/`"closing"`, `active_count_at` counts it to pause *further* admissions
    /// without indicating scheduler over-admission. Keying by `attempt_number` ensures any later
    /// re-admission on the same `TerminalEntry` (`promote_pending` / `continue_assignment`) is
    /// still strictly checked against `max_agents`.
    slot_released_terminals: BTreeSet<(String, String, u32)>,
    /// Cardless `(host_name, scheduled_run_id)` runs observed in a slot-releasing `"blocked"`
    /// state. Mirrors `slot_released_terminals` for cardless `ScheduledRun`s (`!creates_card`),
    /// which release their admission slot while `"blocked"` and conservatively recount if Herdr
    /// later reports `"working"` again.
    slot_released_scheduled_runs: BTreeSet<(String, String)>,
    /// Observed `(blocked_until_ms, host_request_count)` per server host while GitHub
    /// `RateLimitState` is actively backing off, verifying zero requests during backoff.
    gh_blocked_baseline: BTreeMap<String, (u64, u64)>,
    /// Observed `(repo, pr_number) -> baseline reviews+comments request count` after a PR
    /// is observed closed, verifying closed PRs are never repeatedly polled for reviews/comments.
    gh_closed_pr_baselines: BTreeMap<(String, u64), u64>,
    /// Memoized `(host_name -> (state_revision_cursor, ephemeral_counts))` for
    /// `check_snapshot_boundedness` so unchanged revisions skip redundant full `Snapshot` JSON
    /// serialization on intermediate steps (every revision change and quiescence still check).
    checked_snapshot_json_cursors:
        BTreeMap<String, (serde_json::Value, usize, usize, usize, usize)>,
}

impl RuntimeWorkflowOracle {
    /// Registers a Herdr terminal as protected against unsolicited inputs or kills, snapshotting
    /// its current `sent_inputs` count on `host_name`.
    pub fn protect_terminal(
        &mut self,
        world: &SimWorld,
        host_name: &str,
        herdr_addr: impl Into<String>,
    ) {
        let addr = herdr_addr.into();
        let current_sends = world
            .herdr(host_name)
            .map(|h| {
                h.sent_inputs()
                    .iter()
                    .filter(|s| s.terminal == addr)
                    .count()
            })
            .unwrap_or(0);
        self.protected_terminals
            .insert((host_name.to_owned(), addr), current_sends);
    }

    pub fn unprotect_terminal(&mut self, host_name: &str, herdr_addr: &str) {
        self.protected_terminals
            .remove(&(host_name.to_owned(), herdr_addr.to_owned()));
    }

    /// Snapshots the baseline PR + `reviews` + `comments` request count for a closed PR so
    /// `check_github_polling_invariants` can assert zero repeated background polling.
    pub fn record_closed_pr(&mut self, world: &SimWorld, repo: &str, number: u64) {
        let stats = world.github.stats();
        let baseline = stats.requests_for_path(&format!("/repos/{repo}/pulls/{number}"))
            + stats.requests_for_path(&format!("/repos/{repo}/pulls/{number}/reviews"))
            + stats.requests_for_path(&format!("/repos/{repo}/issues/{number}/comments"))
            + stats.requests_for_path(&format!("/repos/{repo}/pulls/{number}/comments"));
        self.gh_closed_pr_baselines
            .insert((repo.to_owned(), number), baseline);
    }

    /// Universal GitHub polling efficiency & rate-limit backoff oracle:
    /// 1. Zero GitHub requests from a host while its `RateLimitState` is actively backing off.
    /// 2. Bounded non-304 and total GitHub requests per simulated minute (catches tight-loop overruns).
    /// 3. Zero repeated `/pulls/{n}` / `reviews` / `comments` polling on tracked closed PRs.
    pub fn check_github_polling_invariants(&mut self, world: &SimWorld) -> Result<()> {
        world.hit("oracle.github_polling_checked");
        let stats = world.github.stats();

        // 1. Rate-limit backoff invariant.
        for (host_name, handle) in &world.servers {
            let Some(server) = handle.server() else {
                self.gh_blocked_baseline.remove(host_name);
                continue;
            };
            let now_ms = server.now_ms();
            if let Some(until) = server.github_rate_limit_blocked_until(now_ms) {
                let cur_reqs = stats.requests_for_host(host_name);
                if let Some(&(prev_until, prev_reqs)) = self.gh_blocked_baseline.get(host_name) {
                    if cur_reqs < prev_reqs {
                        // `reset_stats()` was called; re-anchor baseline cleanly.
                        self.gh_blocked_baseline
                            .insert(host_name.clone(), (until, cur_reqs));
                    } else if now_ms < prev_until {
                        // Still inside the previously observed backoff window: ZERO requests allowed,
                        // even if `until` would have been extended by another 429/403!
                        ensure!(
                            cur_reqs == prev_reqs,
                            "[{host_name}] GITHUB RATE-LIMIT BACKOFF VIOLATION: sent {} request(s) while blocked (now_ms={now_ms} < prev_until={prev_until}, cur_until={until})",
                            cur_reqs - prev_reqs
                        );
                        if until > prev_until {
                            self.gh_blocked_baseline
                                .insert(host_name.clone(), (until, cur_reqs));
                        }
                    } else {
                        self.gh_blocked_baseline
                            .insert(host_name.clone(), (until, cur_reqs));
                    }
                } else {
                    self.gh_blocked_baseline
                        .insert(host_name.clone(), (until, cur_reqs));
                }
            } else {
                self.gh_blocked_baseline.remove(host_name);
            }
        }

        // 2. Request budget / efficiency invariant (catches both non-304 and 304 tight-loop storms).
        let elapsed_mins = world.elapsed_ms() / 60_000;
        let non_304 = stats.non_304_requests();
        let max_non_304 = 150_u64.saturating_add(elapsed_mins.saturating_mul(30));
        ensure!(
            non_304 <= max_non_304,
            "GITHUB REQUEST BUDGET VIOLATION: non-304 requests ({non_304}) exceeded budget ({max_non_304}) over {elapsed_mins} simulated min(s): {:?}",
            stats.requests_by_prefix
        );
        let max_total = 350_u64.saturating_add(elapsed_mins.saturating_mul(30));
        ensure!(
            stats.total_requests <= max_total,
            "GITHUB TOTAL REQUEST BUDGET VIOLATION: total requests ({}) exceeded budget ({max_total}) over {elapsed_mins} simulated min(s): {:?}",
            stats.total_requests,
            stats.requests_by_prefix
        );

        // 3. Closed-PR polling invariant (PR endpoint + reviews/comments).
        for ((repo, number), &baseline) in &self.gh_closed_pr_baselines {
            let cur = stats.requests_for_path(&format!("/repos/{repo}/pulls/{number}"))
                + stats.requests_for_path(&format!("/repos/{repo}/pulls/{number}/reviews"))
                + stats.requests_for_path(&format!("/repos/{repo}/issues/{number}/comments"))
                + stats.requests_for_path(&format!("/repos/{repo}/pulls/{number}/comments"));
            ensure!(
                cur <= baseline,
                "CLOSED PR POLLING VIOLATION: closed PR {repo}#{number} fetched {} extra PR/reviews/comments request(s) after closure (baseline={baseline}, cur={cur})",
                cur - baseline
            );
        }

        Ok(())
    }

    /// Universal quiescence reboot invariants for Herdr terminals and `max_agents` scheduler slots:
    /// 1. Zero `TerminalEntry` with `connection == "connected"` whose `core_id != current_herdr_core_id`.
    /// 2. Zero `max_agents` slot leak (`canban_scheduler::active_count_at == 0`) when no active
    ///    ACP prompt, open permission action, or live Herdr slot PTY exists at quiescence.
    pub(super) fn check_quiescent_reboot_invariants_cached(
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        let mut checked_terminals = false;
        let mut checked_slots = false;
        for (host_name, handle) in &world.servers {
            if handle.server().is_none() {
                continue;
            }
            let Some(snap) = cache.server(host_name) else {
                continue;
            };
            // Always verify full Snapshot JSON boundedness unconditionally at quiescence,
            // independent of step-level revision memoization.
            Self::check_snapshot_json_boundedness(host_name, cache)?;
            let current_core_id = handle.herdr.core_id();
            for term in &snap.terminals {
                if let Some(rt) = term.runtime.as_ref()
                    && rt.connection == "connected"
                    && let Some(cid) = rt.core_id.as_deref()
                    && !cid.is_empty()
                {
                    ensure!(
                        cid == current_core_id,
                        "[{host_name}] STALE CONNECTED TERMINAL AT QUIESCENCE: terminal '{}' has connection='connected' with stale core_id='{}' != current herdr core_id='{}'",
                        term.id,
                        cid,
                        current_core_id
                    );
                }
            }
            checked_terminals = true;

            let active_prompts: usize = handle
                .acp
                .state()
                .lock()
                .unwrap()
                .active_prompts_by_thread
                .values()
                .sum();
            let has_open_permission = snap
                .pending_actions
                .iter()
                .any(|a| a.status.is_open() && a.kind == "permission");
            let live_herdr_addrs: BTreeSet<String> =
                handle.herdr.terminal_addresses().into_iter().collect();
            let has_live_herdr_slot = snap.terminals.iter().any(|t| {
                t.runtime
                    .as_ref()
                    .and_then(|r| r.terminal.as_deref())
                    .is_some_and(|addr| live_herdr_addrs.contains(addr))
                    && (snap.configuration_sessions.iter().any(|s| s.id == t.id)
                        || snap.merge_batches.iter().any(|b| b.id == t.id)
                        || snap
                            .scheduled_runs
                            .iter()
                            .any(|r| r.terminal_id.as_deref() == Some(t.id.as_str())))
            });
            if active_prompts == 0 && !has_open_permission && !has_live_herdr_slot {
                let active_slots = canban_scheduler::active_count_at(snap, handle.clock.now_ms());
                ensure!(
                    active_slots == 0,
                    "[{host_name}] MAX_AGENTS SLOT LEAK AT QUIESCENCE: active_count_at={active_slots} with 0 active ACP prompts, 0 open permissions, and 0 live Herdr slot PTYs (active_acp={}, config_sessions={:?}, merge_batches={:?}, scheduled_runs={:?})",
                    snap.acp_sessions
                        .iter()
                        .filter(|s| s.state.is_active())
                        .count(),
                    snap.configuration_sessions
                        .iter()
                        .map(|s| (&s.id, &s.state))
                        .collect::<Vec<_>>(),
                    snap.merge_batches
                        .iter()
                        .map(|b| (&b.id, &b.state, &b.thread_id))
                        .collect::<Vec<_>>(),
                    snap.scheduled_runs
                        .iter()
                        .map(|r| (&r.id, &r.state, &r.terminal_id))
                        .collect::<Vec<_>>(),
                );
                checked_slots = true;
            }
        }
        if checked_terminals {
            world.hit("oracle.reboot_terminal_core_id_checked");
        }
        if checked_slots {
            world.hit("oracle.reboot_zero_slot_leak_checked");
        }
        Ok(())
    }

    /// Zero-network quiescent Comments & `TimelineEvent` integrity + `ReadCache` parity check:
    /// 1. Asserts every live server's SQLite event journal has zero duplicate `(card_id, id)` or
    ///    `(card_id, sequence)` rows and strictly increasing per-card sequences.
    /// 2. For every client and connected remote host, checks any cached `timeline.list` response
    ///    in `ReadCache` against Server DB for zero duplicate/ghost rows and exact `(id, sequence,
    ///    kind, message)` content parity (and full parity when cache reaches server `highwater`).
    pub(super) fn check_task_timeline_parity_cached(
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        let mut checked_any = false;
        let mut server_events_by_host: BTreeMap<
            String,
            BTreeMap<String, Vec<canban_types::Event>>,
        > = BTreeMap::new();

        for (host_name, handle) in &world.servers {
            let Some(server) = handle.server() else {
                continue;
            };
            let Ok(all_events) = server.events() else {
                continue;
            };
            let mut by_card: BTreeMap<String, Vec<canban_types::Event>> = BTreeMap::new();
            for ev in all_events {
                if ev.card_id.is_empty() {
                    continue;
                }
                by_card.entry(ev.card_id.clone()).or_default().push(ev);
            }
            for (cid, evs) in &mut by_card {
                evs.sort_by_key(|e| e.sequence);
                let mut seen_ids = BTreeSet::new();
                let mut seen_seqs = BTreeSet::new();
                for (idx, ev) in evs.iter().enumerate() {
                    ensure!(
                        seen_ids.insert(ev.id.as_str()),
                        "[{host_name}][card:{cid}] SERVER TIMELINE DUPLICATE EVENT ID: '{}'",
                        ev.id
                    );
                    ensure!(
                        seen_seqs.insert(ev.sequence),
                        "[{host_name}][card:{cid}] SERVER TIMELINE DUPLICATE SEQUENCE: {}",
                        ev.sequence
                    );
                    if idx > 0 {
                        ensure!(
                            ev.sequence > evs[idx - 1].sequence,
                            "[{host_name}][card:{cid}] SERVER TIMELINE OUT OF ORDER: {} -> {}",
                            evs[idx - 1].sequence,
                            ev.sequence
                        );
                    }
                }
                checked_any = true;
            }
            server_events_by_host.insert(host_name.clone(), by_card);
        }

        for client_name in world.client_names() {
            let Some(client) = world.client_named(&client_name) else {
                continue;
            };
            let Some(merged) = cache.client(&client_name) else {
                continue;
            };
            let summaries = world.client_host_summaries_on(&client_name);
            let sync_items = world.client_sync_items_on(&client_name);
            let conflict_cards: BTreeSet<(String, String)> = sync_items
                .iter()
                .filter(|it| matches!(it.state, SyncItemState::Conflict | SyncItemState::Failed))
                .map(|it| {
                    (
                        normalize_client_host_id(&it.host_id),
                        strip_host_prefix(&it.card_id),
                    )
                })
                .collect();

            for (host_name, by_card) in &server_events_by_host {
                let client_host_id = if host_name == "local-server" {
                    "local"
                } else {
                    host_name.as_str()
                };
                if client_host_id == "local" {
                    continue;
                }
                if let Some(summary) = summaries.iter().find(|s| s.id == client_host_id)
                    && !matches!(summary.connection, HostConnectionState::Connected { .. })
                {
                    continue;
                }
                for c in &merged.cards {
                    if !entity_belongs_to_host(merged, &c.id, client_host_id) {
                        continue;
                    }
                    let raw_cid = strip_host_prefix(&c.id);
                    if conflict_cards.contains(&(client_host_id.to_owned(), raw_cid.clone())) {
                        continue;
                    }
                    let Some(cached_val) = client.read_cached_response(
                        "timeline.list",
                        &serde_json::json!({ "card_id": c.id }),
                        Some(c.project_id.as_str()),
                    ) else {
                        continue;
                    };
                    let cached_events: Vec<canban_types::Event> = serde_json::from_value(
                        cached_val
                            .get("events")
                            .cloned()
                            .unwrap_or_else(|| serde_json::json!([])),
                    )
                    .with_context(|| {
                        format!(
                            "[{client_name}][{host_name}] failed to parse ReadCache timeline.list for card '{raw_cid}'"
                        )
                    })?;
                    let srv_events = by_card.get(&raw_cid).map(Vec::as_slice).unwrap_or(&[]);
                    let ctx =
                        format!("{client_name}][{host_name}][read_cache][timeline][card:{raw_cid}");

                    // Always enforce zero duplicates & monotonic order in ReadCache timeline.
                    let mut seen_ids = BTreeSet::new();
                    let mut seen_seqs = BTreeSet::new();
                    for (idx, ce) in cached_events.iter().enumerate() {
                        ensure!(
                            seen_ids.insert(strip_host_prefix(&ce.id)),
                            "[{ctx}] READ_CACHE DUPLICATE TIMELINE EVENT ID: '{}'",
                            ce.id
                        );
                        ensure!(
                            seen_seqs.insert(ce.sequence),
                            "[{ctx}] READ_CACHE DUPLICATE TIMELINE SEQUENCE: {}",
                            ce.sequence
                        );
                        if idx > 0 {
                            ensure!(
                                ce.sequence > cached_events[idx - 1].sequence,
                                "[{ctx}] READ_CACHE TIMELINE OUT OF ORDER: {} -> {}",
                                cached_events[idx - 1].sequence,
                                ce.sequence
                            );
                        }
                    }

                    let srv_highwater = srv_events.last().map(|e| e.sequence).unwrap_or(0);
                    let cli_highwater = cached_events.last().map(|e| e.sequence).unwrap_or(0);
                    if cli_highwater == srv_highwater {
                        let first_seq = cached_events.first().map(|e| e.sequence).unwrap_or(0);
                        let srv_tail: Vec<canban_types::Event> = srv_events
                            .iter()
                            .filter(|e| e.sequence >= first_seq)
                            .cloned()
                            .collect();
                        assert_task_timeline_events_parity(&srv_tail, &cached_events, &ctx)?;
                    } else {
                        let srv_by_seq: BTreeMap<u64, &canban_types::Event> =
                            srv_events.iter().map(|e| (e.sequence, e)).collect();
                        for ce in &cached_events {
                            let Some(se) = srv_by_seq.get(&ce.sequence) else {
                                bail!(
                                    "[{ctx}] READ_CACHE GHOST TIMELINE EVENT: id='{}' seq={} does not exist on server",
                                    ce.id,
                                    ce.sequence
                                );
                            };
                            ensure!(
                                strip_host_prefix(&ce.id) == strip_host_prefix(&se.id)
                                    && ce.kind == se.kind
                                    && ce.message == se.message,
                                "[{ctx}] READ_CACHE TIMELINE CONTENT MISMATCH at seq {}: server=({:?},{:?},{:?}) client=({:?},{:?},{:?})",
                                ce.sequence,
                                se.id,
                                se.kind,
                                se.message,
                                ce.id,
                                ce.kind,
                                ce.message
                            );
                        }
                    }
                    checked_any = true;
                }
            }
        }

        if checked_any {
            world.hit("oracle.task_timeline_parity_checked");
        }
        Ok(())
    }

    /// Ensures no cardless `ScheduledRun` remains zombied in `running`/`working`/`blocked`
    /// after its Herdr terminal was marked `connection == "replaced"` (Core identity changed),
    /// and that no replaced cardless scheduled terminal stays open in `state != "finished"`.
    pub(super) fn check_no_zombie_replaced_schedules(
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        for (host_name, handle) in &world.servers {
            if handle.server().is_none() {
                continue;
            }
            let Some(snap) = cache.server(host_name) else {
                continue;
            };
            for r in snap.scheduled_runs.iter().filter(|r| !r.creates_card) {
                let Some(tid) = r.terminal_id.as_deref() else {
                    ensure!(
                        r.state != "blocked",
                        "[{host_name}] ZOMBIE SCHEDULED RUN: cardless run {} remained blocked without a terminal",
                        r.id
                    );
                    continue;
                };
                let rt_opt = snap
                    .terminals
                    .iter()
                    .find(|t| t.id == tid)
                    .and_then(|t| t.runtime.as_ref());
                let Some(rt) = rt_opt else {
                    ensure!(
                        !matches!(r.state.as_str(), "running" | "working" | "blocked"),
                        "[{host_name}] ZOMBIE SCHEDULED RUN: cardless run {} remained {:?} after terminal {} disappeared",
                        r.id,
                        r.state,
                        tid
                    );
                    continue;
                };
                if rt.connection == "replaced" {
                    ensure!(
                        !matches!(r.state.as_str(), "running" | "working" | "blocked"),
                        "[{host_name}] ZOMBIE SCHEDULED RUN: cardless run {} remained in state {:?} after terminal {} entered connection=\"replaced\"",
                        r.id,
                        r.state,
                        tid
                    );
                    ensure!(
                        rt.state == "finished",
                        "[{host_name}] ZOMBIE SCHEDULED TERMINAL: terminal {} for replaced scheduled run {} remained in runtime.state={:?}",
                        tid,
                        r.id,
                        rt.state
                    );
                }
                if r.state == "blocked" {
                    ensure!(
                        rt.state != "finished",
                        "[{host_name}] ZOMBIE BLOCKED SCHEDULED RUN: cardless run {} remained blocked after terminal {} finished",
                        r.id,
                        tid
                    );
                }
            }
        }
        world.hit("oracle.no_zombie_replaced_schedules_checked");
        Ok(())
    }

    /// #7: Active agent counts in `merged_runtime_state()` match `canban_scheduler::active_count_at`
    /// identically for both local and remote hosts across the UNION of computed & reported host keys
    /// on ALL live clients, cross-checked against `scheduler.max_agents`, Herdr terminal binding
    /// exclusivity, and `protected_terminals` safety!
    pub(super) fn check_herdr_runtime_parity_cached(
        &mut self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        let local_now_ms = world
            .server("local-server")
            .map(|s| s.now_ms())
            .unwrap_or_else(|| world.now_ms());
        let client_now_ms = world.now_ms();
        for client_name in world.client_names() {
            let rt = world.client_merged_runtime_on(&client_name)?;
            let merged = cache
                .client(&client_name)
                .with_context(|| format!("missing cached snapshot for client '{client_name}'"))?;
            let mut per_host: BTreeMap<String, Snapshot> = BTreeMap::new();
            for t in &rt.terminals {
                let host = rt
                    .terminal_hosts
                    .get(&t.id)
                    .cloned()
                    .unwrap_or_else(|| "local".into());
                per_host.entry(host).or_default().terminals.push(t.clone());
            }
            for cs in &merged.configuration_sessions {
                let host = merged.client.host_for(&cs.id).unwrap_or("local").to_owned();
                per_host
                    .entry(host)
                    .or_default()
                    .configuration_sessions
                    .push(cs.clone());
            }
            for mb in &merged.merge_batches {
                let host = merged.client.host_for(&mb.id).unwrap_or("local").to_owned();
                per_host
                    .entry(host)
                    .or_default()
                    .merge_batches
                    .push(mb.clone());
            }
            for sr in &merged.scheduled_runs {
                let host = if !sr.host_id.is_empty() {
                    sr.host_id.clone()
                } else {
                    merged.client.host_for(&sr.id).unwrap_or("local").to_owned()
                };
                per_host
                    .entry(host)
                    .or_default()
                    .scheduled_runs
                    .push(sr.clone());
            }

            for s in &merged.acp_sessions {
                let host = merged
                    .client
                    .host_for(&s.id)
                    .map(str::to_owned)
                    .or_else(|| {
                        canban_types::split_qualified_host_id(&s.id).map(|(h, _)| h.to_owned())
                    })
                    .unwrap_or_else(|| "local".into());
                per_host
                    .entry(host)
                    .or_default()
                    .acp_sessions
                    .push(s.clone());
            }

            let mut computed: BTreeMap<String, usize> = BTreeMap::new();
            for (host, host_snap) in &per_host {
                let host_now = if host == "local" {
                    local_now_ms
                } else {
                    client_now_ms
                };
                let count = canban_scheduler::active_count_at(host_snap, host_now);
                if count > 0 {
                    computed.insert(host.clone(), count);
                }
            }

            // Check UNION of computed and reported host keys (so stale non-zero reported counts are caught!).
            let all_hosts: BTreeSet<String> = computed
                .keys()
                .chain(rt.host_active_agents.keys())
                .cloned()
                .collect();
            for host in all_hosts {
                let expected = computed.get(&host).copied().unwrap_or(0);
                let reported = rt.host_active_agents.get(&host).copied().unwrap_or(0);
                ensure!(
                    reported == expected,
                    "[{client_name}][{host}] merged_runtime_state active_agents mismatch: reported={reported}, computed={expected}"
                );
            }
        }

        // Cross-check scheduler `active_count_at`, `max_agents`, and Herdr binding exclusivity per server.
        for (host_name, handle) in &world.servers {
            let Some(server) = handle.server() else {
                continue;
            };
            let Some(srv_snap) = cache.server(host_name) else {
                continue;
            };
            let srv_now = server.now_ms();
            let max_agents = server.config().scheduler.max_agents;
            self.check_server_scheduler_bounds(
                host_name,
                srv_snap,
                srv_now,
                max_agents,
                "step_invariants",
            )?;

            // Terminal binding exclusivity: at most 1 live non-finished AgentRun per (core_id, herdr_addr).
            let mut live_bindings: BTreeMap<(String, String), String> = BTreeMap::new();
            let current_core = handle.herdr.core_id();
            for t in &srv_snap.terminals {
                let Some(agent) = t.agent.as_ref() else {
                    continue;
                };
                if agent.finished() {
                    continue;
                }
                if let Some(addr) = agent.terminal.as_deref() {
                    let core = agent.core_id.clone().unwrap_or_default();
                    let key = (core.clone(), addr.to_owned());
                    if let Some(existing_tid) = live_bindings.insert(key, t.id.clone()) {
                        bail!(
                            "[{host_name}] Herdr terminal binding exclusivity violated: ({core}, {addr}) bound to both {existing_tid} and {}",
                            t.id
                        );
                    }
                    if agent.connection_state == "connected" && core == current_core {
                        ensure!(
                            handle.herdr.terminal_record(addr).is_some(),
                            "[{host_name}] connected AgentRun {} references missing Herdr terminal {addr} on core {current_core}",
                            t.id
                        );
                    }
                }
            }
        }

        // Enforce `protected_terminals`: zero unsolicited sent_inputs beyond snapshot & zero kills!
        for ((host_name, herdr_addr), &max_sends) in &self.protected_terminals {
            let Some(handle) = world.servers.get(host_name) else {
                continue;
            };
            let actual_sends = handle
                .herdr
                .sent_inputs()
                .iter()
                .filter(|s| s.terminal == *herdr_addr)
                .count();
            ensure!(
                actual_sends <= max_sends,
                "[{host_name}] SAFETY VIOLATION: protected terminal {herdr_addr} received unsolicited input (sends={actual_sends} > allowed={max_sends})"
            );
            ensure!(
                !handle.herdr.killed_terminals().contains(herdr_addr),
                "[{host_name}] SAFETY VIOLATION: protected terminal {herdr_addr} was killed!"
            );
        }
        Ok(())
    }

    /// Verifies `admitted_active <= max_agents` on a single live server snapshot, accounting for
    /// previously slot-released PTYs/scheduled runs and user-adopted interactive PTYs per
    /// `crates/scheduler/src/lib.rs`.
    pub fn check_server_scheduler_bounds(
        &mut self,
        host_name: &str,
        srv_snap: &Snapshot,
        srv_now: u64,
        max_agents: usize,
        step_label: &str,
    ) -> Result<()> {
        let srv_active = canban_scheduler::active_count_at(srv_snap, srv_now);
        // Per `crates/scheduler/src/lib.rs:123`: `max_agents` is an automatic admission
        // budget, not a hard cap on retained/previously-idle or user-adopted interactive PTYs:
        // 1. When a bound Agent PTY releases its admission slot via a verified
        //    `"idle" | "done" | "blocked" | "error"` status, the scheduler may legitimately
        //    admit up to `max_agents` new runs. If that previously slot-released PTY later
        //    flips to `"unknown"` (Herdr offline / stale observation) or resumes
        //    `"working"`/`"closing"`, `active_count_at` conservatively recounts it to pause
        //    *further* admissions without implying the scheduler over-admitted.
        // 2. `card.adopt` (`crates/app-server/src/adoption.rs`) intentionally binds an
        //    already-running standalone interactive PTY (`ExecutionTrigger::Interactive`,
        //    empty `input_path`/`instruction`, or attached to an adopted `WorkflowRun`)
        //    without checking `max_agents`, while `active_count_at` counts it to pause
        //    *further* automatic admissions. Automatic Workflow / StageEntry / Cron / Merge /
        //    `agent.open` admissions remain strictly bounded by `max_agents`.
        let mut slot_released_recounted = 0usize;
        let mut adopted_interactive_active = 0usize;
        for t in &srv_snap.terminals {
            let Some(a) = t.agent.as_ref() else {
                continue;
            };
            let key = (host_name.to_owned(), t.id.clone(), a.number);
            if a.finished() {
                self.slot_released_terminals.remove(&key);
                continue;
            }
            if a.terminal.is_none() {
                continue;
            }
            let runtime_status = a.runtime_status_at(srv_now);
            let observed_status = a
                .observed
                .as_ref()
                .and_then(|v| v["status"]["state"].as_str());
            let is_slot_releasing = matches!(runtime_status, "blocked" | "idle" | "done" | "error")
                || observed_status
                    .is_some_and(|s| matches!(s, "blocked" | "idle" | "done" | "error"));
            if is_slot_releasing {
                self.slot_released_terminals.insert(key.clone());
            }
            let counts_as_bound_active = a.close_state == "closing"
                || !matches!(
                    runtime_status,
                    "closed" | "blocked" | "idle" | "done" | "error"
                );
            if !counts_as_bound_active {
                continue;
            }
            let is_adopted_interactive = a.trigger == ExecutionTrigger::Interactive
                && ((a.input_path.is_empty() && a.instruction.is_empty())
                    || a.workflow_run_id.as_deref().is_some_and(|wf_id| {
                        srv_snap.workflow_runs.iter().any(|r| {
                            r.id == wf_id
                                && r.inputs.get("adopted").and_then(serde_json::Value::as_bool)
                                    == Some(true)
                                && r.terminal_id.as_deref() == Some(t.id.as_str())
                        })
                    }));
            if is_adopted_interactive {
                adopted_interactive_active += 1;
            } else if matches!(a.state.as_str(), "completed" | "backlog")
                || self.slot_released_terminals.contains(&key)
            {
                slot_released_recounted += 1;
            }
        }
        for r in &srv_snap.scheduled_runs {
            if r.creates_card {
                continue;
            }
            let key = (host_name.to_owned(), r.id.clone());
            let finished = matches!(
                r.state.as_str(),
                "completed" | "failed" | "cancelled" | "skipped"
            );
            if finished || r.terminal_id.is_none() {
                self.slot_released_scheduled_runs.remove(&key);
                continue;
            }
            let runtime_blocked = r
                .terminal_id
                .as_deref()
                .and_then(|tid| srv_snap.terminals.iter().find(|t| t.id == tid))
                .and_then(|t| t.runtime.as_ref())
                .and_then(|rt| rt.agent_status.as_deref())
                == Some("blocked");
            if r.state == "blocked" || runtime_blocked {
                self.slot_released_scheduled_runs.insert(key.clone());
            }
            let counts_as_active = matches!(
                r.state.as_str(),
                "starting" | "unknown" | "running" | "working"
            );
            if counts_as_active && self.slot_released_scheduled_runs.contains(&key) {
                slot_released_recounted += 1;
            }
        }
        let admitted_active = srv_active
            .saturating_sub(slot_released_recounted)
            .saturating_sub(adopted_interactive_active);
        ensure!(
            admitted_active <= max_agents,
            "[{host_name}] ONLINE SCHEDULER BOUNDS VIOLATION at {step_label}: admitted active count ({admitted_active}, total active_count_at={srv_active}, slot_released_recounted={slot_released_recounted}, adopted_interactive_active={adopted_interactive_active}) exceeded max_agents ({max_agents})"
        );
        Ok(())
    }

    /// Fast per-step workflow bounds check on a single live server snapshot:
    /// - At most 1 active `WorkflowRun` per card/task (`single active run per task`).
    /// - `waiting_approval` runs reference an existing `Card` with `human_gate.is_some()`.
    /// - `waiting_agent` runs with `terminal_id` reference an existing `TerminalEntry`.
    /// - Active runs point to a defined step and respect `max_steps`.
    pub fn check_server_workflow_bounds(
        host_name: &str,
        snap: &Snapshot,
        step_label: &str,
    ) -> Result<()> {
        let cards_by_id: BTreeMap<&str, &Card> =
            snap.cards.iter().map(|c| (c.id.as_str(), c)).collect();
        let terms_by_id: BTreeMap<&str, &TerminalEntry> =
            snap.terminals.iter().map(|t| (t.id.as_str(), t)).collect();
        let mut active_runs_per_card: BTreeMap<&str, &WorkflowRun> = BTreeMap::new();

        for run in &snap.workflow_runs {
            if run.active()
                && let Some(step) = run.step.as_deref()
            {
                ensure!(
                    run.definition.steps.contains_key(step),
                    "[{host_name}] ONLINE WORKFLOW BOUNDS VIOLATION at {step_label}: active WorkflowRun {} points to unknown step {:?} not in definition.steps",
                    run.id,
                    step
                );
            }
            if run.definition.max_steps > 0 && run.state != "failed" {
                ensure!(
                    run.visit <= run.definition.max_steps,
                    "[{host_name}] ONLINE WORKFLOW BOUNDS VIOLATION at {step_label}: WorkflowRun {} visit={} exceeded max_steps={} without failing (state={})",
                    run.id,
                    run.visit,
                    run.definition.max_steps,
                    run.state
                );
            }
            if let Some(cid) = run.card_id.as_deref() {
                if run.active()
                    && let Some(prev) = active_runs_per_card.insert(cid, run)
                {
                    bail!(
                        "[{host_name}] ONLINE WORKFLOW BOUNDS VIOLATION at {step_label}: Card {cid} has multiple active WorkflowRuns: {} ({}) and {} ({})",
                        prev.id,
                        prev.state,
                        run.id,
                        run.state
                    );
                }
                if run.state == "waiting_approval" {
                    let card = cards_by_id.get(cid).with_context(|| {
                        format!(
                            "[{host_name}] ONLINE WORKFLOW GATE VIOLATION at {step_label}: waiting_approval WorkflowRun {} references missing Card {cid}",
                            run.id
                        )
                    })?;
                    ensure!(
                        card.human_gate.is_some(),
                        "[{host_name}] ONLINE WORKFLOW GATE VIOLATION at {step_label}: WorkflowRun {} is waiting_approval but Card {cid} has human_gate=None",
                        run.id
                    );
                }
            }
            if run.state == "waiting_agent"
                && let Some(tid) = run.terminal_id.as_deref()
            {
                ensure!(
                    terms_by_id.contains_key(tid),
                    "[{host_name}] ONLINE WORKFLOW BOUNDS VIOLATION at {step_label}: waiting_agent WorkflowRun {} references missing terminal_id {tid}",
                    run.id
                );
            }
        }
        Ok(())
    }

    /// Runs fast online scheduler (`active_count <= max_agents`) and workflow bounds
    /// (`<= 1` active run per card, `waiting_approval` human gate parity) across all live servers.
    /// Returns `Ok(true)` if at least one live server snapshot was checked.
    pub(crate) fn check_online_scheduler_and_workflow_bounds(
        &mut self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
        step_label: &str,
    ) -> Result<bool> {
        let mut checked_any = false;
        for (host_name, handle) in &world.servers {
            let Some(server) = handle.server() else {
                continue;
            };
            let Some(snap) = cache.server(host_name) else {
                continue;
            };
            let srv_now = server.now_ms();
            let max_agents = server.config().scheduler.max_agents;
            self.check_server_scheduler_bounds(host_name, snap, srv_now, max_agents, step_label)?;
            Self::check_server_workflow_bounds(host_name, snap, step_label)?;
            checked_any = true;
        }
        Ok(checked_any)
    }

    /// Workflow state-machine invariants across all live servers.
    pub(super) fn check_workflow_invariants(
        &self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        const VALID_WF_STATES: &[&str] = &[
            "running",
            "waiting_agent",
            "waiting_approval",
            "waiting_admit",
            "waiting_capacity",
            "waiting_delivery",
            "waiting_batch",
            "waiting_script",
            "waiting_bot_ask",
            "blocked",
            "stale",
            "completed",
            "failed",
            "cancelled",
            "superseded",
        ];

        for (host_name, handle) in &world.servers {
            if handle.server().is_none() {
                continue;
            }
            let Some(snap) = cache.server(host_name) else {
                continue;
            };
            let cards_by_id: BTreeMap<&str, &Card> =
                snap.cards.iter().map(|c| (c.id.as_str(), c)).collect();
            let terms_by_id: BTreeMap<&str, &TerminalEntry> =
                snap.terminals.iter().map(|t| (t.id.as_str(), t)).collect();
            let mut active_runs_per_card: BTreeMap<&str, &WorkflowRun> = BTreeMap::new();

            for run in &snap.workflow_runs {
                ensure!(
                    VALID_WF_STATES.contains(&run.state.as_str()),
                    "[{host_name}] WorkflowRun {} has invalid state {:?}",
                    run.id,
                    run.state
                );
                if run.active()
                    && let Some(step) = run.step.as_deref()
                {
                    ensure!(
                        run.definition.steps.contains_key(step),
                        "[{host_name}] active WorkflowRun {} points to unknown step {:?} not in definition.steps",
                        run.id,
                        step
                    );
                }
                if run.definition.max_steps > 0 && run.state != "failed" {
                    ensure!(
                        run.visit <= run.definition.max_steps,
                        "[{host_name}] WorkflowRun {} visit={} exceeded max_steps={} without failing (state={})",
                        run.id,
                        run.visit,
                        run.definition.max_steps,
                        run.state
                    );
                }
                if let Some(cid) = run.card_id.as_deref() {
                    if run.active()
                        && let Some(prev) = active_runs_per_card.insert(cid, run)
                    {
                        bail!(
                            "[{host_name}] Card {cid} has multiple active WorkflowRuns: {} ({}) and {} ({})",
                            prev.id,
                            prev.state,
                            run.id,
                            run.state
                        );
                    }
                    if run.state == "waiting_approval" {
                        let card = cards_by_id.get(cid).with_context(|| {
                            format!(
                                "[{host_name}] waiting_approval WorkflowRun {} references missing Card {cid}",
                                run.id
                            )
                        })?;
                        ensure!(
                            card.human_gate.is_some(),
                            "[{host_name}] WorkflowRun {} is waiting_approval but Card {cid} has human_gate=None",
                            run.id
                        );
                    }
                }
                if run.state == "waiting_agent"
                    && let Some(tid) = run.terminal_id.as_deref()
                {
                    let term = terms_by_id.get(tid).copied().with_context(|| {
                        format!(
                            "[{host_name}] waiting_agent WorkflowRun {} references missing terminal_id {tid}",
                            run.id
                        )
                    })?;
                    if let Some(WorkflowStep::Agent { bot, runtime, .. }) = run
                        .step
                        .as_deref()
                        .and_then(|s| run.definition.steps.get(s))
                        && let Some(agent) = term.agent.as_ref()
                    {
                        if let Some(expected_bot) = bot.as_deref() {
                            let clean_expected = expected_bot.trim().trim_start_matches('@');
                            let bot_matches = agent.profile.id == clean_expected
                                || snap.bots.iter().any(|b| {
                                    (b.id == clean_expected || b.slug == clean_expected)
                                        && (agent.profile.id == b.id || agent.profile.id == b.slug)
                                });
                            ensure!(
                                bot_matches,
                                "[{host_name}] WorkflowRun {} waiting_agent on bot={expected_bot} step bound terminal {tid} with profile={:?}",
                                run.id,
                                agent.profile.id
                            );
                        } else if let Some(rt) = runtime.as_deref() {
                            ensure!(
                                agent.profile.id == rt,
                                "[{host_name}] WorkflowRun {} waiting_agent on runtime={rt} step bound terminal {tid} with profile={:?}",
                                run.id,
                                agent.profile.id
                            );
                        }
                    }
                }
            }

            const VALID_BATCH_STATES: &[&str] = &[
                "integrating",
                "testing",
                "queued",
                "running",
                "completed",
                "blocked",
                "failed",
                "cancelled",
            ];
            const VALID_SCHED_STATES: &[&str] = &[
                "queued",
                "starting",
                "unknown",
                "running",
                "working",
                "waiting_bot_ask",
                "completed",
                "blocked",
                "failed",
                "skipped",
                "cancelled",
            ];
            let proj_ids: BTreeSet<&str> = snap.projects.iter().map(|p| p.id.as_str()).collect();
            for batch in &snap.merge_batches {
                ensure!(
                    VALID_BATCH_STATES.contains(&batch.state.as_str()),
                    "[{host_name}] MergeBatch {} has invalid state {:?}",
                    batch.id,
                    batch.state
                );
                ensure!(
                    proj_ids.contains(batch.project_id.as_str()),
                    "[{host_name}] MergeBatch {} references missing project {}",
                    batch.id,
                    batch.project_id
                );
            }
            for sr in &snap.scheduled_runs {
                ensure!(
                    VALID_SCHED_STATES.contains(&sr.state.as_str()),
                    "[{host_name}] ScheduledRun {} has invalid state {:?}",
                    sr.id,
                    sr.state
                );
                ensure!(
                    proj_ids.contains(sr.project_id.as_str())
                        || sr.project_id == "__global"
                        || canban_types::is_global_project_id(&sr.project_id),
                    "[{host_name}] ScheduledRun {} references missing project {}",
                    sr.id,
                    sr.project_id
                );
            }

            // Universal step invariants for `queued_workflows`:
            // - unique thread_id, non-empty thread_id / workflow_id / entry / request_key
            // - valid project_id
            // - any referenced card (via `card_id` or `thread:card:<cid>`) exists, is active
            //   (not archived/removed), and belongs to `project_id`
            let mut seen_queued_threads = BTreeSet::new();
            for qw in &snap.queued_workflows {
                ensure!(
                    !qw.thread_id.trim().is_empty(),
                    "[{host_name}] QUEUED_WORKFLOW INVARIANT: empty thread_id in {qw:?}"
                );
                ensure!(
                    seen_queued_threads.insert(qw.thread_id.as_str()),
                    "[{host_name}] QUEUED_WORKFLOW INVARIANT: duplicate queued workflow for thread '{}'",
                    qw.thread_id
                );
                ensure!(
                    !qw.workflow_id.trim().is_empty()
                        && !qw.entry.trim().is_empty()
                        && !qw.request_key.trim().is_empty(),
                    "[{host_name}] QUEUED_WORKFLOW INVARIANT: thread '{}' has empty workflow_id/entry/request_key: {qw:?}",
                    qw.thread_id
                );
                ensure!(
                    proj_ids.contains(qw.project_id.as_str()),
                    "[{host_name}] QUEUED_WORKFLOW INVARIANT: thread '{}' references missing project '{}'",
                    qw.thread_id,
                    qw.project_id
                );
                if let Some(cid) = qw.card_id.as_deref() {
                    let card = cards_by_id.get(cid).copied().with_context(|| {
                        format!(
                            "[{host_name}] QUEUED_WORKFLOW INVARIANT: thread '{}' references missing card '{cid}'",
                            qw.thread_id
                        )
                    })?;
                    ensure!(
                        card.active(),
                        "[{host_name}] QUEUED_WORKFLOW INVARIANT: thread '{}' left dangling on archived/removed card '{cid}' (archived_at={:?}, removed_at={:?})",
                        qw.thread_id,
                        card.archived_at,
                        card.removed_at
                    );
                    ensure!(
                        card.project_id == qw.project_id,
                        "[{host_name}] QUEUED_WORKFLOW INVARIANT: thread '{}' project_id='{}' != card '{cid}' project_id='{}'",
                        qw.thread_id,
                        qw.project_id,
                        card.project_id
                    );
                }
                if let Some(cid) = qw.thread_id.strip_prefix("thread:card:") {
                    let card = cards_by_id.get(cid).copied().with_context(|| {
                        format!(
                            "[{host_name}] QUEUED_WORKFLOW INVARIANT: card thread '{}' references missing card '{cid}'",
                            qw.thread_id
                        )
                    })?;
                    ensure!(
                        card.active(),
                        "[{host_name}] QUEUED_WORKFLOW INVARIANT: card thread '{}' left dangling on archived/removed card '{cid}'",
                        qw.thread_id
                    );
                }
            }

            // Universal step invariants for `prompt_snippets`:
            // - unique id, non-empty trimmed title & body within configured bounds
            // - Global => project_id == None; Project => project_id references an existing project
            ensure!(
                snap.prompt_snippets.len() <= canban_types::MAX_PROMPT_SNIPPETS,
                "[{host_name}] PROMPT_SNIPPET INVARIANT: count {} exceeded MAX_PROMPT_SNIPPETS ({})",
                snap.prompt_snippets.len(),
                canban_types::MAX_PROMPT_SNIPPETS
            );
            let mut seen_snippet_ids = BTreeSet::new();
            for ps in &snap.prompt_snippets {
                ensure!(
                    !ps.id.trim().is_empty(),
                    "[{host_name}] PROMPT_SNIPPET INVARIANT: empty id in {ps:?}"
                );
                ensure!(
                    seen_snippet_ids.insert(ps.id.as_str()),
                    "[{host_name}] PROMPT_SNIPPET INVARIANT: duplicate snippet id '{}'",
                    ps.id
                );
                ensure!(
                    !ps.title.trim().is_empty() && !ps.body.trim().is_empty(),
                    "[{host_name}] PROMPT_SNIPPET INVARIANT: snippet '{}' has empty title or body",
                    ps.id
                );
                ensure!(
                    ps.title.chars().count() <= canban_types::MAX_PROMPT_SNIPPET_TITLE_CHARS
                        && ps.body.chars().count() <= canban_types::MAX_PROMPT_SNIPPET_BODY_CHARS,
                    "[{host_name}] PROMPT_SNIPPET INVARIANT: snippet '{}' exceeded title/body char limits",
                    ps.id
                );
                match ps.scope {
                    canban_types::PromptSnippetScope::Global => {
                        ensure!(
                            ps.project_id.is_none(),
                            "[{host_name}] PROMPT_SNIPPET INVARIANT: Global snippet '{}' must have project_id=None, got {:?}",
                            ps.id,
                            ps.project_id
                        );
                    }
                    canban_types::PromptSnippetScope::Project => {
                        let pid = ps.project_id.as_deref().with_context(|| {
                            format!(
                                "[{host_name}] PROMPT_SNIPPET INVARIANT: Project snippet '{}' missing project_id",
                                ps.id
                            )
                        })?;
                        ensure!(
                            proj_ids.contains(pid),
                            "[{host_name}] PROMPT_SNIPPET INVARIANT: Project snippet '{}' references missing project '{pid}'",
                            ps.id
                        );
                    }
                }
            }

            // Universal step invariants for `Card.delivery` provenance consistency.
            for card in &snap.cards {
                if let Some(d) = card.delivery.as_ref() {
                    ensure!(
                        !d.commit.trim().is_empty(),
                        "[{host_name}] CARD DELIVERY PROVENANCE INVARIANT: card '{}' has empty delivery.commit",
                        card.id
                    );
                    ensure!(
                        !d.target_branch.trim().is_empty(),
                        "[{host_name}] CARD DELIVERY PROVENANCE INVARIANT: card '{}' has empty delivery.target_branch",
                        card.id
                    );
                    ensure!(
                        !d.request_key.trim().is_empty(),
                        "[{host_name}] CARD DELIVERY PROVENANCE INVARIANT: card '{}' has empty delivery.request_key",
                        card.id
                    );
                    if let Some(base) = d.base_commit.as_deref() {
                        ensure!(
                            !base.trim().is_empty(),
                            "[{host_name}] CARD DELIVERY PROVENANCE INVARIANT: card '{}' has empty delivery.base_commit",
                            card.id
                        );
                    }
                    if let Some(batch_id) = d.batch_id.as_deref() {
                        ensure!(
                            !batch_id.trim().is_empty() && d.strategy.is_some(),
                            "[{host_name}] CARD DELIVERY PROVENANCE INVARIANT: card '{}' has batch_id={batch_id:?} without valid strategy ({:?})",
                            card.id,
                            d.strategy
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// Snapshot boundedness invariants across all live servers.
    pub(super) fn check_snapshot_boundedness(
        &mut self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        for (host_name, handle) in &world.servers {
            let Some(server) = handle.server() else {
                self.checked_snapshot_json_cursors.remove(host_name);
                continue;
            };
            let Some(snap) = cache.server(host_name) else {
                continue;
            };
            let term_by_id: BTreeMap<&str, &canban_types::TerminalEntry> =
                snap.terminals.iter().map(|t| (t.id.as_str(), t)).collect();
            let card_ids: BTreeSet<&str> = snap.cards.iter().map(|c| c.id.as_str()).collect();

            for rs in &snap.reclaim_status {
                let Some(term) = term_by_id.get(rs.terminal_id.as_str()) else {
                    bail!(
                        "[{host_name}] reclaim_status entry references missing terminal {}",
                        rs.terminal_id
                    );
                };
                if let Some(agent) = term.agent.as_ref() {
                    ensure!(
                        !agent.finished(),
                        "[{host_name}] reclaim_status retained finished agent terminal {} (state={})",
                        rs.terminal_id,
                        agent.state
                    );
                }
            }

            for ctx in &snap.terminal_contexts {
                ensure!(
                    term_by_id.contains_key(ctx.terminal_id.as_str()),
                    "[{host_name}] terminal_contexts retained orphan entry for missing terminal {}",
                    ctx.terminal_id
                );
            }

            for cid in snap.card_summaries.keys() {
                ensure!(
                    card_ids.contains(cid.as_str()),
                    "[{host_name}] card_summaries retained orphan summary for missing card {cid}"
                );
            }

            let proj_ids: BTreeSet<&str> = snap.projects.iter().map(|p| p.id.as_str()).collect();
            let mut seen_gh_issues = BTreeSet::new();
            for gi in &snap.github_issues {
                ensure!(
                    seen_gh_issues.insert(gi.id.clone()),
                    "[{host_name}] duplicate github_issues entry {} in server Snapshot",
                    gi.id
                );
                ensure!(
                    proj_ids.contains(gi.project_id.as_str()),
                    "[{host_name}] github_issues entry {} references missing project {}",
                    gi.id,
                    gi.project_id
                );
            }
            ensure!(
                snap.github_issues.len() <= snap.cards.len(),
                "[{host_name}] server Snapshot github_issues ({}) exceeded card count ({})",
                snap.github_issues.len(),
                snap.cards.len()
            );

            // Memoize full Snapshot JSON serialization per `(host_name, revision cursor)` so
            // unchanged revisions skip redundant JSON serialization on intermediate steps.
            // Every revision change and quiescence still execute the full check.
            let memo_key = (
                server.state_revision_for_sim(),
                snap.merging_cards.len(),
                snap.active_reviews.len(),
                snap.reclaim_status.len(),
                snap.terminal_contexts.len(),
            );
            if self.checked_snapshot_json_cursors.get(host_name) != Some(&memo_key) {
                Self::check_snapshot_json_boundedness(host_name, cache)?;
                self.checked_snapshot_json_cursors
                    .insert(host_name.clone(), memo_key);
            }
        }
        Ok(())
    }

    fn check_snapshot_json_boundedness(host_name: &str, cache: &StepSnapshotCache) -> Result<()> {
        const MAX_SIM_SNAPSHOT_JSON_BYTES: usize = 512 * 1024;
        let raw_bytes = cache
            .server_snapshot_json(host_name)?
            .with_context(|| format!("[{host_name}] missing cached server Snapshot JSON"))?;
        const FORBIDDEN_SNAPSHOT_KEYS: &[&str] = &[
            "agent_runs",
            "agent_run_items",
            "swarm_groups",
            "swarm_board_messages",
        ];
        if let Some(forbidden) =
            json_object_has_forbidden_top_level_key(&raw_bytes, FORBIDDEN_SNAPSHOT_KEYS)
        {
            bail!(
                "[{host_name}] BOUNDED SNAPSHOT VIOLATION: Snapshot must never embed '{forbidden}'"
            );
        }
        if raw_bytes.len() > MAX_SIM_SNAPSHOT_JSON_BYTES {
            let snap_val: serde_json::Value =
                serde_json::from_slice(&raw_bytes).unwrap_or(serde_json::Value::Null);
            let mut fields: Vec<(String, usize)> =
                crate::wire_telemetry::measure_snapshot_fields(&snap_val)
                    .into_iter()
                    .collect();
            fields.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let top_fields: Vec<String> = fields
                .into_iter()
                .take(8)
                .map(|(k, v)| format!("{k}={v}B"))
                .collect();
            bail!(
                "[{host_name}] server Snapshot serialized JSON size {}B exceeded ceiling {}B (top fields: {})",
                raw_bytes.len(),
                MAX_SIM_SNAPSHOT_JSON_BYTES,
                top_fields.join(", ")
            );
        }
        Ok(())
    }

    /// Post-bounce startup recovery check on a single server host: asserts zero `AgentRun`s stuck
    /// in `"starting"` and zero `Question`s stuck in `"delivering"`.
    pub fn check_post_bounce_recovery(world: &SimWorld, host_name: &str) -> Result<()> {
        let Some(handle) = world.servers.get(host_name) else {
            bail!("Unknown server host '{host_name}'");
        };
        let Some(server) = handle.server() else {
            bail!("Server '{host_name}' is not running for post-bounce recovery check");
        };
        let snap = server.snapshot()?;
        let db_path = handle.home.join("canban.sqlite");
        let conn = if db_path.exists() {
            Some(rusqlite::Connection::open_with_flags(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?)
        } else {
            None
        };
        Self::check_post_bounce_recovery_inner(world, host_name, &server, &snap, conn.as_ref())
    }

    fn check_post_bounce_recovery_inner(
        world: &SimWorld,
        host_name: &str,
        server: &canban_app_server::AppServer,
        snap: &Snapshot,
        conn: Option<&Connection>,
    ) -> Result<()> {
        for t in &snap.terminals {
            if let Some(agent) = t.agent.as_ref() {
                ensure!(
                    agent.state != "starting",
                    "[{host_name}] post-bounce recovery failed: AgentRun {} stuck in state=\"starting\"",
                    t.id
                );
            }
        }
        for q in &snap.questions {
            ensure!(
                q.state != "delivering",
                "[{host_name}] post-bounce recovery failed: Question {} stuck in state=\"delivering\"",
                q.id
            );
        }
        // Post-bounce recovery: 0 active `agent_runs` on dead/missing ACP sessions + clean FK check.
        // Live warm persistent `Idle` ACP sessions (present with `phase.can_reuse_warm()`, i.e.
        // `AgentSessionPhase::Idle { invalidated: false, .. }` in
        // `server.live_acp_session_snapshots()`) legitimately host multi-turn async orchestration
        // (`swarm_worker`, `child_session`, `bot_delegation`, and active `swarm_groups`) after a
        // host has recovered from an earlier bounce. Immediately post-bounce/reboot
        // `live_acp_session_snapshots()` is empty, and synchronous turn-scoped `subagent_tool`
        // runs (`swarm_id IS NULL`) must still settle whenever their ACP session goes `Idle`.
        if let Some(conn) = conn {
            let mut fk_stmt = conn.prepare_cached("PRAGMA foreign_key_check")?;
            let fk_rows: Vec<(String, i64, String, i64)> = fk_stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ensure!(
                fk_rows.is_empty(),
                "[{host_name}] post-bounce PRAGMA foreign_key_check failed: {fk_rows:?}"
            );

            let live_sessions = server.live_acp_session_snapshots();
            let live_thread_sessions: BTreeSet<(&str, &str)> = live_sessions
                .iter()
                .filter(|(_, _, _, phase)| phase.can_reuse_warm())
                .map(|(tid, _, sid, _)| (tid.as_str(), sid.as_str()))
                .collect();

            struct ActiveRunCandidate {
                thread_id: String,
                swarm_id: Option<String>,
                origin: String,
                sess_id: Option<String>,
                sess_state: Option<String>,
            }
            let mut run_stmt = conn.prepare_cached(
                "SELECT r.thread_id, r.swarm_id, r.origin, s.id, s.state
                 FROM agent_runs r
                 LEFT JOIN acp_sessions s ON s.id = r.acp_session_id
                 WHERE r.status IN ('pending_init', 'running', 'waiting', 'waiting_permission', 'delegated')
                   AND (r.acp_session_id IS NULL
                        OR s.id IS NULL
                        OR s.state NOT IN ('starting', 'running', 'waiting_permission'))",
            )?;
            let run_candidates: Vec<ActiveRunCandidate> = run_stmt
                .query_map([], |r| {
                    Ok(ActiveRunCandidate {
                        thread_id: r.get(0)?,
                        swarm_id: r.get(1)?,
                        origin: r.get(2)?,
                        sess_id: r.get(3)?,
                        sess_state: r.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut orphan_active_runs: i64 = 0;
            for cand in run_candidates {
                let live_warm_async_run = cand.sess_state.as_deref() == Some("idle")
                    && cand.sess_id.as_deref().is_some_and(|sid| {
                        live_thread_sessions.contains(&(cand.thread_id.as_str(), sid))
                    })
                    && !(cand.origin == "subagent_tool" && cand.swarm_id.is_none());
                if !live_warm_async_run {
                    orphan_active_runs += 1;
                }
            }
            ensure!(
                orphan_active_runs == 0,
                "[{host_name}] post-bounce recovery failed: {orphan_active_runs} active agent_runs remain on dead/missing ACP sessions"
            );

            let mut swarm_stmt = conn.prepare_cached(
                "SELECT g.thread_id
                 FROM swarm_groups g
                 WHERE g.status IN ('active', 'waiting')
                   AND NOT EXISTS (
                       SELECT 1 FROM acp_sessions s
                       WHERE s.thread_id = g.thread_id
                         AND s.state IN ('starting', 'running', 'waiting_permission')
                   )",
            )?;
            let swarm_threads: Vec<String> = swarm_stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut idle_sess_stmt = conn.prepare_cached(
                "SELECT id FROM acp_sessions WHERE thread_id = ?1 AND state = 'idle'",
            )?;
            let mut orphan_active_swarms: i64 = 0;
            for thread_id in swarm_threads {
                let idle_sids: Vec<String> = idle_sess_stmt
                    .query_map([thread_id.as_str()], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let has_live_warm_idle = idle_sids
                    .iter()
                    .any(|sid| live_thread_sessions.contains(&(thread_id.as_str(), sid.as_str())));
                if !has_live_warm_idle {
                    orphan_active_swarms += 1;
                }
            }
            ensure!(
                orphan_active_swarms == 0,
                "[{host_name}] post-bounce recovery failed: {orphan_active_swarms} active swarm_groups remain on threads without active ACP sessions"
            );
        }
        world.hit("oracle.post_bounce_recovery_checked");
        Ok(())
    }

    pub(super) fn check_post_bounce_recovery_all(
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        for (host_name, handle) in &world.servers {
            if let Some(server) = handle.server()
                && handle.ever_bounced.load(Ordering::SeqCst)
                && let Some(snap) = cache.server(host_name)
            {
                let mut ran = false;
                cache.with_server_ro_conn(host_name, |conn| {
                    ran = true;
                    Self::check_post_bounce_recovery_inner(
                        world,
                        host_name,
                        &server,
                        snap,
                        Some(conn),
                    )
                })?;
                if !ran {
                    Self::check_post_bounce_recovery_inner(world, host_name, &server, snap, None)?;
                }
            }
        }
        Ok(())
    }

    /// Verifies that a visible Card is completely readable via `MultiHostClient`
    /// (`card.get` returns a complete deserializable `Card` + `timeline.list` returns a valid events array).
    pub fn assert_card_complete_and_readable(
        world: &mut SimWorld,
        card_id: &str,
        project_id: &str,
    ) -> Result<Card> {
        let raw_card = world.client_call(
            "card.get",
            serde_json::json!({ "card_id": card_id, "view": "full" }),
            Some(project_id),
        )?;
        let card: Card = serde_json::from_value(raw_card.clone()).map_err(|e| {
            anyhow::anyhow!(
                "card.get({card_id}) returned incomplete/unparseable Card payload: {e}; raw={raw_card}"
            )
        })?;
        ensure!(
            card.id == card_id
                && !card.project_id.trim().is_empty()
                && !card.title.trim().is_empty()
                && !card.stage.trim().is_empty(),
            "card.get({card_id}) returned incomplete Card fields: {card:?}"
        );
        let timeline = world.client_call(
            "timeline.list",
            serde_json::json!({
                "card_id": card_id,
                "tail": true,
                "limit": 50,
                "view": "full",
            }),
            Some(project_id),
        )?;
        ensure!(
            timeline.get("events").and_then(|v| v.as_array()).is_some(),
            "timeline.list({card_id}) returned malformed payload without events array: {timeline}"
        );
        Ok(card)
    }

    /// Verifies that a newly created project terminal is IMMEDIATELY placed under its Project
    /// in the pure UI terminal projection (`canban_ui::terminals::entries` + `worktrees::entry_scope`)
    /// via its seeded `cwd` / `terminal_contexts` entry — never transiently falling into
    /// `"Other"` / `WorktreeScope::Unassigned`.
    pub fn assert_terminal_in_project(
        world: &SimWorld,
        terminal_id: &str,
        expected_project_id: &str,
    ) -> Result<()> {
        let merged = world.client_merged_snapshot()?;
        let rows = canban_ui::terminals::entries(&merged);
        let entry = rows
            .iter()
            .find(|e| e.saved.id == terminal_id)
            .ok_or_else(|| {
                anyhow::anyhow!("terminal {terminal_id} missing from merged_snapshot entries")
            })?;
        let scope = canban_ui::terminals::worktrees::entry_scope(&merged, entry);
        ensure!(
            entry.project_id.as_deref() == Some(expected_project_id)
                && entry.project_name != "Other"
                && !matches!(
                    scope,
                    canban_ui::terminals::worktrees::WorktreeScope::Unassigned(_)
                )
                && scope.project_id(&merged).as_deref() == Some(expected_project_id),
            "terminal {terminal_id} landed outside project {expected_project_id}: project_id={:?}, project_name={:?}, scope={:?}",
            entry.project_id,
            entry.project_name,
            scope
        );

        // Single-source-of-truth invariant: independent terminals get immediate Project placement
        // from their seeded/observed `terminal_contexts` (`cwd` + `project_id`), not a durable
        // `origin_project_id` field.
        if entry.agent.is_none() && !entry.saved.is_special_session() {
            let ctx = merged
                .terminal_contexts
                .iter()
                .find(|c| c.terminal_id == terminal_id)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "independent terminal {terminal_id} missing seeded terminal_context for project {expected_project_id}"
                    )
                })?;
            ensure!(
                ctx.cwd.is_some() && ctx.project_id.as_deref() == Some(expected_project_id),
                "independent terminal {terminal_id} has incomplete seeded context: {ctx:?}"
            );
        }
        Ok(())
    }

    /// Verifies that `canban_ui::terminals::fallback_after_close` strictly obeys the 4-tier
    /// priority order: `same worktree -> same project -> same host -> cross host`, and never
    /// selects a closed, closing, or missing terminal.
    pub fn assert_close_fallback_priority(
        snapshot: &Snapshot,
        rows: &[canban_ui::terminals::Entry],
        closing: &BTreeSet<String>,
        closed_id: &str,
    ) -> Result<Option<String>> {
        let Some(closed) = rows.iter().find(|e| e.saved.id == closed_id) else {
            bail!("closed terminal {closed_id} missing from rows");
        };
        let actual = canban_ui::terminals::fallback_after_close(snapshot, rows, closing, closed_id);
        let others: Vec<&canban_ui::terminals::Entry> = rows
            .iter()
            .filter(|e| e.saved.id != closed_id && e.listed() && !closing.contains(&e.saved.id))
            .collect();
        if others.is_empty() {
            ensure!(
                actual.is_none(),
                "expected None when no live terminals remain after closing {closed_id}, got {actual:?}"
            );
            return Ok(None);
        }
        let chosen_id = actual.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "fallback_after_close returned None while {} live terminals remained after closing {closed_id}",
                others.len()
            )
        })?;
        let chosen = others
            .iter()
            .copied()
            .find(|e| e.saved.id == chosen_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "fallback_after_close picked non-live/missing/closing terminal {chosen_id} after closing {closed_id}"
                )
            })?;

        let closed_loc = canban_ui::terminals::worktrees::location_key(closed);
        let chosen_loc = canban_ui::terminals::worktrees::location_key(chosen);
        let closed_pid =
            canban_ui::terminals::worktrees::entry_scope(snapshot, closed).project_id(snapshot);
        let chosen_pid =
            canban_ui::terminals::worktrees::entry_scope(snapshot, chosen).project_id(snapshot);

        let has_same_worktree = others
            .iter()
            .any(|e| canban_ui::terminals::worktrees::location_key(e) == closed_loc);
        let has_same_project = closed_pid.is_some()
            && others.iter().any(|e| {
                canban_ui::terminals::worktrees::entry_scope(snapshot, e).project_id(snapshot)
                    == closed_pid
            });
        let has_same_host = others.iter().any(|e| e.host_id == closed.host_id);

        if has_same_worktree {
            ensure!(
                chosen_loc == closed_loc,
                "closing {closed_id} violated Tier 1 (same worktree {closed_loc}): picked {chosen_id} in {chosen_loc}"
            );
        } else if has_same_project {
            ensure!(
                chosen_pid == closed_pid,
                "closing {closed_id} violated Tier 2 (same project {closed_pid:?}): picked {chosen_id} in {chosen_pid:?}"
            );
        } else if has_same_host {
            ensure!(
                chosen.host_id == closed.host_id,
                "closing {closed_id} violated Tier 3 (same host {}): picked {chosen_id} on host {}",
                closed.host_id,
                chosen.host_id
            );
        }

        Ok(Some(chosen_id.to_owned()))
    }
}

/// Scans raw UTF-8 JSON object bytes for any matching top-level key without building a DOM.
/// Assumes unescaped ASCII keys as emitted by `serde_json::to_vec(&snap)`.
fn json_object_has_forbidden_top_level_key(
    raw: &[u8],
    forbidden: &[&'static str],
) -> Option<&'static str> {
    let n = raw.len();
    let mut i = 0usize;
    let skip_ws = |idx: &mut usize| {
        while *idx < n && matches!(raw[*idx], b' ' | b'\t' | b'\r' | b'\n') {
            *idx += 1;
        }
    };
    let skip_string = |idx: &mut usize| -> Option<(usize, usize)> {
        if raw.get(*idx) != Some(&b'"') {
            return None;
        }
        *idx += 1;
        let start = *idx;
        while *idx < n {
            match raw[*idx] {
                b'\\' => *idx += 2,
                b'"' => {
                    let end = *idx;
                    *idx += 1;
                    return Some((start, end));
                }
                _ => *idx += 1,
            }
        }
        None
    };
    skip_ws(&mut i);
    if raw.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    loop {
        skip_ws(&mut i);
        if raw.get(i) == Some(&b'}') {
            return None;
        }
        let (ks, ke) = skip_string(&mut i)?;
        let key = &raw[ks..ke];
        for &target in forbidden {
            if key == target.as_bytes() {
                return Some(target);
            }
        }
        skip_ws(&mut i);
        if raw.get(i) != Some(&b':') {
            return None;
        }
        i += 1;
        skip_ws(&mut i);
        let mut depth = 0usize;
        while i < n {
            match raw[i] {
                b'"' => {
                    skip_string(&mut i)?;
                    if depth == 0 {
                        break;
                    }
                }
                b'{' | b'[' => {
                    depth += 1;
                    i += 1;
                }
                b'}' | b']' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    i += 1;
                    if depth == 0 {
                        break;
                    }
                }
                b',' if depth == 0 => break,
                _ => i += 1,
            }
        }
        skip_ws(&mut i);
        match raw.get(i) {
            Some(b',') => i += 1,
            Some(b'}') => return None,
            _ => return None,
        }
    }
}

/// Verifies committed card comments / timeline events (`id`, `sequence`, `kind`, `body`/`message`)
/// between authoritative Server DB and a client/WebUI view with zero missing, ghost, or duplicate rows.
pub fn assert_task_timeline_events_parity(
    server_events: &[canban_types::Event],
    client_events: &[canban_types::Event],
    ctx: &str,
) -> Result<()> {
    let mut srv_ids = BTreeSet::new();
    let mut srv_seqs = BTreeSet::new();
    for (idx, se) in server_events.iter().enumerate() {
        let raw_id = strip_host_prefix(&se.id);
        ensure!(
            srv_ids.insert(raw_id),
            "[{ctx}] TIMELINE PARITY VIOLATION: duplicate server event id='{}'",
            se.id
        );
        ensure!(
            srv_seqs.insert(se.sequence),
            "[{ctx}] TIMELINE PARITY VIOLATION: duplicate server event sequence={}",
            se.sequence
        );
        if idx > 0 {
            ensure!(
                se.sequence > server_events[idx - 1].sequence,
                "[{ctx}] TIMELINE PARITY VIOLATION: server events out of order ({} -> {})",
                server_events[idx - 1].sequence,
                se.sequence
            );
        }
    }

    let mut cli_ids = BTreeSet::new();
    let mut cli_seqs = BTreeSet::new();
    for (idx, ce) in client_events.iter().enumerate() {
        let raw_id = strip_host_prefix(&ce.id);
        ensure!(
            cli_ids.insert(raw_id),
            "[{ctx}] TIMELINE PARITY VIOLATION: duplicate client event id='{}'",
            ce.id
        );
        ensure!(
            cli_seqs.insert(ce.sequence),
            "[{ctx}] TIMELINE PARITY VIOLATION: duplicate client event sequence={}",
            ce.sequence
        );
        if idx > 0 {
            ensure!(
                ce.sequence > client_events[idx - 1].sequence,
                "[{ctx}] TIMELINE PARITY VIOLATION: client events out of order ({} -> {})",
                client_events[idx - 1].sequence,
                ce.sequence
            );
        }
    }

    ensure!(
        srv_ids == cli_ids && server_events.len() == client_events.len(),
        "[{ctx}] TIMELINE PARITY VIOLATION: event set mismatch (server_count={}, client_count={}, missing={:?}, ghost={:?})",
        server_events.len(),
        client_events.len(),
        srv_ids.difference(&cli_ids).collect::<Vec<_>>(),
        cli_ids.difference(&srv_ids).collect::<Vec<_>>(),
    );

    for (se, ce) in server_events.iter().zip(client_events.iter()) {
        ensure!(
            strip_host_prefix(&ce.id) == strip_host_prefix(&se.id)
                && ce.sequence == se.sequence
                && ce.kind == se.kind
                && ce.message == se.message,
            "[{ctx}] TIMELINE EVENT CONTENT MISMATCH at seq {}:\n  server=(id={:?}, seq={}, kind={:?}, body={:?})\n  client=(id={:?}, seq={}, kind={:?}, body={:?})",
            se.sequence,
            se.id,
            se.sequence,
            se.kind,
            se.message,
            ce.id,
            ce.sequence,
            ce.kind,
            ce.message,
        );
    }
    Ok(())
}

/// Active quiescent verification fetching `timeline.list` via each live client for every
/// non-conflict card with committed timeline events on every connected live server, asserting
/// 100% content parity (`id`, `sequence`, `kind`, `body`/`message`) with zero missing or
/// duplicate rows.
pub fn check_task_timeline_parity(world: &mut SimWorld) -> Result<()> {
    let client_names = world.client_names();
    let host_names: Vec<String> = world.servers.keys().cloned().collect();
    let mut checked_any = false;

    for client_name in client_names {
        let Some(client) = world.client_named(&client_name) else {
            continue;
        };
        let has_local = client.capabilities().local_host;
        let merged = world.client_merged_snapshot_on(&client_name)?;
        let summaries = world.client_host_summaries_on(&client_name);
        let sync_items = world.client_sync_items_on(&client_name);
        let conflict_cards: BTreeSet<(String, String)> = sync_items
            .iter()
            .filter(|it| matches!(it.state, SyncItemState::Conflict | SyncItemState::Failed))
            .map(|it| {
                (
                    normalize_client_host_id(&it.host_id),
                    strip_host_prefix(&it.card_id),
                )
            })
            .collect();

        for host_name in &host_names {
            let client_host_id = if host_name == "local-server" {
                "local"
            } else {
                host_name.as_str()
            };
            if client_host_id == "local" && !has_local {
                continue;
            }
            if let Some(summary) = summaries.iter().find(|s| s.id == client_host_id)
                && !matches!(summary.connection, HostConnectionState::Connected { .. })
            {
                continue;
            }
            let Some(all_server_events) = world.server(host_name).and_then(|s| s.events().ok())
            else {
                continue;
            };
            let mut srv_by_card: BTreeMap<String, Vec<canban_types::Event>> = BTreeMap::new();
            for ev in all_server_events {
                if ev.card_id.is_empty() {
                    continue;
                }
                srv_by_card.entry(ev.card_id.clone()).or_default().push(ev);
            }
            let cli_cards_by_raw: BTreeMap<String, (String, String)> = merged
                .cards
                .iter()
                .filter(|c| entity_belongs_to_host(&merged, &c.id, client_host_id))
                .map(|c| {
                    (
                        strip_host_prefix(&c.id),
                        (c.id.clone(), c.project_id.clone()),
                    )
                })
                .collect();

            for (raw_cid, mut srv_events) in srv_by_card {
                if conflict_cards.contains(&(client_host_id.to_owned(), raw_cid.clone())) {
                    continue;
                }
                let Some((cli_cid, cli_pid)) = cli_cards_by_raw.get(&raw_cid) else {
                    continue;
                };
                srv_events.sort_by_key(|e| e.sequence);
                let cli_resp = world.client_call_on(
                    &client_name,
                    "timeline.list",
                    serde_json::json!({
                        "card_id": cli_cid,
                        "limit": 1000,
                    }),
                    Some(cli_pid.as_str()),
                )?;
                let cli_events: Vec<canban_types::Event> = serde_json::from_value(
                    cli_resp
                        .get("events")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!([])),
                )?;
                let ctx = format!("{client_name}][{host_name}][timeline][card:{raw_cid}");
                assert_task_timeline_events_parity(&srv_events, &cli_events, &ctx)?;
                checked_any = true;
            }
        }
    }

    if checked_any {
        world.hit("oracle.task_timeline_parity_checked");
    }
    Ok(())
}
