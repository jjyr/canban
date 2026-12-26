//! Scenario #1 — Card state automation triggers:
//! v1->v12 workflow migration check, v12 workflow publication, manual + column-entry triggers,
//! idempotent `request_key`, approval `rework` + `approve`, mid-workflow partition & server
//! crash/bounce, `workflow.stop`, orthogonal Herdr `done` vs explicit `execution.report`.
use crate::{
    acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn},
    exec::SimGitRepo,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};
use anyhow::{Context, Result, ensure};
use canban_types::Card;
use rand::Rng;
use serde_json::json;
use std::time::Duration;

const LEGACY_V1_YAML: &str = r#"schema: 1
id: legacy-migrate
name: Legacy Migration Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  start:
    event: manual
    start_at: finish
steps:
  - id: finish
    uses: complete
"#;

const WORKFLOW_YAML_V12: &str = r#"schema: 13
id: sim-flow
name: Sim Automation Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  start:
    event: manual
    start_at: plan
  develop:
    event: card.column_entered
    start_at: build
    match:
      column: develop
steps:
  - id: plan
    uses: agent
    with:
      default_agent: codex
      instruction: Plan the simulated task
    next: approve
  - id: approve
    uses: approval
    with:
      title: Approve simulated plan
    next: to_develop
    on_changes_requested: plan
  - id: to_develop
    uses: card.move
    with:
      column: develop
    next: build
  - id: build
    uses: agent
    with:
      default_agent: developer
      instruction: Build the simulated task
    next: to_review
  - id: to_review
    uses: card.move
    with:
      column: review
    next: finish
  - id: finish
    uses: complete
"#;

const LEGACY_V14_MIGRATION_YAML: &str = r#"schema: 14
id: v14-bot-runtime-migrate
name: Legacy v14 Bot and Runtime Migration
workspace:
  create_worktree: false
  sync_base: false
on:
  develop:
    event: card.column_entered
    start_at: dev_role
    match:
      column: develop
steps:
  - id: dev_role
    uses: agent
    with:
      default_agent: developer
      instruction: Build task
    next: rev_role
  - id: rev_role
    uses: agent
    with:
      override: reviewer
      instruction: Review task
    next: explicit_rt
  - id: explicit_rt
    uses: agent
    with:
      override: codex
      instruction: Run on codex
    next: explicit_bot
  - id: explicit_bot
    uses: agent
    with:
      bot: sec-auditor
      instruction: Audit with bot
    next: ship
  - id: ship
    uses: deliver
    with:
      profile: merger
    next: finish
  - id: finish
    uses: complete
"#;

const V15_DEFAULT_DISPATCH_YAML: &str = r#"schema: 15
id: v15-default-dispatch-flow
name: V15 Default Dispatch Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  develop:
    event: card.column_entered
    start_at: build
    match:
      column: develop
  review:
    event: card.column_entered
    start_at: check
    match:
      column: review
steps:
  - id: build
    uses: agent
    with:
      instruction: Build with default ACP runtime
    next: to_review
  - id: to_review
    uses: card.move
    with:
      column: review
    next: check
  - id: check
    uses: agent
    with:
      runtime: codex
      instruction: Explicit codex check
    next: finish
  - id: finish
    uses: complete
"#;

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "card_automation");
    cfg.remote_hosts = vec!["remote-a".into()];
    cfg.framed_local_transport = true;
    cfg.min_latency_ms = 5;
    cfg.max_latency_ms = 35;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // Use seed to vary mid-workflow fault placement and timing jitter.
        let bounce_before_rework = world.rng.random_bool(0.5);
        let jitter_ms = world.rng.random_range(150..=600);

        let dir = world.project_dir("wf-auto")?;
        let proj = world.client_call(
            "project.create",
            json!({ "host_id": "remote-a", "name": "Automation", "directory": dir }),
            None,
        )?;
        let pid = proj["id"].as_str().unwrap().to_owned();
        let raw_pid = canban_types::split_qualified_host_id(&pid)
            .map(|(_, r)| r.to_owned())
            .unwrap_or_else(|| pid.clone());

        // Exercise sequential workflow schema migration (schema 1 -> CURRENT v12) alongside v12.
        let sources =
            world.client_call("workflow.sources", json!({ "project_id": pid }), Some(&pid))?;
        let _ = world.client_call(
            "workflow.apply",
            json!({
                "project_id": pid,
                "revision": sources["revision"],
                "sources": [
                    { "filename": "legacy-migrate.yaml", "source": LEGACY_V1_YAML },
                    { "filename": "sim-flow.yaml", "source": WORKFLOW_YAML_V12 },
                ],
            }),
            Some(&pid),
        )?;
        let migrated_sources =
            world.client_call("workflow.sources", json!({ "project_id": pid }), Some(&pid))?;
        let migrated_yaml = migrated_sources["sources"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| s["filename"] == "legacy-migrate.yaml")
            .and_then(|s| s["source"].as_str())
            .unwrap_or("");
        let current_schema = format!("schema: {}", canban_workflow_engine::migrations::CURRENT);
        ensure!(
            migrated_yaml.contains(&current_schema),
            "Expected schema: 1 workflow to migrate to {current_schema} on publish, got:\n{migrated_yaml}"
        );
        world.hit("workflow.schema_migrated_v1_to_v12");

        // Card 1: manual start + idempotent `request_key` -> plan agent -> Herdr done (must NOT
        // advance!) -> blocked report -> card.continue -> completed report (idempotent replay) ->
        // approval gate -> `rework` loop back to `plan` -> mid-workflow partition & server bounce ->
        // approve -> develop -> build agent -> review -> complete!
        let c1 = world.client_call(
            "card.create",
            json!({ "project_id": pid, "title": "Automated Feature", "body": "Ship it" }),
            Some(&pid),
        )?;
        let cid1 = c1["id"].as_str().unwrap().to_owned();
        let raw_cid1 = canban_types::split_qualified_host_id(&cid1)
            .map(|(_, r)| r.to_owned())
            .unwrap_or_else(|| cid1.clone());

        // First Bot ACP turn fails via mid-stream EOF so we verify attention/failed state +
        // optional mid-flight bounce + `card.continue` recovery -> `waiting_approval`.
        world
            .acp("remote-a")
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                inject_mid_stream_eof: true,
                ..SimAcpScriptedTurn::default()
            });

        let run1 = world.client_call(
            "workflow.start",
            json!({
                "workflow_id": "sim-flow",
                "card_id": cid1,
                "entry": "start",
                "request_key": format!("wf-start-{seed}"),
            }),
            Some(&pid),
        )?;
        let run1_dup = world.client_call(
            "workflow.start",
            json!({
                "workflow_id": "sim-flow",
                "card_id": cid1,
                "entry": "start",
                "request_key": format!("wf-start-{seed}"),
            }),
            Some(&pid),
        )?;
        ensure!(
            run1["id"] == run1_dup["id"],
            "Duplicate workflow.start with same request_key spawned a second run!"
        );

        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.card_id.as_deref() == Some(raw_cid1.as_str()) && r.state == "failed"))
        })?;
        oracle.check_step_invariants(world)?;

        // Optional seed-varied mid-workflow partition & server crash/bounce before rework.
        if bounce_before_rework {
            world.partition("ui-client", "remote-a");
            world.advance(Duration::from_millis(jitter_ms))?;
            world.crash_server("remote-a")?;
            world.advance(Duration::from_millis(200))?;
            world.bounce_server("remote-a")?;
            world.heal_and_quiesce(15_000)?;
            world.hit("workflow.mid_flight_bounce");
        }

        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let card = snap.cards.iter().find(|c| c.id == raw_cid1).unwrap();
            ensure!(
                card.attention.is_some(),
                "Failed Bot ACP turn must set attention"
            );
            ensure!(
                snap.terminals.iter().all(|t| t.agent.is_none()),
                "Expected zero PTY-Agent terminals"
            );
        }

        // Resume via `card.continue` -> default Bot ACP turn completes -> `waiting_approval`.
        let blocked_rev = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .cards
            .iter()
            .find(|c| c.id == raw_cid1)
            .unwrap()
            .revision;
        let _ = world.client_call(
            "card.continue",
            json!({
                "card_id": cid1,
                "revision": blocked_rev,
                "message": "Proceed with option A",
            }),
            Some(&pid),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_cid1.as_str())
                    && r.state == "waiting_approval"
                    && r.step.as_deref() == Some("approve")
            }))
        })?;

        let (wf_id, wf_visit_1, card_rev_1) = {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let wf = snap
                .workflow_runs
                .iter()
                .find(|r| r.card_id.as_deref() == Some(raw_cid1.as_str()))
                .unwrap();
            ensure!(
                wf.state == "waiting_approval" && wf.step.as_deref() == Some("approve"),
                "Expected waiting_approval at approve, got state={} step={:?}",
                wf.state,
                wf.step
            );
            let card = snap.cards.iter().find(|c| c.id == raw_cid1).unwrap();
            (wf.id.clone(), wf.visit, card.revision)
        };
        let qualified_wf_id = canban_types::qualify_host_id("remote-a", &wf_id);

        // Exercise `workflow.decide(rework)` -> routes back to `plan` with incremented visit!
        let _ = world.client_call(
            "workflow.decide",
            json!({
                "run_id": qualified_wf_id,
                "visit": wf_visit_1,
                "revision": card_rev_1,
                "decision": "rework",
                "feedback": "Add failure recovery plan",
                "request_key": format!("wf-rework-{seed}"),
            }),
            Some(&pid),
        )?;
        // Rework re-enters `plan` -> Bot ACP completes -> back to `waiting_approval` -> approve!
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.id == wf_id && r.state == "waiting_approval" && r.visit > wf_visit_1))
        })?;
        world.hit("workflow.rework");
        oracle.check_step_invariants(world)?;

        // Seed-varied mid-workflow fault during approval if not bounced earlier.
        if !bounce_before_rework {
            world.partition("ui-client", "remote-a");
            world.advance(Duration::from_millis(jitter_ms))?;
            world.crash_server("remote-a")?;
            world.advance(Duration::from_millis(200))?;
            world.bounce_server("remote-a")?;
            world.heal_and_quiesce(15_000)?;
            world.hit("workflow.mid_flight_bounce");
        }

        let (wf_visit_2, card_rev_2) = {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let wf = snap.workflow_runs.iter().find(|r| r.id == wf_id).unwrap();
            ensure!(
                wf.state == "waiting_approval" && wf.step.as_deref() == Some("approve"),
                "Expected waiting_approval after rework, got state={} step={:?}",
                wf.state,
                wf.step
            );
            let card = snap.cards.iter().find(|c| c.id == raw_cid1).unwrap();
            (wf.visit, card.revision)
        };

        let _ = world.client_call(
            "workflow.decide",
            json!({
                "run_id": qualified_wf_id,
                "visit": wf_visit_2,
                "revision": card_rev_2,
                "decision": "approve",
                "request_key": format!("wf-approve-{seed}"),
            }),
            Some(&pid),
        )?;

        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.id == wf_id && r.state == "completed"))
        })?;
        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let card = snap.cards.iter().find(|c| c.id == raw_cid1).unwrap();
            ensure!(card.stage == "review", "Expected card in review");
            let wf = snap.workflow_runs.iter().find(|r| r.id == wf_id).unwrap();
            ensure!(wf.state == "completed");
        }
        world.hit("workflow.full_happy_path");

        // Card 2: Direct `card.move` into `develop` triggers `card.column_entered` ONCE,
        // then exercise `workflow.stop` mid-execution!
        world
            .acp("remote-a")
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                permission_request: Some(SimAcpPermissionSpec::default()),
                ..SimAcpScriptedTurn::default()
            });
        let c2 = world.client_call(
            "card.create",
            json!({ "project_id": pid, "title": "Direct Develop Trigger + Stop" }),
            Some(&pid),
        )?;
        let cid2 = c2["id"].as_str().unwrap().to_owned();
        let raw_cid2 = canban_types::split_qualified_host_id(&cid2)
            .map(|(_, r)| r.to_owned())
            .unwrap_or_else(|| cid2.clone());
        let rev2 = c2["revision"].as_u64().unwrap();

        let _ = world.client_call(
            "card.move",
            json!({ "card_id": cid2, "revision": rev2, "stage": "develop" }),
            Some(&pid),
        )?;

        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_cid2.as_str())
                    && r.state == "waiting_agent"
                    && r.inputs.get("bot_dispatch").is_some()
            }) && !snap.pending_actions.is_empty())
        })?;

        let c2_run_id = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .workflow_runs
            .into_iter()
            .find(|r| r.card_id.as_deref() == Some(raw_cid2.as_str()) && r.active())
            .unwrap()
            .id;
        let qualified_c2_run = canban_types::qualify_host_id("remote-a", &c2_run_id);
        let _ = world.client_call(
            "workflow.stop",
            json!({ "run_id": qualified_c2_run }),
            Some(&pid),
        )?;
        world.hit("workflow.stop");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;

        let final_snap = world.server("remote-a").unwrap().snapshot()?;
        let c2_runs: Vec<_> = final_snap
            .workflow_runs
            .iter()
            .filter(|r| r.card_id.as_deref() == Some(raw_cid2.as_str()))
            .collect();
        ensure!(
            c2_runs.len() == 1 && !c2_runs[0].active(),
            "Column-entry trigger must spawn 1 run and workflow.stop must terminate it; got {c2_runs:?}"
        );
        ensure!(final_snap.projects.iter().any(|p| p.id == raw_pid));

        {
            // ---------------------------------------------------------------------
            // Schema 14 -> 15 migration, mutual exclusivity (`bot` vs `runtime`),
            // legacy JSON tolerance, and default/bot/runtime dispatch checks.
            // ---------------------------------------------------------------------
            let _ = world.client_call(
                "bot.create",
                json!({
                    "host_id": "remote-a",
                    "name": "Migrate Bot",
                    "slug": "sec-auditor-mig",
                    "acp_agent": "agy",
                    "role_instruction": "Audit migrated workflows.",
                }),
                None,
            )?;
            let dir2 = world.project_dir("wf-v15-migration")?;
            let proj2 = world.client_call(
                "project.create",
                json!({ "host_id": "remote-a", "name": "Schema V15 Migration", "directory": dir2 }),
                None,
            )?;
            let pid2 = proj2["id"].as_str().unwrap().to_owned();
            let src2 = world.client_call(
                "workflow.sources",
                json!({ "project_id": pid2 }),
                Some(&pid2),
            )?;

            // 1a. Reject specifying BOTH `bot` and `runtime` on `uses: agent`.
            let invalid_dual_agent = r#"schema: 15
id: invalid-dual-agent
name: Invalid Dual Agent Step
on:
  start:
    event: manual
    start_at: bad
steps:
  - id: bad
    uses: agent
    with:
      bot: sec-auditor-mig
      runtime: codex
    next: finish
  - id: finish
    uses: complete
"#;
            let dual_agent_err = world
                .client_call(
                    "workflow.apply",
                    json!({
                        "project_id": pid2,
                        "revision": src2["revision"],
                        "sources": [{ "filename": "bad-agent.yaml", "source": invalid_dual_agent }],
                    }),
                    Some(&pid2),
                )
                .expect_err(
                    "Expected workflow.apply to reject both bot and runtime on uses: agent",
                );
            ensure!(
                format!("{dual_agent_err:#}").contains("bot")
                    && format!("{dual_agent_err:#}").contains("runtime"),
                "Unexpected dual bot+runtime agent error: {dual_agent_err:#}"
            );

            // 1b. Reject specifying BOTH `bot` and `runtime` on `uses: deliver`.
            let invalid_dual_deliver = r#"schema: 15
id: invalid-dual-deliver
name: Invalid Dual Deliver Step
workspace:
  create_worktree: true
  sync_base: false
on:
  start:
    event: manual
    start_at: ship
steps:
  - id: ship
    uses: deliver
    with:
      bot: sec-auditor-mig
      runtime: codex
    next: finish
  - id: finish
    uses: complete
"#;
            let dual_deliver_err = world
                .client_call(
                    "workflow.apply",
                    json!({
                        "project_id": pid2,
                        "revision": src2["revision"],
                        "sources": [{ "filename": "bad-deliver.yaml", "source": invalid_dual_deliver }],
                    }),
                    Some(&pid2),
                )
                .expect_err("Expected workflow.apply to reject both bot and runtime on uses: deliver");
            ensure!(
                format!("{dual_deliver_err:#}").contains("bot")
                    && format!("{dual_deliver_err:#}").contains("runtime"),
                "Unexpected dual bot+runtime deliver error: {dual_deliver_err:#}"
            );

            // 1c. Reject legacy `default_agent` / `override` / `profile` keys on schema 15 YAML.
            let invalid_legacy_v15 = r#"schema: 15
id: invalid-legacy-v15
name: Invalid Legacy Keys in V15
on:
  start:
    event: manual
    start_at: bad
steps:
  - id: bad
    uses: agent
    with:
      default_agent: developer
    next: finish
  - id: finish
    uses: complete
"#;
            ensure!(
                world
                    .client_call(
                        "workflow.apply",
                        json!({
                            "project_id": pid2,
                            "revision": src2["revision"],
                            "sources": [{ "filename": "bad-legacy.yaml", "source": invalid_legacy_v15 }],
                        }),
                        Some(&pid2),
                    )
                    .is_err(),
                "schema: 15 must reject legacy default_agent"
            );

            // 2. Apply schema 14 migration fixture (`default_agent: developer`, `override: reviewer`,
            //    `profile: merger` stripped; `override: codex` -> `runtime: codex`;
            //    custom `bot: sec-auditor-mig` preserved as `bot: sec-auditor-mig`).
            let v14_with_slug =
                LEGACY_V14_MIGRATION_YAML.replace("bot: sec-auditor", "bot: sec-auditor-mig");
            let _ = world.client_call(
                "workflow.apply",
                json!({
                    "project_id": pid2,
                    "revision": src2["revision"],
                    "sources": [
                        { "filename": "v14-migrate.yaml", "source": v14_with_slug },
                        { "filename": "v15-default.yaml", "source": V15_DEFAULT_DISPATCH_YAML },
                    ],
                }),
                Some(&pid2),
            )?;
            let migrated2 = world.client_call(
                "workflow.sources",
                json!({ "project_id": pid2 }),
                Some(&pid2),
            )?;
            let v14_yaml = migrated2["sources"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|s| s["filename"] == "v14-migrate.yaml")
                .and_then(|s| s["source"].as_str())
                .unwrap_or("");
            ensure!(
                v14_yaml.contains(&format!(
                    "schema: {}",
                    canban_workflow_engine::migrations::CURRENT
                )) && !v14_yaml.contains("default_agent:")
                    && !v14_yaml.contains("override:")
                    && !v14_yaml.contains("profile:")
                    && !v14_yaml.contains("developer")
                    && !v14_yaml.contains("reviewer")
                    && !v14_yaml.contains("merger")
                    && v14_yaml.contains("runtime: codex")
                    && v14_yaml.contains("bot: sec-auditor-mig"),
                "Expected schema 14->15 migration to strip legacy roles and preserve runtime/bot, got:\n{v14_yaml}"
            );

            // Also verify direct `canban_workflow_engine::source::parse` migration for custom bot slug
            // in legacy `profile:`/`override:`/`default_agent:` fields.
            let custom_slug_v14 = r#"schema: 14
id: v14-custom-slug
name: Custom Slug V14
on:
  start:
    event: manual
    start_at: a
steps:
  - id: a
    uses: agent
    with:
      default_agent: sec-auditor-mig
      instruction: Custom bot slug
    next: b
  - id: b
    uses: deliver
    with:
      profile: sec-auditor-mig
    next: finish
  - id: finish
    uses: complete
"#;
            let mig_custom_yaml =
                canban_workflow_engine::migrations::upgrade_yaml(custom_slug_v14)?
                    .context("expected schema 14 custom slug YAML to upgrade to schema 15")?;
            ensure!(
                mig_custom_yaml.contains(&format!(
                    "schema: {}",
                    canban_workflow_engine::migrations::CURRENT
                )) && mig_custom_yaml.matches("bot: sec-auditor-mig").count() == 2
                    && !mig_custom_yaml.contains("default_agent:")
                    && !mig_custom_yaml.contains("profile:"),
                "Expected legacy custom bot slug to migrate to with.bot on both agent & deliver:\n{mig_custom_yaml}"
            );

            // Verify legacy persisted SQLite JSON for `WorkflowStep` (`default_agent`, `override`, `profile`).
            let legacy_wf_json = json!({
                "id": "legacy-sql-wf",
                "name": "Legacy SQL WF",
                "entries": {},
                "steps": {
                    "s_dev": { "type": "agent", "default_agent": "developer", "instruction": "a", "next": "s_rt" },
                    "s_rt": { "type": "agent", "override": "codex", "instruction": "b", "next": "s_bot" },
                    "s_bot": { "type": "agent", "default_agent": "my-custom-bot", "instruction": "c", "next": "s_del" },
                    "s_del": { "type": "deliver", "profile": "merger", "next": "end" },
                    "end": { "type": "complete" }
                }
            });
            let parsed_wf: canban_types::WorkflowDefinition =
                serde_json::from_value(legacy_wf_json)
                    .context("legacy WorkflowDefinition JSON with default_agent/override/profile must deserialize")?;
            ensure!(
                (
                    parsed_wf.steps["s_dev"].agent_bot(),
                    parsed_wf.steps["s_dev"].agent_runtime()
                ) == (None, None)
                    && (
                        parsed_wf.steps["s_rt"].agent_bot(),
                        parsed_wf.steps["s_rt"].agent_runtime(),
                    ) == (None, Some("codex"))
                    && (
                        parsed_wf.steps["s_bot"].agent_bot(),
                        parsed_wf.steps["s_bot"].agent_runtime(),
                    ) == (Some("my-custom-bot"), None)
                    && (
                        parsed_wf.steps["s_del"].deliver_bot(),
                        parsed_wf.steps["s_del"].deliver_runtime(),
                    ) == (None, None),
                "unexpected legacy WorkflowStepWire mapping: {:?}",
                parsed_wf.steps
            );
            // Unknown field must still be rejected by deny_unknown_fields.
            let bad_step_json = json!({ "type": "agent", "bogus_field": 1, "instruction": "x" });
            ensure!(
                serde_json::from_value::<canban_types::WorkflowStep>(bad_step_json).is_err(),
                "WorkflowStepWire must still reject unknown fields"
            );
            world.hit("profile_removal.workflow_v15_migration_and_validation");

            // Keep only `v15-default.yaml` enabled for execution check.
            let _ = world.client_call(
                "workflow.apply",
                json!({
                    "project_id": pid2,
                    "revision": migrated2["revision"],
                    "sources": [
                        { "filename": "v15-default.yaml", "source": V15_DEFAULT_DISPATCH_YAML },
                    ],
                }),
                Some(&pid2),
            )?;

            // 3. Legacy `card.create` containing `"assignee": "codex"` is tolerated cleanly without
            //    persisting an assignee, and runs default ACP step + explicit `runtime: codex` step.
            let ca = world.client_call(
                "card.create",
                json!({
                    "view": "full",
                    "project_id": pid2,
                    "title": "Create & Start V15 Default",
                    "body": "Implement directly in develop",
                    "assignee": "codex",
                    "stage": "develop",
                }),
                Some(&pid2),
            )?;
            ensure!(
                ca.get("assignee").is_none() && ca["stage"].as_str() == Some("develop"),
                "Expected Create & Start receipt without assignee & stage=develop, got {ca}"
            );
            let raw_ca = canban_types::unqualified_entity_id(ca["id"].as_str().unwrap()).to_owned();
            world.wait_until(10_000, |w| {
                let snap = w.server("remote-a").unwrap().snapshot()?;
                Ok(snap.workflow_runs.iter().any(|r| {
                    r.card_id.as_deref() == Some(raw_ca.as_str()) && r.state == "completed"
                }))
            })?;
            world.heal_and_quiesce(15_000)?;
            oracle.check_quiescent_invariants(world)?;
        }

        // =====================================================================
        // Board Ranking (`before_card_id` + rank compaction) & Durability
        // =====================================================================
        let strip = |id: &str| {
            canban_types::split_qualified_host_id(id)
                .map(|(_, r)| r.to_owned())
                .unwrap_or_else(|| id.to_owned())
        };
        let stage_order =
            |w: &crate::world::SimWorld, project_raw: &str, stage: &str| -> Result<Vec<String>> {
                let mut cards: Vec<Card> = w
                    .server("remote-a")
                    .unwrap()
                    .snapshot()?
                    .cards
                    .into_iter()
                    .filter(|c| c.project_id == project_raw && c.stage == stage && c.active())
                    .collect();
                cards.sort_by(Card::board_cmp);
                Ok(cards.into_iter().map(|c| c.id).collect())
            };

        let board_dir = world.project_dir(&format!("board-rank-{seed}"))?;
        let exec_remote = world
            .exec_runner("remote-a")
            .context("remote-a SimExec unavailable")?;
        exec_remote.register_git_repo(&board_dir, SimGitRepo::default());
        let proj_board = world.client_call(
            "project.create",
            json!({
                "host_id": "remote-a",
                "name": "BoardRanking",
                "directory": board_dir,
                "target_branch": "main",
            }),
            None,
        )?;
        let pid_board = proj_board["id"].as_str().unwrap().to_owned();
        let raw_pid_board = strip(&pid_board);
        let board_sources = world.client_call(
            "workflow.sources",
            json!({ "project_id": pid_board }),
            Some(&pid_board),
        )?;
        let board_wf_yaml = WORKFLOW_YAML_V12.replace("id: sim-flow", "id: board-rank-flow");
        let _ = world.client_call(
            "workflow.apply",
            json!({
                "project_id": pid_board,
                "revision": board_sources["revision"],
                "sources": [{ "filename": "board-rank-flow.yaml", "source": board_wf_yaml }],
            }),
            Some(&pid_board),
        )?;

        let ca = world.client_call(
            "card.create",
            json!({ "project_id": pid_board, "title": "Rank A" }),
            Some(&pid_board),
        )?;
        let cb = world.client_call(
            "card.create",
            json!({ "project_id": pid_board, "title": "Rank B" }),
            Some(&pid_board),
        )?;
        let cc = world.client_call(
            "card.create",
            json!({ "project_id": pid_board, "title": "Rank C" }),
            Some(&pid_board),
        )?;
        let (cid_a, raw_a) = (
            ca["id"].as_str().unwrap().to_owned(),
            strip(ca["id"].as_str().unwrap()),
        );
        let (cid_b, raw_b) = (
            cb["id"].as_str().unwrap().to_owned(),
            strip(cb["id"].as_str().unwrap()),
        );
        let (cid_c, raw_c) = (
            cc["id"].as_str().unwrap().to_owned(),
            strip(cc["id"].as_str().unwrap()),
        );

        // Give C a real human_gate (failed Bot ACP turn on plan) and verify same-column reorder
        // preserves human_gate, is idempotent, emits one `card.order_changed`, and survives bounce!
        world
            .acp("remote-a")
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                inject_mid_stream_eof: true,
                ..SimAcpScriptedTurn::default()
            });
        let _ = world.client_call(
            "workflow.start",
            json!({ "workflow_id": "board-rank-flow", "card_id": cid_c, "entry": "start" }),
            Some(&pid_board),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.card_id.as_deref() == Some(raw_c.as_str()) && r.state == "failed"))
        })?;
        world.advance(Duration::from_millis(250))?;
        let (c_rev_before, c_gate_before, terms_before) = {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let c = snap.cards.iter().find(|c| c.id == raw_c).unwrap();
            ensure!(
                c.human_gate.is_some(),
                "Expected blocked report to set human_gate on C"
            );
            (c.revision, c.human_gate.clone(), snap.terminals.len())
        };
        let reorder_args = json!({
            "card_id": cid_c,
            "revision": c_rev_before,
            "stage": "backlog",
            "before_card_id": cid_b,
            "request_key": format!("reorder-c-{seed}"),
        });
        let moved_c = world.client_call("card.move", reorder_args.clone(), Some(&pid_board))?;
        let moved_c_dup = world.client_call("card.move", reorder_args, Some(&pid_board))?;
        ensure!(moved_c["revision"] == moved_c_dup["revision"]);
        ensure!(
            stage_order(world, &raw_pid_board, "backlog")?
                == vec![raw_a.clone(), raw_c.clone(), raw_b.clone()],
            "Expected backlog order [A, C, B]"
        );
        {
            let srv = world.server("remote-a").unwrap();
            let snap = srv.snapshot()?;
            let c_live = snap.cards.iter().find(|c| c.id == raw_c).unwrap();
            ensure!(
                c_live.human_gate == c_gate_before,
                "Reorder must preserve human_gate"
            );
            ensure!(
                snap.terminals.len() == terms_before,
                "Same-column reorder must not dispatch agents"
            );
            let order_events = srv
                .events()?
                .into_iter()
                .filter(|e| e.card_id == raw_c && e.kind == "card.order_changed")
                .count();
            ensure!(
                order_events == 1,
                "Expected exactly 1 card.order_changed event, got {order_events}"
            );
        }
        // No-op reorder must not bump revision.
        let c_rev_after = moved_c["revision"].as_u64().unwrap();
        let noop_c = world.client_call(
            "card.move",
            json!({
                "card_id": cid_c,
                "revision": c_rev_after,
                "stage": "backlog",
                "before_card_id": cid_b,
            }),
            Some(&pid_board),
        )?;
        ensure!(
            noop_c["revision"].as_u64() == Some(c_rev_after),
            "No-op reorder must not bump revision"
        );
        // Durability across server bounce.
        world.bounce_server("remote-a")?;
        world.heal_and_quiesce(10_000)?;
        ensure!(
            stage_order(world, &raw_pid_board, "backlog")?
                == vec![raw_a.clone(), raw_c.clone(), raw_b.clone()],
            "Custom backlog order must survive restart"
        );

        // Cross-column drop with `before_card_id` + idempotent replay dispatches exactly once;
        // stale revision and missing anchor reject cleanly without mutating snapshot.
        // Hold B & A in `develop` (via failing Bot ACP turns) so B stays in `develop` as the drop
        // anchor when A is dropped before B.
        for _ in 0..2 {
            world
                .acp("remote-a")
                .unwrap()
                .enqueue_turn(SimAcpScriptedTurn {
                    inject_mid_stream_eof: true,
                    ..SimAcpScriptedTurn::default()
                });
        }
        let b_rev = cb["revision"].as_u64().unwrap();
        let _ = world.client_call(
            "card.move",
            json!({ "card_id": cid_b, "revision": b_rev, "stage": "develop" }),
            Some(&pid_board),
        )?;
        let a_rev = ca["revision"].as_u64().unwrap();
        let drop_args = json!({
            "card_id": cid_a,
            "revision": a_rev,
            "stage": "develop",
            "before_card_id": cid_b,
            "request_key": format!("drop-a-{seed}"),
        });
        let dropped_a = world.client_call("card.move", drop_args.clone(), Some(&pid_board))?;
        let _ = world.client_call("card.move", drop_args, Some(&pid_board))?;
        ensure!(
            stage_order(world, &raw_pid_board, "develop")? == vec![raw_a.clone(), raw_b.clone()],
            "Expected develop order [A, B]"
        );
        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let a_runs = snap
                .workflow_runs
                .iter()
                .filter(|r| r.card_id.as_deref() == Some(raw_a.as_str()))
                .count();
            ensure!(
                a_runs == 1,
                "Cross-column idempotent drop must dispatch exactly once (got {a_runs})"
            );
        }
        let a_rev_new = dropped_a["revision"].as_u64().unwrap();
        ensure!(
            world
                .client_call(
                    "card.move",
                    json!({ "card_id": cid_a, "revision": a_rev, "stage": "develop", "before_card_id": null }),
                    Some(&pid_board),
                )
                .is_err(),
            "Stale revision card.move must fail"
        );
        ensure!(
            world
                .client_call(
                    "card.move",
                    json!({ "card_id": cid_a, "revision": a_rev_new, "stage": "backlog", "before_card_id": "missing" }),
                    Some(&pid_board),
                )
                .is_err(),
            "Missing before_card_id anchor must fail"
        );
        ensure!(
            stage_order(world, &raw_pid_board, "develop")? == vec![raw_a.clone(), raw_b.clone()],
            "Rejected moves must leave board order unchanged"
        );

        // Exhausted midpoint ranks compact cleanly without bumping peer revisions or altering order!
        let cx = world.client_call(
            "card.create",
            json!({ "project_id": pid_board, "title": "Compact X" }),
            Some(&pid_board),
        )?;
        let cy = world.client_call(
            "card.create",
            json!({ "project_id": pid_board, "title": "Compact Y" }),
            Some(&pid_board),
        )?;
        let cz = world.client_call(
            "card.create",
            json!({ "project_id": pid_board, "title": "Compact Z" }),
            Some(&pid_board),
        )?;
        let cw = world.client_call(
            "card.create",
            json!({ "project_id": pid_board, "title": "Compact W" }),
            Some(&pid_board),
        )?;
        let (cid_x, raw_x) = (
            cx["id"].as_str().unwrap().to_owned(),
            strip(cx["id"].as_str().unwrap()),
        );
        let (cid_y, raw_y) = (
            cy["id"].as_str().unwrap().to_owned(),
            strip(cy["id"].as_str().unwrap()),
        );
        let (cid_z, raw_z) = (
            cz["id"].as_str().unwrap().to_owned(),
            strip(cz["id"].as_str().unwrap()),
        );
        let (cid_w, raw_w) = (
            cw["id"].as_str().unwrap().to_owned(),
            strip(cw["id"].as_str().unwrap()),
        );
        // Give X and Y explicit board_order separated by GAP (1024): move Y before W, then X before Y.
        let _ = world.client_call(
            "card.move",
            json!({ "card_id": cid_y, "revision": cy["revision"], "stage": "backlog", "before_card_id": cid_w }),
            Some(&pid_board),
        )?;
        let _ = world.client_call(
            "card.move",
            json!({ "card_id": cid_x, "revision": cx["revision"], "stage": "backlog", "before_card_id": cid_y }),
            Some(&pid_board),
        )?;
        let (x_rev_pin, y_rev_pin) = {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let x = snap.cards.iter().find(|c| c.id == raw_x).unwrap();
            let y = snap.cards.iter().find(|c| c.id == raw_y).unwrap();
            (x.revision, y.revision)
        };
        // Repeatedly bisect the gap right after X using Z and W until gap == 1, then one more move compacts!
        let mut right_cid = cid_y.clone();
        let mut right_raw = raw_y.clone();
        let mut next_is_z = true;
        let mut compacted = false;
        for _ in 0..16 {
            let (mover_cid, mover_raw) = if next_is_z {
                (&cid_z, &raw_z)
            } else {
                (&cid_w, &raw_w)
            };
            let (mover_rev, x_ord_before, right_ord_before) = {
                let snap = world.server("remote-a").unwrap().snapshot()?;
                let m = snap.cards.iter().find(|c| c.id == *mover_raw).unwrap();
                let x = snap.cards.iter().find(|c| c.id == raw_x).unwrap();
                let r = snap.cards.iter().find(|c| c.id == right_raw).unwrap();
                (m.revision, x.board_order, r.board_order)
            };
            let gap_before = match (x_ord_before, right_ord_before) {
                (Some(l), Some(r)) => r - l,
                _ => i64::MAX,
            };
            let _ = world.client_call(
                "card.move",
                json!({
                    "card_id": mover_cid,
                    "revision": mover_rev,
                    "stage": "backlog",
                    "before_card_id": right_cid,
                }),
                Some(&pid_board),
            )?;
            let snap_after = world.server("remote-a").unwrap().snapshot()?;
            let x_after = snap_after.cards.iter().find(|c| c.id == raw_x).unwrap();
            let y_after = snap_after.cards.iter().find(|c| c.id == raw_y).unwrap();
            ensure!(
                x_after.revision == x_rev_pin && y_after.revision == y_rev_pin,
                "Rank compaction must never bump peer revisions!"
            );
            if gap_before == 1 {
                let m_after = snap_after
                    .cards
                    .iter()
                    .find(|c| c.id == *mover_raw)
                    .unwrap();
                ensure!(
                    m_after.board_order.unwrap() - x_after.board_order.unwrap() > 1,
                    "Expected rank compaction to re-space board_order after gap reached 1"
                );
                let ord = stage_order(world, &raw_pid_board, "backlog")?;
                let pos_x = ord.iter().position(|id| id == &raw_x).unwrap();
                let pos_m = ord.iter().position(|id| id == mover_raw).unwrap();
                let pos_r = ord.iter().position(|id| id == &right_raw).unwrap();
                ensure!(
                    pos_x < pos_m && pos_m < pos_r,
                    "Compaction must preserve relative order"
                );
                compacted = true;
                break;
            }
            right_cid = mover_cid.clone();
            right_raw = mover_raw.clone();
            next_is_z = !next_is_z;
        }
        ensure!(
            compacted,
            "Midpoint insertions never triggered rank compaction"
        );

        // A newly created card appends after existing custom-ordered cards!
        let c_tail = world.client_call(
            "card.create",
            json!({ "project_id": pid_board, "title": "Appended Tail" }),
            Some(&pid_board),
        )?;
        let raw_tail = strip(c_tail["id"].as_str().unwrap());
        let backlog_ord = stage_order(world, &raw_pid_board, "backlog")?;
        ensure!(
            backlog_ord.last().map(String::as_str) == Some(raw_tail.as_str()),
            "New card must append after existing custom order; got {backlog_ord:?}"
        );
        world.hit("card_automation.rank_move_compaction");

        // =====================================================================
        // Manual & Agent `card.resolve` / `card.reopen`, Resolved Ordering & Next-Day Auto-Archive
        // =====================================================================
        let res_dir = world.project_dir(&format!("resolve-archive-{seed}"))?;
        exec_remote.register_git_repo(&res_dir, SimGitRepo::default());
        let proj_res = world.client_call(
            "project.create",
            json!({
                "host_id": "remote-a",
                "name": "ResolveArchive",
                "directory": res_dir,
                "target_branch": "main",
            }),
            None,
        )?;
        let pid_res = proj_res["id"].as_str().unwrap().to_owned();
        let raw_pid_res = strip(&pid_res);
        let res_sources = world.client_call(
            "workflow.sources",
            json!({ "project_id": pid_res }),
            Some(&pid_res),
        )?;
        let res_wf_yaml = WORKFLOW_YAML_V12
            .replace("id: sim-flow", "id: resolve-arch-flow")
            .replace("create_worktree: false", "create_worktree: true");
        let _ = world.client_call(
            "workflow.apply",
            json!({
                "project_id": pid_res,
                "revision": res_sources["revision"],
                "sources": [{ "filename": "resolve-arch-flow.yaml", "source": res_wf_yaml }],
            }),
            Some(&pid_res),
        )?;

        let r1 = world.client_call(
            "card.create",
            json!({ "project_id": pid_res, "title": "Resolve 1" }),
            Some(&pid_res),
        )?;
        let r2 = world.client_call(
            "card.create",
            json!({ "project_id": pid_res, "title": "Resolve 2" }),
            Some(&pid_res),
        )?;
        let r3 = world.client_call(
            "card.create",
            json!({ "project_id": pid_res, "title": "Resolve 3" }),
            Some(&pid_res),
        )?;
        let (cid_r1, raw_r1) = (
            r1["id"].as_str().unwrap().to_owned(),
            strip(r1["id"].as_str().unwrap()),
        );
        let raw_r2 = strip(r2["id"].as_str().unwrap());
        let (cid_r3, raw_r3) = (
            r3["id"].as_str().unwrap().to_owned(),
            strip(r3["id"].as_str().unwrap()),
        );
        ensure!(
            stage_order(world, &raw_pid_res, "backlog")?
                == vec![raw_r1.clone(), raw_r2.clone(), raw_r3.clone()]
        );

        // 1. User manually resolves R1 without code delivery.
        let r1_res = world.client_call(
            "card.resolve",
            json!({
                "card_id": cid_r1,
                "revision": r1["revision"],
                "message": "Already answered in discussion",
                "request_key": format!("resolve-r1-{seed}"),
            }),
            Some(&pid_res),
        )?;
        let r1_res_rev = r1_res["revision"].as_u64().unwrap();
        {
            let srv = world.server("remote-a").unwrap();
            let snap = srv.snapshot()?;
            let c1 = snap.cards.iter().find(|c| c.id == raw_r1).unwrap();
            ensure!(c1.resolved() && !c1.merged());
            let res_meta = c1.resolution.as_ref().unwrap();
            ensure!(
                res_meta.kind == "manual"
                    && res_meta.actor == "user"
                    && res_meta.reason.as_deref() == Some("Already answered in discussion")
            );
            ensure!(srv.events()?.iter().any(|e| {
                e.card_id == raw_r1
                    && e.kind == "card.resolved"
                    && e.actor == "user"
                    && e.message == "Resolved: Already answered in discussion"
            }));
        }

        // Advance clock by 2s (same UTC day) and resolve R3 -> resolved cards sort most-recent-first!
        world.advance(Duration::from_secs(2))?;
        let _ = world.client_call(
            "card.resolve",
            json!({
                "card_id": cid_r3,
                "revision": r3["revision"],
                "request_key": format!("resolve-r3-{seed}"),
            }),
            Some(&pid_res),
        )?;
        ensure!(
            stage_order(world, &raw_pid_res, "backlog")?
                == vec![raw_r2.clone(), raw_r3.clone(), raw_r1.clone()],
            "Expected unresolved first then resolved most-recent-first [R2, R3, R1]"
        );

        // New card R4 appends after unresolved R2, before resolved [R3, R1].
        let r4 = world.client_call(
            "card.create",
            json!({ "project_id": pid_res, "title": "Resolve 4" }),
            Some(&pid_res),
        )?;
        let raw_r4 = strip(r4["id"].as_str().unwrap());
        ensure!(
            stage_order(world, &raw_pid_res, "backlog")?
                == vec![
                    raw_r2.clone(),
                    raw_r4.clone(),
                    raw_r3.clone(),
                    raw_r1.clone()
                ]
        );

        // Same-stage reorder of resolved R1 is a no-op and does not bump revision.
        let noop_resolved = world.client_call(
            "card.move",
            json!({
                "card_id": cid_r1,
                "revision": r1_res_rev,
                "stage": "backlog",
                "before_card_id": cid_r3,
            }),
            Some(&pid_res),
        )?;
        ensure!(noop_resolved["revision"].as_u64() == Some(r1_res_rev));

        // 2. Agent is rejected from reopening (`card.reopen` requires explicit user decision).
        let agent_reopen_err = world
            .client_call(
                "card.reopen",
                json!({
                    "host_id": "remote-a",
                    "card_id": cid_r1,
                    "revision": r1_res_rev,
                    "execution": { "agent": true, "profile_id": "developer" },
                }),
                Some(&pid_res),
            )
            .expect_err("Agent must be rejected from card.reopen");
        ensure!(
            format!("{agent_reopen_err:#}").contains("explicit user decision"),
            "Unexpected agent reopen error: {agent_reopen_err:#}"
        );

        // 3. User reopens R1 -> restores original rank before R2 & R4, and does NOT auto-archive next day!
        let r1_reopened = world.client_call(
            "card.reopen",
            json!({
                "card_id": cid_r1,
                "revision": r1_res_rev,
                "request_key": format!("reopen-r1-{seed}"),
            }),
            Some(&pid_res),
        )?;
        let r1_reopen_rev = r1_reopened["revision"].as_u64().unwrap();
        ensure!(
            stage_order(world, &raw_pid_res, "backlog")?
                == vec![
                    raw_r1.clone(),
                    raw_r2.clone(),
                    raw_r4.clone(),
                    raw_r3.clone()
                ],
            "Reopening R1 must restore its original rank before R2 and R4"
        );
        // Same day: R3 must remain unarchived before midnight boundary.
        ensure!(
            world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .cards
                .iter()
                .find(|c| c.id == raw_r3)
                .unwrap()
                .archived_at
                .is_none()
        );
        // Jump virtual clock across next calendar day (+36h) -> resolved R3 auto-archives, reopened R1 does not!
        world.servers["remote-a"]
            .clock
            .jump_ms(36 * 60 * 60 * 1_000);
        world.server("remote-a").unwrap().wake_runtime();
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .cards
                .iter()
                .find(|c| c.id == raw_r3)
                .is_some_and(|c| c.archived_at.is_some()))
        })?;
        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let r1_live = snap.cards.iter().find(|c| c.id == raw_r1).unwrap();
            ensure!(!r1_live.resolved() && r1_live.archived_at.is_none());
        }

        // 4. Move R1 to `develop` -> automatic workflow + active Bot ACP turn -> `card.resolve.preview` -> agent resolves!
        world
            .acp("remote-a")
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                permission_request: Some(SimAcpPermissionSpec::default()),
                ..SimAcpScriptedTurn::default()
            });
        let _ = world.client_call(
            "card.move",
            json!({ "card_id": cid_r1, "revision": r1_reopen_rev, "stage": "develop" }),
            Some(&pid_res),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_r1.as_str())
                    && r.state == "waiting_agent"
                    && r.inputs.get("bot_dispatch").is_some()
            }) && !snap.pending_actions.is_empty())
        })?;
        let r1_num = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .cards
            .iter()
            .find(|c| c.id == raw_r1)
            .unwrap()
            .number;
        let resolve_preview = world.client_call(
            "card.resolve.preview",
            json!({ "card_id": cid_r1 }),
            Some(&pid_res),
        )?;
        ensure!(
            !resolve_preview["warnings"].as_array().unwrap().is_empty(),
            "card.resolve.preview must warn about active workflow: {resolve_preview}"
        );
        let _ = world.client_call(
            "card.resolve",
            json!({
                "host_id": "remote-a",
                "card": r1_num,
                "project_id": pid_res,
                "profile_id": "developer",
                "message": "Duplicate of #130",
                "request_key": format!("agent-resolve-r1-{seed}"),
            }),
            Some(&pid_res),
        )?;
        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let c = snap.cards.iter().find(|c| c.id == raw_r1).unwrap();
            let res_meta = c.resolution.as_ref().unwrap();
            ensure!(
                res_meta.kind == "agent"
                    && res_meta.actor == "agent:agy"
                    && res_meta.reason.as_deref() == Some("Duplicate of #130"),
                "unexpected card.resolve metadata for legacy profile_id='developer': {res_meta:?}"
            );
            ensure!(
                snap.workflow_runs
                    .iter()
                    .filter(|r| r.card_id.as_deref() == Some(raw_r1.as_str()))
                    .all(|r| !r.active())
            );
        }
        // Verify still unarchived today, then jump +36h -> auto-archives!
        world.advance(Duration::from_millis(500))?;
        ensure!(
            world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .cards
                .iter()
                .find(|c| c.id == raw_r1)
                .unwrap()
                .archived_at
                .is_none()
        );
        world.servers["remote-a"]
            .clock
            .jump_ms(36 * 60 * 60 * 1_000);
        world.server("remote-a").unwrap().wake_runtime();
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .cards
                .iter()
                .find(|c| c.id == raw_r1)
                .is_some_and(|c| c.archived_at.is_some()))
        })?;

        // 5. Genuinely merged Card cannot be reopened (`merged code`).
        let wt_rm = world.client_call(
            "worktree.create",
            json!({ "project_id": pid_res, "branch": format!("merged-reopen-{seed}"), "launch": "none" }),
            Some(&pid_res),
        )?;
        let wt_rm_id = wt_rm["worktree"]["id"].as_str().unwrap().to_owned();
        let rm = world.client_call(
            "worktree.promote",
            json!({ "worktree_id": wt_rm_id, "title": "Merged Reopen Reject" }),
            Some(&pid_res),
        )?;
        let rm_id_str = rm["card"]["id"]
            .as_str()
            .or_else(|| rm["card_id"].as_str())
            .or_else(|| rm["id"].as_str())
            .context("worktree.promote missing card id")?;
        let (cid_rm, raw_rm) = (rm_id_str.to_owned(), strip(rm_id_str));
        let rm_wt = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .cards
            .iter()
            .find(|c| c.id == raw_rm)
            .unwrap()
            .worktree
            .clone()
            .unwrap();
        let _ = exec_remote.commit_in_worktree(&rm_wt, "feat: merged card cannot reopen")?;
        world.advance(Duration::from_millis(300))?;
        let rm_preview = world.client_call(
            "review.preview",
            json!({ "card_id": cid_rm }),
            Some(&pid_res),
        )?;
        let rm_rev = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .cards
            .iter()
            .find(|c| c.id == raw_rm)
            .unwrap()
            .revision;
        let _ = world.client_call(
            "review.merge",
            json!({
                "card_id": cid_rm,
                "revision": rm_rev,
                "token": rm_preview["token"],
                "request_key": format!("merge-rm-{seed}"),
            }),
            Some(&pid_res),
        )?;
        let rm_merged_rev = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .cards
            .iter()
            .find(|c| c.id == raw_rm)
            .unwrap()
            .revision;
        let reopen_merged_err = world
            .client_call(
                "card.reopen",
                json!({ "card_id": cid_rm, "revision": rm_merged_rev }),
                Some(&pid_res),
            )
            .expect_err("Merged card must reject card.reopen");
        ensure!(
            format!("{reopen_merged_err:#}").contains("merged code"),
            "Unexpected merged reopen error: {reopen_merged_err:#}"
        );
        world.hit("card_automation.resolve_reopen_auto_archive");

        // ---------------------------------------------------------------------
        // Plan A invariants: config migration stripping legacy role identities,
        // Option 1 passive references & legacy SQLite/RPC tolerance,
        // workflow default/bot/runtime dispatch with zero @profile leaks,
        // and Bot-only `@` routing in Task Conversation.
        // ---------------------------------------------------------------------
        {
            // Invariant 5: legacy `config/agents.json` with `"profiles"` alias and 4 built-in
            // role identities strips them on `canban_runtimes::migrate` and preserves `developer`'s
            // ACP backend (`pi`) in `default_acp_agent` when unset (and keeps explicit value when set).
            let mut legacy_cfg_val = serde_json::to_value(canban_types::Config::default())?;
            let legacy_obj = legacy_cfg_val
                .as_object_mut()
                .context("Config default must serialize to JSON object")?;
            legacy_obj.remove("runtimes");
            legacy_obj.remove("default_acp_agent");
            legacy_obj.insert("default_agent".into(), json!("developer"));
            legacy_obj.insert(
                "profiles".into(),
                json!([
                    { "id": "developer", "preset": "pi", "identity": true, "enabled": true },
                    { "id": "reviewer", "preset": "codex", "identity": true, "enabled": true },
                    { "id": "planner", "preset": "agy", "identity": true, "enabled": true },
                    { "id": "merger", "preset": "agy", "identity": true, "enabled": true },
                    { "id": "codex", "preset": "codex", "model": "gpt-5.4", "effort": "high", "enabled": true },
                    { "id": "agy", "preset": "agy", "model": "gemini-4-neon", "effort": "medium", "enabled": true }
                ]),
            );
            let migrated_changed = canban_runtimes::migrate(&mut legacy_cfg_val)?;
            ensure!(
                migrated_changed,
                "expected migrate() to report changes for legacy config"
            );
            ensure!(
                legacy_cfg_val["default_acp_agent"] == "pi",
                "expected developer preset 'pi' preserved in default_acp_agent, got: {legacy_cfg_val}"
            );
            let legacy_cfg: canban_types::Config = serde_json::from_value(legacy_cfg_val)
                .context("migrated legacy config must deserialize into Config")?;
            ensure!(
                legacy_cfg.runtimes.len() == 2
                    && legacy_cfg
                        .runtimes
                        .iter()
                        .all(|r| !canban_types::is_legacy_role_id(&r.id)),
                "expected 4 built-in legacy role identities stripped, got: {:?}",
                legacy_cfg.runtimes
            );
            let serialized = serde_json::to_value(&legacy_cfg)?;
            ensure!(
                serialized.get("runtimes").is_some() && serialized.get("profiles").is_none(),
                "Config serialization must emit 'runtimes' (not legacy 'profiles'): {serialized}"
            );
            let mut preset_already_val = json!({
                "default_acp_agent": "codex",
                "default_agent": "developer",
                "profiles": [
                    { "id": "developer", "preset": "pi", "identity": true, "enabled": true },
                    { "id": "codex", "preset": "codex", "enabled": true }
                ]
            });
            let _ = canban_runtimes::migrate(&mut preset_already_val)?;
            ensure!(
                preset_already_val["default_acp_agent"] == "codex",
                "migrate() must not overwrite already-set default_acp_agent: {preset_already_val}"
            );
            world.hit("profile_removal.config_migration_strips_roles");

            // Create a custom enabled Bot (`sec-auditor`) on `remote-a`.
            let sec_bot_resp = world.client_call(
                "bot.create",
                json!({
                    "host_id": "remote-a",
                    "name": "Sec Auditor",
                    "slug": "sec-auditor",
                    "acp_agent": "agy",
                    "model": "gemini-4-neon",
                    "reasoning_effort": "high",
                    "role_instruction": "Audit security boundaries strictly.",
                }),
                None,
            )?;
            let sec_bot_id = strip(
                sec_bot_resp["bot"]["id"]
                    .as_str()
                    .context("bot.create missing bot.id")?,
            );

            let unified_dir = world.project_dir(&format!("unified-rt-{seed}"))?;
            exec_remote.register_git_repo(&unified_dir, SimGitRepo::default());
            let unified_proj = world.client_call(
                "project.create",
                json!({
                    "host_id": "remote-a",
                    "name": "Unified Runtimes & Bots",
                    "directory": unified_dir,
                    "workspace": { "create_worktree": false, "sync_base": false },
                }),
                None,
            )?;
            let pid_u = unified_proj["id"].as_str().unwrap().to_owned();
            let src_u = world.client_call(
                "workflow.sources",
                json!({ "project_id": pid_u }),
                Some(&pid_u),
            )?;

            // Invariant 2: Workflow executing all 3 `uses: agent` modes:
            //   default (empty `with`), explicit `runtime: codex`, explicit `bot: sec-auditor`.
            let three_mode_wf_yaml = r#"schema: 15
id: three-mode-unified-flow
name: Three-Mode Default Runtime and Bot Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  develop:
    event: card.column_entered
    match:
      column: develop
    start_at: agent:default_step
steps:
  - id: agent:default_step
    uses: agent
    with:
      instruction: Implement with default ACP runtime.
    next: agent:runtime_step
  - id: agent:runtime_step
    uses: agent
    with:
      runtime: codex
      instruction: Implement directly using codex runtime.
    next: agent:bot_step
  - id: agent:bot_step
    uses: agent
    with:
      bot: sec-auditor
      instruction: Audit implementation with sec-auditor bot.
    next: __end
  - id: __end
    uses: complete
"#;
            let _ = world.client_call(
                "workflow.apply",
                json!({
                    "project_id": pid_u,
                    "revision": src_u["revision"],
                    "sources": [{ "filename": "three-mode.yaml", "source": three_mode_wf_yaml }],
                }),
                Some(&pid_u),
            )?;

            // Invariant 4: Option 1 passive references on create, update, and comment +
            // legacy SQLite/RPC `"assignee"` tolerance.
            let c_mention = world.client_call(
                "card.create",
                json!({
                    "view": "full",
                    "project_id": pid_u,
                    "title": "Passive ref @sec-auditor and @codex",
                    "body": "Initial body mentioning @sec-auditor and @developer",
                    "assignee": "developer",
                    "stage": "backlog",
                }),
                Some(&pid_u),
            )?;
            ensure!(
                c_mention.get("assignee").is_none(),
                "legacy assignee must not persist on card.create: {c_mention}"
            );
            let cid_m = c_mention["id"].as_str().unwrap().to_owned();
            let raw_cm = strip(&cid_m);
            let c_mention_upd = world.client_call(
                "card.update",
                json!({
                    "view": "full",
                    "card_id": cid_m,
                    "revision": c_mention["revision"],
                    "title": "Updated ref @sec-auditor and @agy",
                    "body": "Updated body mentioning @codex and @reviewer",
                    "assignee": "reviewer",
                }),
                Some(&pid_u),
            )?;
            ensure!(
                c_mention_upd.get("assignee").is_none(),
                "legacy assignee must not persist on card.update: {c_mention_upd}"
            );
            let _ = world.client_call(
                "comment.add",
                json!({
                    "card_id": cid_m,
                    "body": "Please check auth boundary @sec-auditor and @codex",
                }),
                Some(&pid_u),
            )?;
            let _ = world.client_call(
                "comment.add",
                json!({
                    "card_id": cid_m,
                    "body": "Compare directly with @codex and @claude",
                    "mentions": ["codex", "claude"],
                }),
                Some(&pid_u),
            )?;
            world.advance(Duration::from_millis(300))?;
            {
                let snap = world.server("remote-a").unwrap().snapshot()?;
                ensure!(
                    snap.questions.iter().all(|q| q.card_id != raw_cm),
                    "Option 1: create/update/comment with @bot/@runtime must NOT create Question rows: {:?}",
                    snap.questions
                );
                ensure!(
                    snap.terminals
                        .iter()
                        .all(|t| t.agent.as_ref().is_none_or(|a| a.card_id != raw_cm)),
                    "Option 1: create/update/comment must NOT spawn background ACP/PTY turns"
                );
                ensure!(
                    snap.chat_threads.iter().all(|t| {
                        !matches!(&t.owner, canban_bots::ThreadOwner::Resource(r) if r.kind == "card" && r.id == raw_cm)
                    }),
                    "Option 1: create/update/comment must NOT spawn a background card ACP thread"
                );
                // Legacy SQLite `cards` JSON containing `"assignee"` deserializes cleanly.
                let mut legacy_card_json = serde_json::to_value(
                    snap.cards
                        .iter()
                        .find(|c| c.id == raw_cm)
                        .context("c_mention missing")?,
                )?;
                legacy_card_json["assignee"] = json!("developer");
                let deser_card: Card = serde_json::from_value(legacy_card_json)
                    .context("legacy Card JSON with assignee must deserialize")?;
                let reser_card = serde_json::to_value(&deser_card)?;
                ensure!(
                    reser_card.get("assignee").is_none(),
                    "Card re-serialization must drop legacy assignee: {reser_card}"
                );
            }
            world.hit("profile_removal.option1_passive_refs_and_legacy_tolerance");

            // Invariant 2 (live): Run the 3-mode workflow (`default` -> `runtime: codex` -> `bot: sec-auditor`)
            // and verify zero `@developer`/`@reviewer`/`@planner`/`@merger`/`@codex`/`@agy` leaks!
            let default_acp_rt = world
                .server("remote-a")
                .unwrap()
                .config()
                .default_acp_agent
                .clone()
                .unwrap_or_else(|| "agy".into());
            let c_wf = world.client_call(
                "card.create",
                json!({
                    "view": "full",
                    "project_id": pid_u,
                    "title": "Three-Mode Workflow Card",
                    "stage": "develop",
                }),
                Some(&pid_u),
            )?;
            let cid_wf = c_wf["id"].as_str().unwrap().to_owned();
            let raw_cwf = strip(&cid_wf);
            world.wait_until(15_000, |w| {
                let snap = w.server("remote-a").unwrap().snapshot()?;
                Ok(snap.workflow_runs.iter().any(|r| {
                    r.card_id.as_deref() == Some(raw_cwf.as_str()) && r.state == "completed"
                }))
            })?;
            {
                let (card_thread_id, card_thread_bot_id) = {
                    let snap = world.server("remote-a").unwrap().snapshot()?;
                    let card_thread = snap
                        .chat_threads
                        .iter()
                        .find(|t| {
                            matches!(
                                &t.owner,
                                canban_bots::ThreadOwner::Resource(r)
                                    if r.kind == "card" && r.id == raw_cwf
                            )
                        })
                        .context("three-mode workflow card thread missing")?;
                    (card_thread.id.clone(), card_thread.bot_id.clone())
                };
                let msgs_resp = world.client_call(
                    "chat.messages.list",
                    json!({ "host_id": "remote-a", "thread_id": card_thread_id }),
                    Some(&pid_u),
                )?;
                let msgs: Vec<canban_bots::ChatMessage> =
                    serde_json::from_value(msgs_resp["messages"].clone())
                        .context("deserialize three-mode workflow messages")?;
                let has_default_rt = msgs.iter().any(|m| {
                    m.sender_kind == canban_bots::ChatSenderKind::Agent
                        && m.status == canban_bots::ChatMessageStatus::Completed
                        && m.sender_id == "task_agent"
                        && m.profile_id.as_deref() == Some(default_acp_rt.as_str())
                });
                let has_explicit_codex = msgs.iter().any(|m| {
                    m.sender_kind == canban_bots::ChatSenderKind::Agent
                        && m.status == canban_bots::ChatMessageStatus::Completed
                        && m.sender_id == "task_agent"
                        && m.profile_id.as_deref() == Some("codex")
                });
                let has_sec_bot = msgs.iter().any(|m| {
                    m.sender_kind == canban_bots::ChatSenderKind::Bot
                        && m.status == canban_bots::ChatMessageStatus::Completed
                        && strip(&m.sender_id) == sec_bot_id
                        && m.profile_id.is_none()
                });
                ensure!(
                    card_thread_bot_id.is_none(),
                    "Card thread must remain bot_id=None, got {:?}",
                    card_thread_bot_id
                );
                ensure!(
                    has_default_rt && has_explicit_codex && has_sec_bot,
                    "three-mode workflow must run default ({default_acp_rt}), explicit codex, and bot sec-auditor with profile_id=None; msgs={msgs:?}"
                );
                let tl_resp = world.client_call(
                    "timeline.list",
                    json!({ "host_id": "remote-a", "card_id": cid_wf, "limit": 100, "view": "full" }),
                    Some(&pid_u),
                )?;
                let leak_blob = format!("{} {}", msgs_resp["messages"], tl_resp["events"]);
                for forbidden in [
                    "@developer",
                    "@reviewer",
                    "@planner",
                    "@merger",
                    "@codex",
                    "@agy",
                ] {
                    ensure!(
                        !leak_blob.contains(forbidden),
                        "workflow dispatch leaked '{forbidden}' in chat/timeline: {leak_blob}"
                    );
                }
            }

            // Invariant 2 (live `uses: deliver`): Execute `MergeBatch` conflict dispatch under
            // all 3 modes (`default`, `runtime: codex`, `bot: sec-auditor`) and verify exact
            // target attribution + zero `@` leaks in `MergeBatch.thread_id` messages, trigger
            // headers (`batch.prompt` / `thread.title`), and timeline events.
            ensure!(
                default_acp_rt != "codex",
                "deliver 3-mode test requires default_acp_rt != 'codex', got {default_acp_rt:?}"
            );
            struct DeliverMode<'a> {
                name: &'a str,
                target_yaml: &'a str,
                expected_batch_target: &'a str,
                expected_profile_id: Option<&'a str>,
                expected_sender_kind: canban_bots::ChatSenderKind,
                expected_sender_id: &'a str,
            }
            let deliver_modes = [
                DeliverMode {
                    name: "default",
                    target_yaml: "",
                    expected_batch_target: default_acp_rt.as_str(),
                    expected_profile_id: Some(default_acp_rt.as_str()),
                    expected_sender_kind: canban_bots::ChatSenderKind::Agent,
                    expected_sender_id: "task_agent",
                },
                DeliverMode {
                    name: "runtime",
                    target_yaml: "      runtime: codex\n",
                    expected_batch_target: "codex",
                    expected_profile_id: Some("codex"),
                    expected_sender_kind: canban_bots::ChatSenderKind::Agent,
                    expected_sender_id: "task_agent",
                },
                DeliverMode {
                    name: "bot",
                    target_yaml: "      bot: sec-auditor\n",
                    expected_batch_target: "sec-auditor",
                    expected_profile_id: None,
                    expected_sender_kind: canban_bots::ChatSenderKind::Bot,
                    expected_sender_id: sec_bot_id.as_str(),
                },
            ];
            for DeliverMode {
                name: mode_name,
                target_yaml,
                expected_batch_target,
                expected_profile_id,
                expected_sender_kind,
                expected_sender_id,
            } in deliver_modes
            {
                let deliv_dir = world.project_dir(&format!("deliver-mode-{mode_name}-{seed}"))?;
                exec_remote.register_git_repo(&deliv_dir, SimGitRepo::default());
                let deliv_proj = world.client_call(
                    "project.create",
                    json!({
                        "host_id": "remote-a",
                        "name": format!("Deliver Mode {mode_name}"),
                        "directory": deliv_dir,
                        "workspace": { "create_worktree": true, "sync_base": false },
                    }),
                    None,
                )?;
                let pid_d = deliv_proj["id"].as_str().unwrap().to_owned();
                let raw_pid_d = strip(&pid_d);
                let src_d = world.client_call(
                    "workflow.sources",
                    json!({ "project_id": pid_d }),
                    Some(&pid_d),
                )?;
                let deliver_wf_yaml = format!(
                    r#"schema: 15
id: deliver-mode-{mode_name}
name: Deliver Mode {mode_name}
workspace:
  create_worktree: true
  sync_base: false
on:
  start:
    event: manual
    start_at: prep
steps:
  - id: prep
    uses: agent
    with:
      instruction: Prepare commit for {mode_name} delivery.
    next: ship
  - id: ship
    uses: deliver
    with:
{target_yaml}      target_branch: main
      strategy: rebase
      sync_upstream: false
      test_command: sim-cargo-test --workspace
      max_conflict_attempts: 3
    next: __end
  - id: __end
    uses: complete
"#
                );
                let _ = world.client_call(
                    "workflow.apply",
                    json!({
                        "project_id": pid_d,
                        "revision": src_d["revision"],
                        "sources": [{ "filename": "deliver-mode.yaml", "source": deliver_wf_yaml }],
                    }),
                    Some(&pid_d),
                )?;
                let deliv_card = world.client_call(
                    "card.create",
                    json!({
                        "view": "full",
                        "project_id": pid_d,
                        "title": format!("Deliver Mode Card {mode_name}"),
                    }),
                    Some(&pid_d),
                )?;
                let cid_d = deliv_card["id"].as_str().unwrap().to_owned();
                let raw_cid_d = strip(&cid_d);
                let tc_id = format!("tc-deliver-mode-{mode_name}-{seed}");
                if let Some(acp) = world.acp("remote-a") {
                    acp.enqueue_turn(SimAcpScriptedTurn {
                        updates: vec![json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("prep-{mode_name}-done") }
                        })],
                        permission_request: Some(SimAcpPermissionSpec {
                            tool_call: json!({
                                "toolCallId": tc_id,
                                "title": "Prepare commit",
                                "kind": "edit",
                            }),
                            ..SimAcpPermissionSpec::default()
                        }),
                        ..SimAcpScriptedTurn::default()
                    });
                }
                let _ = world.client_call(
                    "workflow.start",
                    json!({
                        "project_id": pid_d,
                        "workflow_id": format!("deliver-mode-{mode_name}"),
                        "entry": "start",
                        "card_id": cid_d,
                        "request_key": format!("deliver-mode-start-{mode_name}-{seed}"),
                    }),
                    Some(&pid_d),
                )?;
                let mut wt_d = String::new();
                let mut perm_d = String::new();
                world.wait_until(15_000, |w| {
                    let snap = w.server("remote-a").unwrap().snapshot()?;
                    let wt = snap
                        .cards
                        .iter()
                        .find(|c| c.id == raw_cid_d)
                        .and_then(|c| c.worktree.as_deref())
                        .filter(|p| std::path::Path::new(p).is_dir());
                    let perm = snap.pending_actions.iter().find(|a| {
                        a.status.is_open()
                            && a.kind == "permission"
                            && a.payload
                                .get("tool_call")
                                .and_then(|tc| tc.get("toolCallId"))
                                .and_then(|v| v.as_str())
                                == Some(tc_id.as_str())
                    });
                    if let (Some(wt_path), Some(pa)) = (wt, perm) {
                        wt_d = wt_path.to_owned();
                        perm_d = pa.id.clone();
                        return Ok(true);
                    }
                    Ok(false)
                })?;
                let c_sha = exec_remote.commit_in_worktree(
                    &wt_d,
                    &format!("feat: conflict commit for deliver {mode_name}"),
                )?;
                exec_remote.inject_merge_conflict_for_commit(
                    &deliv_dir,
                    &c_sha,
                    vec!["src/shared_api.rs".into()],
                );
                if let Some(acp) = world.acp("remote-a") {
                    acp.set_hold_merge_queue_turns(true);
                }
                let _ = world.client_call(
                    "action.resolve",
                    json!({
                        "host_id": "remote-a",
                        "action_id": perm_d,
                        "option_id": "allow_once",
                        "resolution_request_key": format!("deliver-mode-allow-{mode_name}-{seed}"),
                    }),
                    None,
                )?;
                let mut batch_info: Option<(String, String, String, String)> = None;
                let mut batch_perm_id = String::new();
                let wait_mb = world.wait_until(20_000, |w| {
                    let snap = w.server("remote-a").unwrap().snapshot()?;
                    if let Some(b) = snap.merge_batches.iter().find(|b| {
                        b.project_id == raw_pid_d
                            && b.failure_kind.as_deref() == Some("conflict")
                            && b.state == "running"
                            && b.thread_id.is_some()
                    }) {
                        let tid = b.thread_id.clone().unwrap();
                        if let Some(pa) = snap
                            .pending_actions
                            .iter()
                            .find(|a| a.thread_id == tid && a.status.is_open())
                        {
                            let title = snap
                                .chat_threads
                                .iter()
                                .find(|t| t.id == tid)
                                .map(|t| t.title.clone())
                                .unwrap_or_default();
                            batch_perm_id = pa.id.clone();
                            batch_info = Some((tid, b.profile_id.clone(), b.prompt.clone(), title));
                            return Ok(true);
                        }
                    }
                    Ok(false)
                });
                if let Some(acp) = world.acp("remote-a") {
                    acp.set_hold_merge_queue_turns(false);
                }
                if let Err(err) = wait_mb {
                    let snap = world.server("remote-a").unwrap().snapshot()?;
                    anyhow::bail!(
                        "deliver mode '{mode_name}' waiting for conflict MergeBatch failed: {err:#} | wf_runs={:?} | merge_batches={:?} | cards={:?}",
                        snap.workflow_runs
                            .iter()
                            .filter(|r| r.project_id == raw_pid_d)
                            .map(|r| (&r.id, &r.state, &r.step, &r.error))
                            .collect::<Vec<_>>(),
                        snap.merge_batches
                            .iter()
                            .filter(|b| b.project_id == raw_pid_d)
                            .collect::<Vec<_>>(),
                        snap.cards
                            .iter()
                            .filter(|c| c.id == raw_cid_d)
                            .map(|c| (&c.id, &c.stage, &c.worktree, &c.human_gate, &c.attention))
                            .collect::<Vec<_>>()
                    );
                }
                let (batch_tid, batch_profile_id, batch_prompt, thread_title) =
                    batch_info.context("conflict MergeBatch info missing")?;
                ensure!(
                    batch_profile_id == expected_batch_target,
                    "deliver mode '{mode_name}' expected MergeBatch.profile_id={expected_batch_target:?}, got {batch_profile_id:?}"
                );
                let _ = world.client_call(
                    "action.resolve",
                    json!({
                        "host_id": "remote-a",
                        "action_id": batch_perm_id,
                        "option_id": "allow_once",
                        "resolution_request_key": format!("deliver-mode-mb-allow-{mode_name}-{seed}"),
                    }),
                    None,
                )?;
                let wait_reply = world.wait_until(20_000, |w| {
                    let srv = w.server("remote-a").unwrap();
                    let resp = srv.call("chat.messages.list", json!({ "thread_id": batch_tid }))?;
                    let msgs: Vec<canban_bots::ChatMessage> =
                        serde_json::from_value(resp["messages"].clone())?;
                    Ok(msgs.iter().any(|m| {
                        m.sender_kind != canban_bots::ChatSenderKind::System
                            && m.status == canban_bots::ChatMessageStatus::Completed
                    }))
                });
                if let Err(err) = wait_reply {
                    let srv = world.server("remote-a").unwrap();
                    let resp = srv.call("chat.messages.list", json!({ "thread_id": batch_tid }))?;
                    let snap = srv.snapshot()?;
                    anyhow::bail!(
                        "deliver mode '{mode_name}' waiting for MergeBatch reply failed: {err:#} | msgs={} | batches={:?} | sessions={:?}",
                        resp["messages"],
                        snap.merge_batches
                            .iter()
                            .filter(|b| b.project_id == raw_pid_d)
                            .collect::<Vec<_>>(),
                        snap.acp_sessions
                            .iter()
                            .filter(|s| s.thread_id == batch_tid)
                            .collect::<Vec<_>>()
                    );
                }
                let msgs_d_resp = world.client_call(
                    "chat.messages.list",
                    json!({ "host_id": "remote-a", "thread_id": batch_tid }),
                    Some(&pid_d),
                )?;
                let msgs_d: Vec<canban_bots::ChatMessage> =
                    serde_json::from_value(msgs_d_resp["messages"].clone())
                        .context("deserialize deliver MergeBatch messages")?;
                let has_trigger = msgs_d.iter().any(|m| {
                    m.sender_kind == canban_bots::ChatSenderKind::System
                        && m.profile_id.as_deref() == expected_profile_id
                });
                let has_expected_reply = msgs_d.iter().any(|m| {
                    m.sender_kind == expected_sender_kind
                        && m.status == canban_bots::ChatMessageStatus::Completed
                        && strip(&m.sender_id) == expected_sender_id
                        && m.profile_id.as_deref() == expected_profile_id
                });
                ensure!(
                    has_trigger && has_expected_reply,
                    "deliver mode '{mode_name}' MergeBatch attribution mismatch (expected trigger profile={expected_profile_id:?}, reply=({expected_sender_kind:?}, {expected_sender_id}, {expected_profile_id:?})); msgs={msgs_d:?}"
                );
                let tl_d_resp = world.client_call(
                    "timeline.list",
                    json!({ "host_id": "remote-a", "card_id": cid_d, "limit": 100, "view": "full" }),
                    Some(&pid_d),
                )?;
                ensure!(
                    tl_d_resp["events"].as_array().is_some_and(|evs| evs
                        .iter()
                        .any(|e| e["kind"] == "review.merge_conflict")),
                    "deliver mode '{mode_name}' missing review.merge_conflict timeline event: {}",
                    tl_d_resp["events"]
                );
                let deliver_leak_blob = format!(
                    "{} {} {} {}",
                    thread_title, batch_prompt, msgs_d_resp["messages"], tl_d_resp["events"]
                );
                for forbidden in [
                    "@developer",
                    "@reviewer",
                    "@planner",
                    "@merger",
                    "@codex",
                    "@agy",
                ] {
                    ensure!(
                        !deliver_leak_blob.contains(forbidden),
                        "deliver mode '{mode_name}' leaked '{forbidden}' in MergeBatch thread/prompt/timeline: {deliver_leak_blob}"
                    );
                }
                world.wait_until(10_000, |w| {
                    let snap = w.server("remote-a").unwrap().snapshot()?;
                    Ok(snap
                        .merge_batches
                        .iter()
                        .all(|b| b.project_id != raw_pid_d || b.state != "running"))
                })?;
            }
            world.hit("profile_removal.workflow_dispatch_modes_no_leaks");

            // Invariant 3 (server-side): Task Conversation attribution & Bot-only `@`:
            //   (a) `@sec-auditor` routes to Bot (`sender_kind=Bot`, `sender_id=sec_bot_id`, `profile_id=None`).
            //   (b) `@codex`, `@agy`, `@developer` in text do NOT switch runtime or produce
            //       `@codex`/`@developer` sender labels — runs on host `default_acp_agent` as `task_agent`.
            //   (c) Targeting a disabled Runtime via explicit `runtime_id` is rejected cleanly.
            let card_tid = format!("thread:card:{raw_cwf}");
            let bot_chat = world.client_call(
                "chat.send",
                json!({
                    "host_id": "remote-a",
                    "thread_id": card_tid,
                    "text": "@sec-auditor audit this card before follow-up",
                    "trigger_turn": true,
                }),
                Some(&pid_u),
            )?;
            let bot_asst_id = strip(
                bot_chat["assistant_message_id"]
                    .as_str()
                    .context("bot chat.send missing assistant_message_id")?,
            );
            world.wait_until(10_000, |w| {
                let resp = w
                    .server("remote-a")
                    .unwrap()
                    .call("chat.messages.list", json!({ "thread_id": card_tid }))?;
                let msgs: Vec<canban_bots::ChatMessage> =
                    serde_json::from_value(resp["messages"].clone())?;
                Ok(msgs.iter().any(|m| {
                    m.id == bot_asst_id && m.status == canban_bots::ChatMessageStatus::Completed
                }))
            })?;

            let rt_chat = world.client_call(
                "chat.send",
                json!({
                    "host_id": "remote-a",
                    "thread_id": card_tid,
                    "text": "@codex @agy @developer follow up as default task agent",
                    "trigger_turn": true,
                }),
                Some(&pid_u),
            )?;
            let rt_asst_id = strip(
                rt_chat["assistant_message_id"]
                    .as_str()
                    .context("runtime chat.send missing assistant_message_id")?,
            );
            world.wait_until(10_000, |w| {
                let resp = w
                    .server("remote-a")
                    .unwrap()
                    .call("chat.messages.list", json!({ "thread_id": card_tid }))?;
                let msgs: Vec<canban_bots::ChatMessage> =
                    serde_json::from_value(resp["messages"].clone())?;
                Ok(msgs.iter().any(|m| {
                    m.id == rt_asst_id && m.status == canban_bots::ChatMessageStatus::Completed
                }))
            })?;
            {
                let snap = world.server("remote-a").unwrap().snapshot()?;
                let ct = snap
                    .chat_threads
                    .iter()
                    .find(|t| t.id == card_tid)
                    .context("card thread missing after chat.send")?;
                ensure!(
                    ct.bot_id.is_none(),
                    "Card thread bot_id must stay None after Bot + @codex/@developer chat turns, got {:?}",
                    ct.bot_id
                );
                let resp = world.client_call(
                    "chat.messages.list",
                    json!({ "host_id": "remote-a", "thread_id": card_tid }),
                    Some(&pid_u),
                )?;
                let msgs: Vec<canban_bots::ChatMessage> =
                    serde_json::from_value(resp["messages"].clone())?;
                let bot_msg = msgs
                    .iter()
                    .find(|m| strip(&m.id) == bot_asst_id)
                    .context("@sec-auditor chat reply missing")?;
                ensure!(
                    bot_msg.sender_kind == canban_bots::ChatSenderKind::Bot
                        && strip(&bot_msg.sender_id) == sec_bot_id
                        && bot_msg.profile_id.is_none(),
                    "@sec-auditor chat turn must attribute Bot with profile_id=None, got {bot_msg:?}"
                );
                let rt_msg = msgs
                    .iter()
                    .find(|m| strip(&m.id) == rt_asst_id)
                    .context("default task agent chat reply missing")?;
                ensure!(
                    rt_msg.sender_kind == canban_bots::ChatSenderKind::Agent
                        && rt_msg.sender_id == "task_agent"
                        && rt_msg.profile_id.as_deref() == Some(default_acp_rt.as_str()),
                    "@codex/@agy/@developer text must NOT switch runtime; expected task_agent on {default_acp_rt}, got {rt_msg:?}"
                );
            }
            world.hit("profile_removal.task_chat_attribution_and_bot_only_mentions");

            let _ = world.client_call(
                "config.agents.save",
                json!({
                    "host_id": "remote-a",
                    "op": "toggle_agent",
                    "id": "claude",
                    "enabled": false,
                }),
                None,
            )?;
            let disabled_rt_err = world
                .client_call(
                    "chat.send",
                    json!({
                        "host_id": "remote-a",
                        "thread_id": card_tid,
                        "runtime_id": "claude",
                        "text": "Should fail while claude runtime is disabled",
                        "trigger_turn": true,
                    }),
                    Some(&pid_u),
                )
                .expect_err("chat.send targeting a disabled Runtime must be rejected");
            ensure!(
                format!("{disabled_rt_err:#}")
                    .to_lowercase()
                    .contains("disabled"),
                "expected disabled Runtime error from chat.send, got: {disabled_rt_err:#}"
            );
            let _ = world.client_call(
                "config.agents.save",
                json!({
                    "host_id": "remote-a",
                    "op": "toggle_agent",
                    "id": "claude",
                    "enabled": true,
                }),
                None,
            )?;

            // Red-Team remediation regression checks (#19):
            // (1) Default schema: 15 workflow template (`default_document`) compiles without `with.profile`.
            let default_doc = canban_workflow_engine::source::default_document(
                "rt-default-v15",
                canban_types::WorkspaceSettings::default(),
            );
            let default_yaml = canban_workflow_engine::source::encode(&default_doc)?;
            let current_schema_tag =
                format!("schema: {}", canban_workflow_engine::migrations::CURRENT);
            ensure!(
                default_yaml.contains(&current_schema_tag) && !default_yaml.contains("profile:"),
                "default {current_schema_tag} workflow must omit with.profile:\n{default_yaml}"
            );
            let reparsed_default = canban_workflow_engine::source::parse(&default_yaml)?;
            let compiled_default = reparsed_default.compile()?;
            canban_workflow_engine::definition::validate_definition(
                &compiled_default,
                &["backlog".into(), "develop".into(), "review".into()],
                &[],
                &["codex".into(), "agy".into()],
            )?;
            let new_wf_yaml = format!(
                "schema: {}\nid: workflow-check\nname: New workflow\non:\n  manual:\n    event: manual\n    start_at: explain\nsteps:\n  - id: explain\n    uses: agent\n    with:\n      instruction: |\n        Read the Card and propose a concrete plan.\n",
                canban_workflow_engine::migrations::CURRENT
            );
            let parsed_new_wf = canban_workflow_engine::source::parse(&new_wf_yaml)?;
            let _ = parsed_new_wf.compile()?;

            // (2) `rework_conflict_at` honors `default_acp_agent` absent from `config.runtimes`,
            //     skips explicitly disabled ones, and logs zero `@` prefixes on runtime IDs.
            {
                let capture = |out: std::rc::Rc<std::cell::RefCell<(Option<String>, bool)>>| {
                    move |card: &mut Card,
                          dispatch: canban_workflow_engine::runtime::EnqueueDispatch<'_>|
                          -> Result<Option<canban_types::TerminalEntry>> {
                        let cfg = dispatch.config;
                        let project = dispatch.project;
                        let stage = dispatch.stage;
                        let now_ms = dispatch.now_ms;
                        let saw_in_cfg = stage
                            .profile
                            .as_deref()
                            .is_some_and(|id| cfg.runtimes.iter().any(|r| r.id == id && r.enabled));
                        *out.borrow_mut() = (stage.profile.clone(), saw_in_cfg);
                        let rt = stage
                            .profile
                            .as_deref()
                            .and_then(|id| cfg.runtimes.iter().find(|r| r.id == id).cloned())
                            .unwrap_or_else(|| cfg.runtimes[0].clone());
                        let entry: canban_types::TerminalEntry = serde_json::from_value(json!({
                            "id": format!("sim-conflict-{now_ms}"),
                            "conversation_id": null,
                            "number": card.number,
                            "name": rt.id,
                            "origin_card_id": card.id,
                            "runtime": null,
                            "agent": {
                                "card_id": card.id,
                                "card_number": card.number,
                                "project_id": project.id,
                                "number": 1,
                                "stage": card.stage,
                                "profile": rt,
                                "trigger": "workflow",
                                "state": "queued",
                                "core_id": "sim-core",
                                "queued_at": now_ms,
                            },
                            "created_at": now_ms,
                        }))?;
                        Ok(Some(entry))
                    }
                };
                let tmp_db = tempfile::tempdir()?;
                let mut store = canban_storage::Store::open(tmp_db.path())?;
                let proj_obj: canban_types::Project = serde_json::from_value(json!({
                    "id": "p-conflict",
                    "name": "Conflict Test",
                    "directory": tmp_db.path().to_string_lossy(),
                    "workflow": canban_types::Workflow::default(),
                    "created_at": 1_000,
                }))?;
                let deliver_def: canban_types::WorkflowDefinition =
                    serde_json::from_value(json!({
                        "id": "conflict-wf",
                        "name": "Conflict WF",
                        "entries": {},
                        "steps": {
                            "ship": {
                                "type": "deliver",
                                "target_branch": "main",
                                "strategy": "rebase",
                                "sync_upstream": false,
                                "batch_size": 1,
                                "max_conflict_attempts": 3,
                                "next": "done"
                            },
                            "done": { "type": "complete" }
                        }
                    }))?;
                let mut cfg_absent = canban_types::Config {
                    default_acp_agent: Some("agy".into()),
                    default_agent: String::new(),
                    runtimes: vec![serde_json::from_value(json!({
                        "id": "codex",
                        "name": "Codex",
                        "enabled": true,
                        "preset": "codex",
                    }))?],
                    ..Default::default()
                };
                let out_absent = std::rc::Rc::new(std::cell::RefCell::new((None, false)));
                store.write(|db| {
                    db.save(&proj_obj)?;
                    let mut card_a: Card = serde_json::from_value(json!({
                        "id": "c-conflict-a",
                        "project_id": proj_obj.id,
                        "number": 1,
                        "title": "Conflict A",
                        "body": "",
                        "stage": "review",
                        "revision": 1,
                        "created_at": 1_000,
                    }))?;
                    db.save(&card_a)?;
                    let mut run_a: canban_types::WorkflowRun = serde_json::from_value(json!({
                        "id": "r-conflict-a",
                        "project_id": proj_obj.id,
                        "card_id": card_a.id,
                        "workflow_id": deliver_def.id,
                        "definition_revision": 1,
                        "definition": deliver_def,
                        "state": "waiting_delivery",
                        "step": "ship",
                        "visit": 0,
                        "input_digest": "",
                        "inputs": {},
                        "outputs": {},
                        "history": [],
                        "error": null,
                        "created_at": 1_000,
                        "updated_at": 1_000,
                    }))?;
                    let ok = canban_workflow_engine::runtime::WorkflowTx::at(db, 1_000)
                        .rework_conflict(
                            &cfg_absent,
                            &mut card_a,
                            &mut run_a,
                            &canban_workflow_engine::runtime::MergeConflict {
                                target_branch: "main",
                                target_head: "abc123",
                                files: &["src/lib.rs".into()],
                            },
                            capture(std::rc::Rc::clone(&out_absent)),
                        )?;
                    ensure!(
                        ok,
                        "rework_conflict_at must succeed for default_acp_agent absent from runtimes"
                    );
                    let evs = db.events_for_card(&card_a.id)?;
                    let conflict_ev = evs
                        .iter()
                        .find(|e| e.kind == "review.merge_conflict")
                        .context("missing review.merge_conflict event for case A")?;
                    ensure!(
                        !conflict_ev.message.contains('@'),
                        "review.merge_conflict must not leak '@' prefix: {}",
                        conflict_ev.message
                    );
                    Ok(())
                })?;
                let (prof_absent, in_cfg_absent) = out_absent.borrow().clone();
                ensure!(
                    prof_absent.as_deref() == Some("agy") && in_cfg_absent,
                    "rework_conflict_at must resolve & inject absent default_acp_agent='agy': profile={prof_absent:?} in_cfg={in_cfg_absent}"
                );

                cfg_absent.runtimes.push(serde_json::from_value(json!({
                    "id": "agy",
                    "name": "Agy",
                    "enabled": false,
                    "preset": "agy",
                }))?);
                let out_disabled = std::rc::Rc::new(std::cell::RefCell::new((None, false)));
                store.write(|db| {
                    let mut card_b: Card = serde_json::from_value(json!({
                        "id": "c-conflict-b",
                        "project_id": proj_obj.id,
                        "number": 2,
                        "title": "Conflict B",
                        "body": "",
                        "stage": "review",
                        "revision": 1,
                        "created_at": 2_000,
                    }))?;
                    db.save(&card_b)?;
                    let mut run_b: canban_types::WorkflowRun = serde_json::from_value(json!({
                        "id": "r-conflict-b",
                        "project_id": proj_obj.id,
                        "card_id": card_b.id,
                        "workflow_id": deliver_def.id,
                        "definition_revision": 1,
                        "definition": deliver_def,
                        "state": "waiting_delivery",
                        "step": "ship",
                        "visit": 0,
                        "input_digest": "",
                        "inputs": {},
                        "outputs": {},
                        "history": [],
                        "error": null,
                        "created_at": 2_000,
                        "updated_at": 2_000,
                    }))?;
                    let ok = canban_workflow_engine::runtime::WorkflowTx::at(db, 2_000)
                        .rework_conflict(
                            &cfg_absent,
                            &mut card_b,
                            &mut run_b,
                            &canban_workflow_engine::runtime::MergeConflict {
                                target_branch: "main",
                                target_head: "def456",
                                files: &["src/main.rs".into()],
                            },
                            capture(std::rc::Rc::clone(&out_disabled)),
                        )?;
                    ensure!(
                        ok,
                        "rework_conflict_at must fall back when default_acp_agent is disabled"
                    );
                    let evs = db.events_for_card(&card_b.id)?;
                    let conflict_ev = evs
                        .iter()
                        .find(|e| e.kind == "review.merge_conflict")
                        .context("missing review.merge_conflict event for case B")?;
                    ensure!(
                        !conflict_ev.message.contains('@'),
                        "review.merge_conflict fallback must not leak '@' prefix: {}",
                        conflict_ev.message
                    );
                    Ok(())
                })?;
                let (prof_disabled, _) = out_disabled.borrow().clone();
                ensure!(
                    prof_disabled.as_deref() == Some("codex"),
                    "rework_conflict_at must skip disabled 'agy' and fall back to 'codex', got {prof_disabled:?}"
                );
            }

            // (3) `review.send_agent` with `ask_agent: true` and Default (`bot_id`/`runtime_id` omitted)
            //     dispatches using host `default_acp_agent`.
            {
                let ask_card = world.client_call(
                    "card.create",
                    json!({
                        "view": "full",
                        "project_id": pid_u,
                        "title": "Review Default Ask Agent",
                        "stage": "backlog",
                    }),
                    Some(&pid_u),
                )?;
                let ask_cid = ask_card["id"].as_str().unwrap().to_owned();
                let raw_ask_cid = strip(&ask_cid);
                let ask_tid = format!("thread:card:{raw_ask_cid}");
                let expected_ask_rt = world
                    .server("remote-a")
                    .unwrap()
                    .config()
                    .default_acp_agent
                    .clone()
                    .unwrap_or_else(|| "agy".into());
                let send_default = world.client_call(
                    "review.send_agent",
                    json!({
                        "mode": "card",
                        "card_id": ask_cid,
                        "ask_agent": true,
                        "context_label": "default-ask-agent",
                        "summary": "Check default ACP dispatch.",
                        "comments": [],
                        "request_key": format!("rt-ask-default-{seed}"),
                    }),
                    Some(&pid_u),
                )?;
                ensure!(
                    send_default["state"] == "sent",
                    "review.send_agent default failed: {send_default}"
                );
                world.wait_until(10_000, |w| {
                    let resp = w
                        .server("remote-a")
                        .unwrap()
                        .call("chat.messages.list", json!({ "thread_id": ask_tid }))?;
                    let msgs: Vec<canban_bots::ChatMessage> =
                        serde_json::from_value(resp["messages"].clone())?;
                    Ok(msgs.iter().any(|m| {
                        m.sender_kind == canban_bots::ChatSenderKind::Agent
                            && m.sender_id == "task_agent"
                            && m.profile_id.as_deref() == Some(expected_ask_rt.as_str())
                            && m.status == canban_bots::ChatMessageStatus::Completed
                    }))
                })?;
            }

            // (4) `upsert_identity` rejected; `agent.setup` rejects legacy role IDs;
            //     `toggle_agent`, `delete_profile`, `replace_profiles` clear/update `default_acp_agent`;
            //     `resolve_review_profile` falls through cleanly when `default_acp_agent` is disabled.
            let upsert_err = world
                .client_call(
                    "config.agents.save",
                    json!({
                        "host_id": "remote-a",
                        "op": "upsert_identity",
                        "id": "qa",
                        "engine": "codex",
                        "role_instruction": "Legacy identity attempt.",
                    }),
                    None,
                )
                .expect_err("upsert_identity must be rejected");
            ensure!(
                format!("{upsert_err:#}")
                    .to_lowercase()
                    .contains("no longer supported"),
                "unexpected upsert_identity error: {upsert_err:#}"
            );
            for legacy_role in ["developer", "reviewer", "planner", "merger"] {
                ensure!(
                    world
                        .client_call(
                            "agent.setup",
                            json!({
                                "host_id": "remote-a",
                                "enabled_agents": [legacy_role],
                                "default_engine": legacy_role,
                            }),
                            None,
                        )
                        .is_err(),
                    "agent.setup must reject legacy role '{legacy_role}'"
                );
            }
            // Replace with `[codex, agy]`, set default `agy`, then test BOTH:
            //   (1) direct `config/agents.json` with `default_acp_agent: "agy"` and `agy.enabled: false`
            //       + `config.reload`, proving `resolve_review_profile`'s disabled-default fallthrough
            //       branch selects `"codex"` on implicit `review.run_agent`;
            //   (2) `toggle_agent("agy", enabled: false)` updating `default_acp_agent` away from `"agy"`.
            let _ = world.client_call(
                "config.agents.save",
                json!({
                    "host_id": "remote-a",
                    "op": "replace_profiles",
                    "profiles": [
                        { "id": "codex", "preset": "codex", "enabled": true },
                        { "id": "agy", "preset": "agy", "enabled": true }
                    ],
                    "default_agent": "agy",
                }),
                None,
            )?;
            let agents_json_path = world
                .server("remote-a")
                .unwrap()
                .home
                .join("config/agents.json");
            let mut agents_cfg: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&agents_json_path)?)?;
            agents_cfg["default_acp_agent"] = json!("agy");
            if let Some(runtimes) = agents_cfg["runtimes"].as_array_mut() {
                for rt in runtimes {
                    match rt["id"].as_str() {
                        Some("agy") => rt["enabled"] = json!(false),
                        Some("codex") => rt["enabled"] = json!(true),
                        _ => {}
                    }
                }
            }
            std::fs::write(&agents_json_path, serde_json::to_vec_pretty(&agents_cfg)?)?;
            let _ = world.client_call("config.reload", json!({ "host_id": "remote-a" }), None)?;
            {
                let cfg_after_reload = world.server("remote-a").unwrap().config();
                ensure!(
                    cfg_after_reload.default_acp_agent.as_deref() == Some("agy")
                        && cfg_after_reload
                            .runtimes
                            .iter()
                            .any(|r| r.id == "agy" && !r.enabled)
                        && cfg_after_reload
                            .runtimes
                            .iter()
                            .any(|r| r.id == "codex" && r.enabled),
                    "expected reloaded config with disabled default_acp_agent='agy' and enabled 'codex', got default={:?} runtimes={:?}",
                    cfg_after_reload.default_acp_agent,
                    cfg_after_reload
                        .runtimes
                        .iter()
                        .map(|r| (&r.id, r.enabled))
                        .collect::<Vec<_>>()
                );
            }
            let fallthrough_card = world.client_call(
                "card.create",
                json!({
                    "view": "full",
                    "project_id": pid_u,
                    "title": "Review Fallthrough Disabled Default",
                }),
                Some(&pid_u),
            )?;
            let ft_res = world.client_call(
                "review.ask",
                json!({
                    "card_id": fallthrough_card["id"],
                    "focus": "fallthrough check",
                }),
                Some(&pid_u),
            )?;
            ensure!(
                ft_res["state"] == "running" && ft_res["reviewer_id"] == "runtime:codex",
                "review.ask must fall through to enabled 'codex' when default_acp_agent='agy' is disabled: {ft_res}"
            );
            let _ = world.client_call(
                "review.ask.cancel",
                json!({ "card_id": fallthrough_card["id"] }),
                Some(&pid_u),
            );
            let _ = world.client_call(
                "config.agents.save",
                json!({
                    "host_id": "remote-a",
                    "op": "replace_profiles",
                    "profiles": [
                        { "id": "codex", "preset": "codex", "enabled": true },
                        { "id": "agy", "preset": "agy", "enabled": true }
                    ],
                    "default_agent": "agy",
                }),
                None,
            )?;
            let _ = world.client_call(
                "config.agents.save",
                json!({ "host_id": "remote-a", "op": "toggle_agent", "id": "agy", "enabled": false }),
                None,
            )?;
            ensure!(
                world
                    .server("remote-a")
                    .unwrap()
                    .config()
                    .default_acp_agent
                    .as_deref()
                    != Some("agy"),
                "toggle_agent disabling default_acp_agent must not leave it dangling on 'agy'"
            );
            let _ = world.client_call(
                "config.agents.save",
                json!({ "host_id": "remote-a", "op": "toggle_agent", "id": "codex", "enabled": false }),
                None,
            )?;
            ensure!(
                world
                    .server("remote-a")
                    .unwrap()
                    .config()
                    .default_acp_agent
                    .is_none(),
                "disabling last enabled runtime must clear default_acp_agent to None"
            );
            let _ = world.client_call(
                "config.agents.save",
                json!({
                    "host_id": "remote-a",
                    "op": "replace_profiles",
                    "profiles": [
                        { "id": "codex", "preset": "codex", "enabled": true },
                        { "id": "claude", "preset": "claude", "enabled": true }
                    ],
                    "default_agent": "claude",
                }),
                None,
            )?;
            let _ = world.client_call(
                "config.agents.save",
                json!({ "host_id": "remote-a", "op": "delete_profile", "id": "claude" }),
                None,
            )?;
            ensure!(
                world
                    .server("remote-a")
                    .unwrap()
                    .config()
                    .default_acp_agent
                    .as_deref()
                    == Some("codex"),
                "delete_profile of default_acp_agent must shift default_acp_agent to remaining enabled runtime"
            );
            // Unmaterialized ACP backend (`pi` not listed in `config.runtimes`) stays preserved
            // across `replace_profiles` and `toggle_agent` of unrelated runtimes.
            let _ = world.client_call(
                "agent.setup",
                json!({
                    "host_id": "remote-a",
                    "enabled_agents": ["codex", "claude", "pi"],
                    "default_engine": "pi",
                }),
                None,
            )?;
            let _ = world.client_call(
                "config.agents.save",
                json!({
                    "host_id": "remote-a",
                    "op": "replace_profiles",
                    "profiles": [
                        { "id": "codex", "preset": "codex", "enabled": true },
                        { "id": "claude", "preset": "claude", "enabled": true }
                    ],
                }),
                None,
            )?;
            ensure!(
                world
                    .server("remote-a")
                    .unwrap()
                    .config()
                    .default_acp_agent
                    .as_deref()
                    == Some("pi"),
                "replace_profiles must preserve unmaterialized default_acp_agent='pi'"
            );
            let _ = world.client_call(
                "config.agents.save",
                json!({ "host_id": "remote-a", "op": "toggle_agent", "id": "claude", "enabled": false }),
                None,
            )?;
            ensure!(
                world
                    .server("remote-a")
                    .unwrap()
                    .config()
                    .default_acp_agent
                    .as_deref()
                    == Some("pi"),
                "toggle_agent of unrelated runtime must preserve unmaterialized default_acp_agent='pi'"
            );
        }

        world.heal_and_quiesce(10_000)?;
        oracle.check_quiescent_invariants(world)?;

        Ok(finalize_digest(world))
    })
}
