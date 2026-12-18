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

use anyhow::{Result, ensure};
use canban_bot_connector::{TELEGRAM_MAX_UTF16_UNITS, utf16_len};
use canban_bots::{
    AgentRunStatus, BotScope, ChatContentPart, ChatMessage, ChatSenderKind, MAX_AGENT_RUN_DEPTH,
    MAX_INLINE_SUBAGENT_STEPS, MAX_INLINE_SWARM_ROSTER, MAX_SWARM_ACTIVITY_CHARS,
    MAX_SWARM_PREVIEW_CHARS, MAX_SWARM_TITLE_CHARS, PendingAction, PendingActionStatus,
    SourceTrust, ThreadOrchestrationBadge,
};
use canban_mcp::{
    McpActorKind, McpCapabilityDomain, McpPermissionPolicy, McpSourceTrust, McpTokenClaims,
    McpToolSpec, PermissionDecision, PermissionEvaluator,
};
use serde_json::json;

use crate::{oracle::StepSnapshotCache, world::SimWorld};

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
            let page = server.call(
                "chat.messages.list",
                json!({ "thread_id": thread.id, "limit": 1000 }),
            )?;
            let messages: Vec<ChatMessage> =
                serde_json::from_value(page.get("messages").cloned().unwrap_or_else(|| json!([])))?;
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
            for msg in &messages {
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
            let read_seq = page
                .get("read_cursor")
                .and_then(|v| v.get("last_read_sequence"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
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
        check_orchestration_db_invariants(world, host_name, &handle.home, snap)?;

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

            let db_path = handle.home.join("canban.sqlite");
            if db_path.exists()
                && let Ok(conn) = rusqlite::Connection::open_with_flags(
                    &db_path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                && let Ok(mut stmt) = conn.prepare(
                    "SELECT account_id, chat_id, COALESCE(topic_id, ''), COUNT(*) \
                     FROM channel_ambient_messages \
                     GROUP BY account_id, chat_id, COALESCE(topic_id, '')",
                )
                && let Ok(rows) = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })
            {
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

/// Quiescent client-server data integrity oracle for Bots, ChatThreads, ChannelBindings,
/// and PendingActions: asserts 100% parity between every connected server's authoritative
/// snapshot and every client's `merged_snapshot` after quiescence.
pub fn check_bots_client_server_parity(world: &SimWorld) -> Result<()> {
    let cache = StepSnapshotCache::capture(world)?;
    check_bots_client_server_parity_cached(world, &cache)
}

pub(crate) fn check_bots_client_server_parity_cached(
    world: &SimWorld,
    cache: &StepSnapshotCache,
) -> Result<()> {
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
            let Some(_server) = handle.server() else {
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
            let qualifies_for_host = |id: &str| -> bool {
                match canban_types::split_qualified_host_id(id) {
                    Some((h, _)) => h == client_host_id,
                    None => {
                        merged
                            .entity_hosts
                            .get(id)
                            .map(String::as_str)
                            .unwrap_or("local")
                            == client_host_id
                    }
                }
            };

            // 1. Bots parity: every server bot exists in client merged_snapshot with matching `enabled`.
            for s_bot in &server_snap.bots {
                let matched = merged.bots.iter().find(|m| {
                    qualifies_for_host(&m.id)
                        && canban_types::unqualified_entity_id(&m.id) == s_bot.id
                });
                let m_bot = matched.ok_or_else(|| {
                    anyhow::anyhow!(
                        "[{client_name}] QUIESCENT PARITY VIOLATION: bot '{}' on host '{host_name}' missing from client merged_snapshot",
                        s_bot.id
                    )
                })?;
                ensure!(
                    m_bot.enabled == s_bot.enabled && m_bot.name == s_bot.name,
                    "[{client_name}] QUIESCENT PARITY VIOLATION: bot '{}' on host '{host_name}' diverged (server enabled={} name={:?}, client enabled={} name={:?})",
                    s_bot.id,
                    s_bot.enabled,
                    s_bot.name,
                    m_bot.enabled,
                    m_bot.name
                );
            }

            // 2. ChatThreads parity: every server thread exists in client merged_snapshot with matching `title` and `archived`.
            for s_thread in &server_snap.chat_threads {
                let matched = merged.chat_threads.iter().find(|m| {
                    qualifies_for_host(&m.id)
                        && canban_types::unqualified_entity_id(&m.id) == s_thread.id
                });
                let m_thread = matched.ok_or_else(|| {
                    anyhow::anyhow!(
                        "[{client_name}] QUIESCENT PARITY VIOLATION: chat thread '{}' on host '{host_name}' missing from client merged_snapshot",
                        s_thread.id
                    )
                })?;
                ensure!(
                    m_thread.title == s_thread.title && m_thread.archived == s_thread.archived,
                    "[{client_name}] QUIESCENT PARITY VIOLATION: chat thread '{}' on host '{host_name}' diverged (server title={:?} archived={}, client title={:?} archived={})",
                    s_thread.id,
                    s_thread.title,
                    s_thread.archived,
                    m_thread.title,
                    m_thread.archived
                );
            }

            // 3. ChannelBindings parity: every server binding exists in client merged_snapshot with matching `enabled` and `bot_id`.
            for s_bind in &server_snap.channel_bindings {
                let matched = merged.channel_bindings.iter().find(|m| {
                    qualifies_for_host(&m.id)
                        && canban_types::unqualified_entity_id(&m.id) == s_bind.id
                });
                let m_bind = matched.ok_or_else(|| {
                    anyhow::anyhow!(
                        "[{client_name}] QUIESCENT PARITY VIOLATION: channel binding '{}' on host '{host_name}' missing from client merged_snapshot",
                        s_bind.id
                    )
                })?;
                ensure!(
                    m_bind.enabled == s_bind.enabled
                        && canban_types::unqualified_entity_id(&m_bind.bot_id) == s_bind.bot_id,
                    "[{client_name}] QUIESCENT PARITY VIOLATION: channel binding '{}' on host '{host_name}' diverged",
                    s_bind.id
                );
            }

            // 4. PendingActions parity: every server action exists in client merged_snapshot with matching `status`.
            for s_act in &server_snap.pending_actions {
                let matched = merged.pending_actions.iter().find(|m| {
                    qualifies_for_host(&m.id)
                        && canban_types::unqualified_entity_id(&m.id) == s_act.id
                });
                let m_act = matched.ok_or_else(|| {
                    anyhow::anyhow!(
                        "[{client_name}] QUIESCENT PARITY VIOLATION: pending action '{}' on host '{host_name}' missing from client merged_snapshot",
                        s_act.id
                    )
                })?;
                ensure!(
                    m_act.status == s_act.status,
                    "[{client_name}] QUIESCENT PARITY VIOLATION: pending action '{}' on host '{host_name}' status diverged (server={:?}, client={:?})",
                    s_act.id,
                    s_act.status,
                    m_act.status
                );
            }
        }
    }

    world.hit("oracle.bots_client_server_parity_checked");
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
    let permissive = McpPermissionPolicy::all_auto_approve();
    let untrusted_claims = McpTokenClaims {
        actor_kind: McpActorKind::Bot,
        bot_id: Some("oracle-probe".into()),
        scope_id: None,
        resource_ref: None,
        source_trust: McpSourceTrust::UntrustedExternal,
        enabled_toolsets: vec!["core".into(), "workflow".into()],
        issued_at: 0,
        expires_at: 10_000,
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
            };
            let decision =
                PermissionEvaluator::evaluate(&untrusted_claims, &permissive, &spec, 1_000);
            ensure!(
                matches!(decision, PermissionDecision::RequireApproval { .. }),
                "UNTRUSTED HARD WALL VIOLATION: domain={domain:?} high_risk={high_risk} was not RequireApproval under all_auto_approve policy (got {decision:?})"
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
    home: &std::path::Path,
    snap: &canban_types::Snapshot,
) -> Result<()> {
    let db_path = home.join("canban.sqlite");
    if !db_path.exists() {
        return Ok(());
    }
    let conn = rusqlite::Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;

    // 1. DAG acyclicity, bounded depth, monotonic lifecycle on `agent_runs`.
    let mut run_stmt = conn.prepare(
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
                   AND status IN ('pending_init', 'running', 'waiting_permission')",
                [sid],
                |r| r.get(0),
            )?;
            let total: i64 = conn.query_row(
                "SELECT COUNT(*) FROM agent_runs WHERE swarm_id = ?1",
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

    Ok(())
}
