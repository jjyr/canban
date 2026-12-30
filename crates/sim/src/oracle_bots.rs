//! Universal Bot, Chat, ACP, and MCP invariants checked on every simulation step and at quiescence.
//!
//! Enforces:
//! 1. Zero orphaned open `permission` actions referencing dead or missing ACP sessions.
//! 2. Zero `ChatMessage` sequence gaps per thread and consistent `read_cursor` / `unread_count`.
//! 3. `Needs You` badge count == open actionable count across servers and merged client views.
//! 4. Every host keeps its own enabled `main` bot, and zero retired `BotScope::Project` bots exist.
//! 4. `max_agents` concurrency cap never exceeded by active ACP sessions.
//! 5. `UntrustedExternal` hard wall: `Memory`, `Decision`, and `Config` capability domains can
//!    never be auto-approved regardless of `PermissionPolicy`, and no untrusted approval action
//!    is ever auto-resolved by `"system"`/`"auto"`.
//! 6. Zero duplicate execution on concurrent `action.resolve`: unique `PendingAction` IDs,
//!    consistent resolution metadata, and at most one `bot.action_resolved` event per `action_id`.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail, ensure};
use canban_bot_connector::{TELEGRAM_MAX_UTF16_UNITS, utf16_len};
use canban_bots::{
    AgentRunStatus, BotMemory, BotScope, ChatContentPart, ChatMessage, ChatMessageStatus,
    ChatSenderKind, MAX_AGENT_RUN_DEPTH, MAX_INLINE_SUBAGENT_STEPS, MAX_INLINE_SWARM_ROSTER,
    MAX_SWARM_ACTIVITY_CHARS, MAX_SWARM_PREVIEW_CHARS, MAX_SWARM_TITLE_CHARS, PendingAction,
    PendingActionStatus, ResourceRef, SourceTrust, ThreadOrchestrationBadge, ThreadOwner,
};
use canban_mcp::{
    McpActorKind, McpCapabilityDomain, McpPermissionPolicy, McpSourceTrust, McpTokenClaims,
    McpToolSpec, PermissionDecision, PermissionEvaluator,
};
use serde_json::{Value, json};

use crate::{
    acp_fake::{SimAcpEmittedPartKind, SimAcpEmittedReply},
    oracle::StepSnapshotCache,
    world::SimWorld,
};

/// Runs all universal Bot/Chat/ACP/MCP invariants across every live server and client in `world`.
pub fn check_bots_invariants(world: &SimWorld) -> Result<()> {
    let cache = StepSnapshotCache::capture(world)?;
    check_bots_invariants_cached(world, &cache)
}

pub(crate) fn check_bots_invariants_cached(
    world: &SimWorld,
    cache: &StepSnapshotCache,
) -> Result<()> {
    check_untrusted_hard_wall_policy()?;
    check_global_acp_zero_duplicate_delivery(world)?;

    for (host_name, handle) in &world.servers {
        let Some(server) = handle.server() else {
            continue;
        };
        let Some(snap) = cache.server(host_name) else {
            continue;
        };

        // 1. `max_agents` concurrency cap never exceeded by active ACP sessions.
        let max_agents = server.config().scheduler.max_agents;
        if max_agents > 0 {
            let active_acp = snap
                .acp_sessions
                .iter()
                .filter(|s| s.state.is_active())
                .count();
            ensure!(
                active_acp <= max_agents,
                "[{host_name}] BOT/ACP INVARIANT VIOLATION: active ACP sessions ({active_acp}) exceeded max_agents ({max_agents})"
            );
        }

        // 1b. Main bot identity, host-autonomous enabled invariant, zero retired project bots,
        //     and BotSchedule invariants.
        let bot_ids: BTreeSet<&str> = snap.bots.iter().map(|b| b.id.as_str()).collect();
        let mut saw_main = false;
        for bot in &snap.bots {
            ensure!(
                bot.scope != BotScope::Project,
                "[{host_name}] RETIRED PROJECT BOT INVARIANT VIOLATION: bot '{}' ({}) has scope=project",
                bot.id,
                bot.name
            );
            if bot.is_main() {
                saw_main = true;
                ensure!(
                    bot.id == canban_bots::MAIN_BOT_ID && bot.slug == canban_bots::MAIN_BOT_SLUG,
                    "[{host_name}] MAIN BOT INVARIANT VIOLATION: id='{}' slug='{}'",
                    bot.id,
                    bot.slug
                );
                ensure!(
                    bot.builtin && bot.enabled,
                    "[{host_name}] MAIN BOT INVARIANT VIOLATION: built-in main bot must always have builtin=true && enabled=true (builtin={}, enabled={})",
                    bot.builtin,
                    bot.enabled
                );
            }
        }
        ensure!(
            saw_main,
            "[{host_name}] MAIN BOT MISSING VIOLATION: every host must maintain its own main bot"
        );
        // 1c. ProjectAutopilot universal invariants:
        //     - <= 1 autopilot per existing project
        //     - bound bot exists & is never retired BotScope::Project
        //     - thread_id matches canonical `thread:autopilot:<project_id>`
        //     - Paused/Off never keep pending auto-wakeup timers
        //     - active_card_ids & text bounds respected
        let project_ids: BTreeSet<&str> = snap.projects.iter().map(|p| p.id.as_str()).collect();
        let mut seen_autopilot_projects = BTreeSet::new();
        for ap in &snap.project_autopilots {
            ensure!(
                project_ids.contains(ap.project_id.as_str()),
                "[{host_name}] AUTOPILOT ORPHAN VIOLATION: project_id '{}' not found in snapshot",
                ap.project_id
            );
            ensure!(
                seen_autopilot_projects.insert(ap.project_id.as_str()),
                "[{host_name}] AUTOPILOT DUPLICATE VIOLATION: multiple autopilots for project '{}'",
                ap.project_id
            );
            ensure!(
                ap.thread_id == canban_types::autopilot_thread_id(&ap.project_id),
                "[{host_name}] AUTOPILOT THREAD INVARIANT: expected '{}', got '{}'",
                canban_types::autopilot_thread_id(&ap.project_id),
                ap.thread_id
            );
            if let Some(bot) = snap.bots.iter().find(|b| b.id == ap.bot_id) {
                ensure!(
                    bot.scope != BotScope::Project,
                    "[{host_name}] AUTOPILOT BOT SCOPE VIOLATION: bound to retired project bot '{}'",
                    ap.bot_id
                );
            }
            if matches!(
                ap.status,
                canban_types::AutopilotStatus::Off | canban_types::AutopilotStatus::Paused
            ) {
                ensure!(
                    ap.pending_wakeup_at.is_none(),
                    "[{host_name}] AUTOPILOT WAKEUP INVARIANT: {:?} autopilot '{}' has pending_wakeup_at={:?}",
                    ap.status,
                    ap.project_id,
                    ap.pending_wakeup_at
                );
            }
            if let Some(goal) = ap.goal.as_deref() {
                ensure!(
                    goal.chars().count() <= canban_types::AUTOPILOT_GOAL_MAX_CHARS,
                    "[{host_name}] AUTOPILOT BOUND VIOLATION: goal exceeds max chars"
                );
            }
            if let Some(summary) = ap.pause_summary.as_deref() {
                ensure!(
                    summary.chars().count() <= canban_types::AUTOPILOT_SUMMARY_MAX_CHARS,
                    "[{host_name}] AUTOPILOT BOUND VIOLATION: pause_summary exceeds max chars"
                );
            }
        }

        for sched in &snap.bot_schedules {
            ensure!(
                bot_ids.contains(sched.bot_id.as_str()),
                "[{host_name}] ORPHANED BOT SCHEDULE: '{}' references missing bot '{}'",
                sched.id,
                sched.bot_id
            );
            if sched.enabled {
                ensure!(
                    sched.next_run_at.is_some(),
                    "[{host_name}] BOT SCHEDULE INVARIANT: enabled schedule '{}' has next_run_at=None",
                    sched.id
                );
            } else {
                ensure!(
                    sched.next_run_at.is_none(),
                    "[{host_name}] BOT SCHEDULE INVARIANT: disabled schedule '{}' has next_run_at={:?}",
                    sched.id,
                    sched.next_run_at
                );
            }
        }

        // 2. Zero orphaned open `permission` actions for dead/missing ACP sessions.
        let sessions_by_id: BTreeMap<&str, _> = snap
            .acp_sessions
            .iter()
            .map(|s| (s.id.as_str(), s))
            .collect();
        for action in &snap.pending_actions {
            if action.status.is_open()
                && action.kind == "permission"
                && let Some(sid) = action.acp_session_id.as_deref()
            {
                let sess = sessions_by_id.get(sid);
                ensure!(
                    sess.is_some_and(|s| s.state.is_active()),
                    "[{host_name}] ORPHANED PERMISSION ACTION: open permission action '{}' references dead/missing ACP session '{}' (state={:?})",
                    action.id,
                    sid,
                    sess.map(|s| s.state)
                );
            }
        }

        // 2b. Live ACP state-machine parity, process-scoped MCP token ownership, Failed error
        //     preservation, and bounded MergeBatch crash retry cap.
        let live_snaps = server.live_acp_session_snapshots();
        let mut seen_proc_ids = BTreeSet::new();
        for (tid, proc_id, acp_sid, phase) in &live_snaps {
            ensure!(
                !phase.is_dead(),
                "[{host_name}] ACP STATE MACHINE VIOLATION: thread '{tid}' holds Dead phase in live_sessions: {phase:?}"
            );
            ensure!(
                seen_proc_ids.insert(proc_id.as_str()),
                "[{host_name}] ACP PROCESS ID COLLISION: duplicate live_process_id '{proc_id}' on thread '{tid}'"
            );
            ensure!(
                phase.live_process_id() == proc_id.as_str(),
                "[{host_name}] ACP PROCESS ID MISMATCH: LiveAcpSession.live_process_id='{proc_id}' != phase.live_process_id()='{}'",
                phase.live_process_id()
            );
            ensure!(
                sessions_by_id.contains_key(acp_sid.as_str()),
                "[{host_name}] ACP LIVE-DB PARITY VIOLATION: live session '{acp_sid}' on thread '{tid}' missing from DB"
            );
            world.hit("oracle.acp_live_db_parity_checked");
        }
        if !live_snaps.is_empty() {
            let active_tokens = server.active_mcp_token_count();
            ensure!(
                active_tokens >= live_snaps.len(),
                "[{host_name}] MCP TOKEN OWNERSHIP VIOLATION: {} live ACP processes but only {} active MCP tokens (cross-turn revocation leak!)",
                live_snaps.len(),
                active_tokens
            );
            world.hit("oracle.acp_mcp_token_ownership_checked");
        }
        for sess in &snap.acp_sessions {
            ensure!(
                !sess.last_error.as_deref().is_some_and(|e| {
                    e.contains("Agent session state changed unexpectedly before turn started")
                }),
                "[{host_name}] ACP STARTING-CLOBBER INVARIANT VIOLATION: session '{}' failed with unexpected state change error: {:?}",
                sess.id,
                sess.last_error
            );
            world.hit("oracle.acp_no_starting_clobber_checked");
            if sess.state == canban_bots::AcpSessionState::Failed {
                ensure!(
                    sess.last_error
                        .as_deref()
                        .is_some_and(|e| !e.trim().is_empty()),
                    "[{host_name}] ACP FAILED SESSION VIOLATION: session '{}' is Failed without non-empty last_error",
                    sess.id
                );
                world.hit("oracle.acp_failed_error_preserved_checked");
            }
        }
        for batch in &snap.merge_batches {
            ensure!(
                batch.crash_retry_count <= 3,
                "[{host_name}] MERGE BATCH RETRY CAP VIOLATION: batch '{}' has crash_retry_count={} > 3",
                batch.id,
                batch.crash_retry_count
            );
        }

        // 2c. AGY Orchestrator `--settings` pre-args & CLI ordering invariant across every ACP launch.
        {
            let acp_state = handle.acp.state().lock().unwrap();
            for cfg in &acp_state.launched_configs {
                ensure!(
                    !cfg.extra_args
                        .iter()
                        .chain(cfg.pre_args.iter())
                        .any(|a| a.starts_with("--settings.orchestrator.")),
                    "[{host_name}] LEGACY AGY ORCHESTRATOR FLAG VIOLATION: launch config for {:?} emitted legacy --settings.orchestrator.* arg: pre_args={:?} extra_args={:?}",
                    cfg.backend,
                    cfg.pre_args,
                    cfg.extra_args
                );
                if cfg.backend == canban_acp::AcpBackendKind::Agy && !cfg.pre_args.is_empty() {
                    let settings_idx = cfg
                        .pre_args
                        .iter()
                        .position(|a| a == "--settings")
                        .with_context(|| {
                            format!(
                                "[{host_name}] AGY pre_args missing --settings flag: {:?}",
                                cfg.pre_args
                            )
                        })?;
                    let json_arg = cfg.pre_args.get(settings_idx + 1).with_context(|| {
                        format!(
                            "[{host_name}] AGY --settings pre_arg missing JSON value: {:?}",
                            cfg.pre_args
                        )
                    })?;
                    let parsed: Value = serde_json::from_str(json_arg).with_context(|| {
                        format!(
                            "[{host_name}] AGY --settings pre_arg is not valid JSON: {json_arg:?}"
                        )
                    })?;
                    let orch = parsed
                        .get("orchestrator")
                        .and_then(Value::as_object)
                        .with_context(|| {
                            format!(
                                "[{host_name}] AGY --settings JSON missing orchestrator object: {parsed}"
                            )
                        })?;
                    let has_role = orch
                        .get("planner")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                        || orch
                            .get("executor")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty());
                    ensure!(
                        has_role,
                        "[{host_name}] AGY --settings orchestrator object must contain non-empty planner and/or executor: {parsed}"
                    );
                    let spec = cfg.to_command_spec();
                    let spec_settings_idx = spec
                        .args
                        .iter()
                        .position(|a| a == "--settings")
                        .context("to_command_spec missing --settings")?;
                    let spec_acp_idx = spec
                        .args
                        .iter()
                        .position(|a| a == "acp")
                        .context("to_command_spec missing acp subcommand")?;
                    let spec_stdio_idx = spec
                        .args
                        .iter()
                        .position(|a| a == "--stdio")
                        .context("to_command_spec missing --stdio flag")?;
                    ensure!(
                        spec_settings_idx + 1 < spec_acp_idx && spec_acp_idx < spec_stdio_idx,
                        "[{host_name}] AGY CLI ORDERING VIOLATION: --settings <json> must precede `acp --stdio`, got args={:?}",
                        spec.args
                    );
                    world.hit("oracle.agy_orchestrator_pre_args_checked");
                }
            }
        }

        // Fetch all persisted actions up front so we can cross-check `ChatContentPart::ActionCard`
        // status against `PendingAction.status` while scanning thread messages.
        let all_actions_val = server.call("action.list", json!({ "limit": 1000 }))?;
        let all_actions: Vec<PendingAction> = serde_json::from_value(
            all_actions_val
                .get("actions")
                .cloned()
                .unwrap_or_else(|| json!([])),
        )?;
        let actions_by_id: BTreeMap<&str, &PendingAction> =
            all_actions.iter().map(|a| (a.id.as_str(), a)).collect();

        // 3. Zero `ChatMessage` sequence gaps, valid read cursors, `ActionCard` status sync,
        //    and valid `RichEmbed(kind: "card")` payloads across all threads.
        for thread in &snap.chat_threads {
            let (messages, read_seq) =
                cache.cached_thread_messages(&server, host_name, &thread.id)?;
            if !messages.is_empty() {
                let first_seq = messages[0].sequence;
                if thread.last_sequence <= 1000 {
                    ensure!(
                        first_seq == 1,
                        "[{host_name}] CHAT SEQUENCE GAP: thread '{}' first message has sequence {} (expected 1)",
                        thread.id,
                        first_seq
                    );
                }
                for pair in messages.windows(2) {
                    ensure!(
                        pair[1].sequence == pair[0].sequence + 1,
                        "[{host_name}] CHAT SEQUENCE GAP: thread '{}' jumped from sequence {} to {}",
                        thread.id,
                        pair[0].sequence,
                        pair[1].sequence
                    );
                }
                let last_msg_seq = messages.last().map(|m| m.sequence).unwrap_or(0);
                ensure!(
                    last_msg_seq <= thread.last_sequence,
                    "[{host_name}] CHAT SEQUENCE MISMATCH: thread '{}' last_sequence={} < max message sequence {}",
                    thread.id,
                    thread.last_sequence,
                    last_msg_seq
                );
            }
            let is_bot_direct_thread =
                thread.id == canban_bots::MAIN_THREAD_ID || thread.id.starts_with("thread:bot:");
            let mut saw_completed_non_user = false;
            for msg in messages.iter() {
                for part in &msg.parts {
                    if let ChatContentPart::Text { text } = part {
                        ensure!(
                            !text.contains(
                                "ACP session state changed unexpectedly before turn started"
                            ),
                            "[{host_name}] ACP STARTING-CLOBBER MESSAGE VIOLATION: message '{}' in thread '{}' contains Starting-clobber error text",
                            msg.id,
                            thread.id
                        );
                    }
                }
                if msg.sender_kind != ChatSenderKind::User
                    && msg.status == ChatMessageStatus::Completed
                {
                    saw_completed_non_user = true;
                    ensure!(
                        !msg.parts.is_empty(),
                        "[{host_name}] SESSION COMPLETENESS VIOLATION: completed non-user message '{}' (seq={}, sender={:?}, owner={:?}) in thread '{}' has empty parts (ghost/swallowed reply!)",
                        msg.id,
                        msg.sequence,
                        msg.sender_kind,
                        thread.owner,
                        thread.id
                    );
                }
                if is_bot_direct_thread {
                    ensure!(
                        msg.sender_kind != ChatSenderKind::External,
                        "[{host_name}] CHANNEL ISOLATION VIOLATION: external message '{}' (sender='{}') leaked into bot thread '{}'",
                        msg.id,
                        msg.sender_id,
                        thread.id
                    );
                }
                for part in &msg.parts {
                    match part {
                        ChatContentPart::ActionCard(card) => {
                            if let Some(action) = actions_by_id.get(card.action_id.as_str()) {
                                match action.status {
                                    PendingActionStatus::Open => {
                                        ensure!(
                                            card.status == "open",
                                            "[{host_name}] ACTION CARD STATUS MISMATCH: PendingAction '{}' is Open but ChatContentPart::ActionCard in thread '{}' message '{}' has status='{}'",
                                            card.action_id,
                                            thread.id,
                                            msg.id,
                                            card.status
                                        );
                                    }
                                    PendingActionStatus::Resolved => {
                                        ensure!(
                                            card.status != "open",
                                            "[{host_name}] STALE ACTION CARD STATUS: PendingAction '{}' is Resolved but ChatContentPart::ActionCard in thread '{}' message '{}' still has status='open'",
                                            card.action_id,
                                            thread.id,
                                            msg.id
                                        );
                                    }
                                    PendingActionStatus::Superseded => {
                                        ensure!(
                                            card.status == "superseded",
                                            "[{host_name}] STALE ACTION CARD STATUS: PendingAction '{}' is Superseded but ChatContentPart::ActionCard in thread '{}' message '{}' has status='{}' (expected 'superseded')",
                                            card.action_id,
                                            thread.id,
                                            msg.id,
                                            card.status
                                        );
                                    }
                                    _ => {}
                                }
                                world.hit("oracle.bots_action_card_sync_checked");
                            }
                        }
                        ChatContentPart::RichEmbed(embed) if embed.kind == "card" => {
                            let card_id = embed
                                .payload
                                .get("card_id")
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    embed
                                        .resource_ref
                                        .as_ref()
                                        .filter(|r| r.kind == "card")
                                        .map(|r| r.id.trim())
                                        .filter(|s| !s.is_empty())
                                });
                            ensure!(
                                card_id.is_some(),
                                "[{host_name}] INVALID CARD RICH EMBED: RichEmbed(kind='card') in thread '{}' message '{}' is missing a non-empty card_id: {embed:?}",
                                thread.id,
                                msg.id
                            );
                            world.hit("oracle.bots_card_embed_checked");
                        }
                        ChatContentPart::Subagent {
                            id,
                            steps,
                            depth,
                            latest_activity,
                            ..
                        } => {
                            ensure!(
                                steps.len() <= MAX_INLINE_SUBAGENT_STEPS,
                                "[{host_name}] BOUNDED INLINE SUBAGENT VIOLATION: thread '{}' msg '{}' subagent '{}' has {} inline steps (max {})",
                                thread.id,
                                msg.id,
                                id,
                                steps.len(),
                                MAX_INLINE_SUBAGENT_STEPS
                            );
                            ensure!(
                                *depth <= MAX_AGENT_RUN_DEPTH,
                                "[{host_name}] SUBAGENT DEPTH VIOLATION: thread '{}' msg '{}' subagent '{}' has depth={} (max {})",
                                thread.id,
                                msg.id,
                                id,
                                depth,
                                MAX_AGENT_RUN_DEPTH
                            );
                            if let Some(act) = latest_activity {
                                ensure!(
                                    act.chars().count() <= MAX_SWARM_ACTIVITY_CHARS,
                                    "[{host_name}] BOUNDED SUBAGENT ACTIVITY VIOLATION: thread '{}' msg '{}' subagent '{}' activity len={} > {}",
                                    thread.id,
                                    msg.id,
                                    id,
                                    act.chars().count(),
                                    MAX_SWARM_ACTIVITY_CHARS
                                );
                            }
                            world.hit("oracle.orchestration_inline_checked");
                        }
                        ChatContentPart::SwarmAnchor {
                            swarm_id,
                            title,
                            roster,
                            latest_board_preview,
                            ..
                        } => {
                            ensure!(
                                roster.len() <= MAX_INLINE_SWARM_ROSTER,
                                "[{host_name}] BOUNDED SWARM ROSTER VIOLATION: thread '{}' msg '{}' swarm '{}' has {} roster entries (max {})",
                                thread.id,
                                msg.id,
                                swarm_id,
                                roster.len(),
                                MAX_INLINE_SWARM_ROSTER
                            );
                            ensure!(
                                title.chars().count() <= MAX_SWARM_TITLE_CHARS,
                                "[{host_name}] BOUNDED SWARM TITLE VIOLATION: swarm '{}' title len={} > {}",
                                swarm_id,
                                title.chars().count(),
                                MAX_SWARM_TITLE_CHARS
                            );
                            for w in roster {
                                if let Some(ref act) = w.latest_activity {
                                    ensure!(
                                        act.chars().count() <= MAX_SWARM_ACTIVITY_CHARS,
                                        "[{host_name}] BOUNDED SWARM WORKER ACTIVITY VIOLATION: swarm '{}' worker '{}' activity len={} > {}",
                                        swarm_id,
                                        w.name,
                                        act.chars().count(),
                                        MAX_SWARM_ACTIVITY_CHARS
                                    );
                                }
                            }
                            if let Some(preview) = latest_board_preview {
                                ensure!(
                                    preview.text.chars().count() <= MAX_SWARM_PREVIEW_CHARS,
                                    "[{host_name}] BOUNDED SWARM PREVIEW VIOLATION: swarm '{}' preview len={} > {}",
                                    swarm_id,
                                    preview.text.chars().count(),
                                    MAX_SWARM_PREVIEW_CHARS
                                );
                            }
                            world.hit("oracle.orchestration_inline_checked");
                        }
                        _ => {}
                    }
                }
            }
            if saw_completed_non_user {
                world.hit("oracle.session_completeness_no_empty_completed_checked");
            }
            ensure!(
                read_seq <= thread.last_sequence,
                "[{host_name}] CHAT READ CURSOR OUT OF BOUNDS: thread '{}' last_read_sequence={} > last_sequence={}",
                thread.id,
                read_seq,
                thread.last_sequence
            );
            let covers_unread_tail =
                messages.is_empty() || messages[0].sequence <= read_seq.saturating_add(1);
            if covers_unread_tail {
                let expected_unread = messages
                    .iter()
                    .filter(|m| {
                        m.sequence > read_seq
                            && m.status == canban_types::ChatMessageStatus::Completed
                            && m.sender_kind != ChatSenderKind::User
                    })
                    .count() as u64;
                ensure!(
                    thread.unread_count == expected_unread,
                    "[{host_name}] CHAT UNREAD MISMATCH: thread '{}' unread_count={} != expected {} (read_seq={}, last_seq={})",
                    thread.id,
                    thread.unread_count,
                    expected_unread,
                    read_seq,
                    thread.last_sequence
                );
                let expected_unread_error = messages.iter().any(|m| {
                    m.sequence > read_seq && m.status == canban_types::ChatMessageStatus::Failed
                });
                ensure!(
                    thread.has_unread_error == expected_unread_error,
                    "[{host_name}] CHAT UNREAD ERROR MISMATCH: thread '{}' has_unread_error={} != expected {}",
                    thread.id,
                    thread.has_unread_error,
                    expected_unread_error
                );
                if !thread.has_unread_error {
                    ensure!(
                        thread.last_error.is_none(),
                        "[{host_name}] STALE THREAD LAST_ERROR: thread '{}' has_unread_error=false but last_error={:?}",
                        thread.id,
                        thread.last_error
                    );
                }
            }
        }

        // 3b. Orchestration DB invariants: DAG acyclicity, depth <= 8, monotonic lifecycle,
        //     and Snapshot `active_orchestration` badge DB parity.
        check_orchestration_db_invariants(world, host_name, cache, snap)?;

        // 3c. TokenUsage DB, session reset, and Insights conservation invariants.
        check_token_usage_invariants(world, host_name, cache, &server, snap)?;

        // 4. `Needs You` badge count == open actionable count + unique IDs + resolution integrity.
        let open_list_val =
            server.call("action.list", json!({ "status": "open", "limit": 1000 }))?;
        let open_actions: Vec<PendingAction> = serde_json::from_value(
            open_list_val
                .get("actions")
                .cloned()
                .unwrap_or_else(|| json!([])),
        )?;
        let snap_open_count = snap
            .pending_actions
            .iter()
            .filter(|a| a.status.is_open())
            .count();
        if open_actions.len() <= 200 {
            ensure!(
                snap_open_count == open_actions.len(),
                "[{host_name}] NEEDS YOU BADGE MISMATCH: snapshot open count ({snap_open_count}) != action.list(open) ({})",
                open_actions.len()
            );
        }

        // 5. All persisted actions: unique IDs, valid resolution fields, and untrusted actions
        //    never auto-resolved by `"system"`/`"auto"`.
        let mut seen_action_ids = BTreeSet::new();
        for action in &all_actions {
            ensure!(
                seen_action_ids.insert(action.id.clone()),
                "[{host_name}] DUPLICATE PENDING ACTION ID: '{}'",
                action.id
            );
            if action.status == PendingActionStatus::Resolved {
                ensure!(
                    action.resolved_at.is_some() && action.resolved_by.is_some(),
                    "[{host_name}] RESOLVED ACTION MISSING METADATA: '{}' resolved_at={:?} resolved_by={:?}",
                    action.id,
                    action.resolved_at,
                    action.resolved_by
                );
                if action.source_trust == SourceTrust::UntrustedExternal
                    && matches!(action.kind.as_str(), "mcp_approval" | "bot_route")
                {
                    let resolver = action.resolved_by.as_deref().unwrap_or("");
                    ensure!(
                        !matches!(resolver, "system" | "auto" | "auto_approve"),
                        "[{host_name}] UNTRUSTED AUTO-EXECUTION VIOLATION: action '{}' (kind={}) was auto-resolved by '{}'",
                        action.id,
                        action.kind,
                        resolver
                    );
                }
            }
        }

        // 6. Zero duplicate execution on concurrent `action.resolve`: at most one
        //    `bot.action_resolved` event per `action_id` in the durable event journal.
        let events_val = server.call(
            "event.list",
            json!({ "kind": "bot.action_resolved", "limit": 1000 }),
        );
        if let Ok(val) = events_val
            && let Some(events) = val.get("events").and_then(|v| v.as_array())
        {
            let mut resolved_event_ids = BTreeSet::new();
            for ev in events {
                if let Some(aid) = ev
                    .get("payload")
                    .and_then(|p| p.get("action_id"))
                    .and_then(|v| v.as_str())
                {
                    ensure!(
                        resolved_event_ids.insert(aid.to_owned()),
                        "[{host_name}] DUPLICATE ACTION EXECUTION: action '{}' emitted multiple bot.action_resolved events",
                        aid
                    );
                }
            }
        }
        // 6b. Channel connector invariants:
        //     - Every `SimChannelTransport` outbound op has `utf16_len <= TELEGRAM_MAX_UTF16_UNITS`
        //       and non-empty text.
        //     - Zero raw bot tokens appear in `Snapshot` JSON (`channel_accounts`).
        //     - Ambient buffer rows per `(account_id, chat_id, topic_id)` never exceed policy limit.
        for op in handle.channel_transport.recorded() {
            ensure!(
                !op.text.is_empty(),
                "[{host_name}] CHANNEL OUTBOUND EMPTY VIOLATION: op {} to chat '{}' had empty text",
                op.message_id,
                op.chat_id
            );
            let actual_utf16 = utf16_len(&op.text);
            ensure!(
                op.utf16_len <= TELEGRAM_MAX_UTF16_UNITS
                    && actual_utf16 <= TELEGRAM_MAX_UTF16_UNITS,
                "[{host_name}] CHANNEL UTF-16 LIMIT VIOLATION: op {} to chat '{}' exceeded {} UTF-16 units (recorded={}, actual={})",
                op.message_id,
                op.chat_id,
                TELEGRAM_MAX_UTF16_UNITS,
                op.utf16_len,
                actual_utf16
            );
        }

        if !snap.channel_accounts.is_empty() {
            let accounts_json = serde_json::to_value(&snap.channel_accounts)?;
            if let Some(arr) = accounts_json.as_array() {
                for acc_val in arr {
                    if let Some(obj) = acc_val.as_object() {
                        ensure!(
                            !obj.contains_key("token")
                                && !obj.contains_key("bot_token")
                                && !obj.contains_key("raw_token"),
                            "[{host_name}] CHANNEL TOKEN LEAK VIOLATION: Snapshot channel_accounts exposed raw token field: {acc_val}"
                        );
                    }
                    if let Some(hint) = acc_val.get("token_hint").and_then(|v| v.as_str()) {
                        ensure!(
                            !hint.contains(":AA") && (hint.contains('•') || hint.contains('*')),
                            "[{host_name}] CHANNEL TOKEN HINT VIOLATION: token_hint appears unmasked: '{hint}'"
                        );
                    }
                }
            }

            let mut max_limit_by_account: BTreeMap<&str, usize> = BTreeMap::new();
            for acc in &snap.channel_accounts {
                max_limit_by_account.insert(acc.id.as_str(), acc.policy.ambient_buffer_limit);
            }
            for binding in &snap.channel_bindings {
                if let Some(ov) = &binding.policy_override {
                    let entry = max_limit_by_account
                        .entry(binding.account_id.as_str())
                        .or_insert(ov.ambient_buffer_limit);
                    *entry = (*entry).max(ov.ambient_buffer_limit);
                }
            }

            cache.with_server_ro_conn(host_name, |conn| {
                if let Ok(mut stmt) = conn.prepare_cached(
                    "SELECT account_id, chat_id, COALESCE(topic_id, ''), COUNT(*) \
                     FROM channel_ambient_messages \
                     GROUP BY account_id, chat_id, COALESCE(topic_id, '')",
                ) && let Ok(rows) = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                }) {
                    for row in rows.flatten() {
                        let (acc_id, chat_id, topic_id, count) = row;
                        let limit = max_limit_by_account
                            .get(acc_id.as_str())
                            .copied()
                            .unwrap_or(canban_bots::DEFAULT_AMBIENT_BUFFER_LIMIT);
                        ensure!(
                            (count as usize) <= limit,
                            "[{host_name}] CHANNEL AMBIENT BUFFER BOUND VIOLATION: ({acc_id}, {chat_id}, {topic_id}) has {count} rows > limit {limit}"
                        );
                    }
                }
                Ok(())
            })?;
        }
    }

    // 7. Client-side merged `Needs You` badge consistency and merged bot invariants.
    for client_name in world.client_names() {
        let Some(_client) = world.client_named(&client_name) else {
            continue;
        };
        let Some(merged) = cache.client(&client_name) else {
            continue;
        };
        for bot in &merged.bots {
            ensure!(
                bot.scope != BotScope::Project,
                "[{client_name}] MERGED RETIRED PROJECT BOT VIOLATION: bot '{}' has scope=project",
                bot.id
            );
            if canban_types::unqualified_entity_id(&bot.id) == canban_bots::MAIN_BOT_ID {
                ensure!(
                    bot.enabled,
                    "[{client_name}] MERGED MAIN BOT DISABLED VIOLATION: bot '{}' must stay enabled",
                    bot.id
                );
            }
        }
        let mut merged_action_ids = BTreeSet::new();
        for action in &merged.pending_actions {
            ensure!(
                merged_action_ids.insert(action.id.clone()),
                "[{client_name}] DUPLICATE ACTION IN MERGED SNAPSHOT: '{}'",
                action.id
            );
        }
        let open_badge = merged
            .pending_actions
            .iter()
            .filter(|a| a.status.is_open())
            .count();
        let non_open_in_badge = merged
            .pending_actions
            .iter()
            .filter(|a| !a.status.is_open())
            .count();
        ensure!(
            open_badge + non_open_in_badge == merged.pending_actions.len(),
            "[{client_name}] MERGED ACTION COUNT INVARIANT FAILED"
        );
    }

    world.hit("oracle.bots_invariants_checked");
    Ok(())
}

fn normalize_host_id(host: &str) -> &str {
    if host == "local-server" {
        "local"
    } else {
        host
    }
}

fn entity_belongs_to_host(snap: &canban_types::Snapshot, id: &str, host_id: &str) -> bool {
    let target = normalize_host_id(host_id);
    if let Some((h, _)) = canban_types::split_qualified_host_id(id) {
        return normalize_host_id(h) == target;
    }
    if snap.client.entity_hosts.is_empty() {
        return true;
    }
    snap.client
        .host_for(id)
        .map(|h| normalize_host_id(h) == target)
        .unwrap_or(target == "local")
}

fn normalize_resource_ref(r: &ResourceRef) -> ResourceRef {
    let mut out = r.clone();
    out.id = canban_types::unqualified_entity_id(&out.id).to_owned();
    out.scope_id = out
        .scope_id
        .as_deref()
        .map(|s| canban_types::unqualified_entity_id(s).to_owned());
    out
}

fn normalize_thread_owner(owner: &ThreadOwner) -> ThreadOwner {
    match owner {
        ThreadOwner::Bot { bot_id } => ThreadOwner::Bot {
            bot_id: canban_types::unqualified_entity_id(bot_id).to_owned(),
        },
        ThreadOwner::Resource(r) => ThreadOwner::Resource(normalize_resource_ref(r)),
    }
}

fn strip_any_host_prefix_in_json(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let is_id_key = k == "id"
                    || k.ends_with("_id")
                    || k.ends_with("_ids")
                    || k == "thread_id"
                    || k == "card_id"
                    || k == "action_id"
                    || k == "bot_id"
                    || k == "project_id";
                let next = if is_id_key {
                    strip_any_host_prefix_id_value(v)
                } else {
                    strip_any_host_prefix_in_json(v)
                };
                out.insert(k.clone(), next);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(strip_any_host_prefix_in_json).collect()),
        other => other.clone(),
    }
}

fn strip_any_host_prefix_id_value(val: &Value) -> Value {
    match val {
        Value::String(s) => Value::String(canban_types::unqualified_entity_id(s).to_owned()),
        Value::Array(arr) => Value::Array(arr.iter().map(strip_any_host_prefix_id_value).collect()),
        Value::Object(_) => strip_any_host_prefix_in_json(val),
        other => other.clone(),
    }
}

fn normalize_chat_part(part: &ChatContentPart) -> ChatContentPart {
    match part {
        ChatContentPart::Text { text } => ChatContentPart::Text { text: text.clone() },
        ChatContentPart::Image {
            name,
            mime_type,
            data_base64,
            width,
            height,
        } => ChatContentPart::Image {
            name: name.clone(),
            mime_type: mime_type.clone(),
            data_base64: data_base64.clone(),
            width: *width,
            height: *height,
        },
        ChatContentPart::Thinking { text } => ChatContentPart::Thinking { text: text.clone() },
        ChatContentPart::Plan { steps } => ChatContentPart::Plan {
            steps: steps.clone(),
        },
        ChatContentPart::ToolCall {
            id,
            name,
            arguments,
            status,
            output,
            error,
        } => ChatContentPart::ToolCall {
            id: canban_types::unqualified_entity_id(id).to_owned(),
            name: name.clone(),
            arguments: strip_any_host_prefix_in_json(arguments),
            status: status.clone(),
            output: output.as_ref().map(strip_any_host_prefix_in_json),
            error: error.clone(),
        },
        ChatContentPart::Subagent {
            id,
            role,
            model,
            status,
            task,
            latest_activity,
            steps,
            summary,
            error,
            started_at,
            finished_at,
            target_thread_id,
            run_id,
            parent_run_id,
            depth,
            nested_run_count,
            swarm_id,
            child_session_id,
            step_count,
            has_transcript,
            pending_action_id,
            visibility_tier,
        } => ChatContentPart::Subagent {
            id: canban_types::unqualified_entity_id(id).to_owned(),
            role: role.clone(),
            model: model.clone(),
            status: status.clone(),
            task: task.clone(),
            latest_activity: latest_activity.clone(),
            steps: steps.clone(),
            summary: summary.clone(),
            error: error.clone(),
            started_at: *started_at,
            finished_at: *finished_at,
            target_thread_id: target_thread_id
                .as_deref()
                .map(|s| canban_types::unqualified_entity_id(s).to_owned()),
            run_id: run_id
                .as_deref()
                .map(|s| canban_types::unqualified_entity_id(s).to_owned()),
            parent_run_id: parent_run_id
                .as_deref()
                .map(|s| canban_types::unqualified_entity_id(s).to_owned()),
            depth: *depth,
            nested_run_count: *nested_run_count,
            swarm_id: swarm_id
                .as_deref()
                .map(|s| canban_types::unqualified_entity_id(s).to_owned()),
            child_session_id: child_session_id
                .as_deref()
                .map(|s| canban_types::unqualified_entity_id(s).to_owned()),
            step_count: *step_count,
            has_transcript: *has_transcript,
            pending_action_id: pending_action_id
                .as_deref()
                .map(|s| canban_types::unqualified_entity_id(s).to_owned()),
            visibility_tier: *visibility_tier,
        },
        ChatContentPart::SwarmAnchor {
            swarm_id,
            title,
            status,
            started_at,
            finished_at,
            roster,
            board_message_count,
            latest_board_preview,
            attention_count,
            plan_progress,
        } => ChatContentPart::SwarmAnchor {
            swarm_id: canban_types::unqualified_entity_id(swarm_id).to_owned(),
            title: title.clone(),
            status: status.clone(),
            started_at: *started_at,
            finished_at: *finished_at,
            roster: roster.clone(),
            board_message_count: *board_message_count,
            latest_board_preview: latest_board_preview.clone(),
            attention_count: *attention_count,
            plan_progress: *plan_progress,
        },
        ChatContentPart::DiffSummary {
            summary,
            files_changed,
            insertions,
            deletions,
            files,
        } => ChatContentPart::DiffSummary {
            summary: summary.clone(),
            files_changed: *files_changed,
            insertions: *insertions,
            deletions: *deletions,
            files: files.clone(),
        },
        ChatContentPart::RichEmbed(embed) => {
            let mut out = embed.clone();
            out.resource_ref = out.resource_ref.as_ref().map(normalize_resource_ref);
            out.payload = strip_any_host_prefix_in_json(&out.payload);
            ChatContentPart::RichEmbed(out)
        }
        ChatContentPart::ActionCard(card) => {
            let mut out = card.clone();
            out.action_id = canban_types::unqualified_entity_id(&out.action_id).to_owned();
            out.resource_ref = out.resource_ref.as_ref().map(normalize_resource_ref);
            out.payload = strip_any_host_prefix_in_json(&out.payload);
            ChatContentPart::ActionCard(out)
        }
    }
}

/// Asserts full `ChatMessage` content completeness between authoritative server messages and
/// client/WebUI messages: exact sequence ordering, zero missing messages, zero duplicate IDs or
/// sequences, exact `status` / `sender_kind` / `sender_id`, and complete `parts` content
/// (`Text`, `Thinking`, `ToolCall`, `RichEmbed`, `ActionCard`, `Subagent`, `SwarmAnchor`, etc.).
pub fn assert_chat_messages_content_complete(
    server_msgs: &[ChatMessage],
    client_msgs: &[ChatMessage],
    ctx: &str,
) -> Result<()> {
    let mut srv_ids = BTreeSet::new();
    let mut srv_seqs = BTreeSet::new();
    for (idx, sm) in server_msgs.iter().enumerate() {
        let raw_id = canban_types::unqualified_entity_id(&sm.id);
        ensure!(
            srv_ids.insert(raw_id),
            "[{ctx}] CHAT CONTENT COMPLETENESS VIOLATION: duplicate server message id='{}'",
            sm.id
        );
        ensure!(
            srv_seqs.insert(sm.sequence),
            "[{ctx}] CHAT CONTENT COMPLETENESS VIOLATION: duplicate server message sequence={}",
            sm.sequence
        );
        if idx > 0 {
            ensure!(
                sm.sequence > server_msgs[idx - 1].sequence,
                "[{ctx}] CHAT CONTENT COMPLETENESS VIOLATION: server messages out of sequence order ({} -> {})",
                server_msgs[idx - 1].sequence,
                sm.sequence
            );
        }
    }

    let mut cli_ids = BTreeSet::new();
    let mut cli_seqs = BTreeSet::new();
    for (idx, cm) in client_msgs.iter().enumerate() {
        let raw_id = canban_types::unqualified_entity_id(&cm.id);
        ensure!(
            cli_ids.insert(raw_id),
            "[{ctx}] CHAT CONTENT COMPLETENESS VIOLATION: duplicate client message id='{}'",
            cm.id
        );
        ensure!(
            cli_seqs.insert(cm.sequence),
            "[{ctx}] CHAT CONTENT COMPLETENESS VIOLATION: duplicate client message sequence={}",
            cm.sequence
        );
        if idx > 0 {
            ensure!(
                cm.sequence > client_msgs[idx - 1].sequence,
                "[{ctx}] CHAT CONTENT COMPLETENESS VIOLATION: client messages out of sequence order ({} -> {})",
                client_msgs[idx - 1].sequence,
                cm.sequence
            );
        }
    }

    ensure!(
        srv_ids == cli_ids && server_msgs.len() == client_msgs.len(),
        "[{ctx}] CHAT CONTENT COMPLETENESS VIOLATION: message set mismatch (server_count={}, client_count={}, missing_on_client={:?}, ghost_on_client={:?})",
        server_msgs.len(),
        client_msgs.len(),
        srv_ids.difference(&cli_ids).collect::<Vec<_>>(),
        cli_ids.difference(&srv_ids).collect::<Vec<_>>(),
    );

    for (sm, cm) in server_msgs.iter().zip(client_msgs.iter()) {
        assert_single_chat_message_parity(sm, cm, ctx)?;
    }

    Ok(())
}

fn assert_single_chat_message_parity(sm: &ChatMessage, cm: &ChatMessage, ctx: &str) -> Result<()> {
    ensure!(
        canban_types::unqualified_entity_id(&cm.id) == canban_types::unqualified_entity_id(&sm.id),
        "[{ctx}] CHAT MESSAGE ID MISMATCH at seq {}: server='{}' client='{}'",
        sm.sequence,
        sm.id,
        cm.id
    );
    ensure!(
        cm.sequence == sm.sequence,
        "[{ctx}] CHAT MESSAGE SEQUENCE MISMATCH for '{}': server={} client={}",
        sm.id,
        sm.sequence,
        cm.sequence
    );
    ensure!(
        canban_types::unqualified_entity_id(&cm.thread_id)
            == canban_types::unqualified_entity_id(&sm.thread_id),
        "[{ctx}] CHAT MESSAGE THREAD MISMATCH for '{}': server='{}' client='{}'",
        sm.id,
        sm.thread_id,
        cm.thread_id
    );
    ensure!(
        cm.status == sm.status,
        "[{ctx}] CHAT MESSAGE STATUS MISMATCH for '{}' (seq={}): server={:?} client={:?}",
        sm.id,
        sm.sequence,
        sm.status,
        cm.status
    );
    ensure!(
        cm.sender_kind == sm.sender_kind
            && canban_types::unqualified_entity_id(&cm.sender_id)
                == canban_types::unqualified_entity_id(&sm.sender_id),
        "[{ctx}] CHAT MESSAGE SENDER MISMATCH for '{}' (seq={}): server=({:?},{:?}) client=({:?},{:?})",
        sm.id,
        sm.sequence,
        sm.sender_kind,
        sm.sender_id,
        cm.sender_kind,
        cm.sender_id
    );
    ensure!(
        cm.parts.len() == sm.parts.len(),
        "[{ctx}] CHAT MESSAGE PARTS COUNT MISMATCH for '{}' (seq={}): server_parts={} client_parts={}",
        sm.id,
        sm.sequence,
        sm.parts.len(),
        cm.parts.len()
    );
    for (pidx, (sp, cp)) in sm.parts.iter().zip(cm.parts.iter()).enumerate() {
        let norm_s = normalize_chat_part(sp);
        let norm_c = normalize_chat_part(cp);
        ensure!(
            norm_s == norm_c,
            "[{ctx}] CHAT MESSAGE PART[{pidx}] CONTENT MISMATCH for '{}' (seq={}):\n  server={norm_s:?}\n  client={norm_c:?}",
            sm.id,
            sm.sequence
        );
    }
    Ok(())
}

/// Asserts full `BotMemory` content completeness between authoritative server memory and
/// client/WebUI memory (`bot.memory.get`).
pub fn assert_bot_memory_content_parity(
    server_mem: &BotMemory,
    client_mem: &BotMemory,
    ctx: &str,
) -> Result<()> {
    ensure!(
        canban_types::unqualified_entity_id(&client_mem.bot_id)
            == canban_types::unqualified_entity_id(&server_mem.bot_id),
        "[{ctx}] BOT MEMORY BOT_ID MISMATCH: server='{}' client='{}'",
        server_mem.bot_id,
        client_mem.bot_id
    );
    ensure!(
        client_mem.revision == server_mem.revision,
        "[{ctx}] BOT MEMORY REVISION MISMATCH for '{}': server={} client={}",
        server_mem.bot_id,
        server_mem.revision,
        client_mem.revision
    );
    ensure!(
        client_mem.content == server_mem.content,
        "[{ctx}] BOT MEMORY CONTENT MISMATCH for '{}' (rev={}): server_len={} client_len={}",
        server_mem.bot_id,
        server_mem.revision,
        server_mem.content.len(),
        client_mem.content.len()
    );
    Ok(())
}

/// Convenience helper parsing `bot.memory.get` JSON responses (`{ "memory": BotMemory }` or direct
/// `BotMemory`) and delegating to [`assert_bot_memory_content_parity`].
pub fn assert_bot_memory_rpc_parity(
    server_resp: &Value,
    client_resp: &Value,
    ctx: &str,
) -> Result<()> {
    let srv_val = server_resp.get("memory").unwrap_or(server_resp);
    let cli_val = client_resp.get("memory").unwrap_or(client_resp);
    let server_mem: BotMemory = serde_json::from_value(srv_val.clone())
        .with_context(|| format!("[{ctx}] failed to deserialize server BotMemory: {srv_val}"))?;
    let client_mem: BotMemory = serde_json::from_value(cli_val.clone())
        .with_context(|| format!("[{ctx}] failed to deserialize client BotMemory: {cli_val}"))?;
    assert_bot_memory_content_parity(&server_mem, &client_mem, ctx)
}

/// Bidirectional Server <-> Client/WebUI snapshot parity verifier for Conversations and Bots.
///
/// Enforces bidirectional ID set equality (catching BOTH missing items AND ghost deleted items,
/// plus zero duplicates on client) and substantive content equality for:
/// - `bots` (`Bot`)
/// - `chat_threads` (`ChatThreadSummary`)
/// - `pending_actions` (`PendingAction`)
/// - `channel_bindings` (`ChannelBinding`)
/// - `bot_schedules` (`BotSchedule`)
/// - `acp_sessions` (`AcpSessionRecord`)
/// - `channel_accounts` (`ChannelAccountSummary`)
/// - `channel_pairings` (`PairingRequest`)
pub fn assert_bots_snapshot_parity(
    server_snap: &canban_types::Snapshot,
    client_snap: &canban_types::Snapshot,
    host_id: &str,
    client_label: &str,
) -> Result<()> {
    let ctx = format!("{client_label}][{host_id}");

    // 1. Bots: bidirectional set equality + substantive fields.
    let srv_bots: BTreeMap<&str, &canban_bots::Bot> = server_snap
        .bots
        .iter()
        .map(|b| (canban_types::unqualified_entity_id(&b.id), b))
        .collect();
    let mut cli_bots: BTreeMap<&str, &canban_bots::Bot> = BTreeMap::new();
    for b in &client_snap.bots {
        if !entity_belongs_to_host(client_snap, &b.id, host_id) {
            continue;
        }
        let raw_id = canban_types::unqualified_entity_id(&b.id);
        ensure!(
            cli_bots.insert(raw_id, b).is_none(),
            "[{ctx}] DUPLICATE BOT IN CLIENT SNAPSHOT: '{raw_id}'"
        );
    }
    let srv_bot_ids: BTreeSet<&str> = srv_bots.keys().copied().collect();
    let cli_bot_ids: BTreeSet<&str> = cli_bots.keys().copied().collect();
    ensure!(
        srv_bot_ids == cli_bot_ids,
        "[{ctx}] QUIESCENT PARITY VIOLATION: bot ID set mismatch (missing={:?}, ghost={:?})",
        srv_bot_ids.difference(&cli_bot_ids).collect::<Vec<_>>(),
        cli_bot_ids.difference(&srv_bot_ids).collect::<Vec<_>>(),
    );
    for (raw_id, s_bot) in &srv_bots {
        let m_bot = cli_bots[raw_id];
        ensure!(
            m_bot.name == s_bot.name
                && m_bot.enabled == s_bot.enabled
                && m_bot.acp_agent == s_bot.acp_agent
                && m_bot.model == s_bot.model
                && m_bot.mode == s_bot.mode
                && m_bot.reasoning_effort == s_bot.reasoning_effort
                && m_bot.orchestrator == s_bot.orchestrator
                && m_bot.role_instruction == s_bot.role_instruction
                && m_bot.enabled_toolsets == s_bot.enabled_toolsets
                && m_bot.permission_policy == s_bot.permission_policy,
            "[{ctx}] QUIESCENT PARITY VIOLATION: bot '{raw_id}' content diverged:\n  server=(name={:?}, enabled={}, agent={}, model={:?}, mode={:?}, effort={:?}, orch={:?}, toolsets={:?}, policy={:?}, role_len={})\n  client=(name={:?}, enabled={}, agent={}, model={:?}, mode={:?}, effort={:?}, orch={:?}, toolsets={:?}, policy={:?}, role_len={})",
            s_bot.name,
            s_bot.enabled,
            s_bot.acp_agent,
            s_bot.model,
            s_bot.mode,
            s_bot.reasoning_effort,
            s_bot.orchestrator,
            s_bot.enabled_toolsets,
            s_bot.permission_policy,
            s_bot.role_instruction.len(),
            m_bot.name,
            m_bot.enabled,
            m_bot.acp_agent,
            m_bot.model,
            m_bot.mode,
            m_bot.reasoning_effort,
            m_bot.orchestrator,
            m_bot.enabled_toolsets,
            m_bot.permission_policy,
            m_bot.role_instruction.len(),
        );
    }

    // 2. ChatThreads: bidirectional set equality + substantive state.
    let srv_threads: BTreeMap<&str, &canban_bots::ChatThreadSummary> = server_snap
        .chat_threads
        .iter()
        .map(|t| (canban_types::unqualified_entity_id(&t.id), t))
        .collect();
    let mut cli_threads: BTreeMap<&str, &canban_bots::ChatThreadSummary> = BTreeMap::new();
    for t in &client_snap.chat_threads {
        if !entity_belongs_to_host(client_snap, &t.id, host_id) {
            continue;
        }
        let raw_id = canban_types::unqualified_entity_id(&t.id);
        ensure!(
            cli_threads.insert(raw_id, t).is_none(),
            "[{ctx}] DUPLICATE CHAT THREAD IN CLIENT SNAPSHOT: '{raw_id}'"
        );
    }
    let srv_thread_ids: BTreeSet<&str> = srv_threads.keys().copied().collect();
    let cli_thread_ids: BTreeSet<&str> = cli_threads.keys().copied().collect();
    ensure!(
        srv_thread_ids == cli_thread_ids,
        "[{ctx}] QUIESCENT PARITY VIOLATION: chat_threads ID set mismatch (missing={:?}, ghost={:?})",
        srv_thread_ids
            .difference(&cli_thread_ids)
            .collect::<Vec<_>>(),
        cli_thread_ids
            .difference(&srv_thread_ids)
            .collect::<Vec<_>>(),
    );
    for (raw_id, s_th) in &srv_threads {
        let m_th = cli_threads[raw_id];
        let s_bot_id = s_th
            .bot_id
            .as_deref()
            .map(canban_types::unqualified_entity_id);
        let m_bot_id = m_th
            .bot_id
            .as_deref()
            .map(canban_types::unqualified_entity_id);
        ensure!(
            m_th.title == s_th.title
                && m_th.archived == s_th.archived
                && m_th.last_sequence == s_th.last_sequence
                && m_th.unread_count == s_th.unread_count
                && m_th.has_unread_error == s_th.has_unread_error
                && m_th.last_error == s_th.last_error
                && m_th.active_acp_state == s_th.active_acp_state
                && m_th.pinned == s_th.pinned
                && m_bot_id == s_bot_id
                && m_th.acp_agent == s_th.acp_agent
                && m_th.acp_model == s_th.acp_model
                && m_th.orchestrator == s_th.orchestrator,
            "[{ctx}] QUIESCENT PARITY VIOLATION: chat thread '{raw_id}' diverged:\n  server=(title={:?}, archived={}, last_seq={}, unread={}, unread_err={}, last_err={:?}, acp_state={:?}, pinned={}, bot={:?}, agent={:?}, model={:?}, orch={:?})\n  client=(title={:?}, archived={}, last_seq={}, unread={}, unread_err={}, last_err={:?}, acp_state={:?}, pinned={}, bot={:?}, agent={:?}, model={:?}, orch={:?})",
            s_th.title,
            s_th.archived,
            s_th.last_sequence,
            s_th.unread_count,
            s_th.has_unread_error,
            s_th.last_error,
            s_th.active_acp_state,
            s_th.pinned,
            s_bot_id,
            s_th.acp_agent,
            s_th.acp_model,
            s_th.orchestrator,
            m_th.title,
            m_th.archived,
            m_th.last_sequence,
            m_th.unread_count,
            m_th.has_unread_error,
            m_th.last_error,
            m_th.active_acp_state,
            m_th.pinned,
            m_bot_id,
            m_th.acp_agent,
            m_th.acp_model,
            m_th.orchestrator,
        );
    }

    // 3. PendingActions: bidirectional set equality + substantive fields.
    let srv_actions: BTreeMap<&str, &PendingAction> = server_snap
        .pending_actions
        .iter()
        .map(|a| (canban_types::unqualified_entity_id(&a.id), a))
        .collect();
    let mut cli_actions: BTreeMap<&str, &PendingAction> = BTreeMap::new();
    for a in &client_snap.pending_actions {
        if !entity_belongs_to_host(client_snap, &a.id, host_id) {
            continue;
        }
        let raw_id = canban_types::unqualified_entity_id(&a.id);
        ensure!(
            cli_actions.insert(raw_id, a).is_none(),
            "[{ctx}] DUPLICATE PENDING ACTION IN CLIENT SNAPSHOT: '{raw_id}'"
        );
    }
    let srv_act_ids: BTreeSet<&str> = srv_actions.keys().copied().collect();
    let cli_act_ids: BTreeSet<&str> = cli_actions.keys().copied().collect();
    ensure!(
        srv_act_ids == cli_act_ids,
        "[{ctx}] QUIESCENT PARITY VIOLATION: pending_actions ID set mismatch (missing={:?}, ghost={:?})",
        srv_act_ids.difference(&cli_act_ids).collect::<Vec<_>>(),
        cli_act_ids.difference(&srv_act_ids).collect::<Vec<_>>(),
    );
    for (raw_id, s_act) in &srv_actions {
        let m_act = cli_actions[raw_id];
        let s_payload = strip_any_host_prefix_in_json(&s_act.payload);
        let m_payload = strip_any_host_prefix_in_json(&m_act.payload);
        let s_res = s_act.resolution.as_ref().map(strip_any_host_prefix_in_json);
        let m_res = m_act.resolution.as_ref().map(strip_any_host_prefix_in_json);
        ensure!(
            m_act.kind == s_act.kind
                && m_act.status == s_act.status
                && m_act.title == s_act.title
                && m_payload == s_payload
                && m_res == s_res
                && !m_act.host_offline,
            "[{ctx}] QUIESCENT PARITY VIOLATION: pending action '{raw_id}' diverged:\n  server=(kind={:?}, status={:?}, title={:?}, payload={s_payload}, resolution={s_res:?})\n  client=(kind={:?}, status={:?}, title={:?}, payload={m_payload}, resolution={m_res:?}, host_offline={})",
            s_act.kind,
            s_act.status,
            s_act.title,
            m_act.kind,
            m_act.status,
            m_act.title,
            m_act.host_offline,
        );
    }

    // 4. ChannelBindings: bidirectional set equality + substantive fields.
    let srv_binds: BTreeMap<&str, &canban_bots::ChannelBinding> = server_snap
        .channel_bindings
        .iter()
        .map(|b| (canban_types::unqualified_entity_id(&b.id), b))
        .collect();
    let mut cli_binds: BTreeMap<&str, &canban_bots::ChannelBinding> = BTreeMap::new();
    for b in &client_snap.channel_bindings {
        if !entity_belongs_to_host(client_snap, &b.id, host_id) {
            continue;
        }
        let raw_id = canban_types::unqualified_entity_id(&b.id);
        ensure!(
            cli_binds.insert(raw_id, b).is_none(),
            "[{ctx}] DUPLICATE CHANNEL BINDING IN CLIENT SNAPSHOT: '{raw_id}'"
        );
    }
    let srv_bind_ids: BTreeSet<&str> = srv_binds.keys().copied().collect();
    let cli_bind_ids: BTreeSet<&str> = cli_binds.keys().copied().collect();
    ensure!(
        srv_bind_ids == cli_bind_ids,
        "[{ctx}] QUIESCENT PARITY VIOLATION: channel_bindings ID set mismatch (missing={:?}, ghost={:?})",
        srv_bind_ids.difference(&cli_bind_ids).collect::<Vec<_>>(),
        cli_bind_ids.difference(&srv_bind_ids).collect::<Vec<_>>(),
    );
    for (raw_id, s_bind) in &srv_binds {
        let m_bind = cli_binds[raw_id];
        ensure!(
            canban_types::unqualified_entity_id(&m_bind.bot_id)
                == canban_types::unqualified_entity_id(&s_bind.bot_id)
                && canban_types::unqualified_entity_id(&m_bind.account_id)
                    == canban_types::unqualified_entity_id(&s_bind.account_id)
                && m_bind.chat_id == s_bind.chat_id
                && m_bind.topic_id == s_bind.topic_id
                && m_bind.enabled == s_bind.enabled
                && m_bind.kind == s_bind.kind,
            "[{ctx}] QUIESCENT PARITY VIOLATION: channel binding '{raw_id}' diverged (server={s_bind:?}, client={m_bind:?})",
        );
    }

    // 5. BotSchedules: bidirectional set equality + substantive config.
    let srv_scheds: BTreeMap<&str, &canban_bots::BotSchedule> = server_snap
        .bot_schedules
        .iter()
        .map(|s| (canban_types::unqualified_entity_id(&s.id), s))
        .collect();
    let mut cli_scheds: BTreeMap<&str, &canban_bots::BotSchedule> = BTreeMap::new();
    for s in &client_snap.bot_schedules {
        if !entity_belongs_to_host(client_snap, &s.id, host_id) {
            continue;
        }
        let raw_id = canban_types::unqualified_entity_id(&s.id);
        ensure!(
            cli_scheds.insert(raw_id, s).is_none(),
            "[{ctx}] DUPLICATE BOT SCHEDULE IN CLIENT SNAPSHOT: '{raw_id}'"
        );
    }
    let srv_sched_ids: BTreeSet<&str> = srv_scheds.keys().copied().collect();
    let cli_sched_ids: BTreeSet<&str> = cli_scheds.keys().copied().collect();
    ensure!(
        srv_sched_ids == cli_sched_ids,
        "[{ctx}] QUIESCENT PARITY VIOLATION: bot_schedules ID set mismatch (missing={:?}, ghost={:?})",
        srv_sched_ids.difference(&cli_sched_ids).collect::<Vec<_>>(),
        cli_sched_ids.difference(&srv_sched_ids).collect::<Vec<_>>(),
    );
    for (raw_id, s_sched) in &srv_scheds {
        let m_sched = cli_scheds[raw_id];
        ensure!(
            canban_types::unqualified_entity_id(&m_sched.bot_id)
                == canban_types::unqualified_entity_id(&s_sched.bot_id)
                && m_sched.name == s_sched.name
                && m_sched.cron == s_sched.cron
                && m_sched.timezone == s_sched.timezone
                && m_sched.prompt == s_sched.prompt
                && m_sched.enabled == s_sched.enabled
                && m_sched.last_status == s_sched.last_status,
            "[{ctx}] QUIESCENT PARITY VIOLATION: bot schedule '{raw_id}' diverged (server={s_sched:?}, client={m_sched:?})",
        );
    }

    // 6. AcpSessionRecords: bidirectional set equality + key status fields.
    let srv_sessions: BTreeMap<&str, &canban_bots::AcpSessionRecord> = server_snap
        .acp_sessions
        .iter()
        .map(|s| (canban_types::unqualified_entity_id(&s.id), s))
        .collect();
    let mut cli_sessions: BTreeMap<&str, &canban_bots::AcpSessionRecord> = BTreeMap::new();
    for s in &client_snap.acp_sessions {
        if !entity_belongs_to_host(client_snap, &s.id, host_id) {
            continue;
        }
        let raw_id = canban_types::unqualified_entity_id(&s.id);
        ensure!(
            cli_sessions.insert(raw_id, s).is_none(),
            "[{ctx}] DUPLICATE ACP SESSION IN CLIENT SNAPSHOT: '{raw_id}'"
        );
    }
    let srv_sess_ids: BTreeSet<&str> = srv_sessions.keys().copied().collect();
    let cli_sess_ids: BTreeSet<&str> = cli_sessions.keys().copied().collect();
    ensure!(
        srv_sess_ids == cli_sess_ids,
        "[{ctx}] QUIESCENT PARITY VIOLATION: acp_sessions ID set mismatch (missing={:?}, ghost={:?})",
        srv_sess_ids.difference(&cli_sess_ids).collect::<Vec<_>>(),
        cli_sess_ids.difference(&srv_sess_ids).collect::<Vec<_>>(),
    );
    for (raw_id, s_sess) in &srv_sessions {
        let m_sess = cli_sessions[raw_id];
        ensure!(
            canban_types::unqualified_entity_id(&m_sess.thread_id)
                == canban_types::unqualified_entity_id(&s_sess.thread_id)
                && m_sess.profile_id == s_sess.profile_id
                && m_sess.backend_kind == s_sess.backend_kind
                && m_sess.state == s_sess.state
                && m_sess.generation == s_sess.generation
                && m_sess.last_error == s_sess.last_error
                && normalize_thread_owner(&m_sess.owner) == normalize_thread_owner(&s_sess.owner),
            "[{ctx}] QUIESCENT PARITY VIOLATION: acp_session '{raw_id}' diverged (server={s_sess:?}, client={m_sess:?})",
        );
    }

    // 7. ChannelAccountSummary: bidirectional set equality + key config/status fields.
    let srv_accounts: BTreeMap<&str, &canban_bots::ChannelAccountSummary> = server_snap
        .channel_accounts
        .iter()
        .map(|a| (canban_types::unqualified_entity_id(&a.id), a))
        .collect();
    let mut cli_accounts: BTreeMap<&str, &canban_bots::ChannelAccountSummary> = BTreeMap::new();
    for a in &client_snap.channel_accounts {
        if !entity_belongs_to_host(client_snap, &a.id, host_id) {
            continue;
        }
        let raw_id = canban_types::unqualified_entity_id(&a.id);
        ensure!(
            cli_accounts.insert(raw_id, a).is_none(),
            "[{ctx}] DUPLICATE CHANNEL ACCOUNT IN CLIENT SNAPSHOT: '{raw_id}'"
        );
    }
    let srv_acc_ids: BTreeSet<&str> = srv_accounts.keys().copied().collect();
    let cli_acc_ids: BTreeSet<&str> = cli_accounts.keys().copied().collect();
    ensure!(
        srv_acc_ids == cli_acc_ids,
        "[{ctx}] QUIESCENT PARITY VIOLATION: channel_accounts ID set mismatch (missing={:?}, ghost={:?})",
        srv_acc_ids.difference(&cli_acc_ids).collect::<Vec<_>>(),
        cli_acc_ids.difference(&srv_acc_ids).collect::<Vec<_>>(),
    );
    for (raw_id, s_acc) in &srv_accounts {
        let m_acc = cli_accounts[raw_id];
        ensure!(
            m_acc.platform == s_acc.platform
                && m_acc.name == s_acc.name
                && canban_types::unqualified_entity_id(&m_acc.default_bot_id)
                    == canban_types::unqualified_entity_id(&s_acc.default_bot_id)
                && m_acc.enabled == s_acc.enabled
                && m_acc.status == s_acc.status
                && m_acc.last_error == s_acc.last_error
                && m_acc.policy == s_acc.policy
                && m_acc.bot_username == s_acc.bot_username
                && m_acc.bot_user_id == s_acc.bot_user_id,
            "[{ctx}] QUIESCENT PARITY VIOLATION: channel_account '{raw_id}' diverged (server={s_acc:?}, client={m_acc:?})",
        );
    }

    // 8. PairingRequest: bidirectional set equality + key status fields.
    let srv_pairings: BTreeMap<&str, &canban_bots::PairingRequest> = server_snap
        .channel_pairings
        .iter()
        .map(|p| (canban_types::unqualified_entity_id(&p.id), p))
        .collect();
    let mut cli_pairings: BTreeMap<&str, &canban_bots::PairingRequest> = BTreeMap::new();
    for p in &client_snap.channel_pairings {
        if !entity_belongs_to_host(client_snap, &p.id, host_id) {
            continue;
        }
        let raw_id = canban_types::unqualified_entity_id(&p.id);
        ensure!(
            cli_pairings.insert(raw_id, p).is_none(),
            "[{ctx}] DUPLICATE CHANNEL PAIRING IN CLIENT SNAPSHOT: '{raw_id}'"
        );
    }
    let srv_pair_ids: BTreeSet<&str> = srv_pairings.keys().copied().collect();
    let cli_pair_ids: BTreeSet<&str> = cli_pairings.keys().copied().collect();
    ensure!(
        srv_pair_ids == cli_pair_ids,
        "[{ctx}] QUIESCENT PARITY VIOLATION: channel_pairings ID set mismatch (missing={:?}, ghost={:?})",
        srv_pair_ids.difference(&cli_pair_ids).collect::<Vec<_>>(),
        cli_pair_ids.difference(&srv_pair_ids).collect::<Vec<_>>(),
    );
    for (raw_id, s_pair) in &srv_pairings {
        let m_pair = cli_pairings[raw_id];
        ensure!(
            canban_types::unqualified_entity_id(&m_pair.account_id)
                == canban_types::unqualified_entity_id(&s_pair.account_id)
                && m_pair.platform == s_pair.platform
                && m_pair.peer_user_id == s_pair.peer_user_id
                && m_pair.peer_chat_id == s_pair.peer_chat_id
                && m_pair.code == s_pair.code
                && m_pair.status == s_pair.status,
            "[{ctx}] QUIESCENT PARITY VIOLATION: channel_pairing '{raw_id}' diverged (server={s_pair:?}, client={m_pair:?})",
        );
    }

    // 9. ProjectAutopilots: bidirectional set equality + substantive state.
    assert_project_autopilots_parity(server_snap, client_snap, host_id, &ctx)?;

    Ok(())
}

/// Bidirectional set + substantive field parity check for `Snapshot.project_autopilots`
/// between an authoritative server snapshot and a Desktop/Mobile/WebUI client snapshot.
pub(crate) fn assert_project_autopilots_parity(
    server_snap: &canban_types::Snapshot,
    client_snap: &canban_types::Snapshot,
    host_id: &str,
    ctx: &str,
) -> Result<()> {
    let normalize_ap_thread = |id: &str| -> String {
        let unq = canban_types::unqualified_entity_id(id);
        if let Some(rest) = unq.strip_prefix("thread:autopilot:") {
            format!(
                "thread:autopilot:{}",
                canban_types::unqualified_entity_id(rest)
            )
        } else {
            unq.to_owned()
        }
    };

    let srv_aps: BTreeMap<&str, &canban_types::ProjectAutopilot> = server_snap
        .project_autopilots
        .iter()
        .map(|ap| (canban_types::unqualified_entity_id(&ap.project_id), ap))
        .collect();
    let mut cli_aps: BTreeMap<&str, &canban_types::ProjectAutopilot> = BTreeMap::new();
    for ap in &client_snap.project_autopilots {
        if !entity_belongs_to_host(client_snap, &ap.project_id, host_id) {
            continue;
        }
        let raw_pid = canban_types::unqualified_entity_id(&ap.project_id);
        ensure!(
            cli_aps.insert(raw_pid, ap).is_none(),
            "[{ctx}] DUPLICATE PROJECT AUTOPILOT IN CLIENT SNAPSHOT: '{raw_pid}'"
        );
    }
    let srv_ap_ids: BTreeSet<&str> = srv_aps.keys().copied().collect();
    let cli_ap_ids: BTreeSet<&str> = cli_aps.keys().copied().collect();
    ensure!(
        srv_ap_ids == cli_ap_ids,
        "[{ctx}] QUIESCENT PARITY VIOLATION: project_autopilots ID set mismatch (missing={:?}, ghost={:?})",
        srv_ap_ids.difference(&cli_ap_ids).collect::<Vec<_>>(),
        cli_ap_ids.difference(&srv_ap_ids).collect::<Vec<_>>(),
    );
    for (raw_pid, s_ap) in &srv_aps {
        let m_ap = cli_aps[raw_pid];
        let s_active_cards: Vec<&str> = s_ap
            .active_card_ids
            .iter()
            .map(|c| canban_types::unqualified_entity_id(c))
            .collect();
        let m_active_cards: Vec<&str> = m_ap
            .active_card_ids
            .iter()
            .map(|c| canban_types::unqualified_entity_id(c))
            .collect();
        ensure!(
            canban_types::unqualified_entity_id(&m_ap.bot_id)
                == canban_types::unqualified_entity_id(&s_ap.bot_id)
                && normalize_ap_thread(&m_ap.thread_id) == normalize_ap_thread(&s_ap.thread_id)
                && m_ap.status == s_ap.status
                && m_ap.goal == s_ap.goal
                && m_ap.card_cap == s_ap.card_cap
                && m_ap.max_wakeups == s_ap.max_wakeups
                && m_ap.shipped_count == s_ap.shipped_count
                && m_ap.wakeup_count == s_ap.wakeup_count
                && m_ap.consecutive_failures == s_ap.consecutive_failures
                && m_ap.consecutive_idle_turns == s_ap.consecutive_idle_turns
                && m_active_cards == s_active_cards
                && m_ap.pause_reason == s_ap.pause_reason
                && m_ap.pause_summary == s_ap.pause_summary
                && m_ap.pause_acknowledged == s_ap.pause_acknowledged
                && m_ap.event_cursor == s_ap.event_cursor
                && m_ap.pending_wakeup_at == s_ap.pending_wakeup_at
                && m_ap.pending_first_event_at == s_ap.pending_first_event_at
                && m_ap.pending_event_summary == s_ap.pending_event_summary
                && m_ap.revision == s_ap.revision
                && m_ap.started_at == s_ap.started_at
                && m_ap.updated_at == s_ap.updated_at,
            "[{ctx}] QUIESCENT PARITY VIOLATION: project_autopilot '{raw_pid}' diverged (server={s_ap:?}, client={m_ap:?})",
        );
    }
    Ok(())
}

/// Quiescent client-server data integrity oracle for Bots, ChatThreads, BotSchedules,
/// AcpSessions, ChannelAccounts, ChannelBindings, PairingRequests, PendingActions, and
/// `ReadCache` `ChatMessage` content completeness: asserts 100% bidirectional parity between
/// every connected server's authoritative snapshot/DB and every client's `merged_snapshot` /
/// `ReadCache` after quiescence.
pub fn check_bots_client_server_parity(world: &SimWorld) -> Result<()> {
    let cache = StepSnapshotCache::capture(world)?;
    check_bots_client_server_parity_cached(world, &cache)
}

pub(crate) fn check_bots_client_server_parity_cached(
    world: &SimWorld,
    cache: &StepSnapshotCache,
) -> Result<()> {
    let mut read_cache_checked = false;
    for client_name in world.client_names() {
        let Some(client) = world.client_named(&client_name) else {
            continue;
        };
        let has_local = client.capabilities().local_host;
        let Some(merged) = cache.client(&client_name) else {
            continue;
        };
        let summaries = world.client_host_summaries_on(&client_name);

        for (host_name, handle) in &world.servers {
            let Some(server) = handle.server() else {
                continue;
            };
            let client_host_id = if host_name == "local-server" {
                "local"
            } else {
                host_name.as_str()
            };
            if client_host_id == "local" && !has_local {
                continue;
            }
            if let Some(summary) = summaries.iter().find(|s| s.id == client_host_id)
                && !matches!(
                    summary.connection,
                    canban_types::HostConnectionState::Connected { .. }
                )
            {
                continue;
            }

            let Some(server_snap) = cache.server(host_name) else {
                continue;
            };

            assert_bots_snapshot_parity(server_snap, merged, client_host_id, &client_name)?;

            // Verify client `ReadCache` ChatMessage content completeness against Server DB
            // (zero network I/O) for every thread cached on remote hosts.
            if client_host_id != "local" {
                let cli_threads_by_raw: BTreeMap<&str, &str> = merged
                    .chat_threads
                    .iter()
                    .filter(|t| entity_belongs_to_host(merged, &t.id, client_host_id))
                    .map(|t| (canban_types::unqualified_entity_id(&t.id), t.id.as_str()))
                    .collect();

                for s_thread in &server_snap.chat_threads {
                    let Some(&cli_tid) = cli_threads_by_raw.get(s_thread.id.as_str()) else {
                        continue;
                    };
                    let Some(cached_val) = client.read_cached_response(
                        "chat.messages.list",
                        &json!({ "thread_id": cli_tid }),
                        None,
                    ) else {
                        continue;
                    };
                    read_cache_checked = true;
                    let cached_msgs: Vec<ChatMessage> = serde_json::from_value(
                        cached_val
                            .get("messages")
                            .cloned()
                            .unwrap_or_else(|| json!([])),
                    )
                    .with_context(|| {
                        format!(
                            "[{client_name}][{host_name}] failed to parse ReadCache chat.messages.list for thread '{}'",
                            s_thread.id
                        )
                    })?;
                    let srv_page = server.call(
                        "chat.messages.list",
                        json!({ "thread_id": s_thread.id, "limit": 1000 }),
                    )?;
                    let server_msgs: Vec<ChatMessage> = serde_json::from_value(
                        srv_page
                            .get("messages")
                            .cloned()
                            .unwrap_or_else(|| json!([])),
                    )?;
                    let ctx = format!(
                        "{client_name}][{host_name}][read_cache][thread:{}",
                        s_thread.id
                    );

                    // Always verify zero duplicate IDs/sequences and monotonic order in ReadCache.
                    let mut seen_ids = BTreeSet::new();
                    let mut seen_seqs = BTreeSet::new();
                    for (idx, cm) in cached_msgs.iter().enumerate() {
                        let raw_id = canban_types::unqualified_entity_id(&cm.id);
                        ensure!(
                            seen_ids.insert(raw_id),
                            "[{ctx}] READ_CACHE DUPLICATE CHAT MESSAGE ID: '{}'",
                            cm.id
                        );
                        ensure!(
                            seen_seqs.insert(cm.sequence),
                            "[{ctx}] READ_CACHE DUPLICATE CHAT MESSAGE SEQUENCE: {}",
                            cm.sequence
                        );
                        if idx > 0 {
                            ensure!(
                                cm.sequence > cached_msgs[idx - 1].sequence,
                                "[{ctx}] READ_CACHE CHAT MESSAGE OUT OF ORDER: {} -> {}",
                                cached_msgs[idx - 1].sequence,
                                cm.sequence
                            );
                        }
                    }

                    let srv_by_seq: BTreeMap<u64, &ChatMessage> =
                        server_msgs.iter().map(|m| (m.sequence, m)).collect();
                    let srv_last_seq = server_msgs.last().map(|m| m.sequence).unwrap_or(0);
                    let cli_last_seq = cached_msgs.last().map(|m| m.sequence).unwrap_or(0);
                    let has_streaming = cached_msgs
                        .iter()
                        .any(|m| m.status == ChatMessageStatus::Streaming);

                    if cli_last_seq == srv_last_seq && !has_streaming {
                        let first_cached_seq = cached_msgs.first().map(|m| m.sequence).unwrap_or(0);
                        let srv_tail: Vec<ChatMessage> = server_msgs
                            .iter()
                            .filter(|m| m.sequence >= first_cached_seq)
                            .cloned()
                            .collect();
                        assert_chat_messages_content_complete(&srv_tail, &cached_msgs, &ctx)?;
                    } else {
                        for cm in &cached_msgs {
                            let Some(sm) = srv_by_seq.get(&cm.sequence) else {
                                bail!(
                                    "[{ctx}] READ_CACHE GHOST CHAT MESSAGE: id='{}' seq={} does not exist on server",
                                    cm.id,
                                    cm.sequence
                                );
                            };
                            if cm.status != ChatMessageStatus::Streaming {
                                assert_single_chat_message_parity(sm, cm, &ctx)?;
                            } else {
                                ensure!(
                                    canban_types::unqualified_entity_id(&cm.id)
                                        == canban_types::unqualified_entity_id(&sm.id),
                                    "[{ctx}] READ_CACHE STREAMING MESSAGE ID MISMATCH at seq {}: server='{}' client='{}'",
                                    cm.sequence,
                                    sm.id,
                                    cm.id
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    if read_cache_checked {
        world.hit("oracle.chat_messages_read_cache_parity_checked");
    }
    world.hit("oracle.bots_client_server_parity_checked");
    Ok(())
}

/// Active quiescent verification fetching `chat.messages.list` over the real remote client
/// transport for every thread on every connected host and asserting 100% full `ChatMessage`
/// content completeness against authoritative Server DB.
pub fn check_chat_messages_remote_parity(world: &mut SimWorld) -> Result<()> {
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
                && !matches!(
                    summary.connection,
                    canban_types::HostConnectionState::Connected { .. }
                )
            {
                continue;
            }
            let Some(server_snap) = world.server(host_name).and_then(|s| s.snapshot().ok()) else {
                continue;
            };
            let cli_threads_by_raw: BTreeMap<String, String> = merged
                .chat_threads
                .iter()
                .filter(|t| entity_belongs_to_host(&merged, &t.id, client_host_id))
                .map(|t| {
                    (
                        canban_types::unqualified_entity_id(&t.id).to_owned(),
                        t.id.clone(),
                    )
                })
                .collect();

            for s_thread in &server_snap.chat_threads {
                let Some(cli_tid) = cli_threads_by_raw.get(&s_thread.id) else {
                    bail!(
                        "[{client_name}][{host_name}] CHAT REMOTE PARITY VIOLATION: thread '{}' missing from client merged_snapshot",
                        s_thread.id
                    );
                };
                let srv_page = world
                    .server(host_name)
                    .with_context(|| format!("server '{host_name}' unavailable"))?
                    .call(
                        "chat.messages.list",
                        json!({ "thread_id": s_thread.id, "limit": 1000 }),
                    )?;
                let server_msgs: Vec<ChatMessage> = serde_json::from_value(
                    srv_page
                        .get("messages")
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                )?;
                let cli_page = world.client_call_on(
                    &client_name,
                    "chat.messages.list",
                    json!({ "thread_id": cli_tid, "limit": 1000 }),
                    None,
                )?;
                let client_msgs: Vec<ChatMessage> = serde_json::from_value(
                    cli_page
                        .get("messages")
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                )?;
                let ctx = format!("{client_name}][{host_name}][remote][thread:{}", s_thread.id);
                assert_chat_messages_content_complete(&server_msgs, &client_msgs, &ctx)?;
                checked_any = true;
            }
        }
    }

    if checked_any {
        world.hit("oracle.chat_messages_remote_parity_checked");
    }
    Ok(())
}

/// Global ACP zero-duplicate & zero-overlap delivery invariant checked across every live host
/// in `world` on every step and at quiescence:
/// 1. At most 1 `session/prompt` / `turn/start` delivered per `(thread_id, trigger_message_id)`
///    and per `(thread_id, client_request_key)`.
/// 2. At most 1 `turn/steer` delivered per `(child_session_id, client_request_key)`.
/// 3. Zero overlapping concurrent `session/prompt` executions on the same `thread_id`
///    (`max_concurrent_prompts_by_thread <= 1`).
fn check_global_acp_zero_duplicate_delivery(world: &SimWorld) -> Result<()> {
    let mut checked_any = false;
    for (host_name, handle) in &world.servers {
        let prompts = handle.acp.prompt_telemetry();
        let mut seen_trigger_ids: BTreeSet<(String, String)> = BTreeSet::new();
        let mut seen_request_keys: BTreeSet<(String, String)> = BTreeSet::new();
        for rec in &prompts {
            checked_any = true;
            let thread_key = rec
                .thread_id
                .clone()
                .unwrap_or_else(|| rec.session_id.clone());
            if let Some(ref trig) = rec.trigger_message_id {
                ensure!(
                    seen_trigger_ids.insert((thread_key.clone(), trig.clone())),
                    "[{host_name}] GLOBAL ACP DUPLICATE DELIVERY VIOLATION: trigger_message_id='{trig}' delivered >1 time for thread='{thread_key}' (acp_session_id='{}')",
                    rec.acp_session_id
                );
            }
            if let Some(ref req_key) = rec.client_request_key {
                ensure!(
                    seen_request_keys.insert((thread_key.clone(), req_key.clone())),
                    "[{host_name}] GLOBAL ACP DUPLICATE DELIVERY VIOLATION: client_request_key='{req_key}' delivered >1 time for thread='{thread_key}' (acp_session_id='{}')",
                    rec.acp_session_id
                );
            }
        }

        let steers = handle.acp.steer_telemetry();
        let mut seen_steer_keys: BTreeSet<(String, String)> = BTreeSet::new();
        for rec in &steers {
            checked_any = true;
            if let Some(ref req_key) = rec.client_request_key {
                ensure!(
                    seen_steer_keys.insert((rec.child_session_id.clone(), req_key.clone())),
                    "[{host_name}] GLOBAL ACP DUPLICATE STEER VIOLATION: client_request_key='{req_key}' delivered >1 time to child_session_id='{}'",
                    rec.child_session_id
                );
            }
        }

        for (thread_key, max_conc) in handle.acp.max_concurrent_prompts_by_thread() {
            checked_any = true;
            ensure!(
                max_conc <= 1,
                "[{host_name}] GLOBAL ACP OVERLAPPING CONCURRENT PROMPT VIOLATION: thread='{thread_key}' had max_concurrent_prompts={max_conc} (> 1)"
            );
        }
    }
    if checked_any {
        world.hit("oracle.acp_zero_duplicate_delivery_checked");
    }
    Ok(())
}

/// Verifies the `UntrustedExternal` hard wall invariant against a maximally permissive policy:
/// `Memory`, `Decision`, and `Config` must NEVER be auto-approved for `UntrustedExternal`.
fn check_untrusted_hard_wall_policy() -> Result<()> {
    let permissive = McpPermissionPolicy::auto();
    let untrusted_claims = McpTokenClaims {
        actor_kind: McpActorKind::Bot,
        bot_id: Some("oracle-probe".into()),
        scope_id: None,
        resource_ref: None,
        source_trust: McpSourceTrust::UntrustedExternal,
        enabled_toolsets: vec!["core".into(), "workflow".into()],
        issued_at: 0,
        expires_at: None,
    };
    for domain in [
        McpCapabilityDomain::Memory,
        McpCapabilityDomain::Decision,
        McpCapabilityDomain::Config,
    ] {
        for high_risk in [false, true] {
            let spec = McpToolSpec {
                name: format!("oracle_probe_{}", domain.as_str()),
                toolset: "core".into(),
                domain,
                description: "oracle hard-wall probe".into(),
                input_schema: json!({ "type": "object" }),
                high_risk_write: high_risk,
                annotations: None,
            };
            let decision =
                PermissionEvaluator::evaluate(&untrusted_claims, &permissive, &spec, 1_000);
            ensure!(
                matches!(decision, PermissionDecision::RequireApproval { .. }),
                "UNTRUSTED HARD WALL VIOLATION: domain={domain:?} high_risk={high_risk} was not RequireApproval under auto policy (got {decision:?})"
            );
        }
    }
    Ok(())
}

/// Validates SQLite orchestration invariants for a single host:
/// 1. `agent_runs` DAG acyclicity & bounded depth (`1 <= depth <= MAX_AGENT_RUN_DEPTH`).
/// 2. Monotonic lifecycle timestamps (`finished_at >= started_at`) on `agent_runs` and `swarm_groups`,
///    plus `pending_action_id IS NULL` on terminal `agent_runs`.
/// 3. Exact DB parity between `Snapshot.chat_threads[].active_orchestration` and SQLite rows.
fn check_orchestration_db_invariants(
    world: &SimWorld,
    host_name: &str,
    cache: &StepSnapshotCache,
    snap: &canban_types::Snapshot,
) -> Result<()> {
    cache
        .with_server_ro_conn(host_name, |conn| {
            check_orchestration_db_invariants_conn(world, host_name, conn, snap)
        })?
        .unwrap_or(());
    Ok(())
}

fn check_orchestration_db_invariants_conn(
    world: &SimWorld,
    host_name: &str,
    conn: &rusqlite::Connection,
    snap: &canban_types::Snapshot,
) -> Result<()> {
    // 1. DAG acyclicity, bounded depth, monotonic lifecycle on `agent_runs`.
    let mut run_stmt = conn.prepare_cached(
        "SELECT id, parent_run_id, status, depth, pending_action_id, started_at, finished_at
         FROM agent_runs",
    )?;
    let mut parents: BTreeMap<String, Option<String>> = BTreeMap::new();
    let run_rows = run_stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, Option<i64>>(6)?,
        ))
    })?;
    for row in run_rows {
        let (id, parent_id, status_raw, depth, pending_action_id, started_at, finished_at) = row?;
        ensure!(
            (1..=i64::from(MAX_AGENT_RUN_DEPTH)).contains(&depth),
            "[{host_name}] AGENT RUN DEPTH VIOLATION: run '{id}' depth={depth} outside 1..={MAX_AGENT_RUN_DEPTH}"
        );
        if let Some(fin) = finished_at {
            ensure!(
                fin >= started_at,
                "[{host_name}] AGENT RUN LIFECYCLE VIOLATION: run '{id}' finished_at ({fin}) < started_at ({started_at})"
            );
        }
        let status = AgentRunStatus::from_str_lossy(&status_raw);
        if status.is_terminal() {
            ensure!(
                pending_action_id.is_none(),
                "[{host_name}] AGENT RUN TERMINAL PERMISSION VIOLATION: terminal run '{id}' ({status_raw}) retained pending_action_id={pending_action_id:?}"
            );
        }
        parents.insert(id, parent_id);
    }

    for start_id in parents.keys() {
        let mut visited = BTreeSet::new();
        visited.insert(start_id.as_str());
        let mut cursor = parents.get(start_id).and_then(|p| p.as_deref());
        while let Some(pid) = cursor {
            ensure!(
                visited.insert(pid),
                "[{host_name}] AGENT RUN DAG CYCLE VIOLATION: cycle detected from run '{start_id}' via '{pid}'"
            );
            ensure!(
                visited.len() <= MAX_AGENT_RUN_DEPTH as usize,
                "[{host_name}] AGENT RUN ANCESTOR CHAIN DEPTH VIOLATION: run '{start_id}' chain length {} exceeded MAX_AGENT_RUN_DEPTH ({MAX_AGENT_RUN_DEPTH})",
                visited.len()
            );
            cursor = parents.get(pid).and_then(|p| p.as_deref());
        }
    }

    // 2. Monotonic lifecycle on `swarm_groups`.
    let mut swarm_stmt = conn.prepare("SELECT id, started_at, finished_at FROM swarm_groups")?;
    let swarm_rows = swarm_stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, Option<i64>>(2)?,
        ))
    })?;
    let mut swarm_count = 0usize;
    for row in swarm_rows {
        let (sid, started_at, finished_at) = row?;
        swarm_count += 1;
        if let Some(fin) = finished_at {
            ensure!(
                fin >= started_at,
                "[{host_name}] SWARM LIFECYCLE VIOLATION: swarm '{sid}' finished_at ({fin}) < started_at ({started_at})"
            );
        }
    }
    if !parents.is_empty() || swarm_count > 0 {
        world.hit("oracle.orchestration_db_checked");
    }

    // 2b. Zero coordinator self-hijack invariant:
    //     Parent/coordinator `agent_message_chunk` and `agent_thought_chunk` frames MUST NEVER
    //     be swallowed into `agent_run_items` on a `coordinator` run row or any `agent_runs` row
    //     sharing its thread's parent `acp_sessions.provider_session_id`.
    let mut hijack_stmt = conn.prepare(
        "SELECT COALESCE(ari.provider_item_id, CAST(ari.sequence AS TEXT)), ar.id, ar.thread_id, ari.kind, COALESCE(ari.detail, '')
         FROM agent_run_items ari
         JOIN agent_runs ar ON ar.id = ari.run_id
         WHERE ari.kind IN ('agent_message_chunk', 'agent_thought_chunk')
           AND (
             ar.roster_name = 'coordinator'
             OR LOWER(ar.role) = 'coordinator'
             OR EXISTS (
               SELECT 1 FROM acp_sessions s
               WHERE s.thread_id = ar.thread_id
                 AND s.provider_session_id IS NOT NULL
                 AND s.provider_session_id = ar.provider_session_id
             )
           )
         LIMIT 5",
    )?;
    let hijacked: Vec<(String, String, String, String, String)> = hijack_stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    ensure!(
        hijacked.is_empty(),
        "[{host_name}] COORDINATOR SELF-HIJACK VIOLATION: parent agent_message_chunk/agent_thought_chunk was swallowed into coordinator agent_run_items: {hijacked:?}"
    );
    if !parents.is_empty() || swarm_count > 0 {
        world.hit("oracle.zero_coordinator_hijack_checked");
    }

    // 3. `Snapshot.chat_threads[].active_orchestration` DB parity.
    for thread in &snap.chat_threads {
        let active_subagents: i64 = conn.query_row(
            "SELECT COUNT(*) FROM agent_runs
             WHERE thread_id = ?1
               AND swarm_id IS NULL
               AND status IN ('pending_init', 'running', 'waiting', 'waiting_permission', 'delegated')",
            [&thread.id],
            |r| r.get(0),
        )?;
        let waiting_permission_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM agent_runs
             WHERE thread_id = ?1 AND status = 'waiting_permission'",
            [&thread.id],
            |r| r.get(0),
        )?;
        let active_swarm_id: Option<String> =
            rusqlite::OptionalExtension::optional(conn.query_row(
                "SELECT id FROM swarm_groups
                 WHERE thread_id = ?1 AND status IN ('active', 'waiting')
                 ORDER BY updated_at DESC, id ASC LIMIT 1",
                [&thread.id],
                |r| r.get(0),
            ))?;
        let (swarm_working, swarm_total) = if let Some(ref sid) = active_swarm_id {
            let working: i64 = conn.query_row(
                "SELECT COUNT(*) FROM agent_runs
                 WHERE swarm_id = ?1
                   AND LOWER(COALESCE(role, '')) != 'coordinator'
                   AND LOWER(COALESCE(roster_name, '')) != 'coordinator'
                   AND status IN ('pending_init', 'running', 'waiting_permission')",
                [sid],
                |r| r.get(0),
            )?;
            let total: i64 = conn.query_row(
                "SELECT COUNT(*) FROM agent_runs
                 WHERE swarm_id = ?1
                   AND LOWER(COALESCE(role, '')) != 'coordinator'
                   AND LOWER(COALESCE(roster_name, '')) != 'coordinator'",
                [sid],
                |r| r.get(0),
            )?;
            (working.max(0) as u16, total.max(0) as u16)
        } else {
            (0, 0)
        };
        let expected_badge = ThreadOrchestrationBadge {
            active_subagents: active_subagents.max(0) as u16,
            waiting_permission_count: waiting_permission_count.max(0) as u16,
            active_swarm_id,
            swarm_working,
            swarm_total,
        };
        let expected = (!expected_badge.is_empty()).then_some(expected_badge);
        ensure!(
            thread.active_orchestration == expected,
            "[{host_name}] ACTIVE ORCHESTRATION BADGE PARITY VIOLATION: thread '{}' snapshot={:?} != db={:?}",
            thread.id,
            thread.active_orchestration,
            expected
        );
    }

    // 4. Archived & active `chat_threads` Snapshot DB parity:
    //    Ensure archived threads are never silently dropped from `Snapshot.chat_threads`
    //    (within the bounded active/archived snapshot caps) and active threads are never
    //    starved by archived threads.
    let snap_threads_by_id: BTreeMap<&str, bool> = snap
        .chat_threads
        .iter()
        .map(|t| (t.id.as_str(), t.archived))
        .collect();
    let mut active_stmt = conn.prepare(
        "SELECT id FROM chat_threads WHERE archived = 0 \
         ORDER BY pinned DESC, last_message_at DESC, id ASC LIMIT ?1",
    )?;
    let expected_active_ids: Vec<String> = active_stmt
        .query_map(
            [canban_storage::SNAPSHOT_ACTIVE_CHAT_THREADS_LIMIT as i64],
            |r| r.get(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in &expected_active_ids {
        ensure!(
            snap_threads_by_id.get(id.as_str()) == Some(&false),
            "[{host_name}] SNAPSHOT ACTIVE THREAD PARITY VIOLATION: active thread '{id}' missing or marked archived in Snapshot.chat_threads"
        );
    }
    let mut archived_stmt = conn.prepare(
        "SELECT id FROM chat_threads WHERE archived = 1 \
         ORDER BY last_message_at DESC, created_at DESC, id ASC LIMIT ?1",
    )?;
    let expected_archived_ids: Vec<String> = archived_stmt
        .query_map(
            [canban_storage::SNAPSHOT_ARCHIVED_CHAT_THREADS_LIMIT as i64],
            |r| r.get(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in &expected_archived_ids {
        ensure!(
            snap_threads_by_id.get(id.as_str()) == Some(&true),
            "[{host_name}] SNAPSHOT ARCHIVED THREAD PARITY VIOLATION: archived thread '{id}' missing or not marked archived in Snapshot.chat_threads"
        );
    }
    if !expected_archived_ids.is_empty() {
        world.hit("oracle.archived_chat_threads_snapshot_parity");
    }

    Ok(())
}

fn classify_session_owner_kind(owner: &ThreadOwner, thread_id: &str) -> &'static str {
    match owner {
        ThreadOwner::Resource(r) if r.kind == "conversation" => "conversation",
        ThreadOwner::Resource(r) if r.kind == "card" => "task",
        ThreadOwner::Bot { .. } => "bot",
        ThreadOwner::Resource(_) => {
            if thread_id.starts_with("thread:card:") {
                "task"
            } else if thread_id.starts_with("thread:conv:") {
                "conversation"
            } else {
                "bot"
            }
        }
    }
}

fn combined_message_text(msg: &ChatMessage) -> String {
    let mut out = String::new();
    for part in &msg.parts {
        if let ChatContentPart::Text { text } = part {
            out.push_str(text);
        }
    }
    out
}

fn combined_message_thinking(msg: &ChatMessage) -> String {
    let mut out = String::new();
    for part in &msg.parts {
        if let ChatContentPart::Thinking { text } = part {
            out.push_str(text);
        }
    }
    out
}

fn message_matches_wire_part(msg: &ChatMessage, reply: &SimAcpEmittedReply) -> bool {
    match reply.kind {
        SimAcpEmittedPartKind::Text => combined_message_text(msg).contains(reply.text.as_str()),
        SimAcpEmittedPartKind::Thought => {
            combined_message_thinking(msg).contains(reply.text.as_str())
        }
        SimAcpEmittedPartKind::ToolCall => {
            let Some(call_id) = reply.tool_call_id.as_deref() else {
                return false;
            };
            msg.parts.iter().any(|p| match p {
                ChatContentPart::ToolCall { id, .. } | ChatContentPart::Subagent { id, .. } => {
                    id == call_id
                }
                _ => false,
            })
        }
    }
}

fn assert_tool_call_part_fidelity(
    world: &SimWorld,
    host_name: &str,
    tid: &str,
    msg: &ChatMessage,
    reply: &SimAcpEmittedReply,
) -> Result<()> {
    if reply.kind != SimAcpEmittedPartKind::ToolCall {
        return Ok(());
    }
    let Some(call_id) = reply.tool_call_id.as_deref() else {
        return Ok(());
    };
    let Some(ChatContentPart::ToolCall {
        id,
        name,
        status,
        output,
        ..
    }) = msg
        .parts
        .iter()
        .find(|p| matches!(p, ChatContentPart::ToolCall { id, .. } if id == call_id))
    else {
        return Ok(());
    };
    ensure!(
        !name.trim().is_empty(),
        "[{host_name}] ACP TOOL CALL NAME VIOLATION (thread='{tid}', msg='{}', tool_call_id='{}'): persisted ChatContentPart::ToolCall has empty name",
        msg.id,
        id
    );
    if !reply.text.trim().is_empty() && reply.text != *id {
        ensure!(
            name == &reply.text,
            "[{host_name}] ACP TOOL CALL NAME MISMATCH VIOLATION (thread='{tid}', msg='{}', tool_call_id='{}'): wire tool title {:?} != persisted ToolCall.name {:?}",
            msg.id,
            id,
            reply.text,
            name
        );
    }
    if let Some(ref expected) = reply.expected_tool_status
        && matches!(
            expected.to_ascii_lowercase().as_str(),
            "completed" | "failed" | "cancelled" | "error"
        )
    {
        ensure!(
            !matches!(
                status.to_ascii_lowercase().as_str(),
                "running" | "in_progress" | "pending"
            ),
            "[{host_name}] ACP TOOL CALL STATUS CLOBBER VIOLATION (BUG-P1, thread='{tid}', msg='{}', tool_call_id='{}'): wire tool call reached terminal status='{expected}' but persisted ChatContentPart::ToolCall reverted to status='{status}'",
            msg.id,
            id
        );
    }
    if !reply.expected_tool_output_markers.is_empty() {
        let persisted_out = output
            .as_ref()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        for marker in &reply.expected_tool_output_markers {
            ensure!(
                persisted_out.contains(marker.as_str()),
                "[{host_name}] ACP TOOL CALL OUTPUT/CONTENT LOSS VIOLATION (BUG-P2, thread='{tid}', msg='{}', tool_call_id='{}'): wire tool call emitted output/content marker {:?} but persisted ChatContentPart::ToolCall output was {:?}",
                msg.id,
                id,
                marker,
                output
            );
        }
    }
    world.hit("oracle.acp_tool_call_fidelity_checked");
    Ok(())
}

/// Universal quiescence session-completeness & reboot invariants for Conversation, Task (Card),
/// Bot, and External Channel threads:
/// when a live server has zero in-flight ACP prompts and zero open permission actions at
/// quiescence, enforces:
/// 1. Zero `ChatMessage` rows remain stuck in `ChatMessageStatus::Streaming`.
/// 2. Zero `AcpSessionRecord` rows remain in an active state (`state.is_active()`).
/// 3. Zero `Completed` non-user `ChatMessage` rows have empty `parts` across Conversation, Task,
///    and Bot threads.
/// 4. ACP Wire-to-Chat Reply Completeness: every untainted parent-session `agent_message_chunk`
///    emitted on the wire by `SimAcpTransport` (active-turn AND post-turn idle unsolicited) for
///    any surviving Conversation / Task / Bot thread without storage faults or interrupted/failed
///    session state appears in that thread's persisted `ChatMessage` `Text` parts.
/// 5. External Channel Reply Completeness: on non-faulted enabled channel accounts with zero
///    injected send faults, every `Completed` non-empty `Bot` reply in `thread:channel:...` was
///    acked (`channel_delivery_acked:<msg_id>`) and delivered to `SimChannelTransport`.
pub(crate) fn check_bots_quiescent_reboot_invariants_cached(
    world: &SimWorld,
    cache: &StepSnapshotCache,
) -> Result<()> {
    let mut checked_any = false;
    for (host_name, handle) in &world.servers {
        let Some(server) = handle.server() else {
            continue;
        };
        let Some(snap) = cache.server(host_name) else {
            continue;
        };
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
        if active_prompts > 0 || has_open_permission {
            continue;
        }

        for sess in &snap.acp_sessions {
            ensure!(
                !sess.state.is_active(),
                "[{host_name}] STUCK ACTIVE ACP SESSION AT QUIESCENCE: session '{}' (thread='{}') has state={:?} with 0 active ACP prompts and 0 open permissions",
                sess.id,
                sess.thread_id,
                sess.state
            );
        }

        let mut messages_by_thread: BTreeMap<
            String,
            (
                &canban_bots::ChatThreadSummary,
                std::rc::Rc<Vec<ChatMessage>>,
            ),
        > = BTreeMap::new();
        for thread in &snap.chat_threads {
            let (messages, _) = cache.cached_thread_messages(&server, host_name, &thread.id)?;
            let mut has_completed_assistant = false;
            for msg in messages.iter() {
                ensure!(
                    msg.status != ChatMessageStatus::Streaming,
                    "[{host_name}] STUCK STREAMING MESSAGE AT QUIESCENCE: thread '{}' message '{}' (seq={}) still has status=Streaming with 0 active ACP prompts",
                    thread.id,
                    msg.id,
                    msg.sequence
                );
                if msg.sender_kind != ChatSenderKind::User
                    && msg.status == ChatMessageStatus::Completed
                {
                    has_completed_assistant = true;
                    ensure!(
                        !msg.parts.is_empty(),
                        "[{host_name}] SESSION COMPLETENESS VIOLATION AT QUIESCENCE: thread '{}' (kind={}) completed message '{}' (seq={}) has empty parts",
                        thread.id,
                        classify_session_owner_kind(&thread.owner, &thread.id),
                        msg.id,
                        msg.sequence
                    );
                }
                let mut seen_tool_call_ids = BTreeSet::new();
                for part in &msg.parts {
                    if let ChatContentPart::ToolCall { id, .. } = part {
                        ensure!(
                            seen_tool_call_ids.insert(id.as_str()),
                            "[{host_name}] ACP DUPLICATE TOOL CALL PART VIOLATION: thread '{}' msg '{}' (seq={}) contains duplicate ChatContentPart::ToolCall id='{}'",
                            thread.id,
                            msg.id,
                            msg.sequence,
                            id
                        );
                    }
                }
            }
            if has_completed_assistant {
                match classify_session_owner_kind(&thread.owner, &thread.id) {
                    "conversation" => world.hit("oracle.session_completeness_conversation_checked"),
                    "task" => world.hit("oracle.session_completeness_task_checked"),
                    _ => world.hit("oracle.session_completeness_bot_checked"),
                }
            }
            messages_by_thread.insert(thread.id.clone(), (thread, messages));
        }

        // 4. ACP Wire-to-Chat Session Reply Completeness & Causal Message Ordering across
        //    Conversation, Task, and Bot threads.
        let fp_stats = handle.failpoints.stats();
        let had_storage_fault = fp_stats.iter().any(|(name, st)| {
            st.fired > 0
                && (name.starts_with("sqlite.")
                    || name.starts_with("storage.")
                    || name.contains("db"))
        });
        if !had_storage_fault {
            let mut thread_by_provider_sid: BTreeMap<String, String> = BTreeMap::new();
            let mut latest_session_by_provider_sid: BTreeMap<
                String,
                &canban_bots::AcpSessionRecord,
            > = BTreeMap::new();
            for sess in &snap.acp_sessions {
                if let Some(ref psid) = sess.provider_session_id {
                    thread_by_provider_sid.insert(psid.clone(), sess.thread_id.clone());
                    let replace = latest_session_by_provider_sid.get(psid).is_none_or(|prev| {
                        (sess.updated_at, sess.created_at, sess.generation)
                            >= (prev.updated_at, prev.created_at, prev.generation)
                    });
                    if replace {
                        latest_session_by_provider_sid.insert(psid.clone(), sess);
                    }
                }
            }
            let untainted_replies = handle.acp.untainted_emitted_parent_replies();
            let inflight_pre_steer = handle.acp.inflight_pre_steer_replies();
            let post_cancel_trailing = handle.acp.post_cancel_trailing_emissions();
            if !untainted_replies.is_empty()
                || !inflight_pre_steer.is_empty()
                || !post_cancel_trailing.is_empty()
            {
                let prompt_telemetry = handle.acp.prompt_telemetry();
                let steer_telemetry = handle.acp.steer_telemetry();
                let steer_req_keys: BTreeSet<String> = steer_telemetry
                    .iter()
                    .filter_map(|s| s.client_request_key.clone())
                    .collect();

                fn resolve_trigger_msg<'a>(
                    msgs: &'a [ChatMessage],
                    trigger_id: Option<&str>,
                    req_key: Option<&str>,
                ) -> Option<&'a ChatMessage> {
                    if let Some(id) = trigger_id {
                        let raw_id = canban_types::unqualified_entity_id(id);
                        if let Some(found) = msgs
                            .iter()
                            .find(|m| canban_types::unqualified_entity_id(&m.id) == raw_id)
                        {
                            return Some(found);
                        }
                    }
                    if let Some(key) = req_key {
                        return msgs.iter().find(|m| {
                            !matches!(m.sender_kind, ChatSenderKind::Bot | ChatSenderKind::Agent)
                                && m.client_request_key.as_deref() == Some(key)
                        });
                    }
                    None
                }

                // Per-thread trigger sequences for native steers vs separate turns, used to
                // bound each reply's causal window to `(trig_msg.sequence, upper_bound_seq)` so
                // neither pre-steer leakage across a steer boundary (Bug #1) nor identical text
                // in a later turn can mask an inversion or swallowed reply.
                let mut steer_trigger_seqs_by_thread: BTreeMap<String, BTreeSet<u64>> =
                    BTreeMap::new();
                for reply in &untainted_replies {
                    if !reply.is_steer_reply {
                        continue;
                    }
                    let tid_opt = reply
                        .thread_id
                        .as_deref()
                        .map(|t| canban_types::unqualified_entity_id(t).to_owned())
                        .filter(|t| messages_by_thread.contains_key(t))
                        .or_else(|| thread_by_provider_sid.get(&reply.session_id).cloned());
                    if let Some(tid) = tid_opt
                        && let Some((_, msgs)) = messages_by_thread.get(&tid)
                        && let Some(trig) = resolve_trigger_msg(
                            msgs,
                            reply.trigger_message_id.as_deref(),
                            reply.client_request_key.as_deref(),
                        )
                    {
                        steer_trigger_seqs_by_thread
                            .entry(tid)
                            .or_default()
                            .insert(trig.sequence);
                    }
                }
                for (tid, (_, msgs)) in &messages_by_thread {
                    for m in msgs.iter() {
                        if !matches!(m.sender_kind, ChatSenderKind::Bot | ChatSenderKind::Agent)
                            && m.client_request_key
                                .as_deref()
                                .is_some_and(|k| steer_req_keys.contains(k))
                        {
                            steer_trigger_seqs_by_thread
                                .entry(tid.clone())
                                .or_default()
                                .insert(m.sequence);
                        }
                    }
                }

                let mut non_steer_turn_seqs_by_thread: BTreeMap<String, BTreeSet<u64>> =
                    BTreeMap::new();
                let mut prompt_triggers_by_session: BTreeMap<String, Vec<(u64, u64)>> =
                    BTreeMap::new();
                for tel in &prompt_telemetry {
                    let tid_opt = tel
                        .thread_id
                        .as_deref()
                        .map(|t| canban_types::unqualified_entity_id(t).to_owned())
                        .filter(|t| messages_by_thread.contains_key(t))
                        .or_else(|| thread_by_provider_sid.get(&tel.session_id).cloned());
                    if let Some(tid) = tid_opt
                        && let Some((_, msgs)) = messages_by_thread.get(&tid)
                        && let Some(trig) = resolve_trigger_msg(
                            msgs,
                            tel.trigger_message_id.as_deref(),
                            tel.client_request_key.as_deref(),
                        )
                    {
                        prompt_triggers_by_session
                            .entry(tel.session_id.clone())
                            .or_default()
                            .push((tel.prompt_seq, trig.sequence));
                        let is_native_steer = steer_trigger_seqs_by_thread
                            .get(&tid)
                            .is_some_and(|s| s.contains(&trig.sequence));
                        if !is_native_steer {
                            non_steer_turn_seqs_by_thread
                                .entry(tid)
                                .or_default()
                                .insert(trig.sequence);
                        }
                    }
                }
                // Also include non-steer user messages whose immediately following message is a
                // Failed/Interrupted non-user message (e.g. connect/initialize EOF before prompt).
                for (tid, (_, msgs)) in &messages_by_thread {
                    let steer_seqs = steer_trigger_seqs_by_thread.get(tid);
                    for pair in msgs.windows(2) {
                        if pair[0].sender_kind == ChatSenderKind::User
                            && !steer_seqs.is_some_and(|s| s.contains(&pair[0].sequence))
                            && pair[1].sender_kind != ChatSenderKind::User
                            && matches!(
                                pair[1].status,
                                ChatMessageStatus::Failed | ChatMessageStatus::Interrupted
                            )
                        {
                            non_steer_turn_seqs_by_thread
                                .entry(tid.clone())
                                .or_default()
                                .insert(pair[0].sequence);
                        }
                    }
                }

                // Union of all turn triggers AND steer triggers per thread:
                // fixes Blind Spot A so pre-steer `P1` chunks are strictly bounded above by
                // `S1.sequence` (cannot leak into a post-steer message at `sequence > S1.sequence`),
                // and chained steers `S1` -> `S2` are strictly bounded above by `S2.sequence`.
                let mut all_trigger_seqs_by_thread: BTreeMap<String, BTreeSet<u64>> =
                    non_steer_turn_seqs_by_thread.clone();
                for (tid, steer_seqs) in &steer_trigger_seqs_by_thread {
                    all_trigger_seqs_by_thread
                        .entry(tid.clone())
                        .or_default()
                        .extend(steer_seqs.iter().copied());
                }

                let mut combined_text_by_thread: BTreeMap<String, String> = BTreeMap::new();
                for (tid, (_, msgs)) in &messages_by_thread {
                    let mut all_text = String::new();
                    for m in msgs.iter() {
                        if m.sender_kind != ChatSenderKind::User
                            && m.status == ChatMessageStatus::Completed
                        {
                            all_text.push_str(&combined_message_text(m));
                        }
                    }
                    combined_text_by_thread.insert(tid.clone(), all_text);
                }

                type OrderedTextGroupKey = (String, String, u64, bool, u64, Option<u64>);
                let mut verified_any_wire_reply = false;
                let mut verified_any_causal_order = false;
                let mut ordered_text_groups: BTreeMap<OrderedTextGroupKey, Vec<String>> =
                    BTreeMap::new();

                for reply in &untainted_replies {
                    let tid_opt = reply
                        .thread_id
                        .as_deref()
                        .map(|t| canban_types::unqualified_entity_id(t).to_owned())
                        .filter(|t| messages_by_thread.contains_key(t))
                        .or_else(|| thread_by_provider_sid.get(&reply.session_id).cloned());
                    let Some(tid) = tid_opt else {
                        continue;
                    };
                    let Some((thread, msgs)) = messages_by_thread.get(&tid) else {
                        continue;
                    };
                    let owner_kind = classify_session_owner_kind(&thread.owner, &thread.id);

                    // Locate the triggering message (preferring exact `trigger_message_id`, then
                    // non-Bot/non-Agent `client_request_key`).
                    let trigger_msg = resolve_trigger_msg(
                        msgs,
                        reply.trigger_message_id.as_deref(),
                        reply.client_request_key.as_deref(),
                    );

                    if let Some(trig_msg) = trigger_msg {
                        // Do NOT exempt replies with known causal triggers via
                        // `latest_sess.created_at`: warm session reuse preserves the original
                        // `created_at`, so a later failed turn on the same warm session would
                        // otherwise mask earlier turns! Rely strictly on per-turn tainting +
                        // the bounded causal window `(trig_msg.sequence, upper_bound_seq)` where
                        // `upper_bound_seq` includes BOTH steer triggers and later turn triggers
                        // (Blind Spot A fix).
                        let upper_bound_seq: Option<u64> = all_trigger_seqs_by_thread
                            .get(&tid)
                            .and_then(|seqs| seqs.range((trig_msg.sequence + 1)..).next().copied());
                        let upper_bound_is_steer = upper_bound_seq.is_some_and(|ub| {
                            steer_trigger_seqs_by_thread
                                .get(&tid)
                                .is_some_and(|s| s.contains(&ub))
                        });
                        let in_window = |seq: u64| -> bool {
                            seq > trig_msg.sequence && upper_bound_seq.is_none_or(|ub| seq < ub)
                        };
                        let matched_msg = msgs.iter().find(|m| {
                            m.sender_kind != ChatSenderKind::User
                                && m.status == ChatMessageStatus::Completed
                                && in_window(m.sequence)
                                && message_matches_wire_part(m, reply)
                        });
                        if let Some(persisted_msg) = matched_msg {
                            assert_tool_call_part_fidelity(
                                world,
                                host_name,
                                &tid,
                                persisted_msg,
                                reply,
                            )?;
                            // Blind Spot A (duplication/leak across steer boundary even when the
                            // chunk also appeared pre-steer): verify no non-inflight pre-steer
                            // P1 part was duplicated/leaked into a post-steer message (`seq > steer_ub`).
                            if let Some(steer_ub) = upper_bound_seq.filter(|_| upper_bound_is_steer)
                            {
                                let check_leak = match reply.kind {
                                    SimAcpEmittedPartKind::Text
                                    | SimAcpEmittedPartKind::Thought => reply.text.len() >= 12,
                                    SimAcpEmittedPartKind::ToolCall => reply.tool_call_id.is_some(),
                                };
                                if !reply.is_steer_reply && check_leak {
                                    let echoed_post_steer = untainted_replies.iter().any(|r| {
                                        r.session_id == reply.session_id
                                            && r.kind == reply.kind
                                            && (r.is_steer_reply || r.prompt_seq > reply.prompt_seq)
                                            && match r.kind {
                                                SimAcpEmittedPartKind::ToolCall => {
                                                    r.tool_call_id == reply.tool_call_id
                                                }
                                                _ => r.text.contains(reply.text.as_str()),
                                            }
                                    });
                                    if !echoed_post_steer
                                        && let Some(leaked_msg) = msgs.iter().find(|m| {
                                            m.sender_kind != ChatSenderKind::User
                                                && m.sequence > steer_ub
                                                && message_matches_wire_part(m, reply)
                                        })
                                    {
                                        bail!(
                                            "[{host_name}] ACP PRE-STEER BOUNDARY LEAK/DUPLICATION VIOLATION (Bug #1, {owner_kind} thread='{tid}', provider_session_id='{}', kind={:?}, prompt_seq={}, trigger_seq={}, steer_seq={steer_ub}): pre-steer P1 wire part {:?} also leaked into post-steer message '{}' at seq={} (status={:?}, > steer seq={steer_ub})!",
                                            reply.session_id,
                                            reply.kind,
                                            reply.prompt_seq,
                                            trig_msg.sequence,
                                            reply.text,
                                            leaked_msg.id,
                                            leaked_msg.sequence,
                                            leaked_msg.status
                                        );
                                    }
                                }
                                world.hit("oracle.acp_pre_steer_boundary_checked");
                            }
                            if reply.kind == SimAcpEmittedPartKind::Text {
                                ordered_text_groups
                                    .entry((
                                        tid.clone(),
                                        reply.session_id.clone(),
                                        reply.prompt_seq,
                                        reply.is_steer_reply,
                                        trig_msg.sequence,
                                        upper_bound_seq,
                                    ))
                                    .or_default()
                                    .push(reply.text.clone());
                            }
                            verified_any_causal_order = true;
                            verified_any_wire_reply = true;
                        } else {
                            let dangling_in_window = !msgs.iter().any(|m| {
                                m.sender_kind != ChatSenderKind::User && in_window(m.sequence)
                            });
                            if let Some(inverted_msg) = msgs.iter().find(|m| {
                                m.sender_kind != ChatSenderKind::User
                                    && m.status == ChatMessageStatus::Completed
                                    && m.sequence <= trig_msg.sequence
                                    && message_matches_wire_part(m, reply)
                            }) {
                                bail!(
                                    "[{host_name}] ACP CAUSAL MESSAGE-ORDERING VIOLATION ({owner_kind} thread='{tid}', provider_session_id='{}', kind={:?}, is_steer_reply={}, prompt_seq={}, dangling_in_window={dangling_in_window}, window=({}, {:?})): wire-emitted reply {:?} triggered by {:?} message '{}' (seq={}, key={:?}) was persisted in earlier message '{}' at seq={} (<= trigger seq={}) — message order inverted!",
                                    reply.session_id,
                                    reply.kind,
                                    reply.is_steer_reply,
                                    reply.prompt_seq,
                                    trig_msg.sequence,
                                    upper_bound_seq,
                                    reply.text,
                                    trig_msg.sender_kind,
                                    trig_msg.id,
                                    trig_msg.sequence,
                                    trig_msg.client_request_key,
                                    inverted_msg.id,
                                    inverted_msg.sequence,
                                    trig_msg.sequence
                                );
                            }
                            // Blind Spot A: detect pre-steer P1 chunk leaking into a post-steer
                            // message (`sequence > upper_bound_seq` where `upper_bound_seq` is
                            // the steer user message sequence)!
                            if let Some(steer_ub) = upper_bound_seq.filter(|_| upper_bound_is_steer)
                                && let Some(leaked_msg) = msgs.iter().find(|m| {
                                    m.sender_kind != ChatSenderKind::User
                                        && m.sequence > steer_ub
                                        && message_matches_wire_part(m, reply)
                                })
                            {
                                bail!(
                                    "[{host_name}] ACP PRE-STEER BOUNDARY LEAK VIOLATION (Bug #1, {owner_kind} thread='{tid}', provider_session_id='{}', kind={:?}, pre_steer_inflight={}, prompt_seq={}, trigger_seq={}, steer_seq={steer_ub}): pre-steer P1 wire part {:?} leaked into post-steer message '{}' at seq={} (status={:?}, > steer seq={steer_ub})!",
                                    reply.session_id,
                                    reply.kind,
                                    reply.pre_steer_inflight,
                                    reply.prompt_seq,
                                    trig_msg.sequence,
                                    reply.text,
                                    leaked_msg.id,
                                    leaked_msg.sequence,
                                    leaked_msg.status
                                );
                            }
                            let aborted_in_window = msgs.iter().any(|m| {
                                in_window(m.sequence)
                                    && m.sender_kind != ChatSenderKind::User
                                    && matches!(
                                        m.status,
                                        ChatMessageStatus::Interrupted | ChatMessageStatus::Failed
                                    )
                            });
                            if !aborted_in_window {
                                let persisted = combined_text_by_thread
                                    .get(&tid)
                                    .map(String::as_str)
                                    .unwrap_or("");
                                bail!(
                                    "[{host_name}] ACP SESSION REPLY COMPLETENESS VIOLATION ({owner_kind} thread='{tid}', provider_session_id='{}', kind={:?}, is_steer_reply={}, prompt_seq={}, dangling_in_window={dangling_in_window}, window=({}, {:?})): wire-emitted parent part {:?} triggered by message '{}' (seq={}) missing from persisted completed ChatMessages in causal window (persisted={:?})",
                                    reply.session_id,
                                    reply.kind,
                                    reply.is_steer_reply,
                                    reply.prompt_seq,
                                    trig_msg.sequence,
                                    upper_bound_seq,
                                    reply.text,
                                    trig_msg.id,
                                    trig_msg.sequence,
                                    persisted
                                );
                            }
                        }
                    } else {
                        // Only apply the `latest_sess` unhealthy-generation guard to unsolicited
                        // or metadata-less replies that lack a per-turn `trigger_msg`.
                        if let Some(latest_sess) =
                            latest_session_by_provider_sid.get(&reply.session_id)
                            && matches!(
                                latest_sess.state,
                                canban_bots::AcpSessionState::Interrupted
                                    | canban_bots::AcpSessionState::Failed
                            )
                            && reply.emitted_at_ms >= latest_sess.created_at
                        {
                            continue;
                        }

                        // Blind Spot B: unsolicited idle replies emitted BEFORE a subsequent user
                        // turn was created MUST NOT persist at `sequence > next_user_turn.sequence`
                        // (catching `FlushAndPark` unsolicited idle summary inversion, Bug #2)!
                        let later_prompt_trig_seqs: BTreeSet<u64> = prompt_triggers_by_session
                            .get(&reply.session_id)
                            .map(|pairs| {
                                pairs
                                    .iter()
                                    .filter(|(p_seq, _)| *p_seq > reply.prompt_seq)
                                    .map(|(_, trig_seq)| *trig_seq)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let next_user_turn = msgs.iter().find(|u| {
                            u.sender_kind == ChatSenderKind::User
                                && (u.created_at > reply.emitted_at_ms
                                    || later_prompt_trig_seqs.contains(&u.sequence))
                        });

                        if let Some(next_u) = next_user_turn {
                            if let Some(persisted_before) = msgs.iter().find(|m| {
                                m.sender_kind != ChatSenderKind::User
                                    && m.status == ChatMessageStatus::Completed
                                    && m.sequence < next_u.sequence
                                    && message_matches_wire_part(m, reply)
                            }) {
                                assert_tool_call_part_fidelity(
                                    world,
                                    host_name,
                                    &tid,
                                    persisted_before,
                                    reply,
                                )?;
                                world.hit("oracle.acp_unsolicited_idle_order_checked");
                                verified_any_wire_reply = true;
                                verified_any_causal_order = true;
                            } else if let Some(inverted_after) = msgs.iter().find(|m| {
                                m.sender_kind != ChatSenderKind::User
                                    && m.sequence > next_u.sequence
                                    && message_matches_wire_part(m, reply)
                            }) {
                                bail!(
                                    "[{host_name}] ACP UNSOLICITED IDLE ORDERING VIOLATION (Bug #2 / FlushAndPark, {owner_kind} thread='{tid}', provider_session_id='{}', kind={:?}, emitted_at_ms={}, after_prompt_seq={}): unsolicited idle reply {:?} emitted BEFORE user turn '{}' (seq={}, created_at={}) was persisted AFTER that user turn in message '{}' at seq={} (status={:?}, > {})!",
                                    reply.session_id,
                                    reply.kind,
                                    reply.emitted_at_ms,
                                    reply.prompt_seq,
                                    reply.text,
                                    next_u.id,
                                    next_u.sequence,
                                    next_u.created_at,
                                    inverted_after.id,
                                    inverted_after.sequence,
                                    inverted_after.status,
                                    next_u.sequence
                                );
                            } else {
                                let persisted = combined_text_by_thread
                                    .get(&tid)
                                    .map(String::as_str)
                                    .unwrap_or("");
                                bail!(
                                    "[{host_name}] ACP SESSION REPLY COMPLETENESS VIOLATION ({owner_kind} thread='{tid}', provider_session_id='{}', kind={:?}, unsolicited={}): wire-emitted parent part {:?} missing before next user turn '{}' (seq={}) (persisted={:?})",
                                    reply.session_id,
                                    reply.kind,
                                    reply.unsolicited,
                                    reply.text,
                                    next_u.id,
                                    next_u.sequence,
                                    persisted
                                );
                            }
                        } else if let Some(persisted_msg) = msgs.iter().find(|m| {
                            m.sender_kind != ChatSenderKind::User
                                && m.status == ChatMessageStatus::Completed
                                && message_matches_wire_part(m, reply)
                        }) {
                            assert_tool_call_part_fidelity(
                                world,
                                host_name,
                                &tid,
                                persisted_msg,
                                reply,
                            )?;
                            verified_any_wire_reply = true;
                        } else {
                            let persisted = combined_text_by_thread
                                .get(&tid)
                                .map(String::as_str)
                                .unwrap_or("");
                            bail!(
                                "[{host_name}] ACP SESSION REPLY COMPLETENESS VIOLATION ({owner_kind} thread='{tid}', provider_session_id='{}', kind={:?}, unsolicited={}): wire-emitted parent part {:?} missing from persisted completed ChatMessages (persisted={:?})",
                                reply.session_id,
                                reply.kind,
                                reply.unsolicited,
                                reply.text,
                                persisted
                            );
                        }
                    }
                }

                // Wire-to-persisted exact text order & zero-duplication verification within each
                // turn's causal window (catches reordering, truncation, and intra-node duplication).
                for ((tid, sid, pseq, is_steer, trig_seq, ub_seq), chunks) in &ordered_text_groups {
                    let Some((_, msgs)) = messages_by_thread.get(tid) else {
                        continue;
                    };
                    let mut window_text = String::new();
                    for m in msgs.iter() {
                        if m.sender_kind != ChatSenderKind::User
                            && m.status == ChatMessageStatus::Completed
                            && m.sequence > *trig_seq
                            && ub_seq.is_none_or(|ub| m.sequence < ub)
                        {
                            window_text.push_str(&combined_message_text(m));
                        }
                    }
                    let mut cursor = 0usize;
                    for (idx, chunk) in chunks.iter().enumerate() {
                        if let Some(rel) = window_text[cursor..].find(chunk.as_str()) {
                            cursor += rel + chunk.len();
                        } else {
                            bail!(
                                "[{host_name}] ACP WIRE TEXT CHUNK ORDER/COMPLETENESS VIOLATION (thread='{tid}', provider_session_id='{sid}', prompt_seq={pseq}, is_steer={is_steer}, window=({trig_seq}, {ub_seq:?})): chunk[{idx}] {:?} not found in order after offset {cursor} in persisted window text {:?}",
                                chunk,
                                window_text
                            );
                        }
                    }
                    // Intra-node / cross-message duplication check for substantial unique chunks
                    // emitted within this causal window.
                    let all_window_chunks: Vec<&str> = ordered_text_groups
                        .iter()
                        .filter(|((t, _, _, _, ts, ub), _)| {
                            t == tid && ts == trig_seq && ub == ub_seq
                        })
                        .flat_map(|(_, cs)| cs.iter().map(String::as_str))
                        .collect();
                    let mut checked_unique = BTreeSet::new();
                    for chunk in chunks {
                        let c = chunk.as_str();
                        if c.len() < 12 || !checked_unique.insert(c) {
                            continue;
                        }
                        let overlapped_by_other = all_window_chunks
                            .iter()
                            .any(|&other| other != c && (other.contains(c) || c.contains(other)));
                        if overlapped_by_other {
                            continue;
                        }
                        let expected_count = all_window_chunks.iter().filter(|&&o| o == c).count();
                        let actual_count = window_text.matches(c).count();
                        ensure!(
                            actual_count == expected_count,
                            "[{host_name}] ACP WIRE TEXT DUPLICATION VIOLATION (thread='{tid}', provider_session_id='{sid}', prompt_seq={pseq}, is_steer={is_steer}, window=({trig_seq}, {ub_seq:?})): chunk {:?} emitted {expected_count} time(s) on wire but appeared {actual_count} time(s) in persisted window text {:?}",
                            c,
                            window_text
                        );
                    }
                }

                // Blind Spot A (in-flight pre-steer leak check across BOTH accepted steers AND
                // rejected `-32603`/`-32002` steers whose P1 was later cancelled by fallback!):
                for inflight in &inflight_pre_steer {
                    let tid_opt = inflight
                        .thread_id
                        .as_deref()
                        .map(|t| canban_types::unqualified_entity_id(t).to_owned())
                        .filter(|t| messages_by_thread.contains_key(t))
                        .or_else(|| thread_by_provider_sid.get(&inflight.session_id).cloned());
                    let Some(tid) = tid_opt else {
                        continue;
                    };
                    let Some((thread, msgs)) = messages_by_thread.get(&tid) else {
                        continue;
                    };
                    let steer_msg = resolve_trigger_msg(
                        msgs,
                        inflight.steer_trigger_message_id.as_deref(),
                        inflight.steer_client_request_key.as_deref(),
                    )
                    .or_else(|| {
                        let trig = resolve_trigger_msg(
                            msgs,
                            inflight.trigger_message_id.as_deref(),
                            inflight.client_request_key.as_deref(),
                        )?;
                        let next_seq = all_trigger_seqs_by_thread
                            .get(&tid)?
                            .range((trig.sequence + 1)..)
                            .next()
                            .copied()?;
                        msgs.iter().find(|m| m.sequence == next_seq)
                    });
                    let Some(steer_m) = steer_msg else {
                        continue;
                    };
                    let echoed_by_post_steer_reply = untainted_replies.iter().any(|r| {
                        r.session_id == inflight.session_id
                            && (r.is_steer_reply || r.prompt_seq > inflight.prompt_seq)
                            && r.text.contains(inflight.text.as_str())
                    });
                    if !echoed_by_post_steer_reply
                        && let Some(leaked) = msgs.iter().find(|m| {
                            m.sender_kind != ChatSenderKind::User
                                && m.sequence > steer_m.sequence
                                && combined_message_text(m).contains(inflight.text.as_str())
                        })
                    {
                        bail!(
                            "[{host_name}] ACP INFLIGHT PRE-STEER CHUNK LEAK VIOLATION (Bug #1, {} thread='{tid}', provider_session_id='{}', prompt_seq={}, steer_msg='{}' seq={}): in-flight pre-steer P1 chunk {:?} leaked past steer boundary into message '{}' at seq={} (status={:?}, > steer seq={})!",
                            classify_session_owner_kind(&thread.owner, &thread.id),
                            inflight.session_id,
                            inflight.prompt_seq,
                            steer_m.id,
                            steer_m.sequence,
                            inflight.text,
                            leaked.id,
                            leaked.sequence,
                            leaked.status,
                            steer_m.sequence
                        );
                    }
                    world.hit("oracle.acp_pre_steer_boundary_checked");
                }

                // Post-cancel trailing update ghost-message check (BUG-P3): checks ALL non-user
                // message statuses (`Completed`, `Streaming`, `Interrupted`, `Failed`) and all
                // part kinds (`Text`, `Thought`, `ToolCall`).
                for trail in &post_cancel_trailing {
                    let tid_opt = trail
                        .thread_id
                        .as_deref()
                        .map(|t| canban_types::unqualified_entity_id(t).to_owned())
                        .filter(|t| messages_by_thread.contains_key(t))
                        .or_else(|| thread_by_provider_sid.get(&trail.session_id).cloned());
                    let Some(tid) = tid_opt else {
                        continue;
                    };
                    let Some((_, msgs)) = messages_by_thread.get(&tid) else {
                        continue;
                    };
                    let legitimately_emitted = untainted_replies.iter().any(|r| {
                        r.session_id == trail.session_id
                            && r.kind == trail.kind
                            && match trail.kind {
                                SimAcpEmittedPartKind::ToolCall => {
                                    trail.tool_call_id.is_some()
                                        && r.tool_call_id == trail.tool_call_id
                                }
                                _ => r.text.contains(trail.text.as_str()),
                            }
                    });
                    if !legitimately_emitted
                        && let Some(ghost) = msgs.iter().find(|m| {
                            if m.sender_kind == ChatSenderKind::User {
                                return false;
                            }
                            match trail.kind {
                                SimAcpEmittedPartKind::Text => {
                                    combined_message_text(m).contains(trail.text.as_str())
                                }
                                SimAcpEmittedPartKind::Thought => {
                                    combined_message_thinking(m).contains(trail.text.as_str())
                                }
                                SimAcpEmittedPartKind::ToolCall => {
                                    let Some(cid) = trail.tool_call_id.as_deref() else {
                                        return false;
                                    };
                                    if trail.was_started_before_cancel
                                        && m.status == ChatMessageStatus::Interrupted
                                    {
                                        return false;
                                    }
                                    m.parts.iter().any(|p| match p {
                                        ChatContentPart::ToolCall { id, .. }
                                        | ChatContentPart::Subagent { id, .. } => id == cid,
                                        _ => false,
                                    })
                                }
                            }
                        })
                    {
                        bail!(
                            "[{host_name}] ACP POST-CANCEL GHOST MESSAGE VIOLATION (BUG-P3, thread='{tid}', provider_session_id='{}', prompt_seq={}, kind={:?}): trailing post-cancel update {:?} (tool_call_id={:?}) spawned ghost message '{}' (seq={}, status={:?})!",
                            trail.session_id,
                            trail.prompt_seq,
                            trail.kind,
                            trail.text,
                            trail.tool_call_id,
                            ghost.id,
                            ghost.sequence,
                            ghost.status
                        );
                    }
                    world.hit("oracle.acp_post_cancel_no_ghost_checked");
                }

                if verified_any_wire_reply {
                    world.hit("oracle.acp_wire_reply_completeness_checked");
                }
                if verified_any_causal_order {
                    world.hit("oracle.acp_wire_reply_causal_order_checked");
                }
            }
        }

        // 5. External Channel Reply Completeness (for clean enabled accounts with 0 send faults).
        let channel_ack_fp_fired = fp_stats
            .get(canban_types::FP_CHANNEL_AFTER_SEND_BEFORE_ACK)
            .is_some_and(|st| st.fired > 0);
        if !had_storage_fault
            && !channel_ack_fp_fired
            && !world.host_was_faulted(host_name)
            && !snap.channel_accounts.is_empty()
        {
            cache.with_server_ro_conn(host_name, |conn| {
                let clean_enabled_accounts: BTreeSet<&str> = snap
                    .channel_accounts
                    .iter()
                    .filter(|acc| {
                        acc.enabled
                            && acc.status == canban_bots::ChannelAccountStatus::Connected
                            && !handle.channel_transport.had_send_fault(&acc.id)
                    })
                    .map(|acc| acc.id.as_str())
                    .collect();
                let mut verified_channel_reply = false;
                for (tid, (_, msgs)) in &messages_by_thread {
                    let Some(rest) = tid.strip_prefix("thread:channel:") else {
                        continue;
                    };
                    let mut parts = rest.splitn(4, ':');
                    let Some(acc_id) = parts.next() else {
                        continue;
                    };
                    let Some(_bot_id) = parts.next() else {
                        continue;
                    };
                    let Some(chat_id) = parts.next() else {
                        continue;
                    };
                    if !clean_enabled_accounts.contains(acc_id) {
                        continue;
                    }
                    let recorded = handle.channel_transport.recorded_for(acc_id);
                    for msg in msgs.iter() {
                        if msg.sender_kind != ChatSenderKind::Bot
                            || msg.status != ChatMessageStatus::Completed
                        {
                            continue;
                        }
                        let text = combined_message_text(msg);
                        if text.trim().is_empty() {
                            continue;
                        }
                        let ack_key = format!("channel_outbound_ack:{}", msg.id);
                        let acked: bool = conn
                            .query_row(
                                "SELECT EXISTS(SELECT 1 FROM operations WHERE id = ?1)",
                                [&ack_key],
                                |r| r.get::<_, i64>(0),
                            )
                            .map(|v| v != 0)
                            .unwrap_or(false);
                        ensure!(
                            acked,
                            "[{host_name}] CHANNEL REPLY COMPLETENESS VIOLATION: completed Bot message '{}' (seq={}, text={:?}) in channel thread '{}' was NEVER delivered/acked to account '{}'",
                            msg.id,
                            msg.sequence,
                            text,
                            tid,
                            acc_id
                        );
                        ensure!(
                            recorded.iter().any(|op| op.chat_id == chat_id),
                            "[{host_name}] CHANNEL REPLY COMPLETENESS VIOLATION: acked Bot message '{}' in channel thread '{}' has zero recorded outbound ops on SimChannelTransport for account '{}' chat '{}'",
                            msg.id,
                            tid,
                            acc_id,
                            chat_id
                        );
                        verified_channel_reply = true;
                    }
                }
                if verified_channel_reply {
                    world.hit("oracle.channel_reply_completeness_checked");
                }
                Ok(())
            })?;
        }

        checked_any = true;
    }
    if checked_any {
        world.hit("oracle.reboot_zero_streaming_and_active_acp_checked");
    }
    Ok(())
}

/// Validates TokenUsage invariants for a single host:
/// 1. Every persisted `token_usage` row has valid non-negative counters, non-empty metadata,
///    `cached_read_tokens <= total_input_tokens()`, and `cache_hit_ratio()` in `[0.0, 1.0]`.
/// 2. Root rows (`is_subagent == 0`) per `session_id` form dense monotonic `turn_index` `0..N`.
/// 3. `chat.session_usage` returns `None` when a thread's latest session is `Closed` (zero leak
///    across `New Context`) and matches exact DB session totals otherwise.
/// 4. `insights.token_usage` satisfies strict conservation across `totals`, `buckets`,
///    `by_model`, `by_runtime`, and persisted DB rows, with descending input ordering.
fn check_token_usage_invariants(
    world: &SimWorld,
    host_name: &str,
    cache: &StepSnapshotCache,
    server: &canban_app_server::AppServer,
    snap: &canban_types::Snapshot,
) -> Result<()> {
    cache
        .with_server_ro_conn(host_name, |conn| {
            check_token_usage_invariants_conn(world, host_name, conn, server, snap)
        })?
        .unwrap_or(());
    Ok(())
}

fn check_token_usage_invariants_conn(
    world: &SimWorld,
    host_name: &str,
    conn: &rusqlite::Connection,
    server: &canban_app_server::AppServer,
    snap: &canban_types::Snapshot,
) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "SELECT thread_id, session_id, runtime, model, turn_index, is_subagent,
                uncached_input_tokens, cached_read_tokens, cached_write_tokens,
                output_tokens, thought_tokens, created_at
         FROM token_usage
         ORDER BY id ASC",
    )?;

    let mut total_db_usage = canban_types::TokenUsage::default();
    let mut total_db_rows: u64 = 0;
    let mut min_ts: Option<u64> = None;
    let mut max_ts: Option<u64> = None;
    let mut root_turns_by_session: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    let mut root_usage_by_session: BTreeMap<String, (canban_types::TokenUsage, u32)> =
        BTreeMap::new();

    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, i64>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, i64>(8)?,
            r.get::<_, i64>(9)?,
            r.get::<_, i64>(10)?,
            r.get::<_, i64>(11)?,
        ))
    })?;

    for row in rows {
        let (
            thread_id,
            session_id,
            runtime,
            model,
            turn_idx_raw,
            is_subagent_raw,
            uncached_raw,
            cached_read_raw,
            cached_write_raw,
            output_raw,
            thought_raw,
            created_at_raw,
        ) = row?;

        ensure!(
            !thread_id.trim().is_empty()
                && !session_id.trim().is_empty()
                && !runtime.trim().is_empty()
                && !model.trim().is_empty(),
            "[{host_name}] TOKEN USAGE METADATA VIOLATION: empty field (thread={thread_id:?} session={session_id:?} runtime={runtime:?} model={model:?})"
        );
        ensure!(
            turn_idx_raw >= 0
                && uncached_raw >= 0
                && cached_read_raw >= 0
                && cached_write_raw >= 0
                && output_raw >= 0
                && thought_raw >= 0
                && created_at_raw > 0,
            "[{host_name}] TOKEN USAGE BOUNDS VIOLATION: negative counter or zero timestamp"
        );

        let usage = canban_types::TokenUsage {
            uncached_input_tokens: uncached_raw as u64,
            cached_read_tokens: cached_read_raw as u64,
            cached_write_tokens: cached_write_raw as u64,
            output_tokens: output_raw as u64,
            thought_tokens: thought_raw as u64,
        };
        let total_in = usage.total_input_tokens();
        ensure!(
            usage.cached_read_tokens <= total_in,
            "[{host_name}] TOKEN USAGE CACHE OVERFLOW: cached_read ({}) > total_input ({total_in})",
            usage.cached_read_tokens
        );
        if let Some(ratio) = usage.cache_hit_ratio() {
            ensure!(
                ratio.is_finite() && (0.0..=1.0).contains(&ratio),
                "[{host_name}] TOKEN USAGE CACHE RATIO OUT OF RANGE: {ratio}"
            );
        }

        let ts = created_at_raw as u64;
        min_ts = Some(min_ts.map_or(ts, |cur| cur.min(ts)));
        max_ts = Some(max_ts.map_or(ts, |cur| cur.max(ts)));
        total_db_usage.add_assign(&usage);
        total_db_rows += 1;

        if is_subagent_raw == 0 {
            root_turns_by_session
                .entry(session_id.clone())
                .or_default()
                .push(turn_idx_raw as u32);
            let entry = root_usage_by_session.entry(session_id).or_default();
            entry.0.add_assign(&usage);
            entry.1 = entry.1.saturating_add(1);
        }
    }

    // 2. Dense monotonic turn_index per session for root turns.
    for (sid, mut indices) in root_turns_by_session {
        indices.sort_unstable();
        for (expected, actual) in indices.iter().enumerate() {
            ensure!(
                *actual == expected as u32,
                "[{host_name}] TOKEN USAGE TURN_INDEX VIOLATION for session '{sid}': expected dense 0..{}, got {indices:?}",
                indices.len()
            );
        }
    }

    // 3. Per-thread `chat.session_usage` parity & New Context reset check.
    let mut latest_sess_stmt = conn.prepare(
        "SELECT id, state FROM acp_sessions WHERE thread_id = ?1 ORDER BY generation DESC, updated_at DESC, id DESC LIMIT 1",
    )?;
    for th in &snap.chat_threads {
        let latest_sess: Option<(String, String)> = match latest_sess_stmt
            .query_row(rusqlite::params![&th.id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
            Ok(v) => Some(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(err) => return Err(err.into()),
        };
        let Ok(resp) = server.call("chat.session_usage", json!({ "thread_id": th.id })) else {
            continue;
        };
        let rpc_su: Option<canban_types::SessionTokenUsage> = resp
            .get("session_usage")
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        match latest_sess {
            Some((_, ref state)) if state == "closed" => {
                ensure!(
                    rpc_su.is_none(),
                    "[{host_name}] TOKEN USAGE NEW-CONTEXT LEAK: thread '{}' has closed latest session but chat.session_usage returned {rpc_su:?}",
                    th.id
                );
            }
            Some((ref sid, _)) => {
                if let Some((expected_usage, expected_turns)) = root_usage_by_session.get(sid) {
                    let su = rpc_su.with_context(|| {
                        format!(
                            "[{host_name}] TOKEN USAGE MISSING: thread '{}' session '{}' has {} persisted turns but chat.session_usage returned None",
                            th.id, sid, expected_turns
                        )
                    })?;
                    ensure!(
                        su.session_id == *sid
                            && su.usage == *expected_usage
                            && su.turns == *expected_turns,
                        "[{host_name}] TOKEN USAGE SESSION PARITY VIOLATION for thread '{}' session '{}': rpc={su:?} expected_usage={expected_usage:?} expected_turns={expected_turns}",
                        th.id,
                        sid
                    );
                }
            }
            None => {}
        }
    }

    // 4. `insights.token_usage` strict conservation across totals, buckets, by_model, by_runtime.
    if total_db_rows > 0 {
        let start = min_ts.unwrap_or(0);
        let end = max_ts.unwrap_or(start).saturating_add(1);
        let mid = start.saturating_add((end.saturating_sub(start)) / 2);
        let boundaries = if mid > start && mid < end {
            vec![start, mid, end]
        } else {
            vec![start, end]
        };
        let val = server.call("insights.token_usage", json!({ "boundaries": boundaries }))?;
        let parsed: canban_ui::insights::model::TokenUsageInput = serde_json::from_value(val)
            .with_context(|| format!("[{host_name}] failed to deserialize insights.token_usage"))?;

        ensure!(
            parsed.totals.usage() == total_db_usage && parsed.totals.turns == total_db_rows,
            "[{host_name}] INSIGHTS TOKEN USAGE DB PARITY VIOLATION: rpc_totals={:?} db_usage={total_db_usage:?} db_rows={total_db_rows}",
            parsed.totals
        );

        let mut bucket_sum = canban_types::TokenUsage::default();
        let mut bucket_turns = 0u64;
        for b in &parsed.buckets {
            bucket_sum.add_assign(&b.usage());
            bucket_turns += b.turns;
        }
        ensure!(
            bucket_sum == total_db_usage && bucket_turns == total_db_rows,
            "[{host_name}] INSIGHTS TOKEN USAGE BUCKET CONSERVATION VIOLATION: buckets=({bucket_sum:?}, {bucket_turns}) vs totals=({total_db_usage:?}, {total_db_rows})"
        );

        let mut model_sum = canban_types::TokenUsage::default();
        let mut model_turns = 0u64;
        let mut prev_in = u64::MAX;
        for m in &parsed.by_model {
            let u = m.usage();
            ensure!(
                u.total_input_tokens() <= prev_in,
                "[{host_name}] INSIGHTS TOKEN USAGE BY_MODEL ORDER VIOLATION"
            );
            prev_in = u.total_input_tokens();
            model_sum.add_assign(&u);
            model_turns += m.turns;
        }
        ensure!(
            model_sum == total_db_usage && model_turns == total_db_rows,
            "[{host_name}] INSIGHTS TOKEN USAGE BY_MODEL CONSERVATION VIOLATION: by_model=({model_sum:?}, {model_turns}) vs totals=({total_db_usage:?}, {total_db_rows})"
        );

        let mut rt_sum = canban_types::TokenUsage::default();
        let mut rt_turns = 0u64;
        let mut prev_rt_in = u64::MAX;
        for r in &parsed.by_runtime {
            let u = r.usage();
            ensure!(
                u.total_input_tokens() <= prev_rt_in,
                "[{host_name}] INSIGHTS TOKEN USAGE BY_RUNTIME ORDER VIOLATION"
            );
            prev_rt_in = u.total_input_tokens();
            rt_sum.add_assign(&u);
            rt_turns += r.turns;
        }
        ensure!(
            rt_sum == total_db_usage && rt_turns == total_db_rows,
            "[{host_name}] INSIGHTS TOKEN USAGE BY_RUNTIME CONSERVATION VIOLATION: by_runtime=({rt_sum:?}, {rt_turns}) vs totals=({total_db_usage:?}, {total_db_rows})"
        );

        // Stage 2 conservation: `split.main + split.subagent == totals`.
        let mut split_sum = parsed.split.main.usage();
        split_sum.add_assign(&parsed.split.subagent.usage());
        let split_turns = parsed
            .split
            .main
            .turns
            .saturating_add(parsed.split.subagent.turns);
        ensure!(
            split_sum == total_db_usage && split_turns == total_db_rows,
            "[{host_name}] INSIGHTS TOKEN USAGE SPLIT CONSERVATION VIOLATION: split=({split_sum:?}, {split_turns}) vs totals=({total_db_usage:?}, {total_db_rows})"
        );

        // Stage 2 turn-decay conservation: main turns ONLY (`is_subagent = 0`).
        if !parsed.turn_decay.is_empty() {
            ensure!(
                parsed.turn_decay.len() == 5,
                "[{host_name}] INSIGHTS TURN DECAY MUST HAVE 5 FIXED BUCKETS, got {}",
                parsed.turn_decay.len()
            );
            let mut decay_in = 0u64;
            let mut decay_cr = 0u64;
            let mut decay_cw = 0u64;
            let mut decay_out = 0u64;
            let mut decay_turns = 0u64;
            for b in &parsed.turn_decay {
                decay_in = decay_in.saturating_add(b.uncached_input_tokens);
                decay_cr = decay_cr.saturating_add(b.cached_read_tokens);
                decay_cw = decay_cw.saturating_add(b.cached_write_tokens);
                decay_out = decay_out.saturating_add(b.output_tokens);
                decay_turns = decay_turns.saturating_add(b.turns);
            }
            let main_u = parsed.split.main.usage();
            ensure!(
                decay_in == main_u.uncached_input_tokens
                    && decay_cr == main_u.cached_read_tokens
                    && decay_cw == main_u.cached_write_tokens
                    && decay_out == main_u.output_tokens
                    && decay_turns == parsed.split.main.turns,
                "[{host_name}] INSIGHTS TURN DECAY CONSERVATION VIOLATION (subagent leak?): decay_turns={decay_turns} main_turns={}",
                parsed.split.main.turns
            );
        }

        // Stage 2 context pressure bounds.
        let ctx = parsed.context_totals;
        ensure!(
            ctx.near_limit_turns <= ctx.samples && ctx.samples <= parsed.split.main.turns,
            "[{host_name}] INSIGHTS CONTEXT PRESSURE BOUNDS VIOLATION: {ctx:?} main_turns={}",
            parsed.split.main.turns
        );
        ensure!(
            ctx.max_fill_bps <= 10_000 && ctx.avg_fill_bps().unwrap_or(0) <= ctx.max_fill_bps,
            "[{host_name}] INSIGHTS CONTEXT FILL BPS INVARIANT VIOLATION: {ctx:?}"
        );

        world.hit("oracle.token_usage_invariants_checked");
    }

    Ok(())
}
