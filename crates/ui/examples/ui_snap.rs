//! Dev-only deterministic UI visual snapshot runner for Canban Desktop (NSH).
//!
//! Renders full-window Light and Dark offscreen PNGs of Canban's primary views
//! against a 100% deterministic, zero-network, fixed-clock fixture backend
//! (never touches `~/.canban`, zero `SystemTime::now()` / `Utc::now()`).
//!
//! Also supports `--dump-fixture-json <path>` so the Mobile WebUI Playwright
//! capture script consumes the exact same fixture payloads.

use anyhow::{Context, Result, bail};
use canban_types::{
    ActivityBucket, ActivityDetail, ActivityKind, ActivitySegment, AgentBucketStat, AgentWorkData,
    CacheBustThreadStat, Card, CardEffortSample, CardEventSummary, Config, ContextPressureStat,
    DwellBucketTotals, DwellData, DwellLane, Event, HostSummary, Project, ProjectActivityTotals,
    ReviewCommentOrigin, ReviewCommentStatus, ReviewDraft, ReviewDraftComment, ReviewRunMeta,
    ReviewSeverity, Snapshot, Stage, TaskEffortResponse, TurnDecayBucket, Workflow, WorkflowColumn,
    WorkflowDefinition, WorkflowRevision, WorkflowRun, WorkflowSource, WorkspaceBinding,
    WorkspaceSettings,
};
use canban_ui::{
    backend::{BackendEvent, UiBackend},
    presenter::Ui,
};
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

/// Fixed deterministic wall-clock anchor: `2026-04-15T12:00:00Z` (ms).
const FIXED_NOW_MS: u64 = 1_776_254_400_000;
const HOUR_MS: u64 = 3_600_000;
const DAY_MS: u64 = 86_400_000;

const PROJECT_ID: &str = "proj-canban-core";
const PROJECT_DIR: &str = "/workspace/canban-core";
const CARD_PROOF_ID: &str = "card-proof-42";
const CARD_DEV_ID: &str = "card-dev-41";
const CARD_BACKLOG_ID: &str = "card-backlog-43";
const CARD_DONE_1_ID: &str = "card-done-39";
const CARD_DONE_2_ID: &str = "card-done-40";
const BOT_MAIN_ID: &str = "main";
const THREAD_BOT_ID: &str = "thread:bot:main";
const THREAD_CARD_ID: &str = "thread:card:card-proof-42";

const DESKTOP_PAGES: &[&str] = &[
    "board",
    "task-proof",
    "diff-review",
    "workbench-notes",
    "insights",
    "workflow-studio",
    "chats",
    "ui-kit-gallery",
];

const SCHEMA_16_WORKFLOW_YAML: &str = r#"schema: 16
id: delivery:proj-canban-core
name: Delivery Pipeline
max_reworks: 3
columns:
  - id: backlog
    name: Backlog
  - id: develop
    name: Develop
  - id: review
    name: Review
on:
  develop:
    event: card.column_entered
    start_at: implement
    match:
      column: develop
    enabled: true
  review:
    event: card.column_entered
    start_at: ship
    match:
      column: review
    enabled: true
steps:
  - id: implement
    uses: agent
    with:
      instruction: Implement the scoped change with deterministic tests and clean error handling.
    next: verify_checks
  - id: verify_checks
    uses: script
    run: mise run check && mise run lint
    timeout_seconds: 180
    next: parallel_review
  - id: parallel_review
    uses: parallel
    with:
      branches:
        - id: security-audit
          instruction: Audit diff for auth, path traversal, and injection boundaries.
        - id: style-review
          instruction: Verify flat hierarchy, token usage, and concise English copy.
    next: review_gate
  - id: review_gate
    uses: condition
    max_reworks: 2
    with:
      pointer: /outputs/verify_checks/exit_code
      equals: 0
      then: move_review
      otherwise: implement
  - id: move_review
    uses: card.move
    with:
      column: review
  - id: ship
    uses: deliver
    with:
      target_branch: main
      strategy: rebase
      sync_upstream: true
      batch_size: 5
"#;

#[derive(Clone, Debug)]
struct SnapConfig {
    out_dir: PathBuf,
    pages: Vec<String>,
    themes: Vec<String>,
    width: i32,
    height: i32,
    dump_fixture_json: Option<PathBuf>,
}

static SNAP_CONFIG: OnceLock<SnapConfig> = OnceLock::new();
static SNAP_MANIFEST: OnceLock<Mutex<Vec<Value>>> = OnceLock::new();
static SNAP_ERROR: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn parse_args() -> Result<SnapConfig> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut out_dir = PathBuf::from("/tmp/canban-ui-snap");
    let mut pages_raw: Option<String> = None;
    let mut theme_raw = String::from("both");
    let mut width = 1440i32;
    let mut height = 900i32;
    let mut dump_fixture_json = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                i += 1;
                out_dir = PathBuf::from(args.get(i).context("--out requires a directory path")?);
            }
            "--page" | "--pages" => {
                i += 1;
                pages_raw = Some(args.get(i).context("--page requires a page name")?.clone());
            }
            "--theme" => {
                i += 1;
                theme_raw = args
                    .get(i)
                    .context("--theme requires light|dark|both")?
                    .clone();
            }
            "--width" => {
                i += 1;
                width = args
                    .get(i)
                    .context("--width requires an integer")?
                    .parse()?;
            }
            "--height" => {
                i += 1;
                height = args
                    .get(i)
                    .context("--height requires an integer")?
                    .parse()?;
            }
            "--dump-fixture-json" => {
                i += 1;
                dump_fixture_json = Some(PathBuf::from(
                    args.get(i).context("--dump-fixture-json requires a path")?,
                ));
            }
            "--dump-only" => {}
            other => bail!("Unknown argument: {other}"),
        }
        i += 1;
    }

    let pages = match pages_raw {
        Some(raw) => raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        None => DESKTOP_PAGES.iter().map(|s| (*s).to_owned()).collect(),
    };
    for p in &pages {
        if !DESKTOP_PAGES.contains(&p.as_str()) {
            bail!(
                "Unknown desktop page '{p}'. Valid pages: {}",
                DESKTOP_PAGES.join(", ")
            );
        }
    }

    let themes = match theme_raw.to_ascii_lowercase().as_str() {
        "light" => vec!["light".to_owned()],
        "dark" => vec!["dark".to_owned()],
        "both" => vec!["dark".to_owned(), "light".to_owned()],
        other => bail!("Invalid --theme '{other}'. Expected light, dark, or both"),
    };

    Ok(SnapConfig {
        out_dir,
        pages,
        themes,
        width,
        height,
        dump_fixture_json,
    })
}

fn theme_id_for(label: &str) -> &'static str {
    if label == "light" { "paper" } else { "canban" }
}

/// Deterministic fixture bundle shared by Desktop NSH and Mobile WebUI.
struct FixtureData {
    snapshot: Snapshot,
    workflow_sources: Value,
    git_refs: Value,
    git_compare: Value,
    chat_messages: BTreeMap<String, Vec<Value>>,
    acp_runtimes: Value,
    insights_events: Vec<Event>,
    task_effort: TaskEffortResponse,
    log_files: BTreeMap<String, String>,
}

impl FixtureData {
    fn build() -> Result<Self> {
        let doc = canban_workflow_engine::source::parse(SCHEMA_16_WORKFLOW_YAML)
            .context("parse schema 16 workflow fixture")?;
        let wf_def: WorkflowDefinition = doc.compile().context("compile schema 16 workflow")?;
        let wf_hash = canban_context::digest(SCHEMA_16_WORKFLOW_YAML.as_bytes());
        let wf_rev_id = "wfrev-delivery-16".to_owned();

        let wf_source = WorkflowSource {
            host_id: "local".into(),
            id: "wfsrc-delivery".into(),
            project_id: PROJECT_ID.into(),
            filename: "development.yaml".into(),
            workflow_id: format!("delivery:{PROJECT_ID}"),
            revision: 3,
            hash: wf_hash.clone(),
            revision_id: wf_rev_id.clone(),
            enabled: true,
            columns: vec![
                WorkflowColumn {
                    id: "backlog".into(),
                    name: "Backlog".into(),
                },
                WorkflowColumn {
                    id: "develop".into(),
                    name: "Develop".into(),
                },
                WorkflowColumn {
                    id: "review".into(),
                    name: "Review".into(),
                },
            ],
            rules: BTreeMap::new(),
        };

        let wf_revision = WorkflowRevision {
            host_id: "local".into(),
            id: wf_rev_id,
            project_id: PROJECT_ID.into(),
            workflow_id: format!("delivery:{PROJECT_ID}"),
            revision: 3,
            definition: wf_def.clone(),
            source_yaml: Some(SCHEMA_16_WORKFLOW_YAML.to_owned()),
            created_at: FIXED_NOW_MS - 3 * DAY_MS,
        };

        let project = Project {
            github: None,
            detected_github: None,
            github_disconnected: false,
            delivery_mode: Default::default(),
            agent_overrides: BTreeMap::new(),
            tags: vec!["dst".into(), "ui".into(), "sync".into(), "review".into()],
            id: PROJECT_ID.into(),
            name: "canban-core".into(),
            directory: PROJECT_DIR.into(),
            workflow: Workflow {
                name: "Delivery Pipeline".into(),
                workspace: WorkspaceSettings {
                    base_branch: Some("main".into()),
                    ..Default::default()
                },
                stages: vec![
                    Stage {
                        id: "backlog".into(),
                        name: "Backlog".into(),
                        execute: false,
                        profile: None,
                        instruction: String::new(),
                        on_completed: None,
                        require_human_review: false,
                    },
                    Stage {
                        id: "develop".into(),
                        name: "Develop".into(),
                        execute: true,
                        profile: None,
                        instruction: String::new(),
                        on_completed: None,
                        require_human_review: false,
                    },
                    Stage {
                        id: "review".into(),
                        name: "Review".into(),
                        execute: false,
                        profile: None,
                        instruction: String::new(),
                        on_completed: None,
                        require_human_review: true,
                    },
                ],
            },
            target_branch: Some("main".into()),
            autopilot_card_cap: None,
            created_at: FIXED_NOW_MS - 21 * DAY_MS,
        };

        let proof_worktree = format!("{PROJECT_DIR}/.worktrees/card-42-review-proof");
        let card_proof = Card {
            schedule_source: None,
            source_trust: None,
            hold_auto_merge: false,
            github_links: Vec::new(),
            created_by: "human".into(),
            content: Default::default(),
            removed_at: None,
            pull_request: None,
            pull_request_history: Vec::new(),
            delivery_mode: None,
            workspace: Some(WorkspaceBinding {
                directory: PROJECT_DIR.into(),
                path: proof_worktree.clone(),
                branch: Some("feat/review-proof-strip".into()),
                base_commit: Some("a1b2c3d4e5f60718293a4b5c6d7e8f9012345678".into()),
                target_branch: Some("main".into()),
            }),
            workspace_history: Vec::new(),
            id: CARD_PROOF_ID.into(),
            project_id: PROJECT_ID.into(),
            number: 42,
            title: "Deterministic review proof strip & inline findings".into(),
            body: "## Scope\n- Surface script verification outcomes with `$CANBAN_OUTPUT` badges on the card header\n- Render Human and Reviewer (`Blocker` / `Nit`) inline findings in Diff Review\n- Preserve review draft comments across reconnects\n\n#review #ui #dst".into(),
            board_order: Some(1000),
            context_notes: Some(vec![
                "Keep flat 1px hairline hierarchy with zero nested borders.".into(),
                "Bound log drawer payload to 64 KiB.".into(),
            ]),
            stage: "review".into(),
            revision: 7,
            attention: Some("Verification check failed: clippy-wasm".into()),
            archived_at: None,
            archive: None,
            archive_error: None,
            worktree: Some(proof_worktree.clone()),
            branch: Some("feat/review-proof-strip".into()),
            base_commit: Some("a1b2c3d4e5f60718293a4b5c6d7e8f9012345678".into()),
            human_gate: None,
            delivery: Some(canban_types::Delivery {
                target_branch: "main".into(),
                commit: "9f8e7d6c5b4a3210fedcba9876543210abcdef12".into(),
                base_commit: Some("a1b2c3d4e5f60718293a4b5c6d7e8f9012345678".into()),
                strategy: Some(canban_types::MergeStrategy::Rebase),
                batch_id: Some("batch-snap-01".into()),
                request_key: "batch:snap01:42".into(),
                merged_at: FIXED_NOW_MS - 30 * 60_000,
            }),
            resolution: None,
            created_at: FIXED_NOW_MS - 18 * HOUR_MS,
        };

        let card_dev = Card {
            schedule_source: None,
            source_trust: None,
            hold_auto_merge: false,
            github_links: Vec::new(),
            created_by: "human".into(),
            content: Default::default(),
            removed_at: None,
            pull_request: None,
            pull_request_history: Vec::new(),
            delivery_mode: None,
            workspace: None,
            workspace_history: Vec::new(),
            id: CARD_DEV_ID.into(),
            project_id: PROJECT_ID.into(),
            number: 41,
            title: "Outbox coalescing under 15s WAN jitter".into(),
            body: "Deduplicate rapid `review.draft.set` mutations in the offline sync queue while preserving causal revision order.\n\n#sync #dst".into(),
            board_order: Some(1000),
            context_notes: None,
            stage: "develop".into(),
            revision: 4,
            attention: None,
            archived_at: None,
            archive: None,
            archive_error: None,
            worktree: Some(format!("{PROJECT_DIR}/.worktrees/card-41-outbox")),
            branch: Some("feat/outbox-coalesce".into()),
            base_commit: Some("a1b2c3d4e5f60718293a4b5c6d7e8f9012345678".into()),
            human_gate: None,
            delivery: None,
            resolution: None,
            created_at: FIXED_NOW_MS - 2 * DAY_MS,
        };

        let card_backlog = Card {
            schedule_source: None,
            source_trust: None,
            hold_auto_merge: false,
            github_links: Vec::new(),
            created_by: "human".into(),
            content: Default::default(),
            removed_at: None,
            pull_request: None,
            pull_request_history: Vec::new(),
            delivery_mode: None,
            workspace: None,
            workspace_history: Vec::new(),
            id: CARD_BACKLOG_ID.into(),
            project_id: PROJECT_ID.into(),
            number: 43,
            title: "Cache-buster drill-down from Insights turn decay".into(),
            body: "Link warm-turn cache drop rows directly to the originating card or chat thread.\n\n#ui".into(),
            board_order: Some(1000),
            context_notes: None,
            stage: "backlog".into(),
            revision: 1,
            attention: None,
            archived_at: None,
            archive: None,
            archive_error: None,
            worktree: None,
            branch: None,
            base_commit: None,
            human_gate: None,
            delivery: None,
            resolution: None,
            created_at: FIXED_NOW_MS - 6 * HOUR_MS,
        };

        // Workflow run for `card-proof-42` containing passing + failing script steps + `$CANBAN_OUTPUT`
        let proof_run_yaml = r#"schema: 16
id: verify:proj-canban-core
name: Verification Pipeline
on:
  review:
    event: card.column_entered
    start_at: script:cargo-check
    match:
      column: review
    enabled: true
steps:
  - id: script:cargo-check
    uses: script
    run: mise run check
    next: script:dst-corpus
  - id: script:dst-corpus
    uses: script
    run: canban-sim corpus --jobs 4
    next: script:clippy-wasm
  - id: script:clippy-wasm
    uses: script
    run: mise run lint-wasm
"#;
        let proof_def = canban_workflow_engine::source::parse(proof_run_yaml)
            .context("parse proof run workflow")?
            .compile()
            .context("compile proof run workflow")?;

        let mut proof_outputs = BTreeMap::new();
        proof_outputs.insert(
            "script:cargo-check".to_owned(),
            json!({
                "outcome": "success",
                "exit_code": 0,
                "timed_out": false,
                "duration_ms": 4200,
                "path": "/workspace/canban-core/.canban/logs/cargo-check.log",
                "proof": "0 warnings",
                "targets": "36 crates"
            }),
        );
        proof_outputs.insert(
            "script:dst-corpus".to_owned(),
            json!({
                "outcome": "success",
                "exit_code": 0,
                "timed_out": false,
                "duration_ms": 11800,
                "path": "/workspace/canban-core/.canban/logs/dst-corpus.log",
                "proof": "48/48 seeds",
                "coverage": "98.4%"
            }),
        );
        proof_outputs.insert(
            "script:clippy-wasm".to_owned(),
            json!({
                "outcome": "failed",
                "exit_code": 101,
                "timed_out": false,
                "duration_ms": 3400,
                "path": "/workspace/canban-core/.canban/logs/clippy-wasm.log",
                "proof": "2 warnings",
                "crate": "canban-web-app"
            }),
        );

        let proof_run = WorkflowRun {
            id: "wfrun-proof-42".into(),
            project_id: PROJECT_ID.into(),
            card_id: Some(CARD_PROOF_ID.into()),
            workflow_id: "verify:proj-canban-core".into(),
            definition_revision: 3,
            definition: proof_def,
            state: "failed".into(),
            step: Some("script:clippy-wasm".into()),
            visit: 1,
            terminal_id: None,
            trigger_event_id: None,
            input_digest: "fixture-digest-42".into(),
            inputs: json!({}),
            outputs: proof_outputs,
            history: vec![
                json!({"step": "script:cargo-check", "outcome": "success", "at": FIXED_NOW_MS - 300_000}),
                json!({"step": "script:dst-corpus", "outcome": "success", "at": FIXED_NOW_MS - 240_000}),
                json!({"step": "script:clippy-wasm", "outcome": "failed", "at": FIXED_NOW_MS - 180_000}),
            ],
            error: Some("script:clippy-wasm exited with status 101".into()),
            created_at: FIXED_NOW_MS - 400_000,
            updated_at: FIXED_NOW_MS - 180_000,
        };

        // Review draft with Human + Reviewer (Blocker & Nit) inline findings
        let review_draft = ReviewDraft {
            card_id: CARD_PROOF_ID.into(),
            revision: 4,
            repository: None,
            pr_number: None,
            base_sha: Some("a1b2c3d4e5f60718293a4b5c6d7e8f9012345678".into()),
            compare_sha: Some("9f8e7d6c5b4a392817161514131211100f0e0d0c".into()),
            summary: "Verification strip renders clearly; resolve the monotonic revision guard before merging.".into(),
            verdict: "request_changes".into(),
            comments: vec![
                ReviewDraftComment {
                    id: "rev-c-1".into(),
                    path: "crates/sync/src/outbox.rs".into(),
                    section: String::new(),
                    line: 44,
                    end_line: Some(46),
                    side: "new".into(),
                    surface: Default::default(),
                    hunk_header: Some("@@ -38,9 +38,14 @@ impl OutboxQueue".into()),
                    snippet: "if pending.revision <= incoming.revision {".into(),
                    body: "Use strict `<` when coalescing equal-revision retries so an in-flight mutation with the same revision cannot overwrite a fresher payload.".into(),
                    origin: ReviewCommentOrigin::Reviewer,
                    severity: Some(ReviewSeverity::Blocker),
                    status: ReviewCommentStatus::default(),
                    author: Some("Security Reviewer".into()),
                    reviewer_id: Some("security-audit".into()),
                    reviewer_run_id: Some("run-rev-1".into()),
                    anchor_sha: Some("9f8e7d6c5b4a392817161514131211100f0e0d0c".into()),
                    edited_by_user: false,
                },
                ReviewDraftComment {
                    id: "rev-c-2".into(),
                    path: "crates/sync/src/outbox.rs".into(),
                    section: String::new(),
                    line: 51,
                    end_line: None,
                    side: "new".into(),
                    surface: Default::default(),
                    hunk_header: Some("@@ -38,9 +38,14 @@ impl OutboxQueue".into()),
                    snippet: "self.entries.push(incoming);".into(),
                    body: "Can we also emit a telemetry counter when two draft writes coalesce?".into(),
                    origin: ReviewCommentOrigin::Human,
                    severity: None,
                    status: ReviewCommentStatus::default(),
                    author: None,
                    reviewer_id: None,
                    reviewer_run_id: None,
                    anchor_sha: Some("9f8e7d6c5b4a392817161514131211100f0e0d0c".into()),
                    edited_by_user: true,
                },
                ReviewDraftComment {
                    id: "rev-c-3".into(),
                    path: "crates/ui/src/card/proof_strip.rs".into(),
                    section: String::new(),
                    line: 108,
                    end_line: None,
                    side: "new".into(),
                    surface: Default::default(),
                    hunk_header: Some("@@ -102,7 +102,11 @@ pub(crate) fn extract_script_proofs".into()),
                    snippet: "if k == \"proof\" && val_str.chars().count() <= 24 {".into(),
                    body: "Consider extracting `24` into `MAX_INLINE_PROOF_CHARS` for clarity.".into(),
                    origin: ReviewCommentOrigin::Reviewer,
                    severity: Some(ReviewSeverity::Nit),
                    status: ReviewCommentStatus::default(),
                    author: Some("Style Reviewer".into()),
                    reviewer_id: Some("style-review".into()),
                    reviewer_run_id: Some("run-rev-2".into()),
                    anchor_sha: Some("9f8e7d6c5b4a392817161514131211100f0e0d0c".into()),
                    edited_by_user: false,
                },
            ],
            author: None,
            reviewer_runs: vec![
                ReviewRunMeta {
                    run_id: "run-rev-1".into(),
                    reviewer_id: Some("security-audit".into()),
                    author: Some("Security Reviewer".into()),
                    verdict: "request_changes".into(),
                    compare_sha: Some("9f8e7d6c5b4a392817161514131211100f0e0d0c".into()),
                    at: FIXED_NOW_MS - 120_000,
                },
                ReviewRunMeta {
                    run_id: "run-rev-2".into(),
                    reviewer_id: Some("style-review".into()),
                    author: Some("Style Reviewer".into()),
                    verdict: "comment".into(),
                    compare_sha: Some("9f8e7d6c5b4a392817161514131211100f0e0d0c".into()),
                    at: FIXED_NOW_MS - 115_000,
                },
            ],
            updated_at: FIXED_NOW_MS - 60_000,
        };

        let bots: Vec<canban_types::Bot> = serde_json::from_value(json!([
            {
                "id": BOT_MAIN_ID,
                "slug": "mentat",
                "name": "Mentat",
                "scope": "global",
                "enabled": true,
                "is_main": true,
                "created_at": FIXED_NOW_MS - 21 * DAY_MS,
                "updated_at": FIXED_NOW_MS - 60_000
            }
        ]))
        .context("build bots fixture")?;

        let chat_threads: Vec<canban_types::ChatThreadSummary> = serde_json::from_value(json!([
            {
                "id": THREAD_BOT_ID,
                "title": "Mentat",
                "owner": { "type": "bot", "bot_id": BOT_MAIN_ID },
                "bot_id": BOT_MAIN_ID,
                "scope_id": PROJECT_ID,
                "unread_count": 0,
                "last_preview": "Verification strip is wired; 1 blocker remains in outbox.rs.",
                "last_message_at": FIXED_NOW_MS - 90_000,
                "created_at": FIXED_NOW_MS - 7 * DAY_MS,
                "updated_at": FIXED_NOW_MS - 90_000
            },
            {
                "id": THREAD_CARD_ID,
                "title": "#42 Deterministic review proof strip & inline findings",
                "owner": {
                    "type": "resource",
                    "kind": "card",
                    "id": CARD_PROOF_ID,
                    "scope_id": PROJECT_ID
                },
                "scope_id": PROJECT_ID,
                "unread_count": 1,
                "last_preview": "Security Reviewer flagged revision coalescing on line 44.",
                "last_message_at": FIXED_NOW_MS - 120_000,
                "created_at": FIXED_NOW_MS - 18 * HOUR_MS,
                "updated_at": FIXED_NOW_MS - 120_000
            }
        ]))
        .context("build chat_threads fixture")?;

        let mut card_summaries = BTreeMap::new();
        card_summaries.insert(
            CARD_PROOF_ID.to_owned(),
            CardEventSummary {
                last_event_seq: 3,
                reply_count: 3,
                last_activity_at: FIXED_NOW_MS - 120_000,
                last_user_activity_at: FIXED_NOW_MS - 180_000,
            },
        );
        card_summaries.insert(
            CARD_DEV_ID.to_owned(),
            CardEventSummary {
                last_event_seq: 2,
                reply_count: 1,
                last_activity_at: FIXED_NOW_MS - 3_600_000,
                last_user_activity_at: FIXED_NOW_MS - 4_200_000,
            },
        );

        let snapshot = Snapshot {
            projects: vec![project],
            cards: vec![card_proof, card_dev, card_backlog],
            card_summaries,
            workflow_runs: vec![proof_run],
            workflow_sources: vec![wf_source.clone()],
            workflow_revisions: vec![wf_revision],
            review_drafts: vec![review_draft],
            bots,
            chat_threads,
            default_acp_agent: Some("claude".into()),
            prompt_snippets: vec![
                canban_types::PromptSnippet {
                    id: "snip-1".into(),
                    scope: canban_types::PromptSnippetScope::Project,
                    project_id: Some(PROJECT_ID.into()),
                    title: "Run DST + Lint".into(),
                    body: "Run mise run check, mise run lint, and canban-sim corpus + chaos before summarizing.".into(),
                    pinned: true,
                    sort_order: 0,
                    revision: 1,
                    use_count: 6,
                    last_used_at: FIXED_NOW_MS - 1_200_000,
                    created_at: FIXED_NOW_MS - 3_600_000,
                    updated_at: FIXED_NOW_MS - 1_800_000,
                },
                canban_types::PromptSnippet {
                    id: "snip-2".into(),
                    scope: canban_types::PromptSnippetScope::Global,
                    project_id: None,
                    title: "APOSD Audit".into(),
                    body: "Review the diff for shallow wrappers, duplicated state, and leaked complexity.".into(),
                    pinned: true,
                    sort_order: 1,
                    revision: 1,
                    use_count: 4,
                    last_used_at: FIXED_NOW_MS - 1_800_000,
                    created_at: FIXED_NOW_MS - 7_200_000,
                    updated_at: FIXED_NOW_MS - 2_400_000,
                },
                canban_types::PromptSnippet {
                    id: "snip-3".into(),
                    scope: canban_types::PromptSnippetScope::Global,
                    project_id: None,
                    title: "Summarize Diff".into(),
                    body: "Give a concise 5-bullet summary of the changes, risks, and verification results.".into(),
                    pinned: false,
                    sort_order: 2,
                    revision: 1,
                    use_count: 5,
                    last_used_at: FIXED_NOW_MS - 600_000,
                    created_at: FIXED_NOW_MS - 9_000_000,
                    updated_at: FIXED_NOW_MS - 3_000_000,
                },
            ],
            manual_workflows: vec![canban_types::ManualWorkflowOption {
                project_id: PROJECT_ID.into(),
                workflow_id: "development".into(),
                workflow_name: "Delivery Pipeline".into(),
                entry: "manual".into(),
                step_summary: vec![
                    "develop".into(),
                    "parallel review".into(),
                    "merge".into(),
                ],
            }],
            project_autopilots: vec![canban_types::ProjectAutopilot {
                project_id: PROJECT_ID.into(),
                bot_id: canban_types::MAIN_BOT_ID.into(),
                thread_id: canban_types::autopilot_thread_id(PROJECT_ID),
                status: canban_types::AutopilotStatus::Running,
                goal: Some("Ship review proof & delivery pipeline".into()),
                card_cap: Some(5),
                max_wakeups: 25,
                shipped_count: 2,
                wakeup_count: 3,
                consecutive_failures: 0,
                consecutive_idle_turns: 0,
                active_card_ids: vec![CARD_PROOF_ID.into()],
                pause_reason: None,
                pause_summary: None,
                pause_acknowledged: false,
                event_cursor: 42,
                pending_wakeup_at: None,
                pending_first_event_at: None,
                pending_event_summary: Vec::new(),
                revision: 4,
                started_at: Some(FIXED_NOW_MS - 3_600_000),
                updated_at: FIXED_NOW_MS - 120_000,
            }],
            queued_workflows: vec![canban_types::QueuedWorkflowTrigger {
                thread_id: THREAD_CARD_ID.into(),
                project_id: PROJECT_ID.into(),
                card_id: Some(CARD_PROOF_ID.into()),
                workflow_id: "development".into(),
                workflow_name: "Delivery Pipeline".into(),
                entry: "manual".into(),
                request_key: "snap-wf-q-1".into(),
                after_message_id: None,
                created_at: FIXED_NOW_MS - 120_000,
            }],
            ..Default::default()
        };

        let workflow_sources = json!({
            "project_id": PROJECT_ID,
            "revision": wf_hash,
            "sources": [
                {
                    "filename": "development.yaml",
                    "source": SCHEMA_16_WORKFLOW_YAML,
                    "hash": wf_hash,
                    "active": wf_source,
                }
            ],
            "active": [wf_source],
        });

        let git_refs = json!({
            "cwd": proof_worktree,
            "current_branch": "feat/review-proof-strip",
            "default_branch": "main",
            "default_base_ref": "main",
            "head_sha": "9f8e7d6c5b4a392817161514131211100f0e0d0c",
            "upstream": "origin/feat/review-proof-strip",
            "ahead": 2,
            "behind": 0,
            "has_remote": true,
            "remote_name": "origin",
            "sync_remote": "origin",
            "has_sync_remote": true,
            "dirty": false,
            "dirty_count": 0,
            "staged_count": 0,
            "unstaged_count": 0,
            "status_files": [],
            "last_commit_subject": "feat(review): add verification proof strip and inline reviewer findings",
            "last_commit_body": "",
            "branches": [
                { "name": "main", "is_current": false, "is_default": true },
                { "name": "feat/review-proof-strip", "is_current": true, "is_default": false }
            ],
            "tags": [],
            "commits": [
                {
                    "sha": "9f8e7d6c5b4a392817161514131211100f0e0d0c",
                    "short": "9f8e7d6",
                    "parents": ["c0ffee1234567890abcdef1234567890abcdef12"],
                    "relative_time": "12 minutes ago",
                    "author": "Canban Agent",
                    "subject": "feat(review): add verification proof strip and inline reviewer findings"
                }
            ],
            "checkouts": [
                {
                    "kind": "card",
                    "card_id": CARD_PROOF_ID,
                    "path": proof_worktree,
                    "branch": "feat/review-proof-strip"
                }
            ]
        });

        let outbox_patch = "\
@@ -38,9 +38,14 @@ impl OutboxQueue {
     pub fn enqueue(&mut self, incoming: OutboxMutation) {
         if let Some(pending) = self.entries.iter_mut().find(|e| e.key == incoming.key) {
-            *pending = incoming;
-            return;
+            if pending.revision <= incoming.revision {
+                pending.payload = incoming.payload;
+                pending.revision = incoming.revision;
+                pending.coalesced_count += 1;
+            }
+            return;
         }
+        self.entries.push(incoming);
     }
 }";

        let proof_strip_patch = "\
@@ -102,7 +102,11 @@ pub(crate) fn extract_script_proofs(runs: &[WorkflowRun], card_id: &str) -> Vec<
                 let val_str = v
                     .as_str()
                     .map(str::to_owned)
                     .unwrap_or_else(|| v.to_string());
-                outputs.push((k.clone(), val_str));
+                if k == \"proof\" && val_str.chars().count() <= 24 {
+                    inline_proof = Some(val_str.clone());
+                }
+                outputs.push((k.clone(), val_str));
             }
             let proof = ScriptProof {";

        let git_compare = json!({
            "base_ref": "main",
            "compare_ref": "feat/review-proof-strip",
            "base_sha": "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
            "compare_sha": "9f8e7d6c5b4a392817161514131211100f0e0d0c",
            "three_dot": true,
            "cwd": proof_worktree,
            "total_additions": 11,
            "total_deletions": 3,
            "truncated": false,
            "commits": [
                {
                    "sha": "9f8e7d6c5b4a392817161514131211100f0e0d0c",
                    "short": "9f8e7d6",
                    "parents": ["a1b2c3d4e5f60718293a4b5c6d7e8f9012345678"],
                    "relative_time": "12 minutes ago",
                    "author": "Canban Agent",
                    "subject": "feat(review): add verification proof strip and inline reviewer findings"
                }
            ],
            "files": [
                {
                    "filename": "crates/sync/src/outbox.rs",
                    "status": "modified",
                    "additions": 7,
                    "deletions": 2,
                    "patch": outbox_patch
                },
                {
                    "filename": "crates/ui/src/card/proof_strip.rs",
                    "status": "modified",
                    "additions": 4,
                    "deletions": 1,
                    "patch": proof_strip_patch
                }
            ]
        });

        let mut chat_messages = BTreeMap::new();
        chat_messages.insert(
            THREAD_BOT_ID.to_owned(),
            vec![
                json!({
                    "id": "msg-1",
                    "thread_id": THREAD_BOT_ID,
                    "sequence": 1,
                    "sender_kind": "user",
                    "sender_id": "human",
                    "parts": [{ "type": "text", "text": "Summarize the verification status and review findings on #42." }],
                    "status": "completed",
                    "created_at": FIXED_NOW_MS - 300_000,
                    "updated_at": FIXED_NOW_MS - 300_000
                }),
                json!({
                    "id": "msg-2",
                    "thread_id": THREAD_BOT_ID,
                    "sequence": 2,
                    "sender_kind": "bot",
                    "sender_id": BOT_MAIN_ID,
                    "parts": [{
                        "type": "text",
                        "text": "## Task #42 Status\n\n- **cargo-check**: passed (`0 warnings`, 4.2s)\n- **dst-corpus**: passed (`48/48 seeds`, 11.8s)\n- **clippy-wasm**: failed (`2 warnings`, exit 101)\n\n```mermaid\nflowchart LR\n  A[Outbox] --> B{Rev Check}\n  B -->|OK| C[Commit]\n  B -->|Stale| D[Coalesce]\n```\n\n```mermaid\nsequenceDiagram\n  Client->>Server: card.update\n  Server-->>Client: receipt(rev=12)\n```\n\n```mermaid\ninvalid_diagram_syntax %%%\n```"
                    }],
                    "status": "completed",
                    "created_at": FIXED_NOW_MS - 90_000,
                    "updated_at": FIXED_NOW_MS - 90_000
                }),
            ],
        );
        chat_messages.insert(
            THREAD_CARD_ID.to_owned(),
            vec![json!({
                "id": "msg-card-1",
                "thread_id": THREAD_CARD_ID,
                "sequence": 1,
                "sender_kind": "bot",
                "sender_id": BOT_MAIN_ID,
                "parts": [{
                    "type": "text",
                    "text": "Parallel review completed: Security Reviewer posted 1 blocker and Style Reviewer posted 1 nit.\n\n```mermaid\nflowchart LR\n  A[Outbox] --> B{Rev Check}\n  B -->|OK| C[Commit]\n  B -->|Stale| D[Coalesce]\n```\n\n```mermaid\nsequenceDiagram\n  Client->>Server: card.update\n  Server-->>Client: receipt(rev=12)\n```\n\n```mermaid\ninvalid_diagram_syntax %%%\n```"
                }],
                "status": "completed",
                "created_at": FIXED_NOW_MS - 120_000,
                "updated_at": FIXED_NOW_MS - 120_000
            })],
        );

        let acp_runtimes = json!({
            "runtimes": [
                {
                    "id": "claude",
                    "name": "Claude Code",
                    "installed": true,
                    "supports_image": true,
                    "models": [{ "id": "claude-sonnet-4", "name": "Claude Sonnet 4" }],
                    "default_model": "claude-sonnet-4"
                },
                {
                    "id": "codex",
                    "name": "Codex CLI",
                    "installed": true,
                    "supports_image": true,
                    "models": [{ "id": "gpt-5.4", "name": "GPT-5.4" }],
                    "default_model": "gpt-5.4"
                }
            ]
        });

        let insights_events = vec![
            Event {
                id: "ev-1".into(),
                sequence: 1,
                project_id: PROJECT_ID.into(),
                card_id: CARD_DONE_1_ID.into(),
                kind: "review.merged".into(),
                actor: "human".into(),
                message: "Merged #39".into(),
                data: json!({"stage": "review"}),
                created_at: FIXED_NOW_MS - 3 * DAY_MS,
            },
            Event {
                id: "ev-2".into(),
                sequence: 2,
                project_id: PROJECT_ID.into(),
                card_id: CARD_DONE_2_ID.into(),
                kind: "review.merged".into(),
                actor: "human".into(),
                message: "Merged #40".into(),
                data: json!({"stage": "review"}),
                created_at: FIXED_NOW_MS - 2 * DAY_MS,
            },
            Event {
                id: "ev-3".into(),
                sequence: 3,
                project_id: PROJECT_ID.into(),
                card_id: CARD_PROOF_ID.into(),
                kind: "execution.input_required".into(),
                actor: "workflow".into(),
                message: "Review gate waiting".into(),
                data: json!({}),
                created_at: FIXED_NOW_MS - 4 * HOUR_MS,
            },
        ];

        let task_effort = TaskEffortResponse {
            samples: vec![
                CardEffortSample {
                    card_id: CARD_DONE_1_ID.into(),
                    project_id: PROJECT_ID.into(),
                    number: 39,
                    title: "Parallel read-only review fan-out".into(),
                    resolved_at: FIXED_NOW_MS - 3 * DAY_MS,
                    total_tokens: Some(412_000),
                    main_turns: Some(14),
                    agent_ms: Some(1_920_000),
                    primary_model: Some("claude-sonnet-4".into()),
                    primary_runtime: Some("claude".into()),
                    rework_count: 0,
                },
                CardEffortSample {
                    card_id: CARD_DONE_2_ID.into(),
                    project_id: PROJECT_ID.into(),
                    number: 40,
                    title: "Schema 16 max_reworks loop guardrail".into(),
                    resolved_at: FIXED_NOW_MS - 2 * DAY_MS,
                    total_tokens: Some(685_000),
                    main_turns: Some(22),
                    agent_ms: Some(3_240_000),
                    primary_model: Some("gpt-5.4".into()),
                    primary_runtime: Some("codex".into()),
                    rework_count: 1,
                },
                CardEffortSample {
                    card_id: "card-done-38".into(),
                    project_id: PROJECT_ID.into(),
                    number: 38,
                    title: "Mobile WebUI keyboard focus stability".into(),
                    resolved_at: FIXED_NOW_MS - 5 * DAY_MS,
                    total_tokens: Some(298_000),
                    main_turns: Some(9),
                    agent_ms: Some(1_380_000),
                    primary_model: Some("claude-sonnet-4".into()),
                    primary_runtime: Some("claude".into()),
                    rework_count: 0,
                },
            ],
            truncated: false,
            prev_resolved: 4,
            prev_first_pass: 3,
        };

        let mut log_files = BTreeMap::new();
        log_files.insert(
            "/workspace/canban-core/.canban/logs/clippy-wasm.log".to_owned(),
            "warning: unused import `std::time::Duration`\n  --> crates/web-app/src/lib.rs:4:5\nerror: could not compile `canban-web-app` due to 2 previous warnings (-D warnings)\n".to_owned(),
        );

        Ok(Self {
            snapshot,
            workflow_sources,
            git_refs,
            git_compare,
            chat_messages,
            acp_runtimes,
            insights_events,
            task_effort,
            log_files,
        })
    }

    fn insights_activity_for(&self, from_ms: u64, to_ms: u64) -> Value {
        if to_ms <= from_ms {
            return json!({ "segments": [] });
        }
        let span = to_ms.saturating_sub(from_ms);
        let step = (span / 6).max(60_000);
        let mut segments = Vec::new();
        for idx in 0..5u64 {
            let start = from_ms.saturating_add(idx * step);
            if start >= to_ms {
                break;
            }
            let dwell_end = (start + 900_000).min(to_ms);
            segments.push(ActivitySegment {
                id: Some((idx * 2 + 1) as i64),
                kind: ActivityKind::Dwell,
                start_ms: start,
                end_ms: dwell_end,
                project_id: Some(PROJECT_ID.into()),
                card_id: Some(CARD_PROOF_ID.into()),
                terminal_id: None,
                open: false,
                data: ActivityDetail::Dwell(DwellData {
                    lane: DwellLane::Card,
                    page: "review".into(),
                }),
            });
            let agent_end = (start + 3_900_000).min(to_ms);
            segments.push(ActivitySegment {
                id: Some((idx * 2 + 2) as i64),
                kind: ActivityKind::Agent,
                start_ms: start,
                end_ms: agent_end,
                project_id: Some(PROJECT_ID.into()),
                card_id: Some(CARD_PROOF_ID.into()),
                terminal_id: None,
                open: false,
                data: ActivityDetail::Agent(AgentWorkData {
                    profile_id: "claude".into(),
                    provider: "claude".into(),
                    model: "claude-sonnet-4".into(),
                    engine: Some("acp".into()),
                    stage: Some("develop".into()),
                    run_number: Some(idx as u32 + 1),
                    trigger: Some("workflow".into()),
                    manual: false,
                }),
            });
        }
        json!({ "segments": segments })
    }

    fn insights_activity_buckets_for(&self, boundaries: &[u64]) -> Value {
        let mut buckets = Vec::new();
        for (i, win) in boundaries.windows(2).enumerate() {
            let weight = ((i % 4) + 1) as u64;
            let dwell_card = 600_000 * weight;
            let dwell_term = 300_000 * weight;
            let agent_ms = 3_600_000 * weight;
            let mut by_project = BTreeMap::new();
            by_project.insert(
                PROJECT_ID.to_owned(),
                ProjectActivityTotals {
                    dwell_ms: dwell_card + dwell_term,
                    agent_ms,
                },
            );
            buckets.push(ActivityBucket {
                start_ms: win[0],
                end_ms: win[1],
                dwell: DwellBucketTotals {
                    card: dwell_card,
                    terminal: dwell_term,
                    other: 120_000,
                },
                agent_ms,
                by_project,
                by_agent: vec![AgentBucketStat {
                    profile_id: "claude".into(),
                    provider: "claude".into(),
                    model: "claude-sonnet-4".into(),
                    ms: agent_ms,
                }],
            });
        }
        json!({ "buckets": buckets })
    }

    fn insights_token_usage_for(&self, boundaries: &[u64]) -> Value {
        let mut buckets = Vec::new();
        let mut total_uncached = 0u64;
        let mut total_cached_read = 0u64;
        let mut total_cached_write = 0u64;
        let mut total_output = 0u64;
        let mut total_thought = 0u64;
        let mut total_turns = 0u64;

        for (i, win) in boundaries.windows(2).enumerate() {
            let scale = ((i % 5) + 1) as u64;
            let uncached = 24_000 * scale;
            let cached_read = 185_000 * scale;
            let cached_write = 18_000 * scale;
            let output = 14_000 * scale;
            let thought = 6_000 * scale;
            let turns = 6 * scale;

            total_uncached += uncached;
            total_cached_read += cached_read;
            total_cached_write += cached_write;
            total_output += output;
            total_thought += thought;
            total_turns += turns;

            buckets.push(json!({
                "start_ms": win[0],
                "end_ms": win[1],
                "uncached_input_tokens": uncached,
                "cached_read_tokens": cached_read,
                "cached_write_tokens": cached_write,
                "output_tokens": output,
                "thought_tokens": thought,
                "turns": turns
            }));
        }

        let turn_decay = vec![
            TurnDecayBucket {
                bucket_id: 0,
                uncached_input_tokens: 92_000,
                cached_read_tokens: 28_000,
                cached_write_tokens: 64_000,
                output_tokens: 18_000,
                turns: 14,
                context: ContextPressureStat {
                    samples: 14,
                    fill_bps_sum: 30_800,
                    near_limit_turns: 0,
                    max_fill_bps: 3_100,
                },
            },
            TurnDecayBucket {
                bucket_id: 1,
                uncached_input_tokens: 34_000,
                cached_read_tokens: 412_000,
                cached_write_tokens: 22_000,
                output_tokens: 26_000,
                turns: 24,
                context: ContextPressureStat {
                    samples: 24,
                    fill_bps_sum: 88_800,
                    near_limit_turns: 0,
                    max_fill_bps: 4_800,
                },
            },
            TurnDecayBucket {
                bucket_id: 2,
                uncached_input_tokens: 68_000,
                cached_read_tokens: 520_000,
                cached_write_tokens: 31_000,
                output_tokens: 38_000,
                turns: 28,
                context: ContextPressureStat {
                    samples: 28,
                    fill_bps_sum: 148_400,
                    near_limit_turns: 2,
                    max_fill_bps: 7_200,
                },
            },
            TurnDecayBucket {
                bucket_id: 3,
                uncached_input_tokens: 142_000,
                cached_read_tokens: 310_000,
                cached_write_tokens: 44_000,
                output_tokens: 32_000,
                turns: 16,
                context: ContextPressureStat {
                    samples: 16,
                    fill_bps_sum: 118_400,
                    near_limit_turns: 5,
                    max_fill_bps: 8_600,
                },
            },
            TurnDecayBucket {
                bucket_id: 4,
                uncached_input_tokens: 196_000,
                cached_read_tokens: 184_000,
                cached_write_tokens: 52_000,
                output_tokens: 24_000,
                turns: 10,
                context: ContextPressureStat {
                    samples: 10,
                    fill_bps_sum: 84_000,
                    near_limit_turns: 6,
                    max_fill_bps: 9_300,
                },
            },
        ];

        let top_cache_busters = vec![
            CacheBustThreadStat {
                thread_id: THREAD_CARD_ID.into(),
                card_id: Some(CARD_PROOF_ID.into()),
                project_id: Some(PROJECT_ID.into()),
                title: "#42 Deterministic review proof strip & inline findings".into(),
                primary_model: "claude-sonnet-4".into(),
                primary_runtime: "claude".into(),
                warm_turns: 18,
                total_turns: 21,
                warm_uncached_input: 184_000,
                warm_cached_read: 210_000,
                session_resets: 2,
                peak_context_fill_bps: 8_900,
                navigable: true,
                archived: false,
            },
            CacheBustThreadStat {
                thread_id: THREAD_BOT_ID.into(),
                card_id: None,
                project_id: Some(PROJECT_ID.into()),
                title: "Mentat · Architecture & DST Triage".into(),
                primary_model: "gpt-5.4".into(),
                primary_runtime: "codex".into(),
                warm_turns: 12,
                total_turns: 14,
                warm_uncached_input: 96_000,
                warm_cached_read: 290_000,
                session_resets: 1,
                peak_context_fill_bps: 7_400,
                navigable: true,
                archived: false,
            },
        ];

        let main_uncached = (total_uncached * 72) / 100;
        let sub_uncached = total_uncached.saturating_sub(main_uncached);
        let main_cached = (total_cached_read * 76) / 100;
        let sub_cached = total_cached_read.saturating_sub(main_cached);
        let main_write = (total_cached_write * 70) / 100;
        let sub_write = total_cached_write.saturating_sub(main_write);
        let main_output = (total_output * 74) / 100;
        let sub_output = total_output.saturating_sub(main_output);
        let main_turns = (total_turns * 68) / 100;
        let sub_turns = total_turns.saturating_sub(main_turns);

        json!({
            "totals": {
                "uncached_input_tokens": total_uncached,
                "cached_read_tokens": total_cached_read,
                "cached_write_tokens": total_cached_write,
                "output_tokens": total_output,
                "thought_tokens": total_thought,
                "turns": total_turns
            },
            "buckets": buckets,
            "by_model": [
                {
                    "model": "claude-sonnet-4",
                    "runtime": "claude",
                    "uncached_input_tokens": (total_uncached * 65) / 100,
                    "cached_read_tokens": (total_cached_read * 70) / 100,
                    "cached_write_tokens": (total_cached_write * 65) / 100,
                    "output_tokens": (total_output * 64) / 100,
                    "thought_tokens": (total_thought * 75) / 100,
                    "turns": (total_turns * 62) / 100,
                    "context": {
                        "samples": 56,
                        "fill_bps_sum": 313_600,
                        "near_limit_turns": 7,
                        "max_fill_bps": 8_900
                    },
                    "subagent": {
                        "uncached_input_tokens": (sub_uncached * 60) / 100,
                        "cached_read_tokens": (sub_cached * 60) / 100,
                        "cached_write_tokens": (sub_write * 60) / 100,
                        "output_tokens": (sub_output * 60) / 100,
                        "thought_tokens": 0,
                        "turns": (sub_turns * 60) / 100
                    }
                },
                {
                    "model": "gpt-5.4",
                    "runtime": "codex",
                    "uncached_input_tokens": total_uncached - (total_uncached * 65) / 100,
                    "cached_read_tokens": total_cached_read - (total_cached_read * 70) / 100,
                    "cached_write_tokens": total_cached_write - (total_cached_write * 65) / 100,
                    "output_tokens": total_output - (total_output * 64) / 100,
                    "thought_tokens": total_thought - (total_thought * 75) / 100,
                    "turns": total_turns - (total_turns * 62) / 100,
                    "context": {
                        "samples": 36,
                        "fill_bps_sum": 156_800,
                        "near_limit_turns": 6,
                        "max_fill_bps": 9_300
                    },
                    "subagent": {
                        "uncached_input_tokens": sub_uncached - (sub_uncached * 60) / 100,
                        "cached_read_tokens": sub_cached - (sub_cached * 60) / 100,
                        "cached_write_tokens": sub_write - (sub_write * 60) / 100,
                        "output_tokens": sub_output - (sub_output * 60) / 100,
                        "thought_tokens": 0,
                        "turns": sub_turns - (sub_turns * 60) / 100
                    }
                }
            ],
            "by_runtime": [
                {
                    "runtime": "claude",
                    "uncached_input_tokens": (total_uncached * 65) / 100,
                    "cached_read_tokens": (total_cached_read * 70) / 100,
                    "cached_write_tokens": (total_cached_write * 65) / 100,
                    "output_tokens": (total_output * 64) / 100,
                    "thought_tokens": (total_thought * 75) / 100,
                    "turns": (total_turns * 62) / 100
                },
                {
                    "runtime": "codex",
                    "uncached_input_tokens": total_uncached - (total_uncached * 65) / 100,
                    "cached_read_tokens": total_cached_read - (total_cached_read * 70) / 100,
                    "cached_write_tokens": total_cached_write - (total_cached_write * 65) / 100,
                    "output_tokens": total_output - (total_output * 64) / 100,
                    "thought_tokens": total_thought - (total_thought * 75) / 100,
                    "turns": total_turns - (total_turns * 62) / 100
                }
            ],
            "history_start": FIXED_NOW_MS - 30 * DAY_MS,
            "split": {
                "main": {
                    "uncached_input_tokens": main_uncached,
                    "cached_read_tokens": main_cached,
                    "cached_write_tokens": main_write,
                    "output_tokens": main_output,
                    "thought_tokens": total_thought,
                    "turns": main_turns
                },
                "subagent": {
                    "uncached_input_tokens": sub_uncached,
                    "cached_read_tokens": sub_cached,
                    "cached_write_tokens": sub_write,
                    "output_tokens": sub_output,
                    "thought_tokens": 0,
                    "turns": sub_turns
                }
            },
            "context_totals": {
                "samples": 92,
                "fill_bps_sum": 470_400,
                "near_limit_turns": 13,
                "max_fill_bps": 9_300
            },
            "turn_decay": turn_decay,
            "top_cache_busters": top_cache_busters
        })
    }

    fn export_bundle_json(&self) -> Value {
        let default_boundaries: Vec<u64> =
            (0..=7).map(|d| FIXED_NOW_MS - (7 - d) * DAY_MS).collect();
        json!({
            "fixed_now_ms": FIXED_NOW_MS,
            "project_id": PROJECT_ID,
            "card_proof_id": CARD_PROOF_ID,
            "thread_bot_id": THREAD_BOT_ID,
            "snapshot": self.snapshot,
            "workflow_sources": self.workflow_sources,
            "git_refs": self.git_refs,
            "git_compare": self.git_compare,
            "chat_messages": self.chat_messages,
            "acp_runtimes": self.acp_runtimes,
            "insights_events": { "events": self.insights_events },
            "insights_activity": self.insights_activity_for(FIXED_NOW_MS - 7 * DAY_MS, FIXED_NOW_MS),
            "insights_activity_buckets": self.insights_activity_buckets_for(&default_boundaries),
            "insights_token_usage": self.insights_token_usage_for(&default_boundaries),
            "insights_task_effort": self.task_effort,
        })
    }
}

struct FixtureBackend {
    data: Arc<FixtureData>,
    theme: Mutex<String>,
}

impl FixtureBackend {
    fn new(data: Arc<FixtureData>) -> Self {
        Self {
            data,
            theme: Mutex::new("canban".to_owned()),
        }
    }

    fn set_theme(&self, theme_id: &str) {
        *self.theme.lock().unwrap_or_else(|e| e.into_inner()) = theme_id.to_owned();
    }
}

impl UiBackend for FixtureBackend {
    fn call_routed(
        &self,
        method: &str,
        params: Value,
        _active_project_id: Option<&str>,
    ) -> Result<Value> {
        match method {
            "app.state" => Ok(serde_json::to_value(&self.data.snapshot)?),
            "workflow.sources" => Ok(self.data.workflow_sources.clone()),
            "workflow.list" => Ok(serde_json::to_value(
                &self.data.snapshot.workflow_revisions,
            )?),
            "git.refs" => Ok(self.data.git_refs.clone()),
            "git.compare" => Ok(self.data.git_compare.clone()),
            "git.log" => Ok(json!({ "commits": self.data.git_compare["commits"] })),
            "timeline.list" => Ok(json!({
                "events": self.data.insights_events,
                "has_more_before": false,
                "highwater": 3
            })),
            "chat.messages.list" => {
                let tid = params["thread_id"].as_str().unwrap_or(THREAD_BOT_ID);
                let msgs = self
                    .data
                    .chat_messages
                    .get(tid)
                    .cloned()
                    .unwrap_or_default();
                let has_more_before =
                    params.get("before_sequence").is_none_or(Value::is_null) && !msgs.is_empty();
                Ok(json!({
                    "messages": msgs,
                    "has_more": false,
                    "has_more_before": has_more_before,
                }))
            }
            "acp.runtimes.list" => Ok(self.data.acp_runtimes.clone()),
            "acp.commands.list" | "bot.commands.list" => Ok(json!({ "commands": [] })),
            "usage.status" => Ok(json!({ "busy": false, "readings": [] })),
            "utility.get" => {
                let theme = self.theme.lock().unwrap_or_else(|e| e.into_inner()).clone();
                Ok(json!({ "preferences": { "theme": theme } }))
            }
            "insights.events" => Ok(json!({ "events": self.data.insights_events })),
            "insights.activity" => {
                let from_ms = params["from_ms"]
                    .as_u64()
                    .unwrap_or(FIXED_NOW_MS - 7 * DAY_MS);
                let to_ms = params["to_ms"].as_u64().unwrap_or(FIXED_NOW_MS);
                Ok(self.data.insights_activity_for(from_ms, to_ms))
            }
            "insights.activity_buckets" => {
                let boundaries: Vec<u64> = params["boundaries"]
                    .as_array()
                    .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
                    .unwrap_or_else(|| (0..=7).map(|d| FIXED_NOW_MS - (7 - d) * DAY_MS).collect());
                Ok(self.data.insights_activity_buckets_for(&boundaries))
            }
            "insights.token_usage" => {
                let boundaries: Vec<u64> = params["boundaries"]
                    .as_array()
                    .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
                    .unwrap_or_else(|| (0..=7).map(|d| FIXED_NOW_MS - (7 - d) * DAY_MS).collect());
                Ok(self.data.insights_token_usage_for(&boundaries))
            }
            "insights.task_effort" => Ok(serde_json::to_value(&self.data.task_effort)?),
            "workspace.file.read" => {
                let req_path = params["path"].as_str().unwrap_or("");
                let body = self
                    .data
                    .log_files
                    .get(req_path)
                    .cloned()
                    .unwrap_or_else(|| "// fixture preview\n".into());
                Ok(json!({
                    "path": req_path,
                    "text": body,
                    "revision": "fixture-rev-1"
                }))
            }
            "review.draft.set" | "review.draft.clear" | "presence.heartbeat" | "activity.dwell" => {
                Ok(json!({ "ok": true }))
            }
            _ => Ok(json!({ "ok": true })),
        }
    }

    fn call_all_hosts(&self, method: &str, params: Value) -> Vec<(String, Result<Value>)> {
        vec![("local".to_owned(), self.call_routed(method, params, None))]
    }

    fn merged_snapshot(&self) -> Result<Snapshot> {
        Ok(self.data.snapshot.clone())
    }

    fn host_summaries(&self) -> Vec<HostSummary> {
        vec![HostSummary {
            id: "local".into(),
            name: "Local".into(),
            is_local: true,
            transport_label: "local".into(),
            endpoint_label: "local".into(),
            ssh_target: None,
            server_id: None,
            server_pubkey_fingerprint: None,
            connection: canban_types::HostConnectionState::Connected {
                rtt_ms: 1,
                api_version: 1,
                version: "0.1.0".into(),
                platform: std::env::consts::OS.into(),
            },
            active_agents: 0,
            max_agents: 4,
            project_count: 1,
            reconnect_count: 0,
            last_synced_at: Some(FIXED_NOW_MS),
            pending_mutations: 0,
            sync_conflicts: 0,
            next_retry_at: None,
        }]
    }

    fn config_for_host(&self, _host_id: &str) -> Config {
        Config::default()
    }

    fn resolve_target_host(
        &self,
        _method: &str,
        _params: &Value,
        _active_project_id: Option<&str>,
    ) -> String {
        "local".into()
    }

    fn subscribe(&self) -> tokio::sync::mpsc::UnboundedReceiver<BackendEvent> {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        rx
    }
}

/// Dev-only gallery showcasing `canban-ui-kit` primitives in a flat hairline layout.
fn ui_kit_gallery_screen() -> impl IntoElement {
    let toggle_state = signal(true);
    let switch_state = signal(false);
    let check_state = signal(true);
    let seg_active = signal(0usize);
    let input_val = signal(String::from("feat/review-proof-strip"));
    let drawer_state: DisclosureState<&'static str> =
        DisclosureState::with_initial(Some("proof-log"));

    let icons_row: Vec<Icon> = vec![
        Icon::Board,
        Icon::MessageSquare,
        Icon::Compare,
        Icon::Diagnostics,
        Icon::Trigger,
        Icon::Terminal,
        Icon::Search,
        Icon::Settings,
        Icon::Check,
        Icon::TriangleAlert,
        Icon::Close,
        Icon::Plus,
        Icon::Refresh,
        Icon::Copy,
        Icon::Folder,
        Icon::Branch,
    ];

    let swatches: &[(&str, ThemeColor)] = &[
        ("BACKGROUND", BACKGROUND),
        ("SURFACE", SURFACE),
        ("INSET", INSET),
        ("ELEVATED", ELEVATED),
        ("ACCENT", ACCENT),
        ("SUCCESS", SUCCESS),
        ("ATTENTION", ATTENTION),
        ("DANGER", DANGER),
        ("HIGHLIGHT", HIGHLIGHT),
    ];

    view()
        .size_full()
        .bg(BACKGROUND)
        .text_color(TEXT)
        .flex_col()
        .child(
            toolbar_strip()
                .height(44.0)
                .padding_x(20.0)
                .trailing_inset(canban_ui::frame::chrome_right_padding() + 12.0)
                .left(icon(Icon::Theme).w(px(15.)).h(px(15.)).text_color(ACCENT))
                .left(heading("UI Kit Gallery"))
                .right(live_status("Synced", Tone::Success))
                .right(badge("canban-ui-kit")),
        )
        .child(
            scroll().flex_1().min_h(px(0.)).child(
                view()
                    .w_full()
                    .p_5()
                    .gap_5()
                    .flex_row()
                    .child(
                        // Left column: Buttons, Controls, Status, Segmented
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .gap_4()
                            .child(
                                section_group("Actions & Controls")
                                    .child(
                                        view()
                                            .flex_row()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_2()
                                            .child(action("Primary", Variant::Primary, |_| {}))
                                            .child(action("Secondary", Variant::Secondary, |_| {}))
                                            .child(action("Quiet", Variant::Quiet, |_| {}))
                                            .child(action("Danger", Variant::Danger, |_| {}))
                                            .child(action_with_icon(
                                                Icon::Plus,
                                                "New Task",
                                                Variant::Primary,
                                                |_| {},
                                            ))
                                            .child(compact_action(
                                                "Compact",
                                                Variant::Secondary,
                                                |_| {},
                                            ))
                                            .child(compact_action_with_icon(
                                                Icon::Refresh,
                                                "Reload",
                                                Variant::Quiet,
                                                |_| {},
                                            ))
                                            .child(
                                                split_action_button(
                                                    "Quick Merge",
                                                    Variant::Primary,
                                                    |_| {},
                                                )
                                                .compact()
                                                .menu("Merge options", |_| {}),
                                            )
                                            .child(
                                                split_action_button(
                                                    "Deliver",
                                                    Variant::Secondary,
                                                    |_| {},
                                                )
                                                .compact()
                                                .running("Delivering…", || true),
                                            ),
                                    )
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_4()
                                            .pt_2()
                                            .child(toggle(
                                                "Auto-merge",
                                                move || toggle_state.get(),
                                                move |v| {
                                                    toggle_state.set(v);
                                                },
                                            ))
                                            .child(switch(
                                                "Notifications",
                                                move || switch_state.get(),
                                                move |v| {
                                                    switch_state.set(v);
                                                },
                                            ))
                                            .child(checkbox(
                                                "Include nits".into(),
                                                check_state,
                                                move |v| {
                                                    check_state.set(*v);
                                                },
                                            )),
                                    ),
                            )
                            .child(
                                section_group("Status, Badges & Progress")
                                    .child(
                                        view()
                                            .flex_row()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_2()
                                            .child(status("Neutral", Tone::Neutral))
                                            .child(status("Running", Tone::Info))
                                            .child(status("Passed", Tone::Success))
                                            .child(status("Needs review", Tone::Attention))
                                            .child(status("Blocker", Tone::Danger))
                                            .child(attention_count(|| 3))
                                            .child(reminder_count(|| 2, || false))
                                            .child(loading_indicator("Syncing")),
                                    )
                                    .child(
                                        view()
                                            .flex_col()
                                            .gap_2()
                                            .pt_2()
                                            .child(progress_bar(0.72, Tone::Info))
                                            .child(progress_bar(0.94, Tone::Success))
                                            .child(notice(
                                                "1 blocker finding pending in Review Draft",
                                                Tone::Attention,
                                            )),
                                    ),
                            )
                            .child(
                                section_group("Mid-Level Primitives")
                                    .body_gap(SPACE_SM)
                                    .child(
                                        accent_rail_row(Tone::Attention)
                                            .tinted()
                                            .child(
                                                label("Verification check failed: clippy-wasm")
                                                    .font_weight(FontWeight::MEDIUM),
                                            )
                                            .trailing(compact_action(
                                                "Inspect",
                                                Variant::Quiet,
                                                |_| {},
                                            )),
                                    )
                                    .child(inline_confirm(
                                        "Discard 2 unstaged changes?",
                                        "Discard",
                                        Tone::Danger,
                                        |_| {},
                                        |_| {},
                                    ))
                                    .child(when(
                                        move || drawer_state.is_open(&"proof-log"),
                                        move || {
                                            disclosure_drawer("script:clippy-wasm · tail")
                                                .on_close(move |_| drawer_state.close())
                                                .child(
                                                    muted(
                                                        "warning: unused import in canban-web-app",
                                                    )
                                                    .font_family(MONO_FONT),
                                                )
                                        },
                                    ))
                                    .child(empty_state("Manual stage").icon(Icon::Trigger)),
                            )
                            .child(
                                section_group("Segmented & Chrome").child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_3()
                                        .child(
                                            segmented()
                                                .child(segment(
                                                    "Overview",
                                                    None,
                                                    move || seg_active.get() == 0,
                                                    move |_| {
                                                        seg_active.set(0);
                                                    },
                                                ))
                                                .child(segment(
                                                    "Tokens",
                                                    None,
                                                    move || seg_active.get() == 1,
                                                    move |_| {
                                                        seg_active.set(1);
                                                    },
                                                ))
                                                .child(segment(
                                                    "Effort",
                                                    None,
                                                    move || seg_active.get() == 2,
                                                    move |_| {
                                                        seg_active.set(2);
                                                    },
                                                )),
                                        )
                                        .child(chrome_button(Icon::Search, "Search", |_| {}))
                                        .child(copy_icon_button(
                                            "Copy SHA",
                                            "Copy SHA",
                                            28.0,
                                            14.0,
                                            SURFACE,
                                            Placement::Bottom,
                                            || {},
                                        ))
                                        .child(utility_button(
                                            Icon::Terminal,
                                            "Shell",
                                            || false,
                                            || false,
                                            |_| {},
                                        )),
                                ),
                            ),
                    )
                    .child(
                        // Right column: Inputs, Settings, Typography, Icons, Palette
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .gap_4()
                            .border_l_1()
                            .border_color(BORDER_SUBTLE)
                            .pl_5()
                            .child(
                                section_group("KPI Strip & Hairline Table")
                                    .body_gap(SPACE_SM)
                                    .child(kpi_strip([
                                        KpiItem::new("Leverage", "3.8×"),
                                        KpiItem::new("First-Pass", "67%")
                                            .detail("2/3")
                                            .tone(Tone::Attention),
                                        KpiItem::new("Cache Hit", "81.5%").tone(Tone::Info),
                                    ]))
                                    .child(
                                        hairline_table()
                                            .column("Check")
                                            .fixed_column("Duration", 72.0, true)
                                            .fixed_column("Result", 84.0, true)
                                            .row([
                                                label("cargo-check").into_element(),
                                                muted("4.2s").tabular_nums().into_element(),
                                                status("Passed", Tone::Success).into_element(),
                                            ])
                                            .row([
                                                label("clippy-wasm").into_element(),
                                                muted("3.4s").tabular_nums().into_element(),
                                                status("Failed", Tone::Danger).into_element(),
                                            ]),
                                    ),
                            )
                            .child(
                                section_group("Inputs & Settings")
                                    .body_gap(SPACE_MD)
                                    .child(field(input_val, "Branch name"))
                                    .child(
                                        settings_group()
                                            .title("Workspace")
                                            .row(settings_kv_row("Project", label("canban-core")))
                                            .row(settings_kv_row(
                                                "Branch",
                                                label("feat/review-proof-strip"),
                                            ))
                                            .row(settings_kv_row("Schema", label("v16"))),
                                    ),
                            )
                            .child(section_group("Icons").child(
                                view().flex_row().flex_wrap().gap_3().children(
                                    icons_row.into_iter().map(|ic| {
                                        view()
                                            .w(px(30.))
                                            .h(px(30.))
                                            .rounded(px(6.))
                                            .bg(SURFACE)
                                            .items_center()
                                            .justify_center()
                                            .child(icon(ic).w(px(15.)).h(px(15.)).text_color(TEXT))
                                    }),
                                ),
                            ))
                            .child(section_group("Semantic Tokens").child(
                                view().flex_row().flex_wrap().gap_2().children(
                                    swatches.iter().map(|(name, color)| {
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .px_2()
                                            .py_1()
                                            .rounded(px(6.))
                                            .bg(SURFACE)
                                            .child(
                                                view()
                                                    .w(px(12.))
                                                    .h(px(12.))
                                                    .rounded(px(3.))
                                                    .bg(*color)
                                                    .border_1()
                                                    .border_color(BORDER_SUBTLE),
                                            )
                                            .child(
                                                text(*name)
                                                    .font_family(MONO_FONT)
                                                    .text_size(px(10.5))
                                                    .text_color(MUTED),
                                            )
                                    }),
                                ),
                            )),
                    ),
            ),
        )
}

#[cfg(target_os = "linux")]
fn ensure_window_size(width: i32, height: i32) {
    use nsh_platform_linux::gtk4::prelude::*;

    if let Some(window) = nsh_platform_linux::presenting_window() {
        window.set_default_size(width, height);
        window.set_size_request(width, height);
        window.allocate(width, height, -1, None);
        if let Some(child) = window.child() {
            child.set_size_request(width, height);
            child.queue_resize();
            child.queue_draw();
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn ensure_window_size(_width: i32, _height: i32) {}

#[cfg(target_os = "linux")]
fn capture_window_png(target_w: i32, target_h: i32) -> std::result::Result<Vec<u8>, String> {
    use nsh_platform_linux::gtk4::{self as gtk, gdk, prelude::*};

    let window = nsh_platform_linux::presenting_window()
        .ok_or_else(|| "no presenting GTK window".to_owned())?;
    let child = window
        .child()
        .ok_or_else(|| "GTK window has no child widget".to_owned())?;

    let w = target_w.max(1);
    let h = target_h.max(1);
    window.set_default_size(w, h);
    window.set_size_request(w, h);
    child.set_size_request(w, h);
    window.allocate(w, h, -1, None);
    let scale = f64::from(window.scale_factor().max(1));

    let snapshot = gtk::Snapshot::new();
    snapshot.scale(scale as f32, scale as f32);
    let origin = child
        .compute_point(&window, &gtk::graphene::Point::zero())
        .unwrap_or_else(gtk::graphene::Point::zero);
    snapshot.translate(&gtk::graphene::Point::new(-origin.x(), -origin.y()));
    window.snapshot_child(&child, &snapshot);

    let (pw, ph) = ((f64::from(w) * scale) as f32, (f64::from(h) * scale) as f32);
    let node = snapshot.to_node().unwrap_or_else(|| {
        gtk::gsk::ColorNode::new(
            &gdk::RGBA::TRANSPARENT,
            &gtk::graphene::Rect::new(0.0, 0.0, pw, ph),
        )
        .upcast()
    });
    let renderer = window
        .renderer()
        .ok_or_else(|| "GTK window has no GSK renderer".to_owned())?;
    let bounds = gtk::graphene::Rect::new(0.0, 0.0, pw, ph);
    let texture = renderer.render_texture(&node, Some(&bounds));
    Ok(texture.save_to_png_bytes().to_vec())
}

#[cfg(target_os = "macos")]
fn capture_window_png(_target_w: i32, _target_h: i32) -> std::result::Result<Vec<u8>, String> {
    use nsh_platform_macos::objc2::MainThreadMarker;
    use nsh_platform_macos::objc2_app_kit::NSBitmapImageFileType;
    use nsh_platform_macos::objc2_foundation::NSDictionary;

    let mtm = MainThreadMarker::new().ok_or_else(|| "not on macOS main thread".to_owned())?;
    let view = nsh_platform_macos::presenting_view(mtm)
        .ok_or_else(|| "no presenting NSView".to_owned())?;
    let bounds = view.bounds();
    let rep = view
        .bitmapImageRepForCachingDisplayInRect(bounds)
        .ok_or_else(|| "failed to allocate NSBitmapImageRep".to_owned())?;
    view.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
    let props = NSDictionary::new();
    let data =
        unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &props) }
            .ok_or_else(|| "failed to encode PNG from NSBitmapImageRep".to_owned())?;
    Ok(data.to_vec())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn capture_window_png(_target_w: i32, _target_h: i32) -> std::result::Result<Vec<u8>, String> {
    Err("Offscreen desktop capture is supported on Linux and macOS".to_owned())
}

static FIXTURE_BACKEND: OnceLock<Arc<FixtureBackend>> = OnceLock::new();

async fn wait_ms(ms: u64) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = std::cell::RefCell::new(Some(tx));
    set_timeout(Duration::from_millis(ms), move || {
        if let Some(tx) = tx.borrow_mut().take() {
            let _ = tx.send(());
        }
    });
    let _ = rx.await;
}

#[component]
fn SnapRoot() -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    canban_ui::components::activity::set_fixed_now_ms(Some(FIXED_NOW_MS));
    let cfg = SNAP_CONFIG.get().expect("SNAP_CONFIG initialized").clone();
    let backend = FIXTURE_BACKEND
        .get()
        .expect("FIXTURE_BACKEND initialized")
        .clone();

    let show_gallery = signal(false);
    let ui = Ui::with_clock(|| FIXED_NOW_MS);
    let init_backend = backend.clone();
    batch(move || {
        ui.apply_config(&init_backend.config_for_host("local"));
        ui.apply_hosts(init_backend.host_summaries());
        ui.project.set(PROJECT_ID.to_owned());
        ui.github.filter_account.set(Some(String::new()));
        ui.runtime_clock.set(FIXED_NOW_MS);
        ui.utility_clock.set(FIXED_NOW_MS / 1_000);
        ui.insights.anchor_ms.set(Some(FIXED_NOW_MS));
        ui.accept_snapshot(init_backend.data.snapshot.clone());
        ui.snapshot_ready.set(true);
    });
    canban_ui::chats::init(ui);
    canban_ui::review::init(ui);
    canban_ui::frame::configure_window_chrome();

    spawn(async move {
        // Force exact target viewport size (overrides GTK4 Broadway's 1024x768 default)
        // and warm up async SVG icon decoding before taking the first capture.
        let (target_w, target_h) = (cfg.width, cfg.height);
        wait_ms(200).await;
        let _ = run_on_main_thread(move || ensure_window_size(target_w, target_h)).await;
        wait_ms(700).await;

        let run_result: Result<()> = async {
            fs::create_dir_all(&cfg.out_dir)
                .with_context(|| format!("create output dir {}", cfg.out_dir.display()))?;

            for theme_label in &cfg.themes {
                let theme_id = theme_id_for(theme_label);
                backend.set_theme(theme_id);
                canban_ui_kit::tokens::set_theme(theme_id);
                ui.apply_config(&backend.config_for_host("local"));
                // Allow native GTK4 window-control CSS theme transition to settle before capturing.
                wait_ms(350).await;
                let _ = run_on_main_thread(move || ensure_window_size(target_w, target_h)).await;
                wait_ms(150).await;

                for page_name in &cfg.pages {
                    match page_name.as_str() {
                        "board" => {
                            show_gallery.set(false);
                            ui.close_split_pane();
                            canban_ui::files::sidebar::close(ui);
                            ui.card.set(String::new());
                            ui.card_standalone.set(false);
                            ui.navigate("board");
                        }
                        "task-proof" => {
                            show_gallery.set(false);
                            ui.close_split_pane();
                            canban_ui::files::sidebar::close(ui);
                            ui.card_standalone.set(true);
                            ui.open_card(CARD_PROOF_ID.to_owned());
                        }
                        "diff-review" => {
                            show_gallery.set(false);
                            ui.close_split_pane();
                            canban_ui::files::sidebar::close(ui);
                            ui.card_standalone.set(false);
                            canban_ui::review::open_card(ui, CARD_PROOF_ID);
                        }
                        "workbench-notes" => {
                            show_gallery.set(false);
                            ui.close_split_pane();
                            ui.card_standalone.set(false);
                            ui.card.set(CARD_PROOF_ID.to_owned());
                            ui.chats.selected_thread.set(THREAD_CARD_ID.to_owned());
                            ui.navigate("chats");
                            let proof_worktree =
                                format!("{PROJECT_DIR}/.worktrees/card-42-review-proof");
                            canban_ui::files::sidebar::open_worktree_tab(
                                ui,
                                canban_ui::files::WorkbenchWorktreeTarget {
                                    project_id: PROJECT_ID.to_owned(),
                                    worktree_path: proof_worktree,
                                    branch: "feat/review-proof-strip".to_owned(),
                                },
                                canban_ui::files::sidebar::WorkbenchTab::Diff,
                            );
                            let st = canban_ui::files::workbench_review_state(ui);
                            let mut snap_comments = ui.snapshot.with_untracked(|s| {
                                s.review_drafts
                                    .iter()
                                    .find(|d| d.card_id == CARD_PROOF_ID)
                                    .map(|d| {
                                        canban_ui::review::model::ReviewDraftSnapshot::from_server_draft(
                                            d,
                                        )
                                        .pending_comments
                                    })
                                    .unwrap_or_default()
                            });
                            // Dismiss the 3rd (Nit) finding to demonstrate `[✓]` toggle,
                            // 0.45 dimmed dismissed styling, and `Notes (2/3)` count parity.
                            if let Some(nit) = snap_comments.get_mut(2) {
                                nit.status = ReviewCommentStatus::Dismissed;
                            }
                            st.pending_comments.set(snap_comments);
                            canban_ui::files::workbench_annotations::set_workbench_notes_drawer_open(
                                ui, true,
                            );
                        }
                        "insights" => {
                            show_gallery.set(false);
                            ui.close_split_pane();
                            canban_ui::files::sidebar::close(ui);
                            ui.insights.anchor_ms.set(Some(FIXED_NOW_MS));
                            ui.navigate("insights");
                            canban_ui::insights::refresh_data(ui, 1);
                        }
                        "workflow-studio" => {
                            show_gallery.set(false);
                            ui.close_split_pane();
                            canban_ui::files::sidebar::close(ui);
                            ui.navigate("workflows");
                        }
                        "chats" => {
                            show_gallery.set(false);
                            ui.close_split_pane();
                            canban_ui::files::sidebar::close(ui);
                            ui.chats.selected_thread.set(THREAD_CARD_ID.to_owned());
                            ui.navigate("chats");
                        }
                        "ui-kit-gallery" => {
                            ui.close_split_pane();
                            show_gallery.set(true);
                        }
                        other => bail!("Unhandled page: {other}"),
                    }

                    // Give async RPC loaders, SVG icon decoding, and NSH layout/paint passes time to settle.
                    let settle_ms = if page_name == "diff-review" || page_name == "workbench-notes"
                    {
                        700
                    } else {
                        450
                    };
                    wait_ms(settle_ms).await;
                    let _ =
                        run_on_main_thread(move || ensure_window_size(target_w, target_h)).await;
                    wait_ms(120).await;

                    let png_bytes =
                        run_on_main_thread(move || capture_window_png(target_w, target_h))
                            .await
                            .map_err(|e| anyhow::anyhow!("main thread capture failed: {e}"))?
                            .map_err(|e| anyhow::anyhow!("PNG capture failed: {e}"))?;

                    let filename = format!("{page_name}-{theme_label}.png");
                    let out_path = cfg.out_dir.join(&filename);
                    fs::write(&out_path, &png_bytes)
                        .with_context(|| format!("write {}", out_path.display()))?;

                    SNAP_MANIFEST
                        .get_or_init(|| Mutex::new(Vec::new()))
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(json!({
                            "page": page_name,
                            "theme": theme_label,
                            "path": out_path.to_string_lossy(),
                            "bytes": png_bytes.len(),
                        }));
                }
            }
            Ok(())
        }
        .await;

        if let Err(err) = run_result {
            *SNAP_ERROR
                .get_or_init(|| Mutex::new(None))
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(format!("{err:#}"));
        }
        nsh_core::element::desktop::quit();
    });

    // Deterministic captures: never grab a frame mid-transition.
    provide_context(canban_ui_kit::motion::ReducedMotion(signal(true)));
    dynamic(move || {
        if show_gallery.get() {
            ui_kit_gallery_screen().into_element()
        } else {
            canban_ui::frame::screen(ui).into_element()
        }
    })
}

fn write_fixture_json(path: &Path, data: &FixtureData) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(&data.export_bundle_json())?;
    fs::write(path, bytes).with_context(|| format!("write fixture json {}", path.display()))?;
    Ok(())
}

fn main() -> Result<()> {
    let cfg = parse_args()?;
    let fixture = Arc::new(FixtureData::build()?);

    if let Some(dump_path) = &cfg.dump_fixture_json {
        write_fixture_json(dump_path, &fixture)?;
        if cfg.pages.is_empty() {
            return Ok(());
        }
        // When --dump-fixture-json is used standalone (no --out capture requested), exit cleanly.
        if std::env::args().any(|a| a == "--dump-only") {
            return Ok(());
        }
    }

    let backend = Arc::new(FixtureBackend::new(fixture));
    let _ = FIXTURE_BACKEND.set(backend.clone());
    canban_ui::backend::set(backend)
        .map_err(|_| anyhow::anyhow!("UiBackend was already initialized"))?;
    let _ = SNAP_CONFIG.set(cfg.clone());

    canban_ui::platform::init_host(vec![nsh_base::registry(), canban_ui::registry()]);
    let ok = canban_ui::platform::run_root::<SnapRoot>(
        "dev.canban.ui-snap".to_owned(),
        "Canban UI Snap",
        (cfg.width, cfg.height),
    );

    if let Some(err) = SNAP_ERROR
        .get()
        .and_then(|m| m.lock().unwrap_or_else(|e| e.into_inner()).clone())
    {
        bail!("{err}");
    }
    if !ok {
        bail!("Native UI snap host exited with error");
    }

    let manifest = SNAP_MANIFEST
        .get()
        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .unwrap_or_default();
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "out": cfg.out_dir.to_string_lossy(),
            "images": manifest,
        }))?
    );
    Ok(())
}
