//! Named DST scenario: `agy_swarm`.
//!
//! Exercises the end-to-end Antigravity (`agy`) Swarm & ACP v2 protocol stack deterministically
//! with zero host filesystem dependency:
//! 1. Path-traversal rejection and pure real-format `agy` JSON/JSONL parsers (`swarm.json`,
//!    `members.json`, `board.jsonl`, `plan.json`, `transcript.jsonl` + secret redaction).
//! 2. Full `agy /swarm` lifecycle: coordinator wire tool folding (`swarm(title/add/kill/model)`,
//!    `post_message`, `read_board`, `swarm_wait` + follow-up `tool_call_update` without `title`),
//!    coarse `invoke_subagent` tier, `SimSwarmSource` 35-worker roster (`working`/`waiting`/
//!    `stopped`/`killed`), `SwarmAnchor` bounded projection (`roster <= 32`,
//!    `latest_board_preview <= 120`), incremental `swarm.board.list` pagination, and on-demand
//!    `agent.run.transcript` pagination with redaction.
//! 3. `acp.swarm.sidecar_torn_read`: torn trailing JSONL line skipped cleanly without advancing
//!    `head_seq` and recovered on the next poll with zero duplicates and zero lost seqs.
//! 4. `acp.swarm.crash_mid_swarm`: daemon bounce mid-swarm reconciles active runs/swarm cleanly
//!    plus post-restart idempotent board catch-up by `seq` without resurrecting dead workers.
//! 5. ACP v2 forward-compatibility: `subagent_update` (`childSessionId`, nested `parentRunId`,
//!    nested child step) + `session_message` / `session_message_chunk` (both inter-session child
//!    transcript items and swarm-scoped board posts).

use std::{collections::BTreeMap, time::Duration};

use anyhow::{Context, Result, ensure};
use canban_app_server::PushEvent;
use canban_bots::{
    AgentRunOrigin, AgentRunRecord, AgentRunStatus, ChatContentPart, ChatMessage,
    ChatMessageStatus, ChildTranscriptItem, MAX_INLINE_SWARM_ROSTER, MAX_SWARM_PREVIEW_CHARS,
    SubagentVisibilityTier, SwarmBoardMessageRecord, SwarmGroupRecord, SwarmStatus,
};
use canban_runtimes::{
    AgySwarmObservationSource, SwarmObservationSource,
    agy_swarm::{MAX_TRANSCRIPT_PROSE_CHARS, MAX_TRANSCRIPT_TEXT_CHARS},
    parse_agy_board_jsonl, parse_agy_members, parse_agy_plan_json, parse_agy_swarm_meta,
    parse_agy_transcript_jsonl, redact_transcript_text, validate_safe_session_id,
};
use canban_types::{AppEvent, FailpointAction, unqualified_entity_id};
use serde_json::{Value, json};

use crate::{
    acp_fake::SimAcpScriptedTurn,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    swarm_fake::{FP_ACP_SWARM_CRASH_MID_SWARM, FP_ACP_SWARM_SIDECAR_TORN_READ},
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

fn build_members_json(title: &str, all_terminal: bool, coordinator_conv_id: &str) -> String {
    let mut members = serde_json::Map::new();
    members.insert(
        "coordinator".to_owned(),
        json!({
            "conversation_id": coordinator_conv_id,
            "role": "coordinator",
            "desired_state": if all_terminal { "STOPPED" } else { "RUNNING" },
            "applied_model": "gemini-4-neon-high",
            "model": "gemini-4-neon-high",
            "workspace_mode": "inherit",
            "phase": if all_terminal { "STOPPED" } else { "RUNNING" },
            "wake_mode": "working",
            "last_read_seq": 7,
            "killed": false
        }),
    );
    members.insert(
        "worker-alpha".to_owned(),
        json!({
            "conversation_id": "worker-conv-alpha",
            "role": "worker",
            "desired_state": if all_terminal { "KILLED" } else { "RUNNING" },
            "applied_model": "gemini-4-neon-high",
            "model": "gemini-4-neon-high",
            "workspace_mode": "share",
            "workspace_path": "/sim/wt/worker-alpha",
            "phase": if all_terminal { "COMPLETED" } else { "RUNNING" },
            "wake_mode": "working",
            "last_read_seq": 5,
            "killed": false
        }),
    );
    members.insert(
        "worker-beta".to_owned(),
        json!({
            "conversation_id": "worker-conv-beta",
            "role": "worker",
            "desired_state": if all_terminal { "STOPPED" } else { "RUNNING" },
            "model": "gemini-4-hydrogen",
            "workspace_mode": "branch",
            "workspace": { "path": "/sim/wt/worker-beta" },
            "phase": if all_terminal { "STOPPED" } else { "RUNNING" },
            "wake_mode": "mentions",
            "last_read_seq": 4,
            "killed": false
        }),
    );
    members.insert(
        "worker-gamma".to_owned(),
        json!({
            "conversation_id": "worker-conv-gamma",
            "role": "worker",
            "desired_state": "STOPPED",
            "applied_model": "gemini-4-hydrogen",
            "workspace_mode": "inherit",
            "phase": "STOPPED",
            "wake_mode": "all",
            "last_read_seq": 3,
            "killed": false
        }),
    );
    members.insert(
        "worker-delta".to_owned(),
        json!({
            "conversation_id": "worker-conv-delta",
            "role": "worker",
            "desired_state": "KILLED",
            "applied_model": "gemini-4-neon-high",
            "workspace_mode": "inherit",
            "phase": "KILLED",
            "wake_mode": "working",
            "last_read_seq": 2,
            "killed": true
        }),
    );
    // Add 31 extra workers so total roster = 36 > MAX_INLINE_SWARM_ROSTER (32).
    for idx in 1..=31 {
        let name = format!("worker-extra-{idx:02}");
        let conv = format!("worker-conv-extra-{idx:02}");
        members.insert(
            name,
            json!({
                "conversation_id": conv,
                "role": "worker",
                "desired_state": if all_terminal { "KILLED" } else { "RUNNING" },
                "applied_model": "gemini-4-hydrogen",
                "workspace_mode": "inherit",
                "phase": if all_terminal { "KILLED" } else { "RUNNING" },
                "wake_mode": "all",
                "last_read_seq": 1,
                "killed": all_terminal
            }),
        );
    }
    json!({
        "title": title,
        "members": Value::Object(members),
    })
    .to_string()
}

fn build_plan_json() -> String {
    json!({
        "goal": {
            "title": "Ship agy swarm & ACP v2 pipeline",
            "line": "Coordinate protocol workers and verify bounded projections."
        },
        "tasks": {
            "worker-alpha": "Implement read-only agy swarm observation source",
            "worker-beta": "Implement wire folding and ACP v2 normalization",
            "worker-gamma": "Verify torn JSONL recovery",
            "worker-delta": "Audit crash recovery invariants"
        },
        "threads": [
            {
                "id": "t-observer",
                "title": "Read-only observer",
                "goal": "Parse swarm.json, members.json, board.jsonl, plan.json",
                "tasks": ["worker-alpha"]
            },
            {
                "id": "t-wire",
                "title": "Wire folding & ACP v2",
                "goal": "Fold swarm tools and normalize ACP v2 frames",
                "tasks": ["worker-beta"]
            },
            {
                "id": "t-dst",
                "title": "DST resilience",
                "goal": "Torn read and mid-swarm crash verification",
                "tasks": ["worker-gamma", "worker-delta"]
            }
        ]
    })
    .to_string()
}

fn build_initial_board_jsonl() -> String {
    let long_seq5 = format!(
        "@coordinator [done] Completed full protocol pass with detailed telemetry: {}",
        "verified-bounded-preview-segment-".repeat(6)
    );
    let lines = [
        json!({"seq":1,"agent":"coordinator","text":"@worker-alpha @worker-beta Kick off swarm","time":"2026-12-17 19:32:21","kind":"brief"}).to_string(),
        json!({"seq":2,"agent":"worker-alpha","text":"Started reading swarm sidecar layout","time":"2026-12-17 19:33:05","kind":"post"}).to_string(),
        json!({"seq":3,"agent":"worker-beta","text":"@worker-alpha Wire folding ready","time":"2026-12-17 19:34:10","kind":"post"}).to_string(),
        json!({"seq":4,"agent":"worker-gamma","text":"Parked awaiting board update","time":"2026-12-17 19:35:00","kind":"post"}).to_string(),
        json!({"seq":5,"agent":"worker-alpha","text":long_seq5,"time":"2026-12-17 19:36:12","kind":"post"}).to_string(),
    ];
    format!("{}\n", lines.join("\n"))
}

fn build_worker_transcript_jsonl() -> String {
    let lines = [
        json!({"step_index":0,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-17T11:32:21Z","content":"Assignment delivered for worker-alpha."}).to_string(),
        json!({
            "step_index": 1,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-17T11:32:25Z",
            "model": "gemini-4-neon-high",
            "thinking": "Inspecting agy swarm layout with GEMINI_API_KEY=thinking_secret_12345678",
            "tool_calls": [
                {"name": "read_file", "args": {"Path": "\"crates/runtimes/src/orchestration.rs\""}},
                {"name": "read_board", "args": {"since": 1}},
                {"name": "run_command", "args": {
                    "CommandLine": "curl -H \"Authorization: Bearer arg_secret_token_99999999\" https://api.example.com",
                    "env": {"api_key": "nested_raw_secret_value_8888", "nested_deep": {"a": {"b": {"c": {"d": "too-deep"}}}}}
                }}
            ]
        }).to_string(),
        json!({"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-17T11:32:30Z","exit_code":0,"content":"Checked auth headers BEARER super_secret_token_99999999 Basic dXNlcjpwYXNzMTIzNDU2 AIzaSyDummyGoogleKey1234567890 GEMINI_API_KEY=secret_value_12345678 glpat-abcdefghijklmnop ghp_abcdefghijklmnopqrstuvwxyz123456 -----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0\n-----END PRIVATE KEY----- safely."}).to_string(),
        json!({"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-17T11:32:35Z","exit_code":0,"content":"Implemented parse_agy_board_jsonl."}).to_string(),
        json!({"step_index":4,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-17T11:32:40Z","exit_code":0,"content":"Verified pagination cursor bounds."}).to_string(),
        json!({"step_index":5,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-17T11:32:45Z","exit_code":0,"content":"Posted completion summary to board."}).to_string(),
        // Trailing torn line must be silently skipped by parse_agy_transcript_jsonl.
        "{\"step_index\":6,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"content\":\"half-written".to_owned(),
    ];
    lines.join("\n")
}

fn verify_pure_agy_parsers_and_guards() -> Result<()> {
    // 1. Path traversal validation rejects unsafe IDs.
    for bad in [
        "",
        ".",
        "..",
        "../etc/passwd",
        "foo/bar",
        "foo\\bar",
        "abc..def",
        " leading",
        "trailing ",
        "bad:drive",
        "null\0byte",
    ] {
        ensure!(
            validate_safe_session_id(bad).is_err(),
            "validate_safe_session_id must reject unsafe id: {bad:?}"
        );
    }
    ensure!(validate_safe_session_id("b587eb16-46ad-4c45-b9e1-8afe6a89863d").is_ok());

    // 2. Non-agy backend returns Ok(None) without touching filesystem; traversal returns Err.
    let fs_source = AgySwarmObservationSource::with_app_data_root(std::path::PathBuf::from(
        "/nonexistent-canban-dst-agy-root",
    ));
    ensure!(
        fs_source
            .observe_swarm("codex", "any-session", 0, 1_000)?
            .is_none(),
        "AgySwarmObservationSource must ignore non-agy backends"
    );
    ensure!(
        fs_source
            .observe_swarm("agy", "../escape", 0, 1_000)
            .is_err(),
        "AgySwarmObservationSource must reject path traversal in provider_session_id"
    );
    ensure!(
        fs_source
            .read_worker_transcript(&canban_runtimes::WorkerTranscriptQuery::new(
                "agy",
                "valid-session",
                "../../secret",
                10,
                1_000,
            ))
            .is_err(),
        "AgySwarmObservationSource must reject path traversal in worker_conversation_id"
    );

    // 2b. Symlink containment guard under isolated temp root (zero host ~/.gemini access).
    #[cfg(unix)]
    {
        let tmp = tempfile::tempdir().context("create isolated temp dir for symlink check")?;
        let app_root = tmp.path().join("appData");
        let brain = app_root.join("brain");
        let outside = tmp.path().join("outside-secret.txt");
        std::fs::write(&outside, "TOP_SECRET_OUTSIDE_BRAIN")?;

        let symlink_sid_dir = brain.join("symlink-session");
        std::fs::create_dir_all(&brain)?;
        std::os::unix::fs::symlink(tmp.path(), &symlink_sid_dir)?;

        let file_symlink_swarm = brain
            .join("regular-session")
            .join(".system_generated")
            .join("swarm");
        std::fs::create_dir_all(&file_symlink_swarm)?;
        std::os::unix::fs::symlink(&outside, file_symlink_swarm.join("board.jsonl"))?;

        let tx_symlink_logs = brain
            .join("worker-symlink")
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&tx_symlink_logs)?;
        std::os::unix::fs::symlink(&outside, tx_symlink_logs.join("transcript.jsonl"))?;

        let tmp_source = AgySwarmObservationSource::with_app_data_root(app_root.clone());
        ensure!(
            tmp_source
                .observe_swarm("agy", "symlink-session", 0, 1_000)
                .is_err(),
            "AgySwarmObservationSource must reject symlinked session dir"
        );
        ensure!(
            tmp_source
                .observe_swarm("agy", "regular-session", 0, 1_000)
                .is_err(),
            "AgySwarmObservationSource must reject symlinked board.jsonl"
        );
        ensure!(
            tmp_source
                .read_worker_transcript(&canban_runtimes::WorkerTranscriptQuery::new(
                    "agy",
                    "regular-session",
                    "worker-symlink",
                    10,
                    1_000,
                ))
                .is_err(),
            "AgySwarmObservationSource must reject symlinked transcript.jsonl"
        );

        // 2c. Read-only worktree fallback resolves `<appData>/worktrees/<session>/swarm-<name>-*`.
        let wt_swarm_dir = brain
            .join("worktree-session")
            .join(".system_generated")
            .join("swarm");
        std::fs::create_dir_all(&wt_swarm_dir)?;
        let expected_wt = app_root
            .join("worktrees")
            .join("worktree-session")
            .join("swarm-worker-auto-9999");
        std::fs::create_dir_all(&expected_wt)?;
        std::fs::write(
            wt_swarm_dir.join("members.json"),
            json!({
                "title": "Worktree Fallback Swarm",
                "members": {
                    "worker-auto": {
                        "conversation_id": "conv-auto",
                        "role": "worker",
                        "workspace_mode": "share",
                        "phase": "RUNNING",
                        "wake_mode": "working"
                    },
                    "worker-inherit": {
                        "conversation_id": "conv-inh",
                        "role": "worker",
                        "workspace_mode": "inherit",
                        "phase": "RUNNING",
                        "wake_mode": "working"
                    }
                }
            })
            .to_string(),
        )?;
        let observed_wt = tmp_source
            .observe_swarm("agy", "worktree-session", 0, 2_000)?
            .context("expected worktree-session observation")?;
        let auto_member = observed_wt
            .members
            .iter()
            .find(|m| m.name == "worker-auto")
            .context("worker-auto missing")?;
        let inh_member = observed_wt
            .members
            .iter()
            .find(|m| m.name == "worker-inherit")
            .context("worker-inherit missing")?;
        ensure!(
            auto_member.workspace_mode.as_deref() == Some("share")
                && auto_member.workspace_path.as_deref()
                    == Some(expected_wt.to_string_lossy().as_ref())
                && inh_member.workspace_mode.as_deref() == Some("inherit")
                && inh_member.workspace_path.is_none(),
            "unexpected worktree fallback observation: auto={auto_member:?}, inherit={inh_member:?}"
        );
    }

    // 3. Pure JSON/JSONL parsers on real-format fixtures.
    let meta = parse_agy_swarm_meta(
        r#"{"version":1,"backend":"local","swarm_id":"sw-pure-1","created_at":"2026-12-17T11:32:21Z"}"#,
    )?;
    ensure!(meta.swarm_id == "sw-pure-1" && meta.backend.as_deref() == Some("local"));

    let members = parse_agy_members(&build_members_json(
        "Pure Parser Check",
        false,
        "coord-conv-001",
    ))?;
    let by_name: BTreeMap<&str, AgentRunStatus> = members
        .members
        .iter()
        .map(|m| (m.name.as_str(), m.status))
        .collect();
    ensure!(by_name.get("worker-alpha") == Some(&AgentRunStatus::Running));
    ensure!(by_name.get("worker-beta") == Some(&AgentRunStatus::Waiting));
    ensure!(by_name.get("worker-gamma") == Some(&AgentRunStatus::Stopped));
    ensure!(by_name.get("worker-delta") == Some(&AgentRunStatus::Cancelled));

    let plan = parse_agy_plan_json(&build_plan_json(), None)?;
    ensure!(plan.goal_title.as_deref() == Some("Ship agy swarm & ACP v2 pipeline"));
    ensure!(plan.steps.len() == 3);

    let torn_board = format!(
        "{}{{\"seq\":6,\"agent\":\"worker-alpha\",\"text\":\"half",
        build_initial_board_jsonl()
    );
    let board_res = parse_agy_board_jsonl(&torn_board, 2, 10_000);
    ensure!(board_res.torn_lines_skipped == 1);
    ensure!(board_res.head_seq == 5);
    let seqs: Vec<u64> = board_res.messages.iter().map(|m| m.seq).collect();
    ensure!(
        seqs == vec![3, 4, 5],
        "unexpected incremental seqs: {seqs:?}"
    );

    let tx_page = parse_agy_transcript_jsonl(
        "worker-conv-alpha",
        &build_worker_transcript_jsonl(),
        None,
        None,
        10,
        10_000,
    );
    ensure!(tx_page.items.len() == 6 && !tx_page.has_more);

    // Step 1 (`PLANNER_RESPONSE`): thinking stored ONLY in `payload["thinking"]` (never leaked into `text`),
    // backward-compatible `payload["tool_calls"]`, structured `payload["tool_call_details"]` with
    // unquoted stringified args, depth cap, and secret redaction across thinking AND tool args.
    let planner = &tx_page.items[1];
    ensure!(
        planner.kind == "planner_response" && planner.text.is_none(),
        "PLANNER_RESPONSE without visible response must NOT leak thinking into text: {planner:?}"
    );
    let planner_thinking = planner.payload["thinking"]
        .as_str()
        .context("PLANNER_RESPONSE must preserve payload.thinking")?;
    ensure!(
        planner_thinking.contains("Inspecting agy swarm layout")
            && !planner_thinking.contains("thinking_secret_12345678")
            && planner_thinking.contains("[REDACTED]"),
        "payload.thinking must preserve reasoning and redact secrets, got: {planner_thinking}"
    );
    ensure!(
        planner.payload["model"].as_str() == Some("gemini-4-neon-high")
            && planner.payload["tool_calls"] == json!(["read_file", "read_board", "run_command"]),
        "PLANNER_RESPONSE must preserve model and backward-compatible tool_calls: {}",
        planner.payload
    );
    let details = planner.payload["tool_call_details"]
        .as_array()
        .context("PLANNER_RESPONSE must populate payload.tool_call_details")?;
    ensure!(
        details.len() == 3
            && details[0]["name"].as_str() == Some("read_file")
            && details[0]["args"]["Path"].as_str() == Some("crates/runtimes/src/orchestration.rs")
            && details[1]["name"].as_str() == Some("read_board")
            && details[1]["args"]["since"].as_u64() == Some(1)
            && details[2]["name"].as_str() == Some("run_command"),
        "unexpected payload.tool_call_details: {details:?}"
    );
    let cmd_arg = details[2]["args"]["CommandLine"]
        .as_str()
        .context("run_command CommandLine arg missing")?;
    ensure!(
        !cmd_arg.contains("arg_secret_token_99999999") && cmd_arg.contains("[REDACTED]"),
        "tool_call_details args must redact embedded secrets, got: {cmd_arg}"
    );
    ensure!(
        details[2]["args"]["env"]["api_key"].as_str() == Some("[REDACTED]")
            && details[2]["args"]["env"]["nested_deep"]["a"]["b"] == json!("[truncated]"),
        "tool_call_details args must redact sensitive keys and cap nesting depth: {}",
        details[2]["args"]
    );

    // Step 2 (`GENERIC`): preserves `exit_code` and output with all secret patterns redacted.
    ensure!(
        tx_page.items[2].kind == "generic"
            && tx_page.items[2].payload["exit_code"].as_i64() == Some(0),
        "GENERIC step must preserve exit_code: {:?}",
        tx_page.items[2]
    );
    let redacted_text = tx_page.items[2].text.as_deref().unwrap_or("");
    for secret in [
        "super_secret_token_99999999",
        "dXNlcjpwYXNzMTIzNDU2",
        "AIzaSyDummyGoogleKey1234567890",
        "secret_value_12345678",
        "glpat-abcdefghijklmnop",
        "ghp_abcdefghijklmnopqrstuvwxyz123456",
        "MIIEvQIBADANBgkqhkiG9w0",
    ] {
        ensure!(
            !redacted_text.contains(secret),
            "expected secret '{secret}' redacted in worker transcript, got: {redacted_text}"
        );
    }
    ensure!(
        redacted_text.contains("[REDACTED]")
            && redacted_text.contains("[REDACTED PEM PRIVATE KEY]"),
        "expected redaction markers in worker transcript, got: {redacted_text}"
    );

    // Prose steps allow up to MAX_TRANSCRIPT_PROSE_CHARS (keeping thinking separate from response),
    // while GENERIC outputs remain bounded by MAX_TRANSCRIPT_TEXT_CHARS and preserve non-zero exit_code.
    let long_prose = "prose-paragraph-".repeat(200); // 3200 chars (> 2048, < 16384)
    let long_stdout = "stdout-line-".repeat(250); // 3000 chars (> 2048)
    let bounds_jsonl = [
        json!({
            "step_index": 0,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-17T11:33:00Z",
            "thinking": "Private chain of thought",
            "response": long_prose,
        })
        .to_string(),
        json!({
            "step_index": 1,
            "source": "MODEL",
            "type": "GENERIC",
            "status": "FAILED",
            "created_at": "2026-12-17T11:33:05Z",
            "exit_code": 2,
            "content": long_stdout,
        })
        .to_string(),
    ]
    .join("\n");
    let bounds_page =
        parse_agy_transcript_jsonl("worker-conv-bounds", &bounds_jsonl, None, None, 10, 10_000);
    ensure!(bounds_page.items.len() == 2);
    let prose_text = bounds_page.items[0].text.as_deref().unwrap_or("");
    ensure!(
        prose_text.chars().count() == long_prose.chars().count()
            && prose_text.chars().count() <= MAX_TRANSCRIPT_PROSE_CHARS
            && !prose_text.contains("Private chain of thought")
            && bounds_page.items[0].payload["thinking"].as_str()
                == Some("Private chain of thought"),
        "prose step must preserve >2048 char response separately from thinking"
    );
    let generic_text = bounds_page.items[1].text.as_deref().unwrap_or("");
    ensure!(
        generic_text.chars().count() <= MAX_TRANSCRIPT_TEXT_CHARS
            && bounds_page.items[1].payload["exit_code"].as_i64() == Some(2),
        "GENERIC output must stay bounded by MAX_TRANSCRIPT_TEXT_CHARS ({MAX_TRANSCRIPT_TEXT_CHARS}) and preserve exit_code=2"
    );

    // Exhaustive structured arg & JSON secret redaction (camelCase, kebab-case, non-string
    // values under sensitive keys, nested stringified JSON, and benign non-secret key preservation).
    let adv_redaction_jsonl = [
        json!({
            "step_index": 0,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-17T11:34:00Z",
            "tool_calls": [
                {
                    "name": "http_request",
                    "args": {
                        "apiKey": "raw_camel_apikey_val",
                        "authToken": "raw_camel_authtoken_val",
                        "accessToken": "raw_camel_accesstoken_val",
                        "clientSecret": "raw_camel_secret_val",
                        "privateKey": "raw_camel_privkey_val",
                        "userPassword": "raw_camel_password_val",
                        "x-api-key": "raw_kebab_apikey_val",
                        "x-auth-token": "raw_kebab_authtoken_val",
                        "bearer-token": "raw_kebab_bearer_val",
                        "set-cookie": "session=raw_cookie_val_999",
                        "cookie": "sid=raw_cookie_header_888",
                        "passwd": "raw_passwd_val",
                        "password": 12345678,
                        "tokens": ["raw_array_token_1", "raw_array_token_2"],
                        "credentials": {"user": "alice", "pass": "raw_nested_cred_pass"},
                        "body": "{\"apiKey\":\"raw_nested_json_key\",\"password\":\"hunter2\",\"safe\":\"ok\"}"
                    }
                },
                {
                    "name": "llm_call",
                    "args": {
                        "max_tokens": 4096,
                        "client_request_key": "req-42"
                    }
                }
            ]
        })
        .to_string(),
        json!({
            "step_index": 1,
            "source": "MODEL",
            "type": "GENERIC",
            "status": "DONE",
            "created_at": "2026-12-17T11:34:05Z",
            "exit_code": 0,
            "content": "Response JSON: {\"apiKey\": \"raw_prose_json_key\", \"password\": \"hunter2\", \"x-api-key\": \"raw_prose_kebab\", \"numeric_password\": 98765432, \"safe\": \"visible\"}"
        })
        .to_string(),
    ]
    .join("\n");
    let adv_page = parse_agy_transcript_jsonl(
        "worker-conv-adv-redact",
        &adv_redaction_jsonl,
        None,
        None,
        10,
        10_000,
    );
    ensure!(adv_page.items.len() == 2);
    let adv_details = adv_page.items[0].payload["tool_call_details"]
        .as_array()
        .context("expected tool_call_details for http_request")?;
    let http_args_str = serde_json::to_string(&adv_details[0]["args"])?;
    for leaked in [
        "raw_camel_apikey_val",
        "raw_camel_authtoken_val",
        "raw_camel_accesstoken_val",
        "raw_camel_secret_val",
        "raw_camel_privkey_val",
        "raw_camel_password_val",
        "raw_kebab_apikey_val",
        "raw_kebab_authtoken_val",
        "raw_kebab_bearer_val",
        "raw_cookie_val_999",
        "raw_cookie_header_888",
        "raw_passwd_val",
        "12345678",
        "raw_array_token_1",
        "raw_array_token_2",
        "raw_nested_cred_pass",
        "raw_nested_json_key",
        "hunter2",
    ] {
        ensure!(
            !http_args_str.contains(leaked),
            "secret '{leaked}' leaked in tool_call_details.args: {http_args_str}"
        );
    }
    ensure!(
        adv_details[0]["args"]["password"] == json!("[REDACTED]")
            && adv_details[0]["args"]["tokens"] == json!("[REDACTED]")
            && adv_details[0]["args"]["credentials"] == json!("[REDACTED]")
            && adv_details[0]["args"]["x-api-key"] == json!("[REDACTED]")
            && adv_details[0]["args"]["set-cookie"] == json!("[REDACTED]")
            && adv_details[0]["args"]["body"]["apiKey"] == json!("[REDACTED]")
            && adv_details[0]["args"]["body"]["password"] == json!("[REDACTED]")
            && adv_details[0]["args"]["body"]["safe"] == json!("ok"),
        "unexpected sanitized structured args: {}",
        adv_details[0]["args"]
    );
    ensure!(
        adv_details[1]["args"]["max_tokens"] == json!(4096)
            && adv_details[1]["args"]["client_request_key"] == json!("req-42"),
        "benign metadata keys must not be over-redacted: {}",
        adv_details[1]["args"]
    );
    let prose_json_text = adv_page.items[1].text.as_deref().unwrap_or("");
    for leaked in [
        "raw_prose_json_key",
        "hunter2",
        "raw_prose_kebab",
        "98765432",
    ] {
        ensure!(
            !prose_json_text.contains(leaked),
            "JSON secret '{leaked}' leaked in GENERIC prose: {prose_json_text}"
        );
    }
    ensure!(
        prose_json_text.contains("\"safe\": \"visible\""),
        "benign JSON fields in prose must remain intact: {prose_json_text}"
    );

    // Linear-time multi-match redaction check (2,000 secrets in one large buffer + oversized
    // 256 KB step pre-bounded cleanly before final truncation).
    let mut bulk = String::with_capacity(200_000);
    for i in 0..2_000usize {
        use std::fmt::Write as _;
        let _ = write!(
            bulk,
            "line-{i} sk-secretpayload{i:06} Bearer authpayload{i:06} API_KEY=kvpayload{i:06} "
        );
    }
    let bulk_redacted = redact_transcript_text(&bulk);
    ensure!(
        !bulk_redacted.contains("sk-secretpayload")
            && !bulk_redacted.contains("authpayload")
            && !bulk_redacted.contains("kvpayload")
            && bulk_redacted.matches("[REDACTED]").count() == 6_000,
        "linear bulk redaction must redact all 6,000 secrets completely (found {} markers)",
        bulk_redacted.matches("[REDACTED]").count()
    );
    let huge_step_jsonl = json!({
        "step_index": 0,
        "source": "MODEL",
        "type": "GENERIC",
        "status": "DONE",
        "created_at": "2026-12-17T11:35:00Z",
        "exit_code": 0,
        "content": bulk,
    })
    .to_string();
    let huge_page =
        parse_agy_transcript_jsonl("worker-conv-huge", &huge_step_jsonl, None, None, 10, 10_000);
    let huge_text = huge_page.items[0].text.as_deref().unwrap_or("");
    ensure!(
        huge_text.chars().count() <= MAX_TRANSCRIPT_TEXT_CHARS
            && !huge_text.contains("sk-secretpayload")
            && !huge_text.contains("authpayload")
            && !huge_text.contains("kvpayload")
            && huge_text.contains("[REDACTED]"),
        "pre-bounded huge GENERIC step must stay <= {MAX_TRANSCRIPT_TEXT_CHARS} chars with 0 secret leaks"
    );

    // UTF-8 multi-byte boundary safety across `find_next_json_secret` (straddling byte offset 96
    // for every alignment 0..4, CJK/em-dash/emoji, backslash+UTF-8) and `slice_pre_redaction_prefix`.
    for pad in 0..4usize {
        let prefix_pad = "a".repeat(pad);
        let cjk_straddle = format!(
            "\"{prefix_pad}{}\" and \"password\": \"\\中utf8_secret_val\" and {{\"apiKey\": \"utf8_tail_secret_{pad}\"}}",
            "中".repeat(40)
        );
        let emoji_straddle = format!(
            "\"{prefix_pad}{}\" {{\"x-api-key\": \"emoji_tail_secret_{pad}\"}}",
            "🔥—→…".repeat(12)
        );
        let r1 = redact_transcript_text(&cjk_straddle);
        let r2 = redact_transcript_text(&emoji_straddle);
        ensure!(
            !r1.contains("utf8_secret_val")
                && !r1.contains(&format!("utf8_tail_secret_{pad}"))
                && r1.contains("[REDACTED]")
                && !r2.contains(&format!("emoji_tail_secret_{pad}"))
                && r2.contains("[REDACTED]"),
            "UTF-8 boundary redaction failed for pad={pad}: r1={r1}, r2={r2}"
        );
    }
    let long_utf8_prefix_content = format!(
        "\"{} sk-utf8prefixsecret123456 {}",
        "中🔥—".repeat(3_000),
        "尾部".repeat(500)
    );
    let utf8_jsonl = json!({
        "step_index": 0,
        "source": "MODEL",
        "type": "GENERIC",
        "status": "DONE",
        "created_at": "2026-12-17T11:36:00Z",
        "exit_code": 0,
        "content": long_utf8_prefix_content,
    })
    .to_string();
    let utf8_page =
        parse_agy_transcript_jsonl("worker-conv-utf8", &utf8_jsonl, None, None, 10, 10_000);
    let utf8_text = utf8_page.items[0].text.as_deref().unwrap_or("");
    ensure!(
        utf8_text.chars().count() <= MAX_TRANSCRIPT_TEXT_CHARS
            && !utf8_text.contains("sk-utf8prefixsecret123456"),
        "multi-byte UTF-8 pre-redaction slice must not panic or leak secrets"
    );
    Ok(())
}

pub fn run(seed: u64) -> Result<u64> {
    verify_pure_agy_parsers_and_guards()?;

    let mut cfg = SimWorldConfig::desktop_default(seed, "agy_swarm");
    cfg.remote_hosts = vec![REMOTE_HOST.into()];

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        wait_remote_connected(world)?;

        // [B-SETUP] attach scripted ACP transport and SimSwarmSource on remote-a
        let acp = world
            .acp(REMOTE_HOST)
            .context("remote-a SimAcpTransport missing")?;
        let swarm_source = world
            .swarm_source(REMOTE_HOST)
            .context("remote-a SimSwarmSource missing")?;

        world.hit("agy_swarm.pure_parsers_and_traversal_guards_verified");

        // Create an explicit `agy` conversation thread so backend_kind == AcpBackendKind::Agy.
        let conv = remote_call(
            world,
            "chat.thread.create",
            json!({
                "title": "Agy Swarm Coordinator",
                "acp_agent": "agy",
            }),
        )?;
        let thread_id = conv["thread"]["id"]
            .as_str()
            .context("chat.thread.create must return thread.id")?
            .to_owned();
        let raw_thread_id = unqualified_entity_id(&thread_id).to_owned();

        // ------------------------------------------------------------------
        // Phase 1: Wire folding (`swarm`, `post_message`, `read_board`, `swarm_wait`)
        //          + coarse `invoke_subagent` + real-format `SimSwarmSource` roster & pagination.
        // ------------------------------------------------------------------
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-swarm-title",
                    "title": "default_api:swarm",
                    "status": "running",
                    "rawInput": {
                        "action": "title",
                        "title": "Release Pipeline Swarm"
                    }
                }),
                // Follow-up tool_call_update omitting `title` must still fold (no raw `"tool"` card).
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-swarm-title",
                    "status": "completed",
                    "rawOutput": { "ok": true }
                }),
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-swarm-add",
                    "title": "swarm",
                    "status": "completed",
                    "rawInput": {
                        "action": "add",
                        "name": "worker-alpha",
                        "model": "gemini-4-neon-high",
                        "workspace": "share",
                        "brief": "Implement read-only agy swarm observation source"
                    },
                    "rawOutput": {
                        "conversation_id": "worker-conv-alpha",
                        "seq": 1
                    }
                }),
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-swarm-post",
                    "title": "post_message",
                    "status": "completed",
                    "rawInput": {
                        "text": "@worker-alpha Coordinate with @worker-beta"
                    },
                    "rawOutput": { "seq": 1 }
                }),
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-swarm-read",
                    "title": "read_board",
                    "status": "completed",
                    "rawInput": { "since": 0 },
                    "rawOutput": {
                        "messages": [
                            { "seq": 1, "agent": "coordinator", "text": "@worker-alpha @worker-beta Kick off swarm", "kind": "brief" }
                        ],
                        "head": 1
                    }
                }),
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-swarm-wait",
                    "title": "swarm_wait",
                    "status": "running",
                    "rawInput": { "since": 1 }
                }),
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-swarm-wait",
                    "status": "completed"
                }),
                // Legitimate third-party namespaced tools MUST NOT be swallowed as `agy` swarm tools.
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-slack-post",
                    "title": "slack:post_message",
                    "status": "completed",
                    "rawInput": { "channel": "#ops", "text": "Deploy starting" }
                }),
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-docker-swarm",
                    "title": "docker:swarm",
                    "status": "completed",
                    "rawInput": { "action": "inspect" }
                }),
                // Standalone `invoke_subagent` on ACP v1 (no childSessionId) -> Coarse tier.
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-invoke-coarse",
                    "title": "invoke_subagent",
                    "status": "running",
                    "rawInput": {
                        "role": "verifier",
                        "task": "Check release checklist"
                    }
                }),
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-invoke-coarse",
                    "status": "completed",
                    "rawOutput": { "summary": "Checklist verified" }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Swarm coordinator launched and synced." }
                }),
            ],
            ..SimAcpScriptedTurn::default()
        });

        let send1 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": thread_id,
                "client_request_key": format!("agy-swarm-turn-1-{seed}"),
                "text": "/swarm coordinate release pipeline",
            }),
        )?;
        let aid1 = send1["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for turn 1")?
            .to_owned();
        let raw_aid1 = unqualified_entity_id(&aid1).to_owned();

        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll server DB for turn 1 completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": raw_thread_id, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_aid1 && m.status == ChatMessageStatus::Completed))
        })?;

        let provider_sid_1 = {
            // [B-SETUP] discover provider session id to populate simulated sidecar files
            let snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
            snap.acp_sessions
                .iter()
                .find(|s| s.thread_id == raw_thread_id)
                .and_then(|s| s.provider_session_id.clone())
                .context("expected provider_session_id for agy thread")?
        };

        // Verify coordinator chat folded ALL swarm tools into 1 SwarmAnchor and 0 raw ToolCalls,
        // and kept `invoke_subagent` at SubagentVisibilityTier::Coarse.
        let msgs1: Vec<ChatMessage> = serde_json::from_value(
            remote_call(
                world,
                "chat.messages.list",
                json!({ "thread_id": thread_id, "limit": 50 }),
            )?["messages"]
                .clone(),
        )?;
        let assistant1 = msgs1
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_aid1)
            .context("assistant1 message missing")?;
        let raw_tool_names: Vec<&str> = assistant1
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::ToolCall { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        ensure!(
            raw_tool_names == vec!["slack:post_message", "docker:swarm"],
            "agy swarm coordinator tools must fold cleanly while preserving third-party namespaced tools, got: {raw_tool_names:?}"
        );
        let swarm_anchors: Vec<&str> = assistant1
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::SwarmAnchor { swarm_id, .. } => Some(swarm_id.as_str()),
                _ => None,
            })
            .collect();
        ensure!(
            swarm_anchors.len() == 1,
            "expected exactly 1 SwarmAnchor on coordinator message, got: {swarm_anchors:?}"
        );
        let swarm_id = swarm_anchors[0].to_owned();

        let coarse_subagent = assistant1.parts.iter().find_map(|p| match p {
            ChatContentPart::Subagent {
                id,
                visibility_tier,
                status,
                ..
            } if id == "tc-invoke-coarse" => Some((*visibility_tier, status.clone())),
            _ => None,
        });
        ensure!(
            coarse_subagent == Some((SubagentVisibilityTier::Coarse, "completed".to_owned())),
            "invoke_subagent on ACP v1 must stay Coarse/completed, got: {coarse_subagent:?}"
        );
        world.hit("agy_swarm.wire_folding_and_coarse_invoke_verified");

        // Now populate real-format `agy` swarm JSON/JSONL files in `SimSwarmSource` (36 members > 32 cap).
        // Intentionally set `swarm.json.swarm_id` != `provider_sid_1` to verify canonical keying
        // prevents split-brain duplicate SwarmGroups / SwarmAnchors.
        let swarm_json = json!({
            "version": 1,
            "backend": "local",
            "swarm_id": "external-swarm-alias-99",
            "created_at": "2026-12-17T11:32:21Z"
        })
        .to_string();
        swarm_source.set_agy_raw_files(
            &provider_sid_1,
            Some(swarm_json),
            Some(build_members_json(
                "Release Pipeline Swarm",
                false,
                &provider_sid_1,
            )),
            Some(build_initial_board_jsonl()),
            Some(build_plan_json()),
        );
        swarm_source.set_agy_raw_worker_transcript(
            &provider_sid_1,
            "worker-conv-alpha",
            build_worker_transcript_jsonl(),
        );

        // `swarm.get` triggers `poll_swarm_observations` automatically and returns the live roster.
        let swarm_get_1 = remote_call(
            world,
            "swarm.get",
            json!({
                "thread_id": thread_id,
                "swarm_id": swarm_id,
            }),
        )?;
        let roster_1: Vec<AgentRunRecord> = serde_json::from_value(swarm_get_1["roster"].clone())?;
        ensure!(
            roster_1.len() == 36,
            "expected full 36-member roster in swarm.get, got {}",
            roster_1.len()
        );
        ensure!(
            swarm_get_1["board_head_seq"].as_u64() == Some(5),
            "expected board_head_seq == 5 after sidecar poll, got: {swarm_get_1}"
        );
        let status_by_name: BTreeMap<&str, AgentRunStatus> = roster_1
            .iter()
            .filter_map(|r| r.roster_name.as_deref().map(|n| (n, r.status)))
            .collect();
        ensure!(status_by_name.get("worker-alpha") == Some(&AgentRunStatus::Running));
        ensure!(status_by_name.get("worker-beta") == Some(&AgentRunStatus::Waiting));
        ensure!(status_by_name.get("worker-gamma") == Some(&AgentRunStatus::Stopped));
        ensure!(status_by_name.get("worker-delta") == Some(&AgentRunStatus::Cancelled));

        let ws_by_name: BTreeMap<&str, (Option<&str>, Option<&str>)> = roster_1
            .iter()
            .filter_map(|r| {
                r.roster_name.as_deref().map(|n| {
                    (
                        n,
                        (r.workspace_mode.as_deref(), r.workspace_path.as_deref()),
                    )
                })
            })
            .collect();
        ensure!(
            ws_by_name.get("worker-alpha") == Some(&(Some("share"), Some("/sim/wt/worker-alpha")))
                && ws_by_name.get("worker-beta")
                    == Some(&(Some("branch"), Some("/sim/wt/worker-beta")))
                && ws_by_name.get("worker-gamma") == Some(&(Some("inherit"), None)),
            "expected workspace_mode/workspace_path propagation on AgentRunRecord, got: {:?}",
            ws_by_name
        );

        // Verify thread-scoped and workspace-wide `swarm.list` while swarm 1 is active.
        let list_active_thread: Vec<SwarmGroupRecord> = serde_json::from_value(
            remote_call(
                world,
                "swarm.list",
                json!({ "thread_id": thread_id, "include_completed": false }),
            )?["swarms"]
                .clone(),
        )?;
        ensure!(
            list_active_thread.len() == 1
                && unqualified_entity_id(&list_active_thread[0].id) == swarm_id
                && list_active_thread[0].status == SwarmStatus::Active,
            "expected active swarm in thread-scoped swarm.list, got: {list_active_thread:?}"
        );
        // Verify `ThreadOrchestrationBadge` counts ONLY non-coordinator workers (`worker-alpha` working = 1, total workers = 35; coordinator excluded).
        let snap_after_poll = world.server(REMOTE_HOST).unwrap().snapshot()?;
        let badge_after_poll = snap_after_poll
            .chat_threads
            .iter()
            .find(|t| unqualified_entity_id(&t.id) == raw_thread_id)
            .and_then(|t| t.active_orchestration.as_ref())
            .context("expected active_orchestration badge on swarm thread")?;
        ensure!(
            badge_after_poll.swarm_working == 1 && badge_after_poll.swarm_total == 35,
            "coordinator must be excluded from swarm_working/swarm_total (expected 1/35, got {}/{})",
            badge_after_poll.swarm_working,
            badge_after_poll.swarm_total
        );

        let alpha_run_id = roster_1
            .iter()
            .find(|r| r.roster_name.as_deref() == Some("worker-alpha"))
            .context("worker-alpha missing from roster")?
            .id
            .clone();

        // Verify bounded `SwarmAnchor` inline projection (`roster <= 32`, `latest_board_preview <= 120`).
        let msgs_after_poll: Vec<ChatMessage> = serde_json::from_value(
            remote_call(
                world,
                "chat.messages.list",
                json!({ "thread_id": thread_id, "limit": 50 }),
            )?["messages"]
                .clone(),
        )?;
        let anchor_msg = msgs_after_poll
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_aid1)
            .context("assistant1 missing after sidecar poll")?;
        let anchor_checked = anchor_msg.parts.iter().find_map(|p| match p {
            ChatContentPart::SwarmAnchor {
                roster,
                board_message_count,
                latest_board_preview,
                plan_progress,
                ..
            } => Some((
                roster.len(),
                *board_message_count,
                latest_board_preview.clone(),
                *plan_progress,
            )),
            _ => None,
        });
        let (roster_len, board_count, preview_opt, plan_progress) =
            anchor_checked.context("SwarmAnchor missing on assistant1")?;
        ensure!(
            roster_len == MAX_INLINE_SWARM_ROSTER,
            "SwarmAnchor inline roster must cap at {MAX_INLINE_SWARM_ROSTER}, got {roster_len}"
        );
        ensure!(
            board_count == 5,
            "expected board_message_count == 5, got {board_count}"
        );
        let preview = preview_opt.context("expected latest_board_preview on SwarmAnchor")?;
        ensure!(
            preview.seq == 5 && preview.text.chars().count() <= MAX_SWARM_PREVIEW_CHARS,
            "latest_board_preview must be seq 5 and <= {MAX_SWARM_PREVIEW_CHARS} chars, got: {preview:?}"
        );
        ensure!(
            plan_progress.is_some_and(|pp| pp.total == 3),
            "expected plan_progress with 3 steps, got: {plan_progress:?}"
        );
        world.hit("agy_swarm.roster_and_bounded_anchor_verified");

        // Incremental `swarm.board.list` pagination.
        let board_p1 = remote_call(
            world,
            "swarm.board.list",
            json!({
                "thread_id": thread_id,
                "swarm_id": swarm_id,
                "after_seq": 1,
                "limit": 2,
            }),
        )?;
        let p1_msgs: Vec<SwarmBoardMessageRecord> =
            serde_json::from_value(board_p1["messages"].clone())?;
        let p1_seqs: Vec<u64> = p1_msgs.iter().map(|m| m.seq).collect();
        ensure!(
            p1_seqs == vec![2, 3] && board_p1["has_more"].as_bool() == Some(true),
            "expected board page 1 seqs [2, 3] with has_more=true, got: {board_p1}"
        );
        let board_p2 = remote_call(
            world,
            "swarm.board.list",
            json!({
                "thread_id": thread_id,
                "swarm_id": swarm_id,
                "after_seq": 3,
                "limit": 2,
            }),
        )?;
        let p2_msgs: Vec<SwarmBoardMessageRecord> =
            serde_json::from_value(board_p2["messages"].clone())?;
        let p2_seqs: Vec<u64> = p2_msgs.iter().map(|m| m.seq).collect();
        ensure!(
            p2_seqs == vec![4, 5] && board_p2["has_more"].as_bool() == Some(false),
            "expected board page 2 seqs [4, 5] with has_more=false, got: {board_p2}"
        );

        // On-demand worker transcript pagination (`agent.run.transcript`) + redaction.
        let tx_p1 = remote_call(
            world,
            "agent.run.transcript",
            json!({
                "thread_id": thread_id,
                "run_id": alpha_run_id,
                "after_sequence": 0,
                "limit": 3,
            }),
        )?;
        let tx_items_1: Vec<ChildTranscriptItem> = serde_json::from_value(tx_p1["items"].clone())?;
        ensure!(
            tx_p1["source"].as_str() == Some("provider_live")
                && tx_items_1.len() == 3
                && tx_p1["has_more"].as_bool() == Some(true),
            "expected provider_live transcript page 1 of 3 with has_more=true, got: {tx_p1}"
        );
        let step3_text = tx_items_1[2].text.as_deref().unwrap_or("");
        ensure!(
            !step3_text.contains("super_secret_token_99999999")
                && step3_text.contains("[REDACTED]"),
            "worker transcript RPC must redact secrets, got: {step3_text}"
        );
        let tx_p2 = remote_call(
            world,
            "agent.run.transcript",
            json!({
                "thread_id": thread_id,
                "run_id": alpha_run_id,
                "after_sequence": 3,
                "limit": 10,
            }),
        )?;
        let tx_items_2: Vec<ChildTranscriptItem> = serde_json::from_value(tx_p2["items"].clone())?;
        ensure!(
            tx_items_2.len() == 3 && tx_p2["has_more"].as_bool() == Some(false),
            "expected transcript page 2 of 3 with has_more=false, got: {tx_p2}"
        );
        world.hit("agy_swarm.board_and_transcript_pagination_verified");

        // ------------------------------------------------------------------
        // Phase 1b: No-op poll / RPC idempotency & semantic change detection.
        //   Repeated `poll_swarm_observations`, `swarm.get`, `swarm.board.list`, and `swarm.list`
        //   on unchanged sidecar files MUST emit 0 `OrchestrationDelta`, 0 `AppEvent::Changed`,
        //   and leave `swarm.updated_at` and every worker's `updated_at` untouched.
        //   A genuine sidecar change MUST update DB + emit `OrchestrationDelta` once, and the
        //   subsequent poll with no further change MUST emit 0 deltas.
        // ------------------------------------------------------------------
        let baseline_swarm_get = remote_call(
            world,
            "swarm.get",
            json!({ "thread_id": thread_id, "swarm_id": swarm_id }),
        )?;
        let baseline_swarm: SwarmGroupRecord =
            serde_json::from_value(baseline_swarm_get["swarm"].clone())?;
        let baseline_roster: Vec<AgentRunRecord> =
            serde_json::from_value(baseline_swarm_get["roster"].clone())?;
        let baseline_worker_updated: BTreeMap<String, u64> = baseline_roster
            .iter()
            .map(|r| (r.id.clone(), r.updated_at))
            .collect();

        // [B-ORACLE] Direct server push-stream observation for no-op poll silence check.
        let mut push_rx = world.server(REMOTE_HOST).unwrap().subscribe_push();
        let app_rx = world.server(REMOTE_HOST).unwrap().subscribe();

        // Advance simulation clock so any spurious SQLite write WOULD visibly bump `updated_at`.
        world.advance(Duration::from_millis(250))?;
        let noop_poll_1 = world
            .server(REMOTE_HOST)
            .unwrap()
            .poll_swarm_observations(&raw_thread_id)?;
        ensure!(
            noop_poll_1 == 0,
            "unchanged poll_swarm_observations must report 0 changes, got {noop_poll_1}"
        );
        for _ in 0..2 {
            let _ = remote_call(
                world,
                "swarm.get",
                json!({ "thread_id": thread_id, "swarm_id": swarm_id }),
            )?;
            let _ = remote_call(
                world,
                "swarm.board.list",
                json!({ "thread_id": thread_id, "swarm_id": swarm_id, "limit": 20 }),
            )?;
            let _ = remote_call(world, "swarm.list", json!({ "thread_id": thread_id }))?;
        }
        world.advance(Duration::from_millis(250))?;
        let noop_poll_2 = world
            .server(REMOTE_HOST)
            .unwrap()
            .poll_swarm_observations(&raw_thread_id)?;
        ensure!(
            noop_poll_2 == 0,
            "second unchanged poll_swarm_observations must report 0 changes, got {noop_poll_2}"
        );

        let mut noop_orch_deltas = 0usize;
        let mut noop_state_changed = 0usize;
        let mut noop_chat_deltas = 0usize;
        while let Ok(ev) = push_rx.try_recv() {
            match ev {
                PushEvent::OrchestrationDelta { .. } => noop_orch_deltas += 1,
                PushEvent::StateChanged { .. } => noop_state_changed += 1,
                PushEvent::ChatDelta { .. } => noop_chat_deltas += 1,
                _ => {}
            }
        }
        let mut noop_app_changed = 0usize;
        while let Ok(ev) = app_rx.try_recv() {
            if matches!(ev, AppEvent::Changed { .. }) {
                noop_app_changed += 1;
            }
        }
        ensure!(
            noop_orch_deltas == 0
                && noop_state_changed == 0
                && noop_chat_deltas == 0
                && noop_app_changed == 0,
            "unchanged swarm polls/RPCs must emit 0 deltas and 0 AppEvent::Changed, got orch={noop_orch_deltas} state={noop_state_changed} chat={noop_chat_deltas} app={noop_app_changed}"
        );

        let after_noop_get = remote_call(
            world,
            "swarm.get",
            json!({ "thread_id": thread_id, "swarm_id": swarm_id }),
        )?;
        let after_noop_swarm: SwarmGroupRecord =
            serde_json::from_value(after_noop_get["swarm"].clone())?;
        let after_noop_roster: Vec<AgentRunRecord> =
            serde_json::from_value(after_noop_get["roster"].clone())?;
        let after_noop_worker_updated: BTreeMap<String, u64> = after_noop_roster
            .iter()
            .map(|r| (r.id.clone(), r.updated_at))
            .collect();
        ensure!(
            after_noop_swarm.updated_at == baseline_swarm.updated_at
                && after_noop_worker_updated == baseline_worker_updated,
            "unchanged swarm polls/RPCs must NOT bump swarm.updated_at or any worker.updated_at"
        );

        // Now perform a genuine activity-only sidecar mutation on `worker-alpha` (`last_read_seq` 5 -> 6).
        world.advance(Duration::from_millis(250))?;
        let mut updated_members: Value = serde_json::from_str(&build_members_json(
            "Release Pipeline Swarm",
            false,
            &provider_sid_1,
        ))?;
        updated_members["members"]["worker-alpha"]["last_read_seq"] = json!(6);
        swarm_source.set_agy_raw_members(&provider_sid_1, updated_members.to_string());

        let changed_poll = world
            .server(REMOTE_HOST)
            .unwrap()
            .poll_swarm_observations(&raw_thread_id)?;
        ensure!(
            changed_poll > 0,
            "genuine worker activity change must apply changes on next poll"
        );
        let mut real_orch_deltas = 0usize;
        let mut real_app_changed = 0usize;
        while let Ok(ev) = push_rx.try_recv() {
            if matches!(ev, PushEvent::OrchestrationDelta { .. }) {
                real_orch_deltas += 1;
            }
        }
        while let Ok(ev) = app_rx.try_recv() {
            if matches!(ev, AppEvent::Changed { .. }) {
                real_app_changed += 1;
            }
        }
        ensure!(
            real_orch_deltas == 1 && real_app_changed == 0,
            "activity-only worker change must emit 1 OrchestrationDelta and 0 AppEvent::Changed, got orch={real_orch_deltas} app={real_app_changed}"
        );
        let after_change_get = remote_call(
            world,
            "swarm.get",
            json!({ "thread_id": thread_id, "swarm_id": swarm_id }),
        )?;
        let after_change_roster: Vec<AgentRunRecord> =
            serde_json::from_value(after_change_get["roster"].clone())?;
        let alpha_after = after_change_roster
            .iter()
            .find(|r| r.roster_name.as_deref() == Some("worker-alpha"))
            .context("worker-alpha missing after activity change")?;
        ensure!(
            alpha_after.latest_activity.as_deref() == Some("ws:share · seq #6")
                && alpha_after.updated_at > baseline_worker_updated[&alpha_after.id],
            "worker-alpha activity and updated_at must advance on real change: {alpha_after:?}"
        );
        let unchanged_others = after_change_roster
            .iter()
            .filter(|r| r.id != alpha_after.id)
            .all(|r| baseline_worker_updated.get(&r.id) == Some(&r.updated_at));
        ensure!(
            unchanged_others,
            "all 35 unchanged workers must keep their original updated_at when only worker-alpha changed"
        );

        // Drain any events from `swarm.get` above and prove the follow-up poll emits 0 deltas.
        world.advance(Duration::from_millis(250))?;
        let followup_poll = world
            .server(REMOTE_HOST)
            .unwrap()
            .poll_swarm_observations(&raw_thread_id)?;
        let mut followup_orch = 0usize;
        let mut followup_app = 0usize;
        while let Ok(ev) = push_rx.try_recv() {
            if matches!(ev, PushEvent::OrchestrationDelta { .. }) {
                followup_orch += 1;
            }
        }
        while let Ok(ev) = app_rx.try_recv() {
            if matches!(ev, AppEvent::Changed { .. }) {
                followup_app += 1;
            }
        }
        ensure!(
            followup_poll == 0 && followup_orch == 0 && followup_app == 0,
            "follow-up poll after real change must emit 0 deltas, got poll={followup_poll} orch={followup_orch} app={followup_app}"
        );
        // Restore baseline members.json for subsequent phases.
        swarm_source.set_agy_raw_members(
            &provider_sid_1,
            build_members_json("Release Pipeline Swarm", false, &provider_sid_1),
        );
        let _ = world
            .server(REMOTE_HOST)
            .unwrap()
            .poll_swarm_observations(&raw_thread_id)?;
        drop(push_rx);
        drop(app_rx);
        world.hit("agy_swarm.noop_poll_zero_delta_and_change_detection_verified");
        oracle.check_step_invariants(world)?;

        // ------------------------------------------------------------------
        // Phase 2: `acp.swarm.sidecar_torn_read` — torn trailing JSONL line
        //          skipped on first poll and recovered on next poll with 0 duplicates / 0 lost seqs.
        // ------------------------------------------------------------------
        swarm_source.append_agy_raw_board_line(
            &provider_sid_1,
            &json!({"seq":6,"agent":"worker-beta","text":"Completed wire folding tests","time":"2026-12-17 19:37:00","kind":"post"}).to_string(),
        );
        swarm_source.append_agy_raw_board_line(
            &provider_sid_1,
            &json!({"seq":7,"agent":"worker-alpha","text":"Ready for final merge check","time":"2026-12-17 19:37:15","kind":"post"}).to_string(),
        );

        // [B-SETUP] arm torn-read failpoint on remote-a
        world.failpoints(REMOTE_HOST).arm(
            FP_ACP_SWARM_SIDECAR_TORN_READ,
            FailpointAction::FailOnce("tear trailing board.jsonl line 7 mid-JSON".into()),
        );
        let torn_page = remote_call(
            world,
            "swarm.board.list",
            json!({
                "thread_id": thread_id,
                "swarm_id": swarm_id,
                "after_seq": 5,
                "limit": 20,
            }),
        )?;
        let torn_msgs: Vec<SwarmBoardMessageRecord> =
            serde_json::from_value(torn_page["messages"].clone())?;
        let torn_seqs: Vec<u64> = torn_msgs.iter().map(|m| m.seq).collect();
        ensure!(
            torn_seqs == vec![6] && torn_page["head_seq"].as_u64() == Some(6),
            "torn read must deliver complete line 6 and NOT advance past torn line 7, got: {torn_page}"
        );

        // Next poll after writer finishes flushing line 7 must recover seq 7 cleanly.
        let recovered_page = remote_call(
            world,
            "swarm.board.list",
            json!({
                "thread_id": thread_id,
                "swarm_id": swarm_id,
                "after_seq": 6,
                "limit": 20,
            }),
        )?;
        let rec_msgs: Vec<SwarmBoardMessageRecord> =
            serde_json::from_value(recovered_page["messages"].clone())?;
        let rec_seqs: Vec<u64> = rec_msgs.iter().map(|m| m.seq).collect();
        ensure!(
            rec_seqs == vec![7] && recovered_page["head_seq"].as_u64() == Some(7),
            "next poll after torn read must recover seq 7, got: {recovered_page}"
        );

        let full_board_7 = remote_call(
            world,
            "swarm.board.list",
            json!({
                "thread_id": thread_id,
                "swarm_id": swarm_id,
                "limit": 50,
            }),
        )?;
        let full_7: Vec<SwarmBoardMessageRecord> =
            serde_json::from_value(full_board_7["messages"].clone())?;
        let full_7_seqs: Vec<u64> = full_7.iter().map(|m| m.seq).collect();
        ensure!(
            full_7_seqs == vec![1, 2, 3, 4, 5, 6, 7],
            "expected contiguous board seqs 1..=7 with zero duplicates/gaps, got: {full_7_seqs:?}"
        );

        // Verify transient torn `members.json` preserves existing swarm status & roster.
        swarm_source.set_agy_raw_members(
            &provider_sid_1,
            "{\"title\":\"Release Pipeline Swarm\",\"members\":{\"worker-alpha\":".to_owned(),
        );
        let torn_members_swarm = remote_call(
            world,
            "swarm.get",
            json!({
                "thread_id": thread_id,
                "swarm_id": swarm_id,
            }),
        )?;
        let torn_roster: Vec<AgentRunRecord> =
            serde_json::from_value(torn_members_swarm["roster"].clone())?;
        let torn_status: SwarmStatus =
            serde_json::from_value(torn_members_swarm["swarm"]["status"].clone())?;
        ensure!(
            torn_roster.len() == 36 && torn_status == SwarmStatus::Active,
            "transient torn members.json must preserve existing roster (36) and Active status, got len={} status={torn_status:?}",
            torn_roster.len()
        );
        // Restore valid `members.json` before Phase 3 crash test.
        swarm_source.set_agy_raw_members(
            &provider_sid_1,
            build_members_json("Release Pipeline Swarm", false, &provider_sid_1),
        );

        world.hit("agy_swarm.sidecar_torn_read_recovered");
        oracle.check_step_invariants(world)?;

        // ------------------------------------------------------------------
        // Phase 3: `acp.swarm.crash_mid_swarm` — remote daemon bounce mid-swarm reconciles
        //          active runs/swarm cleanly + post-restart idempotent board catch-up by seq.
        // ------------------------------------------------------------------
        // [B-SETUP] arm mid-swarm crash failpoint on remote-a
        world.failpoints(REMOTE_HOST).arm(
            FP_ACP_SWARM_CRASH_MID_SWARM,
            FailpointAction::FailOnce("simulate abrupt crash mid-swarm observation".into()),
        );
        let crash_poll_res = world
            .server(REMOTE_HOST)
            .unwrap()
            .poll_swarm_observations(&raw_thread_id);
        ensure!(
            crash_poll_res.is_err(),
            "FP_ACP_SWARM_CRASH_MID_SWARM must fire during mid-swarm poll"
        );

        world.crash_server(REMOTE_HOST)?;
        world.advance(Duration::from_millis(150))?;
        world.bounce_server(REMOTE_HOST)?;
        world.client_clear_retry_backoff(REMOTE_HOST)?;
        world.client_reconnect(Some(REMOTE_HOST))?;
        wait_remote_connected(world)?;

        // Append seq 8 & 9 flushed across restart while members.json still has stale RUNNING entries.
        swarm_source.append_agy_raw_board_line(
            &provider_sid_1,
            &json!({"seq":8,"agent":"worker-beta","text":"Flushed final diff before restart","time":"2026-12-17 19:38:00","kind":"post"}).to_string(),
        );
        swarm_source.append_agy_raw_board_line(
            &provider_sid_1,
            &json!({"seq":9,"agent":"coordinator","text":"Restart catch-up marker","time":"2026-12-17 19:38:10","kind":"post"}).to_string(),
        );

        // Post-restart board catch-up must ingest 8 & 9 idempotently AND NOT resurrect dead workers.
        let post_crash_board = remote_call(
            world,
            "swarm.board.list",
            json!({
                "thread_id": thread_id,
                "swarm_id": swarm_id,
                "after_seq": 7,
                "limit": 20,
            }),
        )?;
        let pc_msgs: Vec<SwarmBoardMessageRecord> =
            serde_json::from_value(post_crash_board["messages"].clone())?;
        let pc_seqs: Vec<u64> = pc_msgs.iter().map(|m| m.seq).collect();
        ensure!(
            pc_seqs == vec![8, 9] && post_crash_board["head_seq"].as_u64() == Some(9),
            "post-restart catch-up must deliver seqs [8, 9], got: {post_crash_board}"
        );
        // Re-reading the whole board must be 100% idempotent (0 duplicates).
        let post_crash_all = remote_call(
            world,
            "swarm.board.list",
            json!({
                "thread_id": thread_id,
                "swarm_id": swarm_id,
                "limit": 50,
            }),
        )?;
        let pc_all: Vec<SwarmBoardMessageRecord> =
            serde_json::from_value(post_crash_all["messages"].clone())?;
        let pc_all_seqs: Vec<u64> = pc_all.iter().map(|m| m.seq).collect();
        ensure!(
            pc_all_seqs == vec![1, 2, 3, 4, 5, 6, 7, 8, 9],
            "post-restart board must have exact seqs 1..=9 with zero duplicates, got: {pc_all_seqs:?}"
        );

        let post_crash_swarm = remote_call(
            world,
            "swarm.get",
            json!({
                "thread_id": thread_id,
                "swarm_id": swarm_id,
            }),
        )?;
        let pc_roster: Vec<AgentRunRecord> =
            serde_json::from_value(post_crash_swarm["roster"].clone())?;
        ensure!(
            pc_roster.iter().all(|r| !r.status.is_active()),
            "no swarm worker may remain active on a dead session after crash reconciliation"
        );
        let pc_swarm_status: SwarmStatus =
            serde_json::from_value(post_crash_swarm["swarm"]["status"].clone())?;
        ensure!(
            pc_swarm_status == SwarmStatus::Cancelled,
            "swarm status must reconcile to Cancelled on crash, got: {pc_swarm_status:?}"
        );
        world.hit("agy_swarm.crash_mid_swarm_and_board_catchup_verified");
        oracle.check_step_invariants(world)?;

        // ------------------------------------------------------------------
        // Phase 4: ACP v2 `subagent_update` + `session_message` / `session_message_chunk`
        //          forward-compatibility path + stale `RUNNING` members.json non-resurrection
        //          across Turn 2 + single pinned SwarmAnchor invariant.
        // ------------------------------------------------------------------
        // Deliberately keep stale `RUNNING` entries in `members.json` (`all_terminal = false`)
        // across Turn 2 to prove a live Turn 2 NEVER resurrects `Stopped` workers inside the
        // already-terminal (`Cancelled`) swarm!
        let oversized_chunk = format!(
            "Auditing ACP v2 session messages with long bounded payload: {}",
            "segment-".repeat(60)
        );
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                // Coarse `invoke_subagent` parent run at depth 1.
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-v2-parent",
                    "title": "invoke_subagent",
                    "status": "running",
                    "rawInput": {
                        "role": "lead-reviewer",
                        "task": "Coordinate ACP v2 review"
                    }
                }),
                // ACP v2 `subagent_update` nested under `tc-v2-parent` with `childSessionId` + nested step.
                json!({
                    "sessionUpdate": "subagent_update",
                    "childSessionId": "v2-child-session-1",
                    "parentRunId": "tc-v2-parent",
                    "role": "security-auditor",
                    "model": "gemini-4-neon-high",
                    "status": "running",
                    "task": "Inspect ACP v2 frame normalization",
                    "update": {
                        "toolCallId": "v2-step-read-1",
                        "kind": "read",
                        "title": "read_file",
                        "status": "completed",
                        "detail": "crates/acp/src/normalize_agy.rs"
                    }
                }),
                // Two distinct ACP v2 `session_message_chunk` frames WITHOUT explicit `messageId`
                // in the same ms (proving deterministic hash prevents step_id overwrite) + detail bound.
                json!({
                    "sessionUpdate": "session_message_chunk",
                    "fromSessionId": "v2-child-session-1",
                    "content": { "type": "text", "text": oversized_chunk }
                }),
                json!({
                    "sessionUpdate": "session_message_chunk",
                    "fromSessionId": "v2-child-session-1",
                    "content": { "type": "text", "text": "Second distinct chunk in same ms." }
                }),
                json!({
                    "sessionUpdate": "session_message",
                    "messageId": "v2-msg-final-1",
                    "fromSessionId": "v2-child-session-1",
                    "content": "ACP v2 child transcript audit complete."
                }),
                // ACP v2 `session_message` scoped to swarm -> board seq 10 (must pin SwarmAnchor to aid1!).
                json!({
                    "sessionUpdate": "session_message",
                    "swarmId": provider_sid_1,
                    "seq": 10,
                    "fromSessionId": "v2-child-session-1",
                    "content": "@coordinator ACP v2 session_message landed on swarm board."
                }),
                // Complete child and parent cleanly.
                json!({
                    "sessionUpdate": "subagent_update",
                    "childSessionId": "v2-child-session-1",
                    "parentRunId": "tc-v2-parent",
                    "status": "completed",
                    "summary": "ACP v2 audit passed"
                }),
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-v2-parent",
                    "status": "completed",
                    "rawOutput": { "summary": "Lead review complete" }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "ACP v2 verification complete." }
                }),
            ],
            ..SimAcpScriptedTurn::default()
        });

        let send2 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": thread_id,
                "client_request_key": format!("agy-swarm-turn-2-v2-{seed}"),
                "text": "Run ACP v2 forward-compat subagent check",
            }),
        )?;
        let aid2 = send2["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for turn 2")?
            .to_owned();
        let raw_aid2 = unqualified_entity_id(&aid2).to_owned();

        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll server DB for turn 2 completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": raw_thread_id, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_aid2 && m.status == ChatMessageStatus::Completed))
        })?;

        let runs_v2_val = remote_call(
            world,
            "agent.runs.list",
            json!({
                "thread_id": thread_id,
                "message_id": aid2,
                "include_nested": true,
            }),
        )?;
        let runs_v2: Vec<AgentRunRecord> = serde_json::from_value(runs_v2_val["runs"].clone())?;
        let child_v2 = runs_v2
            .iter()
            .find(|r| r.provider_session_id.as_deref() == Some("v2-child-session-1"))
            .context("ACP v2 child run missing from agent.runs.list")?;
        ensure!(
            child_v2.origin == AgentRunOrigin::AcpV2Subagent
                && child_v2.visibility_tier == SubagentVisibilityTier::FullTranscript
                && child_v2.depth == 2
                && child_v2.status == AgentRunStatus::Completed,
            "unexpected ACP v2 child run state: {child_v2:?}"
        );

        let child_v2_tx = remote_call(
            world,
            "agent.run.transcript",
            json!({
                "thread_id": thread_id,
                "run_id": child_v2.id,
                "limit": 20,
            }),
        )?;
        let child_v2_items: Vec<ChildTranscriptItem> =
            serde_json::from_value(child_v2_tx["items"].clone())?;
        let chunk_count = child_v2_items
            .iter()
            .filter(|i| i.kind == "session_message_chunk")
            .count();
        ensure!(
            child_v2_items.len() >= 4
                && chunk_count == 2
                && child_v2_items.iter().any(|i| i.kind == "session_message")
                && child_v2_items
                    .iter()
                    .all(|i| i.detail.as_deref().is_none_or(|d| d.chars().count() <= 256)),
            "expected nested step + 2 distinct bounded session_message_chunks + session_message, got: {child_v2_items:?}"
        );

        let board_v2 = remote_call(
            world,
            "swarm.board.list",
            json!({
                "thread_id": thread_id,
                "swarm_id": swarm_id,
                "after_seq": 9,
                "limit": 10,
            }),
        )?;
        let v2_board_msgs: Vec<SwarmBoardMessageRecord> =
            serde_json::from_value(board_v2["messages"].clone())?;
        ensure!(
            v2_board_msgs.len() == 1 && v2_board_msgs[0].seq == 10,
            "expected ACP v2 session_message board post seq 10, got: {board_v2}"
        );

        // Verify Turn 2 did NOT resurrect any Stopped worker inside the terminal Cancelled swarm,
        // and did NOT spawn a duplicate SwarmAnchor on aid2 (single SwarmAnchor pinned to aid1).
        let post_t2_swarm = remote_call(
            world,
            "swarm.get",
            json!({
                "thread_id": thread_id,
                "swarm_id": swarm_id,
            }),
        )?;
        let post_t2_roster: Vec<AgentRunRecord> =
            serde_json::from_value(post_t2_swarm["roster"].clone())?;
        ensure!(
            post_t2_roster.iter().all(|r| !r.status.is_active()),
            "Turn 2 with stale RUNNING members.json must NOT resurrect Stopped workers inside a Cancelled swarm"
        );
        let msgs_after_t2: Vec<ChatMessage> = serde_json::from_value(
            remote_call(
                world,
                "chat.messages.list",
                json!({ "thread_id": thread_id, "limit": 50 }),
            )?["messages"]
                .clone(),
        )?;
        let total_anchors: usize = msgs_after_t2
            .iter()
            .flat_map(|m| m.parts.iter())
            .filter(|p| matches!(p, ChatContentPart::SwarmAnchor { .. }))
            .count();
        ensure!(
            total_anchors == 1,
            "expected exactly 1 pinned SwarmAnchor across multi-turn thread, got {total_anchors}"
        );
        world.hit("agy_swarm.acp_v2_forward_compat_verified");

        // ------------------------------------------------------------------
        // Phase 5: `swarm.list` RPC verification across active + completed/cancelled swarms
        //          (thread-scoped, workspace-wide, active-first ordering, `include_completed`, `limit`).
        // ------------------------------------------------------------------
        let thread_2_id = remote_call(
            world,
            "chat.thread.create",
            json!({
                "title": "Second Swarm Thread",
                "acp_agent": "agy",
            }),
        )?["thread"]["id"]
            .as_str()
            .context("chat.thread.create must return thread_2.id")?
            .to_owned();
        let raw_thread_2_id = unqualified_entity_id(&thread_2_id).to_owned();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-swarm2-title",
                    "title": "swarm",
                    "status": "completed",
                    "rawInput": {
                        "action": "title",
                        "title": "Second Active Swarm"
                    }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Second swarm active." }
                }),
            ],
            ..Default::default()
        });
        let send2 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": thread_2_id,
                "client_request_key": format!("agy-swarm-thread2-{seed}"),
                "text": "Start second swarm",
            }),
        )?;
        let aid2_t2 = send2["assistant_message_id"]
            .as_str()
            .context("assistant_message_id missing for thread 2")?
            .to_owned();
        let raw_aid2_t2 = unqualified_entity_id(&aid2_t2).to_owned();
        world.wait_until(10_000, |w| {
            let srv = w.server(REMOTE_HOST).unwrap();
            let msgs = srv.call(
                "chat.messages.list",
                json!({ "thread_id": raw_thread_2_id, "limit": 10 }),
            )?;
            let list: Vec<ChatMessage> = serde_json::from_value(msgs["messages"].clone())?;
            Ok(list
                .iter()
                .any(|m| m.id == raw_aid2_t2 && m.status == ChatMessageStatus::Completed))
        })?;
        let provider_sid_2 = {
            let snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
            snap.acp_sessions
                .iter()
                .find(|s| s.thread_id == raw_thread_2_id)
                .and_then(|s| s.provider_session_id.clone())
                .context("expected ACP session id for thread 2")?
        };
        swarm_source.set_agy_raw_files(
            &provider_sid_2,
            Some(
                json!({
                    "version": 1,
                    "backend": "local",
                    "swarm_id": "swarm-two-ref",
                })
                .to_string(),
            ),
            Some(
                json!({
                    "title": "Second Active Swarm",
                    "members": {
                        "worker-live": {
                            "conversation_id": "worker-conv-live",
                            "role": "worker",
                            "desired_state": "RUNNING",
                            "workspace_mode": "share",
                            "workspace_path": "/sim/wt/worker-live",
                            "phase": "RUNNING",
                            "wake_mode": "working"
                        }
                    }
                })
                .to_string(),
            ),
            None,
            None,
        );

        // Thread-scoped `swarm.list` on thread_2 triggers sidecar poll and returns active swarm_2.
        let t2_swarms: Vec<SwarmGroupRecord> = serde_json::from_value(
            remote_call(world, "swarm.list", json!({ "thread_id": thread_2_id }))?["swarms"]
                .clone(),
        )?;
        ensure!(
            t2_swarms.len() == 1 && t2_swarms[0].status == SwarmStatus::Active,
            "expected 1 active swarm on thread_2, got: {t2_swarms:?}"
        );
        let swarm_2_id = unqualified_entity_id(&t2_swarms[0].id).to_owned();

        // Thread-scoped `swarm.list` on thread_1 (Cancelled): included by default, hidden when include_completed=false.
        let t1_all: Vec<SwarmGroupRecord> = serde_json::from_value(
            remote_call(world, "swarm.list", json!({ "thread_id": thread_id }))?["swarms"].clone(),
        )?;
        let t1_active_only: Vec<SwarmGroupRecord> = serde_json::from_value(
            remote_call(
                world,
                "swarm.list",
                json!({ "thread_id": thread_id, "include_completed": false }),
            )?["swarms"]
                .clone(),
        )?;
        ensure!(
            t1_all.len() == 1
                && unqualified_entity_id(&t1_all[0].id) == swarm_id
                && t1_all[0].status == SwarmStatus::Cancelled
                && t1_active_only.is_empty(),
            "thread_1 swarm.list filter mismatch: all={t1_all:?}, active={t1_active_only:?}"
        );

        // Workspace-wide `swarm.list` (omitted thread_id): active swarm_2 MUST sort before cancelled swarm_1,
        // `include_completed: false` returns only active swarm_2, and `limit: 1` caps deterministically.
        let ws_all: Vec<SwarmGroupRecord> =
            serde_json::from_value(remote_call(world, "swarm.list", json!({}))?["swarms"].clone())?;
        ensure!(
            ws_all.len() == 2
                && unqualified_entity_id(&ws_all[0].id) == swarm_2_id
                && ws_all[0].status == SwarmStatus::Active
                && unqualified_entity_id(&ws_all[1].id) == swarm_id
                && ws_all[1].status == SwarmStatus::Cancelled,
            "workspace-wide swarm.list must sort active before terminal: {ws_all:?}"
        );
        let ws_active_only: Vec<SwarmGroupRecord> = serde_json::from_value(
            remote_call(world, "swarm.list", json!({ "include_completed": false }))?["swarms"]
                .clone(),
        )?;
        ensure!(
            ws_active_only.len() == 1 && unqualified_entity_id(&ws_active_only[0].id) == swarm_2_id,
            "workspace-wide swarm.list include_completed=false mismatch: {ws_active_only:?}"
        );
        let ws_limited: Vec<SwarmGroupRecord> = serde_json::from_value(
            remote_call(world, "swarm.list", json!({ "limit": 1 }))?["swarms"].clone(),
        )?;
        ensure!(
            ws_limited.len() == 1 && unqualified_entity_id(&ws_limited[0].id) == swarm_2_id,
            "workspace-wide swarm.list limit=1 mismatch: {ws_limited:?}"
        );

        // Verify `workspace_path` / `workspace_mode` on thread_2's live worker too.
        let swarm_2_detail = remote_call(
            world,
            "swarm.get",
            json!({ "thread_id": thread_2_id, "swarm_id": swarm_2_id }),
        )?;
        let roster_2: Vec<AgentRunRecord> =
            serde_json::from_value(swarm_2_detail["roster"].clone())?;
        ensure!(
            roster_2.len() == 1
                && roster_2[0].workspace_mode.as_deref() == Some("share")
                && roster_2[0].workspace_path.as_deref() == Some("/sim/wt/worker-live"),
            "expected thread_2 worker workspace fields, got: {roster_2:?}"
        );

        // Transition thread_2's worker to `Waiting` (`wake_mode: "mentions"`) and verify:
        // 1. Swarm status transitions `Active -> Waiting` cleanly and emits `OrchestrationDelta` + `AppEvent::Changed` (badge count 1 -> 0).
        // 2. Subsequent polls while `Waiting` do NOT ping-pong back to `Active` and emit 0 deltas / 0 writes.
        // [B-ORACLE] Direct server push-stream observation for Waiting-state delta check.
        let mut t2_push_rx = world.server(REMOTE_HOST).unwrap().subscribe_push();
        let t2_app_rx = world.server(REMOTE_HOST).unwrap().subscribe();
        world.advance(Duration::from_millis(250))?;
        swarm_source.set_agy_raw_members(
            &provider_sid_2,
            json!({
                "title": "Second Active Swarm",
                "members": {
                    "worker-live": {
                        "conversation_id": "worker-conv-live",
                        "role": "worker",
                        "desired_state": "RUNNING",
                        "workspace_mode": "share",
                        "workspace_path": "/sim/wt/worker-live",
                        "phase": "RUNNING",
                        "wake_mode": "mentions"
                    }
                }
            })
            .to_string(),
        );
        let t2_wait_detail = remote_call(
            world,
            "swarm.get",
            json!({ "thread_id": thread_2_id, "swarm_id": swarm_2_id }),
        )?;
        let t2_wait_swarm: SwarmGroupRecord =
            serde_json::from_value(t2_wait_detail["swarm"].clone())?;
        let t2_wait_roster: Vec<AgentRunRecord> =
            serde_json::from_value(t2_wait_detail["roster"].clone())?;
        ensure!(
            t2_wait_swarm.status == SwarmStatus::Waiting
                && t2_wait_roster.len() == 1
                && t2_wait_roster[0].status == AgentRunStatus::Waiting,
            "expected thread_2 swarm and worker to transition cleanly to Waiting: swarm={t2_wait_swarm:?} roster={t2_wait_roster:?}"
        );
        // Regression: a member with `phase: "RUNNING"` and omitted `wake_mode` (alive/parked,
        // not actively executing a turn) must map to `Waiting`, never `Running`, and must not
        // increment `swarm_working` (verified via both sidecar parser and live badge).
        let parked_parsed = canban_runtimes::agy_swarm::parse_agy_members(
            &json!({
                "title": "Parked Check",
                "members": {
                    "coordinator": {
                        "conversation_id": "coord-parked",
                        "role": "coordinator",
                        "phase": "RUNNING",
                        "wake_mode": "working"
                    },
                    "worker-parked": {
                        "conversation_id": "worker-conv-parked",
                        "role": "worker",
                        "phase": "RUNNING"
                    }
                }
            })
            .to_string(),
        )?;
        let parked_worker = parked_parsed
            .members
            .iter()
            .find(|m| m.name == "worker-parked")
            .context("worker-parked missing from parsed members")?;
        ensure!(
            parked_worker.status == AgentRunStatus::Waiting
                && parked_parsed.inferred_status == SwarmStatus::Waiting,
            "phase=RUNNING without wake_mode=working must map to Waiting (got worker={:?}, swarm={:?})",
            parked_worker.status,
            parked_parsed.inferred_status
        );
        let t2_wait_snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
        let t2_wait_badge = t2_wait_snap
            .chat_threads
            .iter()
            .find(|t| unqualified_entity_id(&t.id) == raw_thread_2_id)
            .and_then(|t| t.active_orchestration.as_ref())
            .context("expected active_orchestration badge on waiting thread_2")?;
        ensure!(
            t2_wait_badge.swarm_working == 0 && t2_wait_badge.swarm_total == 1,
            "waiting swarm must report swarm_working=0, got {}/{}",
            t2_wait_badge.swarm_working,
            t2_wait_badge.swarm_total
        );
        let mut wait_orch = 0usize;
        let mut wait_app = 0usize;
        while let Ok(ev) = t2_push_rx.try_recv() {
            if matches!(ev, PushEvent::OrchestrationDelta { .. }) {
                wait_orch += 1;
            }
        }
        while let Ok(ev) = t2_app_rx.try_recv() {
            if matches!(ev, AppEvent::Changed { topic: "chat", .. }) {
                wait_app += 1;
            }
        }
        ensure!(
            wait_orch == 1 && wait_app == 1,
            "Active -> Waiting badge transition must emit 1 OrchestrationDelta and 1 AppEvent::Changed(chat), got orch={wait_orch} app={wait_app}"
        );
        world.advance(Duration::from_millis(250))?;
        let t2_wait_noop = world
            .server(REMOTE_HOST)
            .unwrap()
            .poll_swarm_observations(&raw_thread_2_id)?;
        let t2_wait_again = remote_call(
            world,
            "swarm.get",
            json!({ "thread_id": thread_2_id, "swarm_id": swarm_2_id }),
        )?;
        let t2_wait_swarm_2: SwarmGroupRecord =
            serde_json::from_value(t2_wait_again["swarm"].clone())?;
        let t2_wait_roster_2: Vec<AgentRunRecord> =
            serde_json::from_value(t2_wait_again["roster"].clone())?;
        let mut wait_noop_orch = 0usize;
        let mut wait_noop_app = 0usize;
        while let Ok(ev) = t2_push_rx.try_recv() {
            if matches!(ev, PushEvent::OrchestrationDelta { .. }) {
                wait_noop_orch += 1;
            }
        }
        while let Ok(ev) = t2_app_rx.try_recv() {
            if matches!(ev, AppEvent::Changed { .. }) {
                wait_noop_app += 1;
            }
        }
        ensure!(
            t2_wait_noop == 0
                && wait_noop_orch == 0
                && wait_noop_app == 0
                && t2_wait_swarm_2.status == SwarmStatus::Waiting
                && t2_wait_swarm_2.updated_at == t2_wait_swarm.updated_at
                && t2_wait_roster_2[0].updated_at == t2_wait_roster[0].updated_at,
            "Waiting swarm must stay steady with 0 deltas and unchanged updated_at across repeated polls"
        );
        drop(t2_push_rx);
        drop(t2_app_rx);

        // Complete thread_2's swarm cleanly so `include_completed=false` becomes empty before quiescence.
        swarm_source.set_agy_raw_files(
            &provider_sid_2,
            Some(
                json!({
                    "version": 1,
                    "backend": "local",
                    "swarm_id": "swarm-two-ref",
                })
                .to_string(),
            ),
            Some(
                json!({
                    "title": "Second Active Swarm",
                    "members": {
                        "worker-live": {
                            "conversation_id": "worker-conv-live",
                            "role": "worker",
                            "desired_state": "COMPLETED",
                            "workspace_mode": "share",
                            "workspace_path": "/sim/wt/worker-live",
                            "phase": "COMPLETED",
                            "wake_mode": "working"
                        }
                    }
                })
                .to_string(),
            ),
            None,
            None,
        );
        let t2_done: Vec<SwarmGroupRecord> = serde_json::from_value(
            remote_call(world, "swarm.list", json!({ "thread_id": thread_2_id }))?["swarms"]
                .clone(),
        )?;
        let ws_none_active: Vec<SwarmGroupRecord> = serde_json::from_value(
            remote_call(world, "swarm.list", json!({ "include_completed": false }))?["swarms"]
                .clone(),
        )?;
        ensure!(
            t2_done.len() == 1
                && t2_done[0].status == SwarmStatus::Completed
                && ws_none_active.is_empty(),
            "completed thread_2 swarm must settle and exit include_completed=false: done={t2_done:?}, active={ws_none_active:?}"
        );
        world.hit("agy_swarm.swarm_list_and_workspace_verified");

        // ------------------------------------------------------------------
        // Phase 6: Swarm crash/restart -> `continue` -> live `chat.steer` ->
        //          coordinator reply -> reload & verify strict causal ordering
        //          (zero 4<->5 message order inversion after reload).
        // ------------------------------------------------------------------
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Swarm coordinator running before unexpected exit..." }
            })],
            inject_mid_stream_eof: true,
            ..SimAcpScriptedTurn::default()
        });
        let crash_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": thread_2_id,
                "client_request_key": format!("agy-swarm-p6-crash-{seed}"),
                "text": "Run swarm release verification",
            }),
        )?;
        let crash_asst = unqualified_entity_id(
            crash_send["assistant_message_id"]
                .as_str()
                .context("Phase 6 crash assistant_message_id missing")?,
        )
        .to_owned();
        world.wait_until(10_000, |w| {
            let srv = w.server(REMOTE_HOST).unwrap();
            let msgs: Vec<ChatMessage> = serde_json::from_value(
                srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_thread_2_id, "limit": 50 }),
                )?["messages"]
                    .clone(),
            )?;
            Ok(msgs
                .iter()
                .any(|m| m.id == crash_asst && m.status == ChatMessageStatus::Failed))
        })?;

        // User sends `continue` (reloading `provider_sid_2` via `session/load`), then steers
        // mid-execution while the coordinator is streaming.
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Swarm coordinator continuing after restart... " }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "never unsteered swarm tail" }
                }),
            ],
            inter_chunk_delay_ms: 800,
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Swarm coordinator steered reply after restart." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let continue_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": thread_2_id,
                "client_request_key": format!("agy-swarm-p6-continue-{seed}"),
                "text": "continue",
            }),
        )?;
        let continue_user_id = unqualified_entity_id(
            continue_send["message"]["id"]
                .as_str()
                .context("Phase 6 continue message.id missing")?,
        )
        .to_owned();
        world.wait_until(10_000, |w| {
            let srv = w.server(REMOTE_HOST).unwrap();
            let phase_ok = srv
                .live_acp_session_phase(&raw_thread_2_id)
                .is_some_and(|p| p.can_native_steer());
            let msgs: Vec<ChatMessage> = serde_json::from_value(
                srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_thread_2_id, "limit": 50 }),
                )?["messages"]
                    .clone(),
            )?;
            let saw_chunk = msgs.iter().any(|m| {
                m.parts.iter().any(|p| {
                    matches!(p, ChatContentPart::Text { text } if text.contains("Swarm coordinator continuing after restart..."))
                })
            });
            Ok(phase_ok && saw_chunk)
        })?;

        let steer_res = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": thread_2_id,
                "client_request_key": format!("agy-swarm-p6-steer-{seed}"),
                "text": "Focus on post-restart coordinator summary",
            }),
        )?;
        ensure!(
            steer_res["steered"].as_bool() == Some(true)
                && steer_res["native_steer"].as_bool() == Some(true)
                && steer_res["cancelled_previous"].as_bool() == Some(false),
            "Phase 6 expected Agy native prompt-steer on swarm thread after restart: {steer_res}"
        );
        let steer_user_id = unqualified_entity_id(
            steer_res["message"]["id"]
                .as_str()
                .context("Phase 6 steer message.id missing")?,
        )
        .to_owned();

        world.wait_until(10_000, |w| {
            let srv = w.server(REMOTE_HOST).unwrap();
            let msgs: Vec<ChatMessage> = serde_json::from_value(
                srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_thread_2_id, "limit": 50 }),
                )?["messages"]
                    .clone(),
            )?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let has_reply = msgs.iter().any(|m| {
                m.sender_kind != canban_bots::ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && m.parts.iter().any(|p| {
                        matches!(p, ChatContentPart::Text { text } if text.contains("Swarm coordinator steered reply after restart."))
                    })
            });
            Ok(!any_streaming && has_reply)
        })?;

        // Reload via remote RPC (simulating thread switch & return) and assert strict causal order.
        let reloaded_p6: Vec<ChatMessage> = serde_json::from_value(
            remote_call(
                world,
                "chat.messages.list",
                json!({ "thread_id": thread_2_id, "limit": 50 }),
            )?["messages"]
                .clone(),
        )?;
        let msg_text = |m: &ChatMessage| -> String {
            m.parts
                .iter()
                .filter_map(|p| match p {
                    ChatContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        };
        let continue_seq = reloaded_p6
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == continue_user_id)
            .context("Phase 6 continue user message missing after reload")?
            .sequence;
        let steer_seq = reloaded_p6
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == steer_user_id)
            .context("Phase 6 steer user message missing after reload")?
            .sequence;
        let steered_reply = reloaded_p6
            .iter()
            .find(|m| {
                m.sender_kind != canban_bots::ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains("Swarm coordinator steered reply after restart.")
            })
            .context("Phase 6 steered coordinator reply missing after reload")?;
        ensure!(
            continue_seq < steer_seq && steer_seq < steered_reply.sequence,
            "Phase 6 AGY SWARM CAUSAL ORDER INVERSION after reload: continue.seq={continue_seq}, steer.seq={steer_seq}, steered_reply.seq={} (reply_id={:?}, steer_id={:?}, tail={:?})",
            steered_reply.sequence,
            steered_reply.id,
            steer_user_id,
            reloaded_p6
                .iter()
                .rev()
                .take(6)
                .rev()
                .map(|m| format!(
                    "seq={} id={} kind={:?} status={:?} text={:?}",
                    m.sequence,
                    m.id,
                    m.sender_kind,
                    m.status,
                    msg_text(m)
                ))
                .collect::<Vec<_>>()
        );
        ensure!(
            reloaded_p6
                .last()
                .is_some_and(|m| unqualified_entity_id(&m.id) != steer_user_id),
            "Phase 6 left dangling unanswered steer message at tail of swarm thread after reload"
        );
        world.hit("agy_swarm.crash_continue_steer_causal_order_verified");

        oracle.check_step_invariants(world)?;
        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
