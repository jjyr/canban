//! Named DST scenario: `acp_subagent_protocols`.
//!
//! Exercises Standard ACP v1 multi-vendor subagent & swarm wire normalization end-to-end
//! through real `AcpStdioClient` + `canban_acp::normalize_acp_v1` + `AppServer` + SQLite +
//! `InvariantOracle`:
//! - Claude Code (`claude-agent-acp`): `_meta.claudeCode.parentToolUseId` depth-1/depth-2 nesting,
//!   mid-child permission (`acp.subagent.permission_mid_child`), `agent_id` resume aliasing, and
//!   experimental Agent Teams (`TeamCreate`, `TeammateTool`, `TaskCreate`, `SendMessage`,
//!   `TaskUpdate`, `TeamDelete`).
//! - Orphan-child-first (`acp.subagent.orphan_child_first`) and duplicate/out-of-order
//!   (`acp.subagent.duplicate_and_out_of_order`) resilience.
//! - OpenCode (`opencode acp`): `task` + `sessionID` binding with `SubagentVisibilityTier::Coarse`.
//! - Gemini CLI (`gemini --acp`): `Codebase Investigator` (`kind == "subagent"`) with
//!   `SubagentVisibilityTier::Coarse` and `has_transcript == false`.
//! - `pi` (`pi-acp`) strict negative-gating: normal MCP `"task"` / `"agent"` tools produce
//!   0 `agent_runs`, 0 `swarm_groups`, 0 `ChatContentPart::Subagent`, and stay `ToolCall`.

use anyhow::{Context, Result, ensure};
use canban_bots::{
    AgentRunOrigin, AgentRunRecord, AgentRunStatus, ChatContentPart, ChatMessage,
    ChatMessageStatus, ChildTranscriptItem, MAIN_BOT_ID, MAIN_THREAD_ID, PendingAction,
    PendingActionStatus, SourceTrust, SubagentVisibilityTier, SwarmBoardMessageRecord,
    SwarmGroupRecord, SwarmStatus,
};
use canban_types::{FailpointAction, GLOBAL_PROJECT_ID, unqualified_entity_id};
use serde_json::{Value, json};

use crate::{
    acp_fake::{
        FP_ACP_SUBAGENT_DUPLICATE_AND_OUT_OF_ORDER, FP_ACP_SUBAGENT_ORPHAN_CHILD_FIRST,
        FP_ACP_SUBAGENT_PERMISSION_MID_CHILD, SimAcpPermissionSpec, SimAcpScriptedTurn,
        claude_mid_child_permission_spec, claude_nested_subagent_turn, claude_resume_subagent_turn,
        claude_teams_turn, gemini_coarse_subagent_turn, opencode_task_turn,
        pi_normal_task_tool_turn,
    },
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorld, SimWorldConfig, run_with_world},
};

const REMOTE_HOST: &str = "remote-a";

fn remote_call(world: &mut SimWorld, method: &str, mut params: Value) -> Result<Value> {
    if let Some(obj) = params.as_object_mut() {
        obj.entry("host_id".to_owned())
            .or_insert_with(|| Value::String(REMOTE_HOST.to_owned()));
    }
    world.client_call(method, params, None)
}

fn wait_remote_connected(world: &mut SimWorld) -> Result<()> {
    world.wait_until(15_000, |w| {
        Ok(w.client_host_summaries()
            .iter()
            .any(|s| s.id == REMOTE_HOST && s.is_connected()))
    })
}

fn wait_for_completed_message(
    world: &mut SimWorld,
    thread_id: &str,
    msg_id: &str,
) -> Result<ChatMessage> {
    let raw_tid = unqualified_entity_id(thread_id).to_owned();
    let raw_mid = unqualified_entity_id(msg_id).to_owned();
    world.wait_until(12_000, |w| {
        // [B-ORACLE] poll remote server DB for message completion before fetching via client RPC
        let srv = w.server(REMOTE_HOST).unwrap();
        let list = srv.call(
            "chat.messages.list",
            json!({ "thread_id": raw_tid, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        if let Some(m) = msgs.into_iter().find(|m| m.id == raw_mid) {
            if m.status == ChatMessageStatus::Completed {
                return Ok(true);
            }
            if m.status != ChatMessageStatus::Streaming {
                anyhow::bail!(
                    "message '{raw_mid}' in thread '{raw_tid}' ended in unexpected status {:?}: {:?}",
                    m.status,
                    m.parts
                );
            }
        }
        Ok(false)
    })?;
    let net_list = remote_call(
        world,
        "chat.messages.list",
        json!({ "thread_id": thread_id, "limit": 50 }),
    )?;
    let net_msgs: Vec<ChatMessage> = serde_json::from_value(net_list["messages"].clone())?;
    net_msgs
        .into_iter()
        .find(|m| {
            unqualified_entity_id(&m.id) == raw_mid && m.status == ChatMessageStatus::Completed
        })
        .with_context(|| format!("completed message '{msg_id}' missing over network"))
}

fn create_conv_thread(
    world: &mut SimWorld,
    title: &str,
    acp_agent: Option<&str>,
) -> Result<String> {
    let mut params = json!({
        "scope_id": GLOBAL_PROJECT_ID,
        "title": title,
    });
    if let Some(agent) = acp_agent {
        params["acp_agent"] = json!(agent);
    }
    let res = remote_call(world, "chat.thread.create", params)?;
    let tid = res["thread"]["id"]
        .as_str()
        .context("chat.thread.create missing thread.id")?
        .to_owned();
    Ok(tid)
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "acp_subagent_protocols");
    cfg.remote_hosts = vec![REMOTE_HOST.into()];
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        wait_remote_connected(world)?;
        // [B-SETUP] attach scripted ACP transport on remote-a
        let acp = world
            .acp(REMOTE_HOST)
            .context("remote-a SimAcpTransport missing")?;

        // =====================================================================
        // 1. Claude Code: nested depth-1 + depth-2 subagent + mid-child permission
        //    (`acp.subagent.permission_mid_child`) + `agent_id` resume aliasing
        // =====================================================================
        let claude_thread = create_conv_thread(world, "Claude ACP Subagents", Some("agy"))?;
        let raw_claude_thread = unqualified_entity_id(&claude_thread).to_owned();
        let agent_alias = format!("claude-agent-alias-{seed}");

        // [B-SETUP] arm mid-child permission failpoint on remote-a
        world.failpoints(REMOTE_HOST).arm(
            FP_ACP_SUBAGENT_PERMISSION_MID_CHILD,
            FailpointAction::FailOnce("inject mid-child Claude permission prompt".into()),
        );
        acp.enqueue_turn(claude_nested_subagent_turn(
            &format!("main-{seed}"),
            &agent_alias,
            false,
        ));

        let send_claude = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": claude_thread,
                "client_request_key": format!("claude-nested-{seed}"),
                "text": "Audit ACP normalization with nested subagent",
            }),
        )?;
        let claude_msg_id = send_claude["assistant_message_id"]
            .as_str()
            .context("missing assistant_message_id for Claude nested turn")?
            .to_owned();
        let raw_claude_msg_id = unqualified_entity_id(&claude_msg_id).to_owned();

        // Wait until the mid-child permission prompt pauses the subagent in `WaitingPermission`.
        let mut open_action_id = String::new();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for active_orchestration badge + open permission
            let srv = w.server(REMOTE_HOST).unwrap();
            let snap = srv.snapshot()?;
            let badge_ok = snap.chat_threads.iter().any(|t| {
                t.id == raw_claude_thread
                    && t.active_orchestration
                        .as_ref()
                        .is_some_and(|b| b.waiting_permission_count == 1)
            });
            if badge_ok
                && let Some(act) = snap.pending_actions.iter().find(|a| {
                    a.thread_id == raw_claude_thread && a.kind == "permission" && a.status.is_open()
                })
            {
                open_action_id = act.id.clone();
                return Ok(true);
            }
            Ok(false)
        })?;

        // Verify the correlated `AgentRun` is in `WaitingPermission` with `pending_action_id` linked.
        let paused_runs_val = remote_call(
            world,
            "agent.runs.list",
            json!({ "thread_id": claude_thread, "include_nested": true }),
        )?;
        let paused_runs: Vec<AgentRunRecord> =
            serde_json::from_value(paused_runs_val["runs"].clone())?;
        let waiting_run = paused_runs
            .iter()
            .find(|r| r.status == AgentRunStatus::WaitingPermission)
            .context("expected an AgentRun in WaitingPermission while mid-child prompt is open")?;
        ensure!(
            waiting_run
                .pending_action_id
                .as_deref()
                .map(unqualified_entity_id)
                == Some(open_action_id.as_str()),
            "expected pending_action_id={open_action_id}, got {:?}",
            waiting_run.pending_action_id
        );
        oracle.check_step_invariants(world)?;

        // Approve the mid-child permission via `action.resolve` and verify clean clearing.
        remote_call(
            world,
            "action.resolve",
            json!({
                "action_id": open_action_id,
                "resolution_request_key": format!("resolve-claude-perm-{seed}"),
                "decision": "approve",
                "option_id": "allow_once",
            }),
        )?;

        let claude_msg = wait_for_completed_message(world, &claude_thread, &claude_msg_id)?;
        world.failpoints(REMOTE_HOST).clear();

        // Check `active_orchestration.waiting_permission_count == 0` after resolution & completion.
        // [B-ORACLE] verify server snapshot cleared waiting_permission_count
        let post_snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
        let claude_summary = post_snap
            .chat_threads
            .iter()
            .find(|t| t.id == raw_claude_thread)
            .context("claude_thread missing from snapshot")?;
        let waiting_after = claude_summary
            .active_orchestration
            .as_ref()
            .map_or(0, |b| b.waiting_permission_count);
        ensure!(
            waiting_after == 0,
            "expected waiting_permission_count == 0 after resolve/complete, got {waiting_after}"
        );

        // Inline message projection must stay flat at `depth == 1` with `nested_run_count == 1`.
        let inline_subagents: Vec<_> = claude_msg
            .parts
            .iter()
            .filter(|p| matches!(p, ChatContentPart::Subagent { .. }))
            .collect();
        ensure!(
            inline_subagents.len() == 1,
            "expected exactly 1 flat depth-1 inline Subagent part, got {}: {:?}",
            inline_subagents.len(),
            inline_subagents
        );
        if let ChatContentPart::Subagent {
            depth,
            nested_run_count,
            pending_action_id,
            role,
            model,
            child_session_id,
            status,
            ..
        } = inline_subagents[0]
        {
            ensure!(
                *depth == 1,
                "expected inline subagent depth == 1, got {depth}"
            );
            ensure!(
                *nested_run_count == 1,
                "expected nested_run_count == 1 for depth-2 child, got {nested_run_count}"
            );
            ensure!(
                pending_action_id.is_none(),
                "expected pending_action_id cleared, got {pending_action_id:?}"
            );
            ensure!(
                role == "Explore" && model.as_deref() == Some("claude-sonnet-4-5"),
                "unexpected Claude role/model: role={role} model={model:?}"
            );
            ensure!(
                child_session_id.as_deref() == Some(agent_alias.as_str()),
                "expected child_session_id={agent_alias}, got {child_session_id:?}"
            );
            ensure!(
                status == "completed",
                "expected completed inline status, got {status}"
            );
        }

        // `agent.runs.list(include_nested: false)` returns depth-1 only; `true` returns full tree.
        let top_only: Vec<AgentRunRecord> = serde_json::from_value(
            remote_call(
                world,
                "agent.runs.list",
                json!({ "thread_id": claude_thread, "include_nested": false }),
            )?["runs"]
                .clone(),
        )?;
        let all_runs: Vec<AgentRunRecord> = serde_json::from_value(
            remote_call(
                world,
                "agent.runs.list",
                json!({ "thread_id": claude_thread, "include_nested": true }),
            )?["runs"]
                .clone(),
        )?;
        ensure!(
            top_only.len() == 1 && top_only[0].depth == 1,
            "expected 1 top-level run, got {top_only:?}"
        );
        ensure!(
            all_runs.len() == 2,
            "expected 2 total runs (depth 1 + depth 2), got {all_runs:?}"
        );
        let depth1_run = all_runs
            .iter()
            .find(|r| r.depth == 1)
            .context("depth-1 run missing")?;
        let depth2_run = all_runs
            .iter()
            .find(|r| r.depth == 2)
            .context("depth-2 run missing")?;
        ensure!(
            depth2_run
                .parent_run_id
                .as_deref()
                .map(unqualified_entity_id)
                == Some(unqualified_entity_id(&depth1_run.id)),
            "depth-2 parent_run_id {:?} != depth-1 id {}",
            depth2_run.parent_run_id,
            depth1_run.id
        );
        ensure!(
            depth1_run.step_count == 1 && depth2_run.step_count == 1,
            "expected 1 step each on depth-1 ({}) and depth-2 ({})",
            depth1_run.step_count,
            depth2_run.step_count
        );
        let canonical_run_id = depth1_run.id.clone();
        let raw_canonical_run_id = unqualified_entity_id(&canonical_run_id).to_owned();

        world.hit("acp_proto.claude_nested_depth2_verified");
        world.hit("acp_proto.claude_mid_child_permission_verified");
        oracle.check_step_invariants(world)?;

        // =====================================================================
        // 2. Claude Code `agent_id` resume aliasing with orphan-child-first
        //    provisional merge + Turn-2 mid-child permission + terminal-first resume
        // =====================================================================
        let mut resume_turn = claude_resume_subagent_turn(&format!("resume-{seed}"), &agent_alias);
        let resume_call_id = format!("toolu_claude_resume_resume-{seed}");
        // Reorder child step `Bash` BEFORE the `Agent { resume }` spawn so Turn 2 exercises
        // `merge_provisional_run_into_canonical` AND a mid-child permission in Turn 2!
        resume_turn.updates.swap(0, 1);
        resume_turn.permission_request = Some(claude_mid_child_permission_spec(&resume_call_id));
        acp.enqueue_turn(resume_turn);
        let send_resume = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": claude_thread,
                "client_request_key": format!("claude-resume-{seed}"),
                "text": "Resume subagent to check edge cases",
            }),
        )?;
        let resume_msg_id = send_resume["assistant_message_id"]
            .as_str()
            .context("missing assistant_message_id for Claude resume turn")?
            .to_owned();
        let raw_resume_msg_id = unqualified_entity_id(&resume_msg_id).to_owned();

        // Wait for Turn-2 mid-child permission on the resumed canonical run.
        let mut resume_action_id = String::new();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for Turn-2 permission action
            let srv = w.server(REMOTE_HOST).unwrap();
            let snap = srv.snapshot()?;
            if let Some(act) = snap.pending_actions.iter().find(|a| {
                a.thread_id == raw_claude_thread
                    && a.kind == "permission"
                    && a.status.is_open()
                    && a.message_id.as_deref() == Some(raw_resume_msg_id.as_str())
            }) {
                resume_action_id = act.id.clone();
                return Ok(true);
            }
            Ok(false)
        })?;

        // Resolve Turn-2 permission and verify Turn-2 message clears `pending_action_id`
        // while Turn-1's historical card remains untouched (`status == "completed"`).
        remote_call(
            world,
            "action.resolve",
            json!({
                "action_id": resume_action_id,
                "resolution_request_key": format!("resolve-claude-resume-perm-{seed}"),
                "decision": "approve",
                "option_id": "allow_once",
            }),
        )?;

        let resume_msg = wait_for_completed_message(world, &claude_thread, &resume_msg_id)?;
        ensure!(
            resume_msg.parts.iter().any(|p| matches!(
                p,
                ChatContentPart::Subagent {
                    status,
                    pending_action_id: None,
                    ..
                } if status == "completed"
            )),
            "expected Turn-2 resumed inline Subagent completed with cleared pending_action_id: {:?}",
            resume_msg.parts
        );

        let msgs_after_resume: Vec<ChatMessage> = serde_json::from_value(
            remote_call(
                world,
                "chat.messages.list",
                json!({ "thread_id": claude_thread, "limit": 20 }),
            )?["messages"]
                .clone(),
        )?;
        let turn1_historical = msgs_after_resume
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_claude_msg_id)
            .context("Turn-1 message missing after Turn-2 resume")?;
        ensure!(
            turn1_historical.parts.iter().any(|p| matches!(
                p,
                ChatContentPart::Subagent {
                    status,
                    pending_action_id: None,
                    ..
                } if status == "completed"
            )),
            "Turn-1 historical card must stay untouched 'completed' after Turn-2 resume/resolve: {:?}",
            turn1_historical.parts
        );

        let post_resume_runs: Vec<AgentRunRecord> = serde_json::from_value(
            remote_call(
                world,
                "agent.runs.list",
                json!({ "thread_id": claude_thread, "include_nested": true }),
            )?["runs"]
                .clone(),
        )?;
        ensure!(
            post_resume_runs.len() == 2,
            "resumed agent_id must NOT duplicate AgentRun; expected 2 runs, got {}",
            post_resume_runs.len()
        );
        let resumed_canon = post_resume_runs
            .iter()
            .find(|r| unqualified_entity_id(&r.id) == raw_canonical_run_id)
            .context("canonical run missing after resume")?;
        ensure!(
            resumed_canon.generation == 2
                && unqualified_entity_id(&resumed_canon.message_id) == raw_resume_msg_id
                && resumed_canon.status == AgentRunStatus::Completed
                && resumed_canon.pending_action_id.is_none()
                && resumed_canon.step_count == 2,
            "expected canonical run updated to gen=2 on Turn 2 with step_count=2, got {resumed_canon:?}"
        );

        let transcript_val = remote_call(
            world,
            "agent.run.transcript",
            json!({ "thread_id": claude_thread, "run_id": canonical_run_id, "limit": 20 }),
        )?;
        let transcript_items: Vec<ChildTranscriptItem> =
            serde_json::from_value(transcript_val["items"].clone())?;
        ensure!(
            transcript_items.len() == 2
                && transcript_items
                    .iter()
                    .any(|it| it.name.as_deref() == Some("Read"))
                && transcript_items
                    .iter()
                    .any(|it| it.name.as_deref() == Some("Bash")),
            "expected canonical transcript to contain Read + Bash, got {transcript_items:?}"
        );

        // Turn 3: single-shot terminal-first resume (`status: "completed"` directly) must bump
        // generation to 3 and rebind to Turn 3 without duplicating.
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": format!("toolu_claude_resume_oneshot_{seed}"),
                    "title": "Agent",
                    "kind": "other",
                    "status": "completed",
                    "rawInput": {
                        "resume": agent_alias,
                        "description": "One-shot terminal resume check",
                    },
                    "rawOutput": { "summary": "Terminal-first resume succeeded" },
                    "_meta": { "claudeCode": { "toolName": "Agent", "agentId": agent_alias } }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "One-shot resume complete." }
                }),
            ],
            ..SimAcpScriptedTurn::default()
        });
        let send_resume3 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": claude_thread,
                "client_request_key": format!("claude-resume-oneshot-{seed}"),
                "text": "One-shot terminal resume",
            }),
        )?;
        let resume3_msg_id = send_resume3["assistant_message_id"]
            .as_str()
            .context("missing assistant_message_id for Turn-3 resume")?
            .to_owned();
        let raw_resume3_msg_id = unqualified_entity_id(&resume3_msg_id).to_owned();
        let _resume3_msg = wait_for_completed_message(world, &claude_thread, &resume3_msg_id)?;
        let post_resume3_runs: Vec<AgentRunRecord> = serde_json::from_value(
            remote_call(
                world,
                "agent.runs.list",
                json!({ "thread_id": claude_thread, "include_nested": true }),
            )?["runs"]
                .clone(),
        )?;
        let resumed3 = post_resume3_runs
            .iter()
            .find(|r| unqualified_entity_id(&r.id) == raw_canonical_run_id)
            .context("canonical run missing after Turn-3 one-shot resume")?;
        ensure!(
            post_resume3_runs.len() == 2
                && resumed3.generation == 3
                && unqualified_entity_id(&resumed3.message_id) == raw_resume3_msg_id
                && resumed3.summary.as_deref() == Some("Terminal-first resume succeeded"),
            "terminal-first resume failed: {resumed3:?}"
        );

        world.hit("acp_proto.claude_agent_id_resume_verified");
        oracle.check_step_invariants(world)?;

        // =====================================================================
        // 3. Claude Code Experimental Agent Teams (`TeamCreate`, `TeammateTool`,
        //    `TaskCreate`, `SendMessage`, `TaskUpdate`, `TeamDelete`)
        // =====================================================================
        let teams_thread = create_conv_thread(world, "Claude Agent Teams", Some("agy"))?;
        acp.enqueue_turn(claude_teams_turn(&format!("team-{seed}")));
        let send_teams = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": teams_thread,
                "client_request_key": format!("claude-teams-{seed}"),
                "text": "Coordinate security review team",
            }),
        )?;
        let teams_msg_id = send_teams["assistant_message_id"]
            .as_str()
            .context("missing assistant_message_id for Claude Teams turn")?
            .to_owned();
        let teams_msg = wait_for_completed_message(world, &teams_thread, &teams_msg_id)?;

        let swarm_id = teams_msg
            .parts
            .iter()
            .find_map(|p| match p {
                ChatContentPart::SwarmAnchor {
                    swarm_id,
                    status,
                    roster,
                    board_message_count,
                    plan_progress,
                    ..
                } => Some((
                    swarm_id.clone(),
                    status.clone(),
                    roster.clone(),
                    *board_message_count,
                    *plan_progress,
                )),
                _ => None,
            })
            .context("expected SwarmAnchor part for Claude Agent Teams")?;
        ensure!(
            swarm_id.1 == "completed",
            "expected completed SwarmAnchor status, got {}",
            swarm_id.1
        );
        ensure!(
            swarm_id.2.iter().any(|w| w.name == "auditor"),
            "expected 'auditor' teammate in SwarmAnchor roster: {:?}",
            swarm_id.2
        );
        ensure!(
            swarm_id.3 == 1,
            "expected 1 board message from SendMessage, got {}",
            swarm_id.3
        );
        ensure!(
            swarm_id.4.is_some_and(|p| p.done == 1 && p.total == 1),
            "expected plan_progress 1/1 after TaskCreate + TaskUpdate, got {:?}",
            swarm_id.4
        );

        let swarm_get = remote_call(
            world,
            "swarm.get",
            json!({ "thread_id": teams_thread, "swarm_id": swarm_id.0 }),
        )?;
        let swarm_rec: SwarmGroupRecord = serde_json::from_value(swarm_get["swarm"].clone())?;
        ensure!(
            swarm_rec.status == SwarmStatus::Completed && swarm_rec.plan_steps.len() == 1,
            "unexpected swarm.get record: {swarm_rec:?}"
        );
        let board_res = remote_call(
            world,
            "swarm.board.list",
            json!({ "thread_id": teams_thread, "swarm_id": swarm_id.0, "limit": 20 }),
        )?;
        let board_msgs: Vec<SwarmBoardMessageRecord> =
            serde_json::from_value(board_res["messages"].clone())?;
        ensure!(
            board_msgs.len() == 1 && board_msgs[0].mentions.iter().any(|m| m == "auditor"),
            "unexpected swarm.board.list messages: {board_msgs:?}"
        );
        world.hit("acp_proto.claude_teams_verified");
        oracle.check_step_invariants(world)?;

        // =====================================================================
        // 4. Orphan-Child-First + Duplicate/Out-of-Order Resilience Failpoints
        // =====================================================================
        let fault_thread = create_conv_thread(world, "Orphan & Duplicate Resilience", Some("agy"))?;
        // [B-SETUP] arm orphan-child and duplicate/out-of-order failpoints on remote-a
        world.failpoints(REMOTE_HOST).arm(
            FP_ACP_SUBAGENT_ORPHAN_CHILD_FIRST,
            FailpointAction::FailOnce("deliver child step before parent spawn".into()),
        );
        world.failpoints(REMOTE_HOST).arm(
            FP_ACP_SUBAGENT_DUPLICATE_AND_OUT_OF_ORDER,
            FailpointAction::FailOnce(
                "duplicate completions and replay stale running frames".into(),
            ),
        );
        acp.enqueue_turn(claude_nested_subagent_turn(
            &format!("fault-{seed}"),
            &format!("claude-fault-agent-{seed}"),
            false,
        ));
        let send_fault = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": fault_thread,
                "client_request_key": format!("claude-fault-{seed}"),
                "text": "Exercise orphan-child-first and duplicate/out-of-order frames",
            }),
        )?;
        let fault_msg_id = send_fault["assistant_message_id"]
            .as_str()
            .context("missing assistant_message_id for fault turn")?
            .to_owned();
        let _fault_msg = wait_for_completed_message(world, &fault_thread, &fault_msg_id)?;
        world.failpoints(REMOTE_HOST).clear();

        let fault_runs: Vec<AgentRunRecord> = serde_json::from_value(
            remote_call(
                world,
                "agent.runs.list",
                json!({ "thread_id": fault_thread, "include_nested": true }),
            )?["runs"]
                .clone(),
        )?;
        ensure!(
            fault_runs.len() == 2,
            "orphan-child-first + duplicates must converge to 2 runs, got {fault_runs:?}"
        );
        let fault_d1 = fault_runs
            .iter()
            .find(|r| r.depth == 1)
            .context("fault depth-1 run missing")?;
        ensure!(
            !fault_d1.provisional
                && fault_d1.role == "Explore"
                && fault_d1.model.as_deref() == Some("claude-sonnet-4-5")
                && fault_d1.status == AgentRunStatus::Completed
                && fault_d1.generation == 1
                && fault_d1.step_count == 1,
            "orphan-child-first/duplicate convergence failed on depth-1 run: {fault_d1:?}"
        );
        let fault_items_val = remote_call(
            world,
            "agent.run.transcript",
            json!({ "thread_id": fault_thread, "run_id": fault_d1.id, "limit": 20 }),
        )?;
        let fault_items: Vec<ChildTranscriptItem> =
            serde_json::from_value(fault_items_val["items"].clone())?;
        ensure!(
            fault_items.len() == 1 && fault_items[0].status.as_deref() == Some("completed"),
            "duplicate/out-of-order replay must not duplicate or regress step status: {fault_items:?}"
        );
        world.hit("acp_proto.orphan_child_first_verified");
        world.hit("acp_proto.duplicate_out_of_order_verified");
        oracle.check_step_invariants(world)?;

        // =====================================================================
        // 5. OpenCode (`opencode acp`): `task` + `sessionID` -> `Coarse` tier
        // =====================================================================
        let opencode_thread = create_conv_thread(world, "OpenCode ACP Task", Some("agy"))?;
        let oc_child_sid = format!("ses_opencode_{seed}");
        acp.enqueue_turn(opencode_task_turn(&format!("oc-{seed}"), &oc_child_sid));
        let send_oc = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": opencode_thread,
                "client_request_key": format!("opencode-task-{seed}"),
                "text": "Run OpenCode task subagent",
            }),
        )?;
        let oc_msg_id = send_oc["assistant_message_id"]
            .as_str()
            .context("missing assistant_message_id for OpenCode turn")?
            .to_owned();
        let _oc_msg = wait_for_completed_message(world, &opencode_thread, &oc_msg_id)?;

        let oc_runs: Vec<AgentRunRecord> = serde_json::from_value(
            remote_call(
                world,
                "agent.runs.list",
                json!({ "thread_id": opencode_thread, "include_nested": true }),
            )?["runs"]
                .clone(),
        )?;
        ensure!(
            oc_runs.len() == 1
                && oc_runs[0].provider_session_id.as_deref() == Some(oc_child_sid.as_str())
                && oc_runs[0].visibility_tier == SubagentVisibilityTier::Coarse
                && oc_runs[0].status == AgentRunStatus::Completed,
            "OpenCode task run must bind child_session_id and stay Coarse when child events absent: {oc_runs:?}"
        );
        world.hit("acp_proto.opencode_task_coarse_verified");
        oracle.check_step_invariants(world)?;

        // =====================================================================
        // 6. Gemini CLI (`gemini --acp`): `Codebase Investigator` -> `Coarse`,
        //    `has_transcript == false`
        // =====================================================================
        let gemini_thread = create_conv_thread(world, "Gemini CLI Subagent", Some("agy"))?;
        acp.enqueue_turn(gemini_coarse_subagent_turn(&format!("gem-{seed}")));
        let send_gem = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": gemini_thread,
                "client_request_key": format!("gemini-sub-{seed}"),
                "text": "Investigate SQLite migrations with Gemini",
            }),
        )?;
        let gem_msg_id = send_gem["assistant_message_id"]
            .as_str()
            .context("missing assistant_message_id for Gemini turn")?
            .to_owned();
        let gem_msg = wait_for_completed_message(world, &gemini_thread, &gem_msg_id)?;

        let gem_runs: Vec<AgentRunRecord> = serde_json::from_value(
            remote_call(
                world,
                "agent.runs.list",
                json!({ "thread_id": gemini_thread, "include_nested": true }),
            )?["runs"]
                .clone(),
        )?;
        ensure!(
            gem_runs.len() == 1
                && gem_runs[0].role == "Codebase Investigator"
                && gem_runs[0].model.as_deref() == Some("gemini-2.5-pro")
                && gem_runs[0].visibility_tier == SubagentVisibilityTier::Coarse
                && !gem_runs[0].has_transcript
                && gem_runs[0].step_count == 0
                && gem_runs[0].summary.is_some(),
            "Gemini coarse subagent invariant failed: {gem_runs:?}"
        );
        ensure!(
            gem_msg.parts.iter().any(|p| matches!(
                p,
                ChatContentPart::Subagent {
                    role,
                    visibility_tier: SubagentVisibilityTier::Coarse,
                    has_transcript: false,
                    steps,
                    ..
                } if role == "Codebase Investigator" && steps.is_empty()
            )),
            "expected Gemini Coarse inline Subagent without empty tools drawer: {:?}",
            gem_msg.parts
        );
        world.hit("acp_proto.gemini_coarse_subagent_verified");
        oracle.check_step_invariants(world)?;

        // =====================================================================
        // 7. `pi` (`pi-acp`) Strict Negative-Gating:
        //    Normal MCP tool named `"task"` + `"agent"` -> 0 agent_runs,
        //    0 swarm_groups, 0 Subagent parts, kept as standard ToolCall parts!
        // =====================================================================
        let pi_thread = create_conv_thread(world, "Pi Strict Negative Gate", Some("pi"))?;
        let raw_pi_thread = unqualified_entity_id(&pi_thread).to_owned();
        acp.enqueue_turn(pi_normal_task_tool_turn(&format!("pi-{seed}")));
        let send_pi = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": pi_thread,
                "client_request_key": format!("pi-negative-{seed}"),
                "text": "Create a task via normal pi MCP tool",
            }),
        )?;
        let pi_msg_id = send_pi["assistant_message_id"]
            .as_str()
            .context("missing assistant_message_id for Pi turn")?
            .to_owned();
        let pi_msg = wait_for_completed_message(world, &pi_thread, &pi_msg_id)?;

        let pi_runs: Vec<AgentRunRecord> = serde_json::from_value(
            remote_call(
                world,
                "agent.runs.list",
                json!({ "thread_id": pi_thread, "include_nested": true }),
            )?["runs"]
                .clone(),
        )?;
        ensure!(
            pi_runs.is_empty(),
            "PI FALSE POSITIVE: pi thread with normal 'task'/'agent' tools must produce 0 agent_runs, got {pi_runs:?}"
        );
        ensure!(
            !pi_msg.parts.iter().any(|p| matches!(
                p,
                ChatContentPart::Subagent { .. } | ChatContentPart::SwarmAnchor { .. }
            )),
            "PI FALSE POSITIVE: pi message must contain 0 Subagent/SwarmAnchor parts: {:?}",
            pi_msg.parts
        );
        let pi_tool_calls: Vec<&str> = pi_msg
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::ToolCall { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        ensure!(
            pi_tool_calls.contains(&"task")
                && pi_tool_calls.contains(&"agent")
                && pi_tool_calls.contains(&"invoke_subagent")
                && pi_tool_calls.contains(&"TeamCreate")
                && pi_tool_calls.contains(&"SendMessage")
                && pi_tool_calls.contains(&"Codebase Investigator"),
            "expected all pi tools (incl. task/agent/invoke_subagent/TeamCreate/SendMessage/Codebase Investigator) to remain ChatContentPart::ToolCall, got {:?}",
            pi_msg.parts
        );
        // [B-ORACLE] verify pi_thread snapshot summary + SQLite swarm_groups == 0
        let final_snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
        let pi_summary = final_snap
            .chat_threads
            .iter()
            .find(|t| t.id == raw_pi_thread)
            .context("pi_thread missing from snapshot")?;
        ensure!(
            pi_summary.active_orchestration.is_none(),
            "expected pi_thread active_orchestration == None, got {:?}",
            pi_summary.active_orchestration
        );
        // Verify 0 swarm_groups exist for pi_thread in SQLite directly.
        {
            let db_path = world
                .servers
                .get(REMOTE_HOST)
                .context("remote-a handle missing")?
                .home
                .join("canban.sqlite");
            let conn = rusqlite::Connection::open_with_flags(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            let swarm_cnt: i64 = conn.query_row(
                "SELECT COUNT(*) FROM swarm_groups WHERE thread_id = ?1",
                [&raw_pi_thread],
                |r| r.get(0),
            )?;
            ensure!(
                swarm_cnt == 0,
                "PI FALSE POSITIVE: expected 0 swarm_groups on pi_thread, got {swarm_cnt}"
            );
        }
        world.hit("acp_proto.pi_negative_gating_verified");

        // =====================================================================
        // 8. Non-`pi` False-Positive Guard (M1/M2) + Depth-2 Mid-Child Permission
        //    + Inline String Bounds (M3)
        // =====================================================================
        let fp_thread = create_conv_thread(world, "Non-Pi False Positive Guard", Some("agy"))?;
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                // Linear/Jira MCP tool with `rawInput.parent_id` & `rawOutput.parent_id`
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": format!("mcp_linear_{seed}"),
                    "title": "linear_create_issue",
                    "kind": "other",
                    "status": "completed",
                    "rawInput": { "parent_id": "LIN-42", "title": "Track item" },
                    "rawOutput": { "parent_id": "LIN-42", "id": "LIN-99" },
                }),
                // Generic Slack/Email MCP `send_message` without `team_name` or active team
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": format!("mcp_slack_{seed}"),
                    "title": "send_message",
                    "kind": "other",
                    "status": "completed",
                    "rawInput": { "to": "#general", "text": "Deploy done" },
                }),
                // Claude Code single-agent `TaskCreate` (has `_meta.claudeCode`, NO active team)
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": format!("claude_todo_{seed}"),
                    "title": "TaskCreate",
                    "kind": "other",
                    "status": "completed",
                    "rawInput": { "subject": "Personal single-agent todo", "status": "pending" },
                    "_meta": { "claudeCode": { "toolName": "TaskCreate" } },
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "All ordinary MCP/todo tools ran cleanly." }
                }),
            ],
            ..SimAcpScriptedTurn::default()
        });
        let send_fp = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": fp_thread,
                "client_request_key": format!("non-pi-fp-guard-{seed}"),
                "text": "Run ordinary MCP and single-agent todo tools",
            }),
        )?;
        let fp_msg_id = send_fp["assistant_message_id"]
            .as_str()
            .context("missing assistant_message_id for false-positive guard turn")?
            .to_owned();
        let fp_msg = wait_for_completed_message(world, &fp_thread, &fp_msg_id)?;
        let fp_runs: Vec<AgentRunRecord> = serde_json::from_value(
            remote_call(
                world,
                "agent.runs.list",
                json!({ "thread_id": fp_thread, "include_nested": true }),
            )?["runs"]
                .clone(),
        )?;
        ensure!(
            fp_runs.is_empty(),
            "FALSE POSITIVE: ordinary MCP/todo tools fabricated agent_runs: {fp_runs:?}"
        );
        ensure!(
            !fp_msg.parts.iter().any(|p| matches!(
                p,
                ChatContentPart::Subagent { .. } | ChatContentPart::SwarmAnchor { .. }
            )),
            "FALSE POSITIVE: ordinary MCP/todo tools fabricated Subagent/SwarmAnchor: {:?}",
            fp_msg.parts
        );
        let fp_tools: Vec<&str> = fp_msg
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::ToolCall { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        ensure!(
            fp_tools.contains(&"linear_create_issue")
                && fp_tools.contains(&"send_message")
                && fp_tools.contains(&"TaskCreate"),
            "expected all 3 tools to stay ToolCall, got {fp_tools:?}"
        );
        world.hit("acp_proto.non_pi_false_positive_guard_verified");

        // Depth-2 child permission surfacing on depth-1 inline card + oversized inline bounds (M3).
        let d2_thread = create_conv_thread(world, "Depth-2 Perm & Bounds", Some("agy"))?;
        let raw_d2_thread = unqualified_entity_id(&d2_thread).to_owned();
        let d2_p1 = format!("toolu_d2_p1_{seed}");
        let d2_p2 = format!("toolu_d2_p2_{seed}");
        let d2_step = format!("toolu_d2_step_{seed}");
        let huge_task = "T".repeat(600);
        let huge_summary = "S".repeat(900);
        let huge_detail = "D".repeat(500);
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": d2_p1,
                    "title": "Agent",
                    "kind": "other",
                    "status": "running",
                    "rawInput": {
                        "subagent_type": "architect",
                        "description": huge_task,
                    },
                    "_meta": { "claudeCode": { "toolName": "Agent" } }
                }),
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": d2_step,
                    "title": "Bash",
                    "kind": "execute",
                    "status": "completed",
                    "rawInput": { "command": huge_detail },
                    "_meta": { "claudeCode": { "parentToolUseId": d2_p1, "toolName": "Bash" } }
                }),
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": d2_p2,
                    "title": "Task",
                    "kind": "other",
                    "status": "running",
                    "rawInput": { "subagent_type": "nested-verifier", "description": "Check depth-2" },
                    "_meta": { "claudeCode": { "parentToolUseId": d2_p1, "toolName": "Task" } }
                }),
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": d2_p2,
                    "status": "completed",
                    "rawOutput": { "summary": "Depth-2 ok" },
                    "_meta": { "claudeCode": { "parentToolUseId": d2_p1, "toolName": "Task" } }
                }),
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": d2_p1,
                    "status": "completed",
                    "rawOutput": { "summary": huge_summary },
                    "_meta": { "claudeCode": { "toolName": "Agent" } }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Depth-2 permission & bounds complete." }
                }),
            ],
            permission_request: Some(claude_mid_child_permission_spec(&d2_p2)),
            ..SimAcpScriptedTurn::default()
        });
        let send_d2 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": d2_thread,
                "client_request_key": format!("depth2-perm-bounds-{seed}"),
                "text": "Exercise depth-2 child permission and inline string bounds",
            }),
        )?;
        let d2_msg_id = send_d2["assistant_message_id"]
            .as_str()
            .context("missing assistant_message_id for depth-2 perm turn")?
            .to_owned();
        let raw_d2_msg_id = unqualified_entity_id(&d2_msg_id).to_owned();
        let mut d2_act_id = String::new();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for surfaced depth-2 permission on depth-1 card
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": raw_d2_thread, "limit": 20 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            if let Some(m) = msgs.iter().find(|m| m.id == raw_d2_msg_id)
                && let Some(act_id) = m.parts.iter().find_map(|p| match p {
                    ChatContentPart::Subagent {
                        depth: 1,
                        status,
                        pending_action_id: Some(aid),
                        ..
                    } if status == "waiting_permission" => Some(aid.clone()),
                    _ => None,
                })
            {
                d2_act_id = act_id;
                return Ok(true);
            }
            Ok(false)
        })?;
        remote_call(
            world,
            "action.resolve",
            json!({
                "action_id": d2_act_id,
                "resolution_request_key": format!("resolve-d2-perm-{seed}"),
                "decision": "approve",
                "option_id": "allow_once",
            }),
        )?;
        let d2_msg = wait_for_completed_message(world, &d2_thread, &d2_msg_id)?;
        let d2_part = d2_msg
            .parts
            .iter()
            .find(|p| matches!(p, ChatContentPart::Subagent { .. }))
            .context("missing depth-1 Subagent part on d2_msg")?;
        if let ChatContentPart::Subagent {
            task,
            summary,
            steps,
            pending_action_id,
            status,
            ..
        } = d2_part
        {
            ensure!(
                status == "completed" && pending_action_id.is_none(),
                "depth-2 permission did not clear cleanly on depth-1 inline card: status={status} pending={pending_action_id:?}"
            );
            ensure!(
                task.chars().count() <= 256,
                "inline task exceeded 256 chars: {}",
                task.chars().count()
            );
            ensure!(
                summary.as_deref().is_some_and(|s| s.chars().count() <= 512),
                "inline summary exceeded 512 chars: {:?}",
                summary.as_ref().map(|s| s.chars().count())
            );
            ensure!(
                steps.iter().all(|st| st
                    .detail
                    .as_deref()
                    .is_none_or(|d| d.chars().count() <= 256)),
                "inline step detail exceeded 256 chars: {steps:?}"
            );
        }
        world.hit("acp_proto.depth2_permission_and_inline_bounds_verified");

        // =====================================================================
        // 9. Async `BotDelegation` Surviving Caller Turn `Idle` (B1)
        // =====================================================================
        let helper_bot_res = remote_call(
            world,
            "bot.create",
            json!({
                "name": format!("Delegate Helper {seed}"),
                "acp_agent": "agy",
                "permission_mode": "auto",
            }),
        )?;
        let helper_bot_id = helper_bot_res["bot"]["id"]
            .as_str()
            .context("bot.create missing bot.id")?
            .to_owned();
        let raw_helper_bot_id = unqualified_entity_id(&helper_bot_id).to_owned();
        let helper_bot_slug = helper_bot_res["bot"]["slug"]
            .as_str()
            .unwrap_or("delegate-helper")
            .to_owned();
        let caller_thread = MAIN_THREAD_ID.to_owned();
        // Caller turn on `MAIN_THREAD_ID` (owned by `MAIN_BOT_ID`) pauses on a permission so we
        // can resolve a `bot_route` action -> `deliver_routed_bot_message` while the caller
        // assistant message is Streaming, then let caller complete to `Idle` while the helper bot
        // is still paused on its own permission!
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Delegating work to helper bot." }
            })],
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Helper bot completed delegated task." }
            })],
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });
        let send_caller = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": caller_thread,
                "client_request_key": format!("caller-del-{seed}"),
                "text": "Delegate audit to helper bot",
            }),
        )?;
        let caller_msg_id = send_caller["assistant_message_id"]
            .as_str()
            .context("missing caller assistant_message_id")?
            .to_owned();
        let raw_caller_msg_id = unqualified_entity_id(&caller_msg_id).to_owned();
        let mut caller_perm_id = String::new();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for caller permission action
            let srv = w.server(REMOTE_HOST).unwrap();
            let snap = srv.snapshot()?;
            if let Some(act) = snap.pending_actions.iter().find(|a| {
                a.thread_id == caller_thread && a.kind == "permission" && a.status.is_open()
            }) {
                caller_perm_id = act.id.clone();
                return Ok(true);
            }
            Ok(false)
        })?;
        // Trigger `deliver_routed_bot_message` through real `action.resolve("bot_route")` while
        // `MAIN_BOT_ID`'s caller turn is actively Streaming.
        let route_action_id = format!("act-bot-route-{seed}");
        {
            // [B-SETUP] seed pending bot_route action in remote-a SQLite
            let now_ms = world.server(REMOTE_HOST).unwrap().now_ms();
            let mut store = canban_storage::Store::open(&world.servers[REMOTE_HOST].home)?;
            let route_action = PendingAction {
                id: route_action_id.clone(),
                host_id: "local".into(),
                kind: "bot_route".into(),
                status: PendingActionStatus::Open,
                thread_id: caller_thread.clone(),
                message_id: Some(raw_caller_msg_id.clone()),
                bot_id: Some(MAIN_BOT_ID.to_owned()),
                scope_id: None,
                resource_ref: None,
                acp_session_id: None,
                source_trust: SourceTrust::TrustedOwner,
                title: format!("Approve routing to @{helper_bot_slug}"),
                payload: json!({
                    "target_bot_id": raw_helper_bot_id,
                    "target_slug": helper_bot_slug,
                    "message": "Run async background audit",
                    "propagated_trust": SourceTrust::TrustedOwner,
                }),
                expires_at: None,
                created_at: now_ms,
                resolved_at: None,
                resolved_by: None,
                resolution_request_key: None,
                resolution: None,
                host_offline: false,
            };
            store.write_topic("chat", |db| db.save_pending_action(&route_action))?;
        }
        remote_call(
            world,
            "action.resolve",
            json!({
                "action_id": route_action_id,
                "resolution_request_key": format!("resolve-route-del-{seed}"),
                "decision": "approve",
            }),
        )?;
        // Wait for helper bot turn to pause on its own permission before letting caller complete.
        let mut helper_perm_id = String::new();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for helper permission action
            let srv = w.server(REMOTE_HOST).unwrap();
            let snap = srv.snapshot()?;
            if let Some(act) = snap.pending_actions.iter().find(|a| {
                a.thread_id != caller_thread && a.kind == "permission" && a.status.is_open()
            }) {
                helper_perm_id = act.id.clone();
                return Ok(true);
            }
            Ok(false)
        })?;
        // Finish caller turn -> caller ACP session becomes `Idle`!
        remote_call(
            world,
            "action.resolve",
            json!({
                "action_id": caller_perm_id,
                "resolution_request_key": format!("resolve-caller-del-{seed}"),
                "decision": "approve",
                "option_id": "allow_once",
            }),
        )?;
        let caller_msg_while_idle =
            wait_for_completed_message(world, &caller_thread, &caller_msg_id)?;

        // CRITICAL (B1): Caller session is now `Idle`, yet BOTH the async `BotDelegation` run AND
        // its inline `Subagent` card MUST still be `Delegated` (NOT prematurely closed to `Completed`)!
        let caller_runs_while_idle: Vec<AgentRunRecord> = serde_json::from_value(
            remote_call(
                world,
                "agent.runs.list",
                json!({ "thread_id": caller_thread, "include_nested": true }),
            )?["runs"]
                .clone(),
        )?;
        ensure!(
            caller_runs_while_idle.len() == 1
                && caller_runs_while_idle[0].origin == AgentRunOrigin::BotDelegation
                && caller_runs_while_idle[0].status == AgentRunStatus::Delegated,
            "B1 REGRESSION: async BotDelegation was prematurely settled on caller Idle: {caller_runs_while_idle:?}"
        );
        ensure!(
            caller_msg_while_idle.parts.iter().any(|p| matches!(
                p,
                ChatContentPart::Subagent {
                    status,
                    target_thread_id: Some(_),
                    ..
                } if status == "delegated"
            )),
            "B1 REGRESSION: inline BotDelegation card was prematurely settled on caller Idle: {:?}",
            caller_msg_while_idle.parts
        );

        // Now let the helper bot finish cleanly and verify `apply_delegation_writeback` completes
        // both the `AgentRunRecord` and the caller's inline `Subagent` card.
        remote_call(
            world,
            "action.resolve",
            json!({
                "action_id": helper_perm_id,
                "resolution_request_key": format!("resolve-helper-del-{seed}"),
                "decision": "approve",
                "option_id": "allow_once",
            }),
        )?;
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for delegation completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let val = srv.call(
                "agent.runs.list",
                json!({ "thread_id": caller_thread, "include_nested": true }),
            )?;
            let runs: Vec<AgentRunRecord> = serde_json::from_value(val["runs"].clone())?;
            Ok(runs
                .first()
                .is_some_and(|r| r.status == AgentRunStatus::Completed))
        })?;
        let caller_msg_after_writeback =
            wait_for_completed_message(world, &caller_thread, &caller_msg_id)?;
        ensure!(
            caller_msg_after_writeback.parts.iter().any(|p| matches!(
                p,
                ChatContentPart::Subagent {
                    status,
                    target_thread_id: Some(_),
                    ..
                } if status == "completed"
            )),
            "expected apply_delegation_writeback to complete inline BotDelegation card: {:?}",
            caller_msg_after_writeback.parts
        );
        world.hit("acp_proto.bot_delegation_survives_caller_idle_verified");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
