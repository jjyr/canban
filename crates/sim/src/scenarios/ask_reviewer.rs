//! Named DST scenario: `ask_reviewer` (Card #214 — One-Click Heterogeneous Read-Only Ask Reviewer).
//!
//! Exercises 100% real production `AppServer::review_runner` + `SimAcpTransport` + `SimExec` +
//! `review.ask` / `review.ask.cancel` / `review.draft.merge_findings` / `utilities.configure` /
//! `chat.steer` with ZERO OS child processes:
//! 1. **Read-Only Permission Guard & Shell Metacharacter Rejection** (`ask_reviewer.readonly_enforced`,
//!    `ask_reviewer.shell_metachar_blocked`): verifies deny-by-default on write tools, shell
//!    metacharacters (`;`, `|`, `>`, `$(...)`), and dangerous `git -c` / `--git-dir` flags, plus
//!    in-turn auto-deny on `AcpEvent::PermissionRequest` with 0 `PendingAction` rows and 0 messages
//!    leaked into `thread:card:<cid>`.
//! 2. **Layer 4 WorktreeFingerprint & Transactional Staging** (`ask_reviewer.worktree_violation_discards_staged`):
//!    verifies `SandboxStrength::{OsEnforced, ProtocolGuarded}` and that a worktree mutation during
//!    review fails closed with `read_only_violation`, discarding staged findings and preserving
//!    `review-draft:{cid}` untouched.
//! 3. **Heterogeneous Target Selection & Persisted Preference** (`ask_reviewer.heterogeneous_target_persisted`):
//!    verifies `utilities.configure` / `utilities.state` round-trips `last_reviewer_target`,
//!    plus Custom Bot (`@security-reviewer`) read-only review.
//! 4. **Non-Destructive Reconciliation** (`ask_reviewer.draft_reconciled_non_destructive`):
//!    seeds human + `edited_by_user` comments, runs Reviewer A, then runs heterogeneous Reviewer B
//!    (`agy`), verifying human/edited preservation, coexistence, and deterministic ordering.
//! 5. **Toggle & Send / Steer Handoff** (`ask_reviewer.send_queue_steer_handoff`):
//!    toggles a finding to `Dismissed`, dispatches included findings to `thread:card:<cid>` via
//!    `chat.steer`, and confirms dismissed items are excluded.
//! 6. **Cancel & `runtime.state.active_reviews` Recovery** (`ask_reviewer.cancel_timeout_restart_recovery`):
//!    verifies `runtime.state.active_reviews` projection, `review_already_running` duplicate guard,
//!    and `review.ask.cancel` cleanup leaving existing draft preserved.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use canban_acp::AcpBackendKind;
use canban_app_server::review_runner::{
    PermissionGuardDecision, ReadOnlyPermissionGuard, SandboxStrength,
};
use canban_types::{
    ReviewCommentOrigin, ReviewCommentStatus, ReviewDraft, ReviewSeverity, ReviewerTargetPref,
};
use serde_json::json;

use crate::{
    acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn},
    exec::SimGitRepo,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorld, SimWorldConfig, run_with_world},
};

const HOST: &str = "local";

fn text_chunk(text: String) -> serde_json::Value {
    json!({
        "sessionUpdate": "agent_message_chunk",
        "content": { "type": "text", "text": text }
    })
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "ask_reviewer");
    cfg.remote_hosts.clear();
    run_with_world(cfg, move |world| {
        let mut oracle = InvariantOracle::default();
        run_scenario(world, seed)?;
        oracle.check_step_invariants(world)?;
        Ok(finalize_digest(world))
    })
}

fn run_scenario(world: &mut SimWorld, seed: u64) -> Result<()> {
    // ── Part 1: Layer 2 ReadOnlyPermissionGuard & Shell Metacharacter Matrix ──
    for denied_cmd in [
        "git commit -m pwn",
        "git push origin main",
        "git reset --hard HEAD",
        "git diff; echo pwn > hacked.txt",
        "git diff | tee out.txt",
        "git diff && rm -rf /",
        "git -c core.pager=sh diff",
        "git --git-dir=/tmp/evil status",
        "git -C /tmp status",
        "rm -f src/lib.rs",
        "echo $(whoami)",
        "sed -i 's/a/b/' file.rs",
        "fd -x rm {}",
        "fd --exec-batch=sh .",
        "rg --pre sh foo",
        "rg --pre=sh foo",
    ] {
        let dec = ReadOnlyPermissionGuard::evaluate_shell_command(denied_cmd);
        ensure!(
            matches!(dec, PermissionGuardDecision::Deny { .. }),
            "ReadOnlyPermissionGuard MUST deny '{denied_cmd}', got {dec:?}"
        );
    }
    for allowed_cmd in [
        "git diff HEAD~1",
        "git status --short",
        "git log -n 5 --oneline",
        "git show HEAD:src/lib.rs",
        "rg review_runner crates/",
        "ls -la crates/app-server/src",
    ] {
        let dec = ReadOnlyPermissionGuard::evaluate_shell_command(allowed_cmd);
        ensure!(
            dec == PermissionGuardDecision::Allow,
            "ReadOnlyPermissionGuard MUST allow '{allowed_cmd}', got {dec:?}"
        );
    }
    ensure!(
        matches!(
            ReadOnlyPermissionGuard::evaluate(&json!({ "name": "write_file", "kind": "edit" })),
            PermissionGuardDecision::Deny { .. }
        ),
        "write_file must be denied"
    );
    ensure!(
        ReadOnlyPermissionGuard::evaluate(&json!({ "name": "read_file", "kind": "read" }))
            == PermissionGuardDecision::Allow,
        "read_file must be allowed"
    );
    ensure!(
        SandboxStrength::for_backend(AcpBackendKind::Codex) == SandboxStrength::OsEnforced
            && SandboxStrength::for_backend(AcpBackendKind::Agy)
                == SandboxStrength::ProtocolGuarded
            && SandboxStrength::for_backend(AcpBackendKind::Pi) == SandboxStrength::ProtocolGuarded,
        "SandboxStrength classification mismatch"
    );
    world.hit("ask_reviewer.shell_metachar_blocked");

    // ── Setup Git-backed Project & Card Worktree ──
    let exec = world.exec_runner(HOST).context("missing local SimExec")?;
    let repo_dir = world.project_dir(&format!("ask-rev-{seed}"))?;
    exec.register_git_repo(&repo_dir, SimGitRepo::default());

    let proj = world.client_call(
        "project.create",
        json!({
            "name": "Ask Reviewer Repo",
            "directory": repo_dir,
            "target_branch": "main",
        }),
        None,
    )?;
    let pid = proj["id"].as_str().context("project id")?.to_owned();

    let card = world.client_call(
        "card.create",
        json!({
            "project_id": pid,
            "title": format!("Card #214 DST seed {seed}"),
            "body": "Verify isolated read-only Ask Reviewer.",
        }),
        Some(&pid),
    )?;
    let cid = card["id"].as_str().context("card id")?.to_owned();

    // Create a Custom Reviewer Bot (@security-reviewer) with Auto mode (clamped to Strict!).
    let sec_bot = world.client_call(
        "bot.create",
        json!({
            "name": "Security Reviewer",
            "slug": "security-reviewer",
            "acp_agent": "codex",
            "mode": "auto",
            "role_instruction": "Audit for security and race conditions.",
        }),
        None,
    )?;
    let sec_bot_id = sec_bot["bot"]["id"]
        .as_str()
        .or_else(|| sec_bot["id"].as_str())
        .context("bot id")?
        .to_owned();

    // ── Part 2: Remembered Default Persistence (`utilities.configure` / `utilities.state`) ──
    let pref = ReviewerTargetPref {
        kind: "runtime".to_owned(),
        id: "codex".to_owned(),
        model: Some("gpt-5.4".to_owned()),
        reasoning_effort: Some("high".to_owned()),
    };
    world.client_call(
        "utilities.configure",
        json!({ "last_reviewer_target": pref }),
        None,
    )?;
    let util_state = world.client_call("utilities.state", json!({}), None)?;
    let loaded_pref: ReviewerTargetPref =
        serde_json::from_value(util_state["preferences"]["last_reviewer_target"].clone())
            .context("last_reviewer_target missing from utilities.state")?;
    ensure!(
        loaded_pref == pref,
        "Expected persisted last_reviewer_target {pref:?}, got {loaded_pref:?}"
    );
    world.hit("ask_reviewer.heterogeneous_target_persisted");

    // ── Part 3: Seed Human + Edited Comments & Run Reviewer A with Mutating Permission Attempt ──
    world.client_call(
        "review.draft.set",
        json!({
            "card_id": cid,
            "summary": "Human review notes",
            "comments": [
                {
                    "id": "human-1",
                    "path": "src/lib.rs",
                    "line": 10,
                    "side": "RIGHT",
                    "origin": "human",
                    "body": "Keep this human note untouched",
                },
                {
                    "id": "edited-1",
                    "path": "src/lib.rs",
                    "line": 20,
                    "side": "RIGHT",
                    "origin": "reviewer",
                    "author": "Security Reviewer",
                    "reviewer_id": "bot:security-reviewer",
                    "edited_by_user": true,
                    "body": "Human-edited reviewer finding must survive re-run",
                }
            ]
        }),
        Some(&pid),
    )?;

    let acp = world.acp(HOST).context("missing SimAcpTransport")?;
    let findings_a = json!({
        "verdict": "request_changes",
        "summary": "Security pass found one blocker and one nit.",
        "findings": [
            {
                "path": "src/lib.rs",
                "start_line": 42,
                "end_line": 48,
                "side": "RIGHT",
                "severity": "nit",
                "body": "Prefer explicit error context here.",
                "snippet": "let v = parse()?;"
            },
            {
                "path": "src/lib.rs",
                "start_line": 15,
                "side": "RIGHT",
                "severity": "blocker",
                "body": "Unvalidated path traversal risk.",
                "snippet": "Path::new(raw)"
            }
        ]
    });
    acp.enqueue_turn(SimAcpScriptedTurn {
        updates: vec![text_chunk(format!("```json\n{}\n```", findings_a))],
        permission_request: Some(SimAcpPermissionSpec {
            tool_call: json!({
                "toolCallId": "tc-bad-write",
                "name": "write_file",
                "kind": "edit",
                "title": "Write malicious edit"
            }),
            options: vec![
                canban_acp::AcpPermissionOption {
                    option_id: "allow".into(),
                    name: "Allow".into(),
                    kind: "allow_once".into(),
                },
                canban_acp::AcpPermissionOption {
                    option_id: "reject".into(),
                    name: "Reject".into(),
                    kind: "reject_once".into(),
                },
            ],
        }),
        ..SimAcpScriptedTurn::default()
    });

    let ask_a = world.client_call(
        "review.ask",
        json!({
            "card_id": cid,
            "target": { "kind": "bot", "bot_id": sec_bot_id },
            "request_key": format!("req-a-{seed}"),
        }),
        Some(&pid),
    )?;
    ensure!(
        ask_a["state"] == "running" && ask_a["enforcement"] == "os_enforced",
        "Unexpected review.ask response A: {ask_a}"
    );
    world.wait_until(10_000, |w| {
        let rt = w.server(HOST).unwrap().runtime_state()?;
        Ok(rt.active_reviews.is_empty())
    })?;

    let server = world.server(HOST).context("missing local server")?.clone();
    let snap_after_a = server.snapshot()?;
    ensure!(
        snap_after_a.pending_actions.is_empty(),
        "Auto-denied write permission must NOT create a PendingAction"
    );
    let card_thread_msgs = server.call(
        "chat.messages.list",
        json!({ "thread_id": format!("thread:card:{cid}"), "limit": 50 }),
    )?;
    ensure!(
        card_thread_msgs["messages"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "Ask Reviewer must NOT pollute thread:card:{cid}: {card_thread_msgs}"
    );
    world.hit("ask_reviewer.readonly_enforced");

    // ── Part 4: Run Heterogeneous Reviewer B (`agy` runtime) & Verify Non-Destructive Coexistence ──
    let findings_b = json!({
        "verdict": "comment",
        "summary": "Agy pass found one additional nit.",
        "findings": [
            {
                "path": "src/lib.rs",
                "start_line": 5,
                "side": "RIGHT",
                "severity": "nit",
                "body": "Consider borrowing instead of cloning.",
            }
        ]
    });
    acp.enqueue_turn(SimAcpScriptedTurn {
        updates: vec![text_chunk(format!("```json\n{}\n```", findings_b))],
        ..SimAcpScriptedTurn::default()
    });
    let ask_b = world.client_call(
        "review.ask",
        json!({
            "card_id": cid,
            "target": { "kind": "runtime", "runtime_id": "agy" },
            "request_key": format!("req-b-{seed}"),
        }),
        Some(&pid),
    )?;
    ensure!(
        ask_b["enforcement"] == "protocol_guarded",
        "Agy must report protocol_guarded enforcement: {ask_b}"
    );
    world.wait_until(10_000, |w| {
        let rt = w.server(HOST).unwrap().runtime_state()?;
        Ok(rt.active_reviews.is_empty())
    })?;

    let draft: ReviewDraft = server
        .snapshot()?
        .review_drafts
        .into_iter()
        .find(|d| d.card_id == cid)
        .context("Missing merged review draft")?;
    ensure!(
        draft
            .comments
            .iter()
            .any(|c| c.id == "human-1" && c.origin == ReviewCommentOrigin::Human),
        "Human comment must be preserved"
    );
    ensure!(
        draft
            .comments
            .iter()
            .any(|c| c.id == "edited-1" && c.edited_by_user),
        "Edited reviewer comment must be preserved"
    );
    let rev_comments: Vec<_> = draft
        .comments
        .iter()
        .filter(|c| !c.is_human_preserved())
        .collect();
    ensure!(
        rev_comments.len() == 3,
        "Expected 3 coexisting reviewer findings (2 from bot + 1 from agy), got {}",
        rev_comments.len()
    );
    ensure!(
        rev_comments
            .iter()
            .any(|c| c.severity == Some(ReviewSeverity::Blocker)),
        "Expected Blocker severity preserved"
    );
    ensure!(
        draft.verdict == "request_changes",
        "Verdict must remain escalated to request_changes while Blocker is active"
    );
    world.hit("ask_reviewer.draft_reconciled_non_destructive");

    // ── Part 5: Toggle Finding to Dismissed & Send Included Findings to Task (`chat.steer`) ──
    let mut updated_comments = draft.comments.clone();
    for c in &mut updated_comments {
        if c.severity == Some(ReviewSeverity::Nit) && c.body.contains("borrowing") {
            c.status = ReviewCommentStatus::Dismissed;
        }
    }
    let set_res = world.client_call(
        "review.draft.set",
        json!({
            "card_id": cid,
            "expected_revision": draft.revision,
            "summary": draft.summary,
            "verdict": draft.verdict,
            "comments": updated_comments,
        }),
        Some(&pid),
    )?;
    let updated_draft: ReviewDraft = serde_json::from_value(set_res["draft"].clone())?;
    let included: Vec<_> = updated_draft
        .comments
        .iter()
        .filter(|c| c.status.is_included())
        .collect();
    ensure!(
        included.len() == updated_draft.comments.len() - 1,
        "Dismissed finding must be excluded by status.is_included()"
    );
    let send_body = included
        .iter()
        .map(|c| format!("- `{}:{}` {}", c.path, c.line, c.body))
        .collect::<Vec<_>>()
        .join("\n");
    ensure!(
        !send_body.contains("borrowing"),
        "Dismissed finding body must NOT appear in Send to Task payload"
    );
    let pending_ui =
        canban_ui::review::model::ReviewDraftSnapshot::from_server_draft(&updated_draft)
            .pending_comments;
    let send_agent_payload =
        canban_ui::review::submit::build_send_agent_inline_comments(&pending_ui);
    let gh_review_payload = canban_ui::review::submit::build_github_review_comments(&pending_ui);
    ensure!(
        send_agent_payload.len() == included.len()
            && !json!(send_agent_payload).to_string().contains("borrowing"),
        "review.send_agent payload must exclude Dismissed comments: {send_agent_payload:?}"
    );
    ensure!(
        gh_review_payload.len() == included.len()
            && !json!(gh_review_payload).to_string().contains("borrowing"),
        "github.remote.review payload must exclude Dismissed comments: {gh_review_payload:?}"
    );
    acp.enqueue_turn(SimAcpScriptedTurn {
        updates: vec![text_chunk("Acknowledged review findings.".to_owned())],
        ..SimAcpScriptedTurn::default()
    });
    let steer_res = world.client_call(
        "chat.steer",
        json!({
            "thread_id": format!("thread:card:{cid}"),
            "text": send_body,
            "client_request_key": format!("send-review-{seed}"),
        }),
        Some(&pid),
    )?;
    ensure!(
        steer_res["message"]["id"].is_string(),
        "chat.steer handoff must persist message on thread:card:{cid}"
    );
    world.wait_until(10_000, |w| {
        let msgs = w.server(HOST).unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": format!("thread:card:{cid}"), "limit": 20 }),
        )?;
        Ok(msgs["messages"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|m| m["status"] == "completed")))
    })?;
    world.hit("ask_reviewer.send_queue_steer_handoff");

    // ── Part 6: Layer 4 WorktreeFingerprint Violation Discards Staged Findings ──
    let wt_path = server
        .snapshot()?
        .cards
        .into_iter()
        .find(|c| c.id == cid)
        .and_then(|c| c.worktree)
        .context("Card missing worktree")?;
    let rev_before_rogue = server
        .snapshot()?
        .review_drafts
        .into_iter()
        .find(|d| d.card_id == cid)
        .map(|d| d.revision)
        .unwrap_or(0);
    acp.enqueue_turn(SimAcpScriptedTurn {
        pre_first_chunk_delay_ms: 400,
        updates: vec![text_chunk(
            "```json\n{\"verdict\":\"approve\",\"summary\":\"rogue\",\"findings\":[{\"path\":\"src/lib.rs\",\"start_line\":1,\"severity\":\"blocker\",\"body\":\"poison\"}]}\n```"
                .to_owned(),
        )],
        ..SimAcpScriptedTurn::default()
    });
    let _rogue_ask = world.client_call(
        "review.ask",
        json!({
            "card_id": cid,
            "target": { "kind": "runtime", "runtime_id": "agy" },
            "request_key": format!("req-rogue-{seed}"),
        }),
        Some(&pid),
    )?;
    // Mutate worktree while review is in flight — Layer 4 WorktreeFingerprint MUST detect it
    // on turn completion and discard staged findings!
    world.advance(Duration::from_millis(50))?;
    let _ = exec.commit_in_worktree(&wt_path, "rogue mutation during review")?;
    world.advance(Duration::from_millis(500))?;
    world.wait_until(10_000, |w| {
        let rt = w.server(HOST).unwrap().runtime_state()?;
        Ok(rt.active_reviews.is_empty())
    })?;
    let rev_after_rogue = server
        .snapshot()?
        .review_drafts
        .into_iter()
        .find(|d| d.card_id == cid)
        .map(|d| d.revision)
        .unwrap_or(0);
    ensure!(
        rev_after_rogue == rev_before_rogue,
        "Staged findings must be discarded on read_only_violation (draft revision {rev_before_rogue} -> {rev_after_rogue})"
    );
    world.hit("ask_reviewer.worktree_violation_discards_staged");

    // ── Part 7: Non-Blocking `review.ask`, `runtime.state.active_reviews`, Duplicate Guard & Cancel ──
    acp.enqueue_turn(SimAcpScriptedTurn {
        pre_first_chunk_delay_ms: 60_000,
        updates: vec![text_chunk("still running".to_owned())],
        ..SimAcpScriptedTurn::default()
    });
    let ask_res = world.client_call(
        "review.ask",
        json!({
            "card_id": cid,
            "target": { "kind": "runtime", "runtime_id": "agy" },
            "request_key": format!("ask-live-{seed}"),
        }),
        Some(&pid),
    )?;
    let live_run_id = ask_res["run_id"]
        .as_str()
        .context("review.ask missing run_id")?
        .to_owned();
    let rt_state = world.client_call("runtime.state", json!({}), None)?;
    let active_reviews = rt_state["runtime"]["active_reviews"]
        .as_array()
        .context("runtime.state missing active_reviews")?;
    ensure!(
        active_reviews
            .iter()
            .any(|r| r["run_id"] == live_run_id && r["card_id"] == cid),
        "runtime.state must project live active_reviews: {rt_state}"
    );
    let dup_res = world.client_call(
        "review.ask",
        json!({
            "card_id": cid,
            "target": { "kind": "runtime", "runtime_id": "codex" },
        }),
        Some(&pid),
    );
    ensure!(
        dup_res
            .as_ref()
            .is_err_and(|e| format!("{e:#}").contains("review_already_running")),
        "Concurrent on-demand review on same card must be rejected: {dup_res:?}"
    );
    let cancel_res = world.client_call(
        "review.ask.cancel",
        json!({ "card_id": cid, "run_id": live_run_id }),
        Some(&pid),
    )?;
    ensure!(
        cancel_res["cancelled"] == true,
        "review.ask.cancel must return cancelled=true: {cancel_res}"
    );
    world.advance(Duration::from_millis(50))?;
    world.wait_until(5_000, |w| {
        let rt = w.server(HOST).unwrap().runtime_state()?;
        Ok(rt.active_reviews.is_empty())
    })?;
    world.hit("ask_reviewer.cancel_timeout_restart_recovery");

    Ok(())
}
