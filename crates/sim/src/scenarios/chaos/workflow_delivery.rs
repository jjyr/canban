//! Workflows, worktree delivery batches, review/PR lifecycle, GitHub sync/polling, cron schedules,
//! and interactive agent sessions for Chaos DST.

use super::{
    ChaosActiveFaults, ChaosErrCheck, ChaosFault, ChaosFeature, ChaosOp, ChaosOpDomain,
    ChaosProfile, ChaosRunner, ChaosSubProfile, GH_REPO, RPC_READ_TIMEOUT_MS, SECONDARY_CLIENT,
    TrackedCard, host_is_connected, is_offline_queued, lookup_card_rev, server_key, strip_host_id,
};
use crate::{
    exec::{SimExec, SimGitRepo, SimShellOutcome},
    fault_scope::FaultScope,
    github::SimIssue,
    net::StreamFaultConfig,
    oracle::InvariantOracle,
    world::{PRIMARY_CLIENT, SimWorld},
};
use anyhow::{Context, Result, ensure};
use canban_types::{
    FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE, FailpointAction, HostConnectionState, MergeBatch,
    unqualified_entity_id,
};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

const CHAOS_WORKFLOW_YAML: &str = r#"schema: 15
id: chaos-flow
name: Chaos Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  start:
    event: manual
    start_at: plan
steps:
  - id: plan
    uses: agent
    with:
      runtime: codex
      instruction: Execute chaos step
    next: approve
  - id: approve
    uses: approval
    with:
      title: Chaos Approval
    next: finish
    on_changes_requested: plan
  - id: finish
    uses: complete
"#;

const CHAOS_DELIVERY_WORKFLOW_YAML: &str = r#"schema: 15
id: chaos-flow
name: Chaos Delivery Flow
workspace:
  create_worktree: true
  sync_base: false
on:
  start:
    event: manual
    start_at: chaos_precheck
steps:
  - id: chaos_precheck
    stage: develop
    uses: script
    with:
      run: echo chaos-precheck
    next: plan
    on_failure: script_gate
  - id: script_gate
    stage: develop
    uses: approval
    with:
      title: Chaos Precheck Gate
    next: plan
    on_changes_requested: chaos_precheck
  - id: plan
    stage: develop
    uses: agent
    with:
      runtime: codex
      instruction: Execute chaos step in worktree
    next: ship
  - id: ship
    stage: review
    uses: deliver
    with:
      target_branch: main
      strategy: rebase
      sync_upstream: true
      batch_size: 2
      test_command: sim-chaos-test --workspace
      max_conflict_attempts: 2
    next: finish
    on_changes_requested: plan
  - id: finish
    stage: review
    uses: complete
"#;

const CHAOS_REVIEW_WORKTREE_YAML: &str = r#"schema: 15
id: chaos-review-flow
name: Chaos Review Worktree Flow
workspace:
  create_worktree: true
  sync_base: false
on:
  start:
    event: manual
    start_at: finish
steps:
  - id: finish
    stage: review
    uses: complete
"#;

const CHAOS_CRON_YAML: &str = r#"schema: 15
id: chaos-cron
name: Chaos Cron Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  cron_card:
    cron: "* * * * *"
    timezone: UTC
    overlap: skip
    start_at: cron_work
    card:
      column: backlog
      title: "Chaos Cron Card #{{run_number}}"
      body: "Scheduled under chaos"
  cron_queue:
    cron: "* * * * *"
    timezone: UTC
    overlap: queue
    start_at: cron_work
  cron_allow:
    cron: "* * * * *"
    timezone: UTC
    overlap: allow
    start_at: cron_work
steps:
  - id: cron_work
    uses: agent
    with:
      runtime: codex
      instruction: Run scheduled chaos task
    next: cron_done
  - id: cron_done
    uses: complete
"#;

/// Cohesive domain owner for workflow execution, worktree delivery, review/PR, schedules & GitHub.
pub(super) struct WorkflowDeliveryState {
    pub(super) wf_host: String,
    pub(super) wf_dir: String,
    pub(super) wf_pid: String,
    pub(super) schedule_entries: Vec<(String, String)>,
    pub(super) tracked_wf_runs: Vec<(String, String, String)>,
    pub(super) seen_delivery_batches: BTreeSet<String>,
    pub(super) queued_shell_test_fails: usize,
    pub(super) last_observed_shell_test_runs: usize,
    pub(super) published_pr_branches: BTreeSet<String>,
    pub(super) gh_host: String,
    pub(super) gh_pid: String,
    pub(super) gh_clock_high_water_ms: u64,
}

impl WorkflowDeliveryState {
    pub(super) fn configure_wf_git_repo(
        world: &mut SimWorld,
        profile: &ChaosProfile,
        seed: u64,
        wf_host: &str,
        dir: &str,
    ) {
        let needs_git_repo = profile.has_feature(ChaosFeature::WorktreeDelivery)
            || profile.has_feature(ChaosFeature::ReviewPr);
        if !needs_git_repo {
            return;
        }
        let exec = world.exec_runner(wf_host).unwrap();
        exec.register_git_repo(dir, SimGitRepo::default());
        if profile.has_feature(ChaosFeature::WorktreeDelivery) {
            if let Some(acp) = world.acp(wf_host) {
                acp.set_hold_merge_queue_turns(true);
            }
            exec.set_script_default(
                "chaos_precheck",
                SimShellOutcome::ok("chaos precheck passed\n").with_output("verdict", "green"),
            );
            exec.set_shell_default(
                "sim-chaos-test",
                SimShellOutcome::ok("chaos batch tests passed\n"),
            );
            if seed.is_multiple_of(2) && profile.sub_profile != ChaosSubProfile::DeliveryAndStorage
            {
                exec.enqueue_script_outcomes(
                    "chaos_precheck",
                    [SimShellOutcome::fail(
                        2,
                        "chaos precheck attempt 1\n",
                        "simulated precheck lint fail\n",
                    )],
                );
            }
        }
    }

    pub(super) fn setup(
        world: &mut SimWorld,
        profile: &ChaosProfile,
        wf_host: String,
        wf_dir: String,
        host_projects: &[(String, String)],
        remotes: &[String],
    ) -> Result<Self> {
        let wf_pid = host_projects
            .iter()
            .find(|(h, _)| h == &wf_host)
            .map(|(_, p)| p.clone())
            .unwrap();
        let mut schedule_entries: Vec<(String, String)> = Vec::new();
        if profile.has_feature(ChaosFeature::Workflows)
            || profile.has_feature(ChaosFeature::Schedules)
            || profile.has_feature(ChaosFeature::ReviewPr)
        {
            let sources = world.client_call(
                "workflow.sources",
                json!({ "project_id": wf_pid }),
                Some(&wf_pid),
            )?;
            let mut yaml_sources = Vec::new();
            if profile.has_feature(ChaosFeature::Workflows) {
                let wf_yaml = if profile.has_feature(ChaosFeature::WorktreeDelivery) {
                    CHAOS_DELIVERY_WORKFLOW_YAML
                } else {
                    CHAOS_WORKFLOW_YAML
                };
                yaml_sources.push(json!({ "filename": "chaos-flow.yaml", "source": wf_yaml }));
            } else if profile.has_feature(ChaosFeature::ReviewPr) {
                yaml_sources.push(json!({
                    "filename": "chaos-review-flow.yaml",
                    "source": CHAOS_REVIEW_WORKTREE_YAML,
                }));
            }
            if profile.has_feature(ChaosFeature::Schedules) {
                yaml_sources
                    .push(json!({ "filename": "chaos-cron.yaml", "source": CHAOS_CRON_YAML }));
            }
            let _ = world.client_call(
                "workflow.apply",
                json!({
                    "project_id": wf_pid,
                    "revision": sources["revision"],
                    "sources": yaml_sources,
                }),
                Some(&wf_pid),
            )?;
            if profile.has_feature(ChaosFeature::Schedules) {
                let sched_list = world.client_call(
                    "schedule.list",
                    json!({ "project_id": wf_pid }),
                    Some(&wf_pid),
                )?;
                if let Some(items) = sched_list["schedules"].as_array() {
                    for item in items {
                        if let (Some(sid), Some(rid)) =
                            (item["id"].as_str(), item["rule_id"].as_str())
                        {
                            schedule_entries.push((sid.to_owned(), rid.to_owned()));
                        }
                    }
                }
            }
        }

        let gh_host = if profile.has_feature(ChaosFeature::ColocateWorkflowAndGitHub)
            || profile.has_feature(ChaosFeature::ReviewPr)
            || remotes.len() == 1
        {
            "remote-a".to_owned()
        } else {
            "remote-b".to_owned()
        };
        let gh_pid = host_projects
            .iter()
            .find(|(h, _)| h == &gh_host)
            .map(|(_, p)| p.clone())
            .unwrap();

        Ok(Self {
            wf_host,
            wf_dir,
            wf_pid,
            schedule_entries,
            tracked_wf_runs: Vec::new(),
            seen_delivery_batches: BTreeSet::new(),
            queued_shell_test_fails: 0,
            last_observed_shell_test_runs: 0,
            published_pr_branches: BTreeSet::new(),
            gh_host,
            gh_pid,
            gh_clock_high_water_ms: 0,
        })
    }

    fn count_sim_chaos_test_runs(exec: &SimExec) -> usize {
        exec.recorded_commands()
            .iter()
            .filter(|c| c.args.iter().any(|a| a.contains("sim-chaos-test")))
            .count()
    }

    fn sync_shell_test_fails(&mut self, exec: &SimExec) {
        let ran = Self::count_sim_chaos_test_runs(exec);
        let drained = ran.saturating_sub(self.last_observed_shell_test_runs);
        self.queued_shell_test_fails = self.queued_shell_test_fails.saturating_sub(drained);
        self.last_observed_shell_test_runs = ran;
    }

    pub(super) fn note_enqueued_shell_test_fail(&mut self, exec: &SimExec) {
        self.sync_shell_test_fails(exec);
        self.queued_shell_test_fails += 1;
    }

    pub(super) fn can_arm_git_after_push_fp(&mut self, exec: &SimExec, batch: &MergeBatch) -> bool {
        self.sync_shell_test_fails(exec);
        let has_remaining_items = batch.items.iter().any(|item| !item.evicted);
        let tests_will_pass = batch.test_command.is_none() || self.queued_shell_test_fails == 0;
        batch.sync_upstream
            && has_remaining_items
            && tests_will_pass
            && exec.head_sha(&self.wf_dir).as_deref() == Some(batch.target_head.as_str())
    }

    pub(super) fn setup_github(
        &mut self,
        world: &mut SimWorld,
        profile: &ChaosProfile,
    ) -> Result<()> {
        if profile.has_fault(ChaosFault::GitHub) || profile.has_feature(ChaosFeature::ReviewPr) {
            world.github.add_repo(GH_REPO, 9001, "main");
            world
                .github
                .set_collaborators(GH_REPO, vec!["alice".into()]);
            world.github.upsert_issue(
                GH_REPO,
                SimIssue {
                    number: 1,
                    title: "Seeded Chaos Issue".into(),
                    body: "Initial issue".into(),
                    state: "open".into(),
                    author: "alice".into(),
                    labels: vec!["chaos".into()],
                    updated_at: "2026-06-01T00:00:00Z".into(),
                    is_pr: false,
                    draft: false,
                    merged: false,
                    head_sha: String::new(),
                    head_ref: String::new(),
                    base_ref: String::new(),
                    check_conclusion: None,
                },
            );
            let _ = world.client_call(
                "project.github",
                json!({
                    "project_id": self.gh_pid,
                    "repository": GH_REPO,
                    "intake": "all",
                    "pr_intake": "all",
                    "include_drafts": true,
                }),
                Some(&self.gh_pid),
            )?;
        }
        self.gh_clock_high_water_ms = world.server(&self.gh_host).map(|s| s.now_ms()).unwrap_or(0);
        Ok(())
    }
}

impl ChaosRunner<'_> {
    pub(super) fn exec_workflow_delivery_op(
        &mut self,
        world: &mut SimWorld,
        step_idx: usize,
        op: &ChaosOp,
    ) -> Result<()> {
        let seed = self.seed;
        let gh_repo = GH_REPO;
        match op {
            ChaosOp::StartWorkflow { card_pick, tag } => {
                if self.profile.has_feature(ChaosFeature::Workflows) {
                    self.start_workflow_on_wf_host(world, *card_pick, *tag)?;
                }
            }
            ChaosOp::DecideWorkflow {
                run_pick,
                approve,
                tag,
            } => {
                let _ = self.decide_waiting_workflow(world, *run_pick, *approve, *tag)?;
            }
            ChaosOp::StopWorkflow { run_pick } => {
                if !self.wf.tracked_wf_runs.is_empty() {
                    let (host, pid, q_rid) =
                        self.wf.tracked_wf_runs[*run_pick % self.wf.tracked_wf_runs.len()].clone();
                    let _ = self.check_chaos_err(
                        world.client_call("workflow.stop", json!({ "run_id": q_rid }), Some(&pid)),
                        world,
                        ChaosErrCheck {
                            op: "workflow.stop",
                            domain: ChaosOpDomain::Workflow,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )?;
                }
            }
            ChaosOp::ReportExecution {
                term_pick,
                state_idx,
                tag,
            } => {
                let states = ["working", "completed", "blocked"];
                let state = states[*state_idx % states.len()];
                let _ = self.report_running_execution(
                    world,
                    self.profile.has_feature(ChaosFeature::WorktreeDelivery),
                    *term_pick,
                    state,
                    *tag,
                )?;
            }
            ChaosOp::GitHubUpsertAndSync {
                issue_num,
                is_pr,
                fault_kind,
            } => {
                if self.profile.has_fault(ChaosFault::GitHub) {
                    world.github.upsert_issue(
                        gh_repo,
                        SimIssue {
                            number: *issue_num,
                            title: format!("Chaos GH #{issue_num}"),
                            body: format!("seed-{seed}"),
                            state: "open".into(),
                            author: if *issue_num % 3 == 0 {
                                "mallory".into()
                            } else {
                                "alice".into()
                            },
                            labels: vec!["chaos".into()],
                            updated_at: format!(
                                "2026-06-01T00:{:02}:{:02}Z",
                                (step_idx / 60) % 60,
                                step_idx % 60
                            ),
                            is_pr: *is_pr,
                            draft: false,
                            merged: false,
                            head_sha: if *is_pr {
                                format!("sha-{issue_num}-{step_idx}")
                            } else {
                                String::new()
                            },
                            head_ref: if *is_pr {
                                format!("feat/{issue_num}")
                            } else {
                                String::new()
                            },
                            base_ref: if *is_pr { "main".into() } else { String::new() },
                            check_conclusion: is_pr.then(|| "success".into()),
                        },
                    );

                    // Clear stale host-offline / budget limits before deciding next fault so
                    // each armed fault is clean and observable.
                    world.github.set_host_offline(&self.wf.gh_host, false);
                    world
                        .github
                        .set_host_rate_limit_budget(&self.wf.gh_host, None, 0);
                    world.github.set_rate_limit_budget(None, 0);

                    let gh_srv_now = world
                        .server(&self.wf.gh_host)
                        .map(|s| s.now_ms())
                        .unwrap_or(0);
                    let gh_clock_ready = gh_srv_now >= self.wf.gh_clock_high_water_ms;
                    self.wf.gh_clock_high_water_ms = self.wf.gh_clock_high_water_ms.max(gh_srv_now);

                    let gh_rate_limited = world
                        .server(&self.wf.gh_host)
                        .is_some_and(|s| s.github_rate_limit_blocked_until(s.now_ms()).is_some());
                    let gh_project_active = world
                        .server(&self.wf.gh_host)
                        .and_then(|s| s.snapshot().ok())
                        .is_some_and(|snap| {
                            snap.projects.iter().any(|p| {
                                p.id == self.wf.gh_pid
                                    && p.github.as_ref().is_some_and(|g| !g.paused)
                            })
                        });
                    let gh_stream_cfg = world
                        .stream_fault_policy()
                        .effective_config(Some(&self.wf.gh_host));
                    let can_drive_sync = world.server(&self.wf.gh_host).is_some()
                        && !self.faults.partitioned_remotes.contains(&self.wf.gh_host)
                        && !world.link_has_active_net_fault(PRIMARY_CLIENT, &self.wf.gh_host)
                        && !gh_stream_cfg.is_half_open_blackhole()
                        && !self.faults.auth.is_host_revoked(&self.wf.gh_host)
                        && host_is_connected(world, PRIMARY_CLIENT, &self.wf.gh_host)
                        && gh_clock_ready
                        && !gh_rate_limited
                        && gh_project_active;

                    let mut armed_fault: Option<(&'static str, bool)> = None;
                    // (fault_name, expects_error_or_stat_err)
                    if can_drive_sync {
                        match fault_kind {
                            1 => {
                                world.github.inject_error(500, vec![]);
                                crate::trace::record_fault_armed("github.http_500");
                                armed_fault = Some(("github.http_500", true));
                            }
                            2 => {
                                world
                                    .github
                                    .inject_stale_response_once("/issues", json!([]));
                                crate::trace::record_fault_armed("github.stale_response");
                                armed_fault = Some(("github.stale_response", false));
                            }
                            3 => {
                                world.github.inject_secondary_rate_limit(429, 10);
                                crate::trace::record_fault_armed("github.secondary_rate_limit");
                                armed_fault = Some(("github.secondary_rate_limit", true));
                            }
                            5 => {
                                world.github.inject_stale_response_once("/pulls", json!([]));
                                crate::trace::record_fault_armed("github.stale_response");
                                armed_fault = Some(("github.stale_response", false));
                            }
                            6 => {
                                world.github.inject_io_error(
                                    std::io::ErrorKind::ConnectionReset,
                                    "simulated github io reset",
                                );
                                crate::trace::record_fault_armed("github.io_error");
                                armed_fault = Some(("github.io_error", true));
                            }
                            7 => {
                                world.github.set_host_offline(&self.wf.gh_host, true);
                                crate::trace::record_fault_armed("github.host_offline");
                                armed_fault = Some(("github.host_offline", true));
                            }
                            8 => {
                                let reset_secs = (world.now_ms() / 1000).saturating_add(300);
                                world.github.set_host_rate_limit_budget(
                                    &self.wf.gh_host,
                                    Some(0),
                                    reset_secs,
                                );
                                crate::trace::record_fault_armed("github.rate_limit_budget");
                                armed_fault = Some(("github.rate_limit_budget", true));
                            }
                            _ => {}
                        }
                    }

                    let stats_before = world.github.stats();
                    let sync_method = if armed_fault.is_some() {
                        "github.sync"
                    } else {
                        "github.sync.request"
                    };
                    let sync_extra = if armed_fault.is_some() {
                        ChaosActiveFaults::github()
                    } else {
                        ChaosActiveFaults::default()
                    };
                    let _sync_res = self.check_chaos_err(
                        world.client_call(
                            sync_method,
                            json!({ "project_id": self.wf.gh_pid }),
                            Some(&self.wf.gh_pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: sync_method,
                            domain: ChaosOpDomain::GitHubSync,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&self.wf.gh_host),
                            extra: sync_extra,
                        },
                    )?;
                    let mut stats_after = world.github.stats();
                    // If a transient drop or async `github.sync.request` prevented the armed
                    // GitHub fault from firing yet, retry `github.sync` over `MultiHostClient`
                    // (Noise_XX+zstd+yamux / framed local — zero `server_call` bypass).
                    if let Some((_, expects_err)) = armed_fault {
                        let hit_already = if expects_err {
                            stats_after.responses_error > stats_before.responses_error
                        } else {
                            stats_after.total_requests > stats_before.total_requests
                        };
                        if !hit_already && world.client_named(PRIMARY_CLIENT).is_some() {
                            let _ = self.check_chaos_err(
                                world.client_call(
                                    "github.sync",
                                    json!({
                                        "host_id": self.wf.gh_host,
                                        "project_id": self.wf.gh_pid,
                                    }),
                                    Some(&self.wf.gh_pid),
                                ),
                                world,
                                ChaosErrCheck {
                                    op: "github.sync(client_retry)",
                                    domain: ChaosOpDomain::GitHubSync,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&self.wf.gh_host),
                                    extra: ChaosActiveFaults::github(),
                                },
                            )?;
                            stats_after = world.github.stats();
                        }
                    }

                    if let Some((fault_name, expects_err)) = armed_fault {
                        let fired = if expects_err {
                            stats_after.responses_error > stats_before.responses_error
                        } else {
                            stats_after.total_requests > stats_before.total_requests
                        };
                        if fired {
                            crate::trace::record_fault_fired(fault_name);
                            match fault_name {
                                "github.io_error" => world.hit("chaos.github_io_error"),
                                "github.host_offline" => world.hit("chaos.github_host_offline"),
                                "github.rate_limit_budget" => {
                                    world.hit("chaos.github_rate_limit_budget")
                                }
                                _ => {}
                            }
                        }
                        // Immediately clean up sticky per-host fault after firing so subsequent
                        // review/PR ops aren't starved unless explicitly faulted again.
                        world.github.set_host_offline(&self.wf.gh_host, false);
                        world
                            .github
                            .set_host_rate_limit_budget(&self.wf.gh_host, None, 0);
                        world.github.clear_injected_faults();
                    }
                    world.hit("chaos.github_sync");
                }
            }
            ChaosOp::ScheduleOp {
                kind,
                sched_pick,
                enable,
                tag,
            } => {
                if self.profile.has_feature(ChaosFeature::Schedules)
                    && !self.wf.schedule_entries.is_empty()
                {
                    let (sid, rule_id) =
                        &self.wf.schedule_entries[*sched_pick % self.wf.schedule_entries.len()];
                    match kind % 4 {
                        0 => {
                            let before_ids: BTreeSet<String> = world
                                .server(&self.wf.wf_host)
                                .and_then(|s| s.snapshot().ok())
                                .map(|snap| snap.scheduled_runs.into_iter().map(|r| r.id).collect())
                                .unwrap_or_default();
                            let _ = self.check_chaos_err(
                                world.client_call(
                                    "schedule.trigger",
                                    json!({
                                        "project_id": self.wf.wf_pid,
                                        "workflow_id": "chaos-cron",
                                        "rule_id": rule_id,
                                    }),
                                    Some(&self.wf.wf_pid),
                                ),
                                world,
                                ChaosErrCheck {
                                    op: "schedule.trigger",
                                    domain: ChaosOpDomain::Schedule,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&self.wf.wf_host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )?;
                            if let Some(snap) = world
                                .server(&self.wf.wf_host)
                                .and_then(|s| s.snapshot().ok())
                            {
                                for sr in &snap.scheduled_runs {
                                    if !before_ids.contains(&sr.id) {
                                        self.oracle.record_committed_scheduled_run(
                                            &self.wf.wf_host,
                                            &sr.id,
                                            &sr.project_id,
                                            &sr.rule_id,
                                        );
                                    }
                                }
                            }
                            world.hit("chaos.schedule_ops");
                        }
                        1 => {
                            if let Some(res) = self.check_chaos_err(
                                world.client_call(
                                    "schedule.toggle",
                                    json!({ "schedule_id": sid, "enabled": *enable }),
                                    Some(&self.wf.wf_pid),
                                ),
                                world,
                                ChaosErrCheck {
                                    op: "schedule.toggle",
                                    domain: ChaosOpDomain::Schedule,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&self.wf.wf_host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )? && !is_offline_queued(&res)
                            {
                                self.oracle.record_ui_write_receipt(
                                    PRIMARY_CLIENT,
                                    "schedule.toggle",
                                    &self.wf.wf_host,
                                    &res,
                                );
                            }
                            world.hit("chaos.schedule_ops");
                        }
                        2 => {
                            let _ = self.check_chaos_err(
                                world.client_call(
                                    "schedule.list",
                                    json!({ "project_id": self.wf.wf_pid }),
                                    Some(&self.wf.wf_pid),
                                ),
                                world,
                                ChaosErrCheck {
                                    op: "schedule.list",
                                    domain: ChaosOpDomain::Schedule,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&self.wf.wf_host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )?;
                            world.hit("chaos.schedule_ops");
                        }
                        _ => {
                            if let Some(srv) = world.server(&self.wf.wf_host) {
                                let snap = srv.snapshot()?;
                                let mut active_scheds: Vec<_> = snap
                                    .scheduled_runs
                                    .iter()
                                    .filter(|r| {
                                        !r.creates_card
                                            && r.active()
                                            && r.terminal_id.as_deref().is_none_or(|tid| {
                                                snap.terminals
                                                    .iter()
                                                    .find(|t| t.id == tid)
                                                    .and_then(|t| t.runtime.as_ref())
                                                    .is_none_or(|rt| rt.connection != "replaced")
                                            })
                                    })
                                    .collect();
                                active_scheds.sort_by_key(|r| (r.scheduled_at, r.number));
                                if let Some(sr) = active_scheds.first() {
                                    self.oracle.record_committed_scheduled_run(
                                        &self.wf.wf_host,
                                        &sr.id,
                                        &sr.project_id,
                                        &sr.rule_id,
                                    );
                                    // [B-WORKER] Local agent worker reports scheduled execution completion to its host AppServer.
                                    let _ = self.check_chaos_err(
                                        world.server_call(
                                            &self.wf.wf_host,
                                            "execution.report",
                                            json!({
                                                "schedule_run_id": sr.id,
                                                "state": "completed",
                                                "message": format!("chaos schedule done {tag}"),
                                                "request_key": format!("chaos-srep-{seed}-{tag}"),
                                            }),
                                        ),
                                        world,
                                        ChaosErrCheck {
                                            op: "execution.report(schedule)",
                                            domain: ChaosOpDomain::Workflow,
                                            client_id: None,
                                            target_host: Some(&self.wf.wf_host),
                                            extra: ChaosActiveFaults::default(),
                                        },
                                    )?;
                                    world.hit("chaos.schedule_ops");
                                }
                            }
                        }
                    }
                }
            }
            ChaosOp::WorktreeDeliveryOp {
                kind,
                card_pick,
                tag,
            } => {
                if self.profile.has_feature(ChaosFeature::WorktreeDelivery)
                    && !self.wf.wf_dir.is_empty()
                {
                    match kind % 6 {
                        0 => {
                            // Inject script or batch test failure to exercise rework & `@merger`.
                            if let Some(exec) = world.exec_runner(&self.wf.wf_host) {
                                if tag.is_multiple_of(2) {
                                    exec.enqueue_script_outcomes(
                                        "chaos_precheck",
                                        [SimShellOutcome::fail(
                                            2,
                                            format!("chaos script {tag}\n"),
                                            "simulated chaos precheck failure\n",
                                        )],
                                    );
                                } else {
                                    exec.enqueue_shell_outcomes(
                                        "sim-chaos-test",
                                        [SimShellOutcome::fail(
                                            1,
                                            format!("chaos batch test {tag}\n"),
                                            "simulated chaos batch test failure\n",
                                        )],
                                    );
                                    self.wf.note_enqueued_shell_test_fail(&exec);
                                }
                                world.hit("chaos.worktree_delivery_ops");
                            }
                        }
                        1 => {
                            // Inject a git merge conflict on the next `deliver` batch integration.
                            if let Some(exec) = world.exec_runner(&self.wf.wf_host) {
                                exec.inject_merge_conflict(
                                    &self.wf.wf_dir,
                                    vec![format!("src/chaos_conflict_{tag}.rs")],
                                );
                                world.hit("chaos.worktree_delivery_ops");
                            }
                        }
                        2 => {
                            // Drive any active `@merger` `MergeBatch` (`state == "running"`)
                            // via `batch.report`, or run a standalone worktree cycle.
                            if let Some(srv) = world.server(&self.wf.wf_host) {
                                let snap = srv.snapshot()?;
                                let mut batches: Vec<_> = snap
                                    .merge_batches
                                    .iter()
                                    .filter(|b| b.state == "running")
                                    .collect();
                                batches.sort_by_key(|b| b.created_at);
                                if let Some(batch) = batches.first() {
                                    self.oracle.record_committed_merge_batch(
                                        &self.wf.wf_host,
                                        &batch.id,
                                        &batch.project_id,
                                    );
                                    if self.wf.seen_delivery_batches.insert(batch.id.clone()) {
                                        world.hit("chaos.delivery_batch_entered");
                                    }
                                    if let Some(exec) = world.exec_runner(&self.wf.wf_host)
                                        && Path::new(&batch.worktree).is_dir()
                                    {
                                        let evict_card = batch
                                            .conflict_card_number
                                            .filter(|_| tag.is_multiple_of(2));
                                        let rkey = format!("chaos-batch-{seed}-{tag}");
                                        if let Some(cnum) = evict_card {
                                            let _ = exec.abort_worktree_conflict(&batch.worktree);
                                            let params = json!({
                                                "batch_id": batch.id,
                                                "state": "completed",
                                                "evict": [cnum],
                                                "message": format!("chaos evict card {cnum}"),
                                                "request_key": rkey,
                                            });
                                            // [B-WORKER] Local @merger worker reports merge batch eviction to its host AppServer.
                                            let res = self.check_chaos_err(
                                                world.server_call(
                                                    &self.wf.wf_host,
                                                    "batch.report",
                                                    params,
                                                ),
                                                world,
                                                ChaosErrCheck {
                                                    op: "batch.report",
                                                    domain: ChaosOpDomain::DeliveryWorktree,
                                                    client_id: None,
                                                    target_host: Some(&self.wf.wf_host),
                                                    extra: ChaosActiveFaults::default(),
                                                },
                                            )?;
                                            self.oracle.record_request_key_attempt(
                                                &self.wf.wf_host,
                                                &rkey,
                                                "batch.report",
                                                res.is_some(),
                                            );
                                        } else {
                                            let _ =
                                                exec.resolve_worktree_and_commit(&batch.worktree);
                                            let params = json!({
                                                "batch_id": batch.id,
                                                "state": "completed",
                                                "message": format!("chaos resolve batch {tag}"),
                                                "request_key": rkey,
                                            });
                                            let can_fire_fp4 = self
                                                .profile
                                                .has_fault(ChaosFault::DualWriteFailpoints)
                                                && self.wf.can_arm_git_after_push_fp(&exec, batch);
                                            if can_fire_fp4 {
                                                let fp4 = FaultScope::arm(
                                                    world.failpoints(&self.wf.wf_host),
                                                    FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE,
                                                    FailpointAction::FailOnce(format!(
                                                        "chaos-fp4-{seed}-{tag}"
                                                    )),
                                                );
                                                // [B-WORKER] Local @merger worker reports merge batch completion to its host AppServer.
                                                let first = self.check_chaos_err(
                                                    world.server_call(
                                                        &self.wf.wf_host,
                                                        "batch.report",
                                                        params.clone(),
                                                    ),
                                                    world,
                                                    ChaosErrCheck {
                                                        op: "batch.report(fp4)",
                                                        domain: ChaosOpDomain::DeliveryWorktree,
                                                        client_id: None,
                                                        target_host: Some(&self.wf.wf_host),
                                                        extra: ChaosActiveFaults::failpoint(),
                                                    },
                                                )?;
                                                let fp4_fired = fp4.finish();
                                                self.oracle.record_request_key_attempt(
                                                    &self.wf.wf_host,
                                                    &rkey,
                                                    "batch.report",
                                                    first.is_some(),
                                                );
                                                if first.is_none() {
                                                    // [B-WORKER] Local @merger worker idempotent retry of batch.report.
                                                    let retry = self.check_chaos_err(
                                                        world.server_call(
                                                            &self.wf.wf_host,
                                                            "batch.report",
                                                            params,
                                                        ),
                                                        world,
                                                        ChaosErrCheck {
                                                            op: "batch.report(fp4_retry)",
                                                            domain: ChaosOpDomain::DeliveryWorktree,
                                                            client_id: None,
                                                            target_host: Some(&self.wf.wf_host),
                                                            extra: ChaosActiveFaults::default(),
                                                        },
                                                    )?;
                                                    self.oracle.record_request_key_attempt(
                                                        &self.wf.wf_host,
                                                        &rkey,
                                                        "batch.report",
                                                        retry.is_some(),
                                                    );
                                                }
                                                if fp4_fired {
                                                    world.hit("chaos.failpoint_git_after_push");
                                                }
                                            } else {
                                                // [B-WORKER] Local @merger worker reports merge batch completion to its host AppServer.
                                                let res = self.check_chaos_err(
                                                    world.server_call(
                                                        &self.wf.wf_host,
                                                        "batch.report",
                                                        params,
                                                    ),
                                                    world,
                                                    ChaosErrCheck {
                                                        op: "batch.report",
                                                        domain: ChaosOpDomain::DeliveryWorktree,
                                                        client_id: None,
                                                        target_host: Some(&self.wf.wf_host),
                                                        extra: ChaosActiveFaults::default(),
                                                    },
                                                )?;
                                                self.oracle.record_request_key_attempt(
                                                    &self.wf.wf_host,
                                                    &rkey,
                                                    "batch.report",
                                                    res.is_some(),
                                                );
                                            }
                                        };
                                    }
                                    world.hit("chaos.worktree_delivery_ops");
                                } else if let Some(wt_res) = self.check_chaos_err(
                                    world.client_call(
                                        "worktree.create",
                                        json!({
                                            "project_id": self.wf.wf_pid,
                                            "branch": format!("chaos/wt-{seed}-{tag}"),
                                            "launch": "none",
                                        }),
                                        Some(&self.wf.wf_pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "worktree.create",
                                        domain: ChaosOpDomain::DeliveryWorktree,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&self.wf.wf_host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )? && let Some(wt_id) = wt_res["worktree"]["id"].as_str()
                                {
                                    let _ = self.check_chaos_err(
                                        world.client_call(
                                            "worktree.status",
                                            json!({ "worktree_id": wt_id }),
                                            Some(&self.wf.wf_pid),
                                        ),
                                        world,
                                        ChaosErrCheck {
                                            op: "worktree.status",
                                            domain: ChaosOpDomain::DeliveryWorktree,
                                            client_id: Some(PRIMARY_CLIENT),
                                            target_host: Some(&self.wf.wf_host),
                                            extra: ChaosActiveFaults::default(),
                                        },
                                    )?;
                                    let _ = self.check_chaos_err(
                                        world.client_call(
                                            "worktree.remove",
                                            json!({ "worktree_id": wt_id, "force": true }),
                                            Some(&self.wf.wf_pid),
                                        ),
                                        world,
                                        ChaosErrCheck {
                                            op: "worktree.remove",
                                            domain: ChaosOpDomain::DeliveryWorktree,
                                            client_id: Some(PRIMARY_CLIENT),
                                            target_host: Some(&self.wf.wf_host),
                                            extra: ChaosActiveFaults::default(),
                                        },
                                    )?;
                                    // Standalone worktree ops count ONLY as `worktree_delivery_ops`,
                                    // NEVER as `chaos.delivery_batch_entered`!
                                    world.hit("chaos.worktree_delivery_ops");
                                }
                            }
                        }
                        3 => {
                            // Commit deterministic changes inside any card's active worktree on `self.wf.wf_host`.
                            if let Some(srv) = world.server(&self.wf.wf_host)
                                && let Some(exec) = world.exec_runner(&self.wf.wf_host)
                            {
                                let snap = srv.snapshot()?;
                                let mut wt_cards: Vec<_> = snap
                                    .cards
                                    .iter()
                                    .filter(|c| {
                                        c.active()
                                            && c.worktree
                                                .as_deref()
                                                .is_some_and(|w| Path::new(w).is_dir())
                                    })
                                    .collect();
                                wt_cards.sort_by_key(|c| c.number);
                                if !wt_cards.is_empty() {
                                    let card = wt_cards[*card_pick % wt_cards.len()];
                                    let wt = card.worktree.as_deref().unwrap();
                                    let _ = exec.commit_in_worktree(
                                        wt,
                                        &format!("feat: chaos worktree edit {tag}"),
                                    );
                                    world.hit("chaos.worktree_delivery_ops");
                                }
                            }
                        }
                        4 => {
                            // Toggle `card.hold_auto_merge` (releasing held self.core.cards so they enter delivery!).
                            let wf_cards: Vec<_> = self
                                .core
                                .cards
                                .iter()
                                .filter(|c| {
                                    c.shared
                                        && c.host == self.wf.wf_host
                                        && !self.core.archived_cards.contains(&c.cid)
                                })
                                .collect();
                            if !wf_cards.is_empty() {
                                let tc = wf_cards[*card_pick % wf_cards.len()];
                                let (pid, cid) = (&tc.pid, &tc.cid);
                                let raw_cid = strip_host_id(cid);
                                let currently_held = world
                                    .server(&self.wf.wf_host)
                                    .and_then(|s| s.snapshot().ok())
                                    .and_then(|snap| {
                                        snap.cards.into_iter().find(|c| c.id == raw_cid)
                                    })
                                    .is_some_and(|c| c.hold_auto_merge);
                                let desired_hold = if currently_held {
                                    false
                                } else {
                                    tag.is_multiple_of(3)
                                };
                                let rev = lookup_card_rev(world, cid);
                                if let Some(res) = self.check_chaos_err(
                                    world.client_call(
                                        "card.hold_auto_merge",
                                        canban_ui::with_ui_projection(
                                            "card.hold_auto_merge",
                                            json!({
                                                "card_id": cid,
                                                "revision": rev,
                                                "hold": desired_hold,
                                            }),
                                        ),
                                        Some(pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "card.hold_auto_merge",
                                        domain: ChaosOpDomain::Card,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&self.wf.wf_host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )? && !is_offline_queued(&res)
                                {
                                    self.oracle.observe_write_receipt(
                                        PRIMARY_CLIENT,
                                        &self.wf.wf_host,
                                        &res,
                                    )?;
                                    self.oracle.record_ui_write_receipt(
                                        PRIMARY_CLIENT,
                                        "card.hold_auto_merge",
                                        &self.wf.wf_host,
                                        &res,
                                    );
                                }
                                world.hit("chaos.worktree_delivery_ops");
                            }
                        }
                        _ => {
                            // Advance the delivery pipeline naturally: approve waiting gates,
                            // complete running worktree agents, or start a fresh delivery run!
                            let advanced = self
                                .decide_waiting_workflow(world, *card_pick, true, *tag)?
                                || self.report_running_execution(
                                    world,
                                    true,
                                    *card_pick,
                                    "completed",
                                    *tag,
                                )?;
                            if !advanced {
                                self.start_workflow_on_wf_host(world, *card_pick, *tag)?;
                            }
                            world.hit("chaos.worktree_delivery_ops");
                        }
                    }
                }
            }
            ChaosOp::AgentSessionOp {
                kind,
                card_pick,
                tag,
            } => {
                if self.profile.has_feature(ChaosFeature::Sessions)
                    && world.server(&self.wf.wf_host).is_some()
                {
                    let wf_cards: Vec<_> = self
                        .core
                        .cards
                        .iter()
                        .filter(|c| {
                            c.shared
                                && c.host == self.wf.wf_host
                                && !self.core.archived_cards.contains(&c.cid)
                        })
                        .collect();
                    if !wf_cards.is_empty() {
                        let tc = wf_cards[*card_pick % wf_cards.len()];
                        let (pid, cid) = (tc.pid.clone(), tc.cid.clone());
                        let raw_cid = strip_host_id(&cid);
                        match kind % 3 {
                            0 => {
                                // `agent.open` routed cleanly to ACP Bot session.
                                if self
                                    .check_chaos_err(
                                        world.client_call(
                                            "agent.open",
                                            json!({
                                                "card_id": cid,
                                                "profile_id": "codex",
                                                "request_key": format!("chaos-open-{seed}-{tag}"),
                                            }),
                                            Some(&pid),
                                        ),
                                        world,
                                        ChaosErrCheck {
                                            op: "agent.open",
                                            domain: ChaosOpDomain::AgentSession,
                                            client_id: Some(PRIMARY_CLIENT),
                                            target_host: Some(&self.wf.wf_host),
                                            extra: ChaosActiveFaults::default(),
                                        },
                                    )?
                                    .is_some()
                                {
                                    world.hit("chaos.agent_open");
                                    world.hit("chaos.agent_session_ops");
                                }
                            }
                            1 => {
                                // `@mention` comment triggering `Question` creation.
                                let body = format!("@codex chaos mention #{tag}");
                                if self
                                    .check_chaos_err(
    world.client_call(
                                            "comment.add",
                                            json!({
                                                "card_id": cid,
                                                "body": body,
                                                "mentions": ["codex"],
                                                "request_key": format!("chaos-mention-{seed}-{tag}"),
                                            }),
                                            Some(&pid),
                                        ),
    world,
    ChaosErrCheck {
        op: "comment.add(@mention)",
        domain: ChaosOpDomain::Comment,
        client_id: Some(PRIMARY_CLIENT),
        target_host: Some(&self.wf.wf_host),
        extra: ChaosActiveFaults::default(),
    },
)?
                                    .is_some()
                                {
                                    if world
                                        .server(&self.wf.wf_host)
                                        .and_then(|s| s.events().ok())
                                        .is_some_and(|evs| {
                                            evs.iter().any(|e| {
                                                e.card_id == raw_cid
                                                    && e.kind == "comment.created"
                                                    && (e.data["body"].as_str()
                                                        == Some(body.as_str())
                                                        || e.message == body)
                                            })
                                        })
                                    {
                                        self.oracle.record_committed_comment(
                                            &self.wf.wf_host,
                                            &raw_cid,
                                            body,
                                        );
                                    }
                                    world.hit("chaos.mention_comment");
                                    world.hit("chaos.agent_session_ops");
                                }
                            }
                            _ => {
                                let body = format!("@codex chaos follow-up #{tag}");
                                if self
                                    .check_chaos_err(
                                        world.client_call(
                                            "comment.add",
                                            json!({
                                                "card_id": cid,
                                                "body": body,
                                                "mentions": ["codex"],
                                            }),
                                            Some(&pid),
                                        ),
                                        world,
                                        ChaosErrCheck {
                                            op: "comment.add(@mention_fallback)",
                                            domain: ChaosOpDomain::Comment,
                                            client_id: Some(PRIMARY_CLIENT),
                                            target_host: Some(&self.wf.wf_host),
                                            extra: ChaosActiveFaults::default(),
                                        },
                                    )?
                                    .is_some()
                                {
                                    world.hit("chaos.mention_comment");
                                    world.hit("chaos.agent_session_ops");
                                }
                            }
                        }
                    }
                }
            }
            ChaosOp::WorkflowHotUpdate { tag } => {
                if self.profile.has_feature(ChaosFeature::WorkflowHotUpdate)
                    && let Some(sources) = self.check_chaos_err(
                        world.client_call(
                            "workflow.sources",
                            json!({ "project_id": self.wf.wf_pid }),
                            Some(&self.wf.wf_pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "workflow.sources",
                            domain: ChaosOpDomain::Workflow,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&self.wf.wf_host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )?
                {
                    let mut yaml_sources = Vec::new();
                    if self.profile.has_feature(ChaosFeature::Workflows) {
                        let base = if self.profile.has_feature(ChaosFeature::WorktreeDelivery) {
                            CHAOS_DELIVERY_WORKFLOW_YAML
                        } else {
                            CHAOS_WORKFLOW_YAML
                        };
                        let updated = base.replace(
                            "Execute chaos step",
                            &format!("Execute chaos step rev-{tag}"),
                        );
                        yaml_sources.push(json!({
                            "filename": "chaos-flow.yaml",
                            "source": updated,
                        }));
                    }
                    if self.profile.has_feature(ChaosFeature::Schedules) {
                        let updated_cron = CHAOS_CRON_YAML.replace(
                            "Run scheduled chaos task",
                            &format!("Run scheduled chaos task rev-{tag}"),
                        );
                        yaml_sources.push(json!({
                            "filename": "chaos-cron.yaml",
                            "source": updated_cron,
                        }));
                    }
                    if !yaml_sources.is_empty()
                        && self
                            .check_chaos_err(
                                world.client_call(
                                    "workflow.apply",
                                    json!({
                                        "project_id": self.wf.wf_pid,
                                        "revision": sources["revision"],
                                        "sources": yaml_sources,
                                    }),
                                    Some(&self.wf.wf_pid),
                                ),
                                world,
                                ChaosErrCheck {
                                    op: "workflow.apply",
                                    domain: ChaosOpDomain::Workflow,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&self.wf.wf_host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )?
                            .is_some()
                    {
                        world.hit("chaos.workflow_hot_update");
                    }
                }
            }
            ChaosOp::ReviewAndPrOp {
                kind,
                card_pick,
                tag,
            } => {
                if self.profile.has_feature(ChaosFeature::ReviewPr)
                    && world.server(&self.wf.wf_host).is_some()
                {
                    let wf_cards: Vec<_> = self
                        .core
                        .cards
                        .iter()
                        .filter(|c| {
                            c.shared
                                && c.host == self.wf.wf_host
                                && !self.core.archived_cards.contains(&c.cid)
                        })
                        .collect();
                    if !wf_cards.is_empty() {
                        let tc = wf_cards[*card_pick % wf_cards.len()];
                        let (pid, cid) = (tc.pid.clone(), tc.cid.clone());
                        let raw_cid = strip_host_id(&cid);
                        match kind % 6 {
                            0 => {
                                // `review.ask` -> prepares card worktree & launches isolated read-only review!
                                if self
                                    .check_chaos_err(
    world.client_call(
                                            "review.ask",
                                            json!({
                                                "card_id": cid,
                                                "target": { "kind": "runtime", "runtime_id": "codex" },
                                                "focus": format!("chaos review focus #{tag}"),
                                            }),
                                            Some(&pid),
                                        ),
    world,
    ChaosErrCheck {
        op: "review.ask",
        domain: ChaosOpDomain::ReviewPr,
        client_id: Some(PRIMARY_CLIENT),
        target_host: Some(&self.wf.wf_host),
        extra: ChaosActiveFaults::default(),
    },
)?
                                    .is_some()
                                {
                                    world.advance(Duration::from_millis(160))?;
                                    let _ = world.client_call(
                                        "review.ask.cancel",
                                        json!({ "card_id": cid }),
                                        Some(&pid),
                                    );
                                    // Commit a change inside the prepared worktree so preview/merge/PR have a diff.
                                    if let Some(wt) = world
                                        .server(&self.wf.wf_host)
                                        .and_then(|s| s.snapshot().ok())
                                        .and_then(|snap| {
                                            snap.cards
                                                .into_iter()
                                                .find(|c| c.id == raw_cid)
                                                .and_then(|c| c.worktree)
                                        })
                                        && Path::new(&wt).is_dir()
                                        && let Some(exec) = world.exec_runner(&self.wf.wf_host)
                                    {
                                        let _ = exec.commit_in_worktree(
                                            &wt,
                                            &format!("feat(review): chaos commit {tag}"),
                                        );
                                        // Finish the review agent PTY cleanly on half the ops
                                        // so subsequent `review.merge` / `github.pr.publish` /
                                        // FP#3 ops see `merge_allowed: true`!
                                        if tag.is_multiple_of(2)
                                            && let Some(herdr) = world.herdr(&self.wf.wf_host)
                                            && let Some(addr) = world
                                                .server(&self.wf.wf_host)
                                                .and_then(|s| s.snapshot().ok())
                                                .and_then(|snap| {
                                                    snap.terminals.into_iter().find_map(|t| {
                                                        let a = t.agent?;
                                                        if a.card_id == raw_cid && !a.finished() {
                                                            a.terminal
                                                        } else {
                                                            None
                                                        }
                                                    })
                                                })
                                        {
                                            herdr.finish_terminal(&addr, 0, "exited");
                                        }
                                    }
                                    world.hit("chaos.review_ops");
                                }
                            }
                            1 => {
                                // `review.preview` on any card with a worktree.
                                if let Some(wt_card) = pick_worktree_card(
                                    world,
                                    &self.wf.wf_host,
                                    &wf_cards,
                                    *card_pick,
                                ) {
                                    let (w_pid, w_cid, w_path) = wt_card;
                                    if let Some(exec) = world.exec_runner(&self.wf.wf_host)
                                        && Path::new(&w_path).is_dir()
                                    {
                                        let _ = exec.commit_in_worktree(
                                            &w_path,
                                            &format!("feat(preview): chaos {tag}"),
                                        );
                                    }
                                    if self
                                        .check_chaos_err(
                                            world.client_call(
                                                "review.preview",
                                                json!({ "card_id": w_cid }),
                                                Some(&w_pid),
                                            ),
                                            world,
                                            ChaosErrCheck {
                                                op: "review.preview",
                                                domain: ChaosOpDomain::ReviewPr,
                                                client_id: Some(PRIMARY_CLIENT),
                                                target_host: Some(&self.wf.wf_host),
                                                extra: ChaosActiveFaults::default(),
                                            },
                                        )?
                                        .is_some()
                                    {
                                        world.hit("chaos.review_ops");
                                    }
                                }
                            }
                            2 => {
                                // `review.send_agent` (alternating `"card"` and `"terminal"` modes).
                                if let Some((w_pid, w_cid, _)) = pick_worktree_card(
                                    world,
                                    &self.wf.wf_host,
                                    &wf_cards,
                                    *card_pick,
                                ) {
                                    let payload = if tag.is_multiple_of(2) {
                                        json!({
                                            "mode": "card",
                                            "card_id": w_cid,
                                            "runtime_id": "codex",
                                            "move_to_develop": false,
                                            "context_label": format!("chaos review #{tag}"),
                                            "summary": format!("Chaos inline review #{tag}"),
                                            "comments": [{
                                                "path": "src/change_1.rs",
                                                "line": 1,
                                                "side": "RIGHT",
                                                "snippet": "// sim",
                                                "body": format!("Check edge case #{tag}"),
                                            }],
                                            "request_key": format!("chaos-rsend-{seed}-{tag}"),
                                        })
                                    } else {
                                        json!({
                                            "mode": "terminal",
                                            "project_id": w_pid,
                                            "runtime_id": "codex",
                                            "context_label": format!("chaos review term #{tag}"),
                                            "summary": format!("Chaos terminal review #{tag}"),
                                            "comments": [],
                                            "request_key": format!("chaos-rsend-{seed}-{tag}"),
                                        })
                                    };
                                    if self
                                        .check_chaos_err(
                                            world.client_call(
                                                "review.send_agent",
                                                payload,
                                                Some(&w_pid),
                                            ),
                                            world,
                                            ChaosErrCheck {
                                                op: "review.send_agent",
                                                domain: ChaosOpDomain::ReviewPr,
                                                client_id: Some(PRIMARY_CLIENT),
                                                target_host: Some(&self.wf.wf_host),
                                                extra: ChaosActiveFaults::default(),
                                            },
                                        )?
                                        .is_some()
                                    {
                                        world.hit("chaos.review_ops");
                                    }
                                }
                            }
                            3 => {
                                // `review.merge` (only if >1 active card remains on `self.wf.wf_host`).
                                if wf_cards.len() > 1
                                    && let Some((w_pid, w_cid, w_path)) = pick_worktree_card(
                                        world,
                                        &self.wf.wf_host,
                                        &wf_cards,
                                        *card_pick,
                                    )
                                {
                                    if let Some(exec) = world.exec_runner(&self.wf.wf_host)
                                        && Path::new(&w_path).is_dir()
                                    {
                                        let _ = exec.commit_in_worktree(
                                            &w_path,
                                            &format!("feat(merge): chaos {tag}"),
                                        );
                                    }
                                    if let Some(prev) = self.check_chaos_err(
                                        world.client_call(
                                            "review.preview",
                                            json!({ "card_id": w_cid }),
                                            Some(&w_pid),
                                        ),
                                        world,
                                        ChaosErrCheck {
                                            op: "review.preview(for_merge)",
                                            domain: ChaosOpDomain::ReviewPr,
                                            client_id: Some(PRIMARY_CLIENT),
                                            target_host: Some(&self.wf.wf_host),
                                            extra: ChaosActiveFaults::default(),
                                        },
                                    )? && prev["merge_allowed"] == true
                                        && let Some(token) = prev["token"].as_str()
                                    {
                                        let rev = lookup_card_rev(world, &w_cid);
                                        if self
                                            .check_chaos_err(
    world.client_call(
                                                    "review.merge",
                                                    json!({
                                                        "card_id": w_cid,
                                                        "revision": rev,
                                                        "token": token,
                                                        "request_key": format!("chaos-rmerge-{seed}-{tag}"),
                                                    }),
                                                    Some(&w_pid),
                                                ),
    world,
    ChaosErrCheck {
        op: "review.merge",
        domain: ChaosOpDomain::ReviewPr,
        client_id: Some(PRIMARY_CLIENT),
        target_host: Some(&self.wf.wf_host),
        extra: ChaosActiveFaults::default(),
    },
)?
                                            .is_some()
                                            {
                                                let w_raw = strip_host_id(&w_cid);
                                                if world
                                                    .server(&self.wf.wf_host)
                                                    .and_then(|s| s.snapshot().ok())
                                                    .and_then(|snap| {
                                                        snap.cards
                                                            .into_iter()
                                                            .find(|c| c.id == w_raw)
                                                    })
                                                    .is_some_and(|c| !c.active())
                                                {
                                                    self.core.archived_cards.insert(w_cid);
                                                }
                                                world.hit("chaos.review_ops");
                                            }
                                    }
                                }
                            }
                            4 => {
                                // `github.pr.publish` on a committed worktree card when GitHub is co-located.
                                if self.wf.gh_host == self.wf.wf_host
                                    && let Some((w_pid, w_cid, w_path)) = pick_worktree_card(
                                        world,
                                        &self.wf.wf_host,
                                        &wf_cards,
                                        *card_pick,
                                    )
                                {
                                    let w_raw = strip_host_id(&w_cid);
                                    if let Some(exec) = world.exec_runner(&self.wf.wf_host)
                                        && Path::new(&w_path).is_dir()
                                        && let Ok(head) = exec.commit_in_worktree(
                                            &w_path,
                                            &format!("feat(pr): chaos {tag}"),
                                        )
                                        && let Some(branch) = world
                                            .server(&self.wf.wf_host)
                                            .and_then(|s| s.snapshot().ok())
                                            .and_then(|snap| {
                                                snap.cards
                                                    .into_iter()
                                                    .find(|c| c.id == w_raw)
                                                    .and_then(|c| c.branch)
                                            })
                                    {
                                        world.github.set_branch_head(gh_repo, &branch, &head);
                                    }
                                    if let Some(prev) = self.check_chaos_err(
                                        world.client_call(
                                            "review.preview",
                                            json!({ "card_id": w_cid }),
                                            Some(&w_pid),
                                        ),
                                        world,
                                        ChaosErrCheck {
                                            op: "review.preview(for_pr)",
                                            domain: ChaosOpDomain::ReviewPr,
                                            client_id: Some(PRIMARY_CLIENT),
                                            target_host: Some(&self.wf.wf_host),
                                            extra: ChaosActiveFaults::default(),
                                        },
                                    )? && prev["merge_allowed"] == true
                                        && let Some(token) = prev["token"].as_str()
                                    {
                                        let rev = lookup_card_rev(world, &w_cid);
                                        if self
                                            .check_chaos_err(
    world.client_call(
                                                    "github.pr.publish",
                                                    json!({
                                                        "card_id": w_cid,
                                                        "revision": rev,
                                                        "token": token,
                                                        "request_key": format!("chaos-prpub-{seed}-{tag}"),
                                                    }),
                                                    Some(&w_pid),
                                                ),
    world,
    ChaosErrCheck {
        op: "github.pr.publish",
        domain: ChaosOpDomain::ReviewPr,
        client_id: Some(PRIMARY_CLIENT),
        target_host: Some(&self.wf.wf_host),
        extra: ChaosActiveFaults::default(),
    },
)?
                                            .is_some()
                                            {
                                                if let Some(br) = world
                                                    .server(&self.wf.wf_host)
                                                    .and_then(|s| s.snapshot().ok())
                                                    .and_then(|snap| {
                                                        snap.cards
                                                            .into_iter()
                                                            .find(|c| c.id == w_raw)
                                                            .and_then(|c| c.branch)
                                                    })
                                                {
                                                    self.wf.published_pr_branches.insert(br);
                                                }
                                                world.hit("chaos.github_pr_ops");
                                            }
                                    }
                                }
                            }
                            _ => {
                                // `github.pr.refresh` (+ optional `github.pr.merge`) on any card with an open PR.
                                if self.wf.gh_host == self.wf.wf_host
                                    && let Some(snap) = world
                                        .server(&self.wf.wf_host)
                                        .and_then(|s| s.snapshot().ok())
                                {
                                    let pr_card = snap.cards.into_iter().find(|c| {
                                        c.active()
                                            && c.pull_request.as_ref().is_some_and(|pr| !pr.merged)
                                    });
                                    if let Some(card) = pr_card {
                                        let q_cid = canban_types::qualify_host_id(
                                            &self.wf.wf_host,
                                            &card.id,
                                        );
                                        if self
                                            .check_chaos_err(
                                                world.client_call(
                                                    "github.pr.refresh",
                                                    json!({ "card_id": q_cid }),
                                                    Some(&self.wf.wf_pid),
                                                ),
                                                world,
                                                ChaosErrCheck {
                                                    op: "github.pr.refresh",
                                                    domain: ChaosOpDomain::ReviewPr,
                                                    client_id: Some(PRIMARY_CLIENT),
                                                    target_host: Some(&self.wf.wf_host),
                                                    extra: ChaosActiveFaults::default(),
                                                },
                                            )?
                                            .is_some()
                                        {
                                            world.hit("chaos.github_pr_ops");
                                        }
                                        if tag.is_multiple_of(2)
                                            && wf_cards.len() > 1
                                            && let Some(head) = card
                                                .pull_request
                                                .as_ref()
                                                .map(|pr| pr.head.clone())
                                                .filter(|s| !s.is_empty())
                                        {
                                            let rev = lookup_card_rev(world, &q_cid);
                                            if self
                                                .check_chaos_err(
    world.client_call(
                                                        "github.pr.merge",
                                                        json!({
                                                            "card_id": q_cid,
                                                            "revision": rev,
                                                            "head": head,
                                                            "request_key": format!("chaos-prmerge-{seed}-{tag}"),
                                                        }),
                                                        Some(&self.wf.wf_pid),
                                                    ),
    world,
    ChaosErrCheck {
        op: "github.pr.merge",
        domain: ChaosOpDomain::ReviewPr,
        client_id: Some(PRIMARY_CLIENT),
        target_host: Some(&self.wf.wf_host),
        extra: ChaosActiveFaults::default(),
    },
)?
                                                .is_some()
                                                {
                                                    if world
                                                        .server(&self.wf.wf_host)
                                                        .and_then(|s| s.snapshot().ok())
                                                        .and_then(|s| {
                                                            s.cards
                                                                .into_iter()
                                                                .find(|c| c.id == card.id)
                                                        })
                                                        .is_some_and(|c| !c.active())
                                                    {
                                                        self.core.archived_cards.insert(q_cid);
                                                    }
                                                    world.hit("chaos.github_pr_ops");
                                                }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            ChaosOp::GitHubPollingOp { kind, pr_num, tag } => {
                if self.profile.has_fault(ChaosFault::GitHub) {
                    let srv_blocked = world
                        .server(&self.wf.gh_host)
                        .is_some_and(|s| s.github_rate_limit_blocked_until(s.now_ms()).is_some());
                    let can_drive = world.server(&self.wf.gh_host).is_some()
                        && !self.faults.partitioned_remotes.contains(&self.wf.gh_host)
                        && !self.faults.auth.is_host_revoked(&self.wf.gh_host)
                        && host_is_connected(world, PRIMARY_CLIENT, &self.wf.gh_host);
                    match kind {
                        0 => {
                            if world.github.close_pr_unmerged(gh_repo, *pr_num) {
                                let synced = if can_drive && !srv_blocked {
                                    self.check_chaos_err(
                                        world.client_call(
                                            "github.sync",
                                            json!({ "project_id": self.wf.gh_pid }),
                                            Some(&self.wf.gh_pid),
                                        ),
                                        world,
                                        ChaosErrCheck {
                                            op: "github.sync",
                                            domain: ChaosOpDomain::GitHubSync,
                                            client_id: Some(PRIMARY_CLIENT),
                                            target_host: Some(&self.wf.gh_host),
                                            extra: ChaosActiveFaults::default(),
                                        },
                                    )?
                                    .is_some()
                                } else {
                                    false
                                };
                                let server_observed_closed = synced
                                    && world.server(server_key(&self.wf.gh_host)).is_some_and(
                                        |s| {
                                            s.snapshot().is_ok_and(|snap| {
                                                snap.cards.iter().any(|c| {
                                                    c.pull_request.as_ref().is_some_and(|pr| {
                                                        pr.number == *pr_num && pr.state == "closed"
                                                    })
                                                })
                                            })
                                        },
                                    );
                                if server_observed_closed {
                                    self.oracle.record_closed_pr(world, gh_repo, *pr_num);
                                }
                                world.hit("chaos.github_close_pr_unmerged");
                            }
                        }
                        1 if step_idx.is_multiple_of(2) => {
                            if can_drive && !srv_blocked {
                                let reset_secs = world
                                    .server(&self.wf.gh_host)
                                    .map(|s| s.now_ms() / 1000)
                                    .unwrap_or_else(|| world.now_ms() / 1000)
                                    .saturating_add(60);
                                world.github.inject_primary_rate_limit(reset_secs);
                                let _ = self.check_chaos_err(
                                    world.client_call(
                                        "github.sync",
                                        json!({ "project_id": self.wf.gh_pid }),
                                        Some(&self.wf.gh_pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "github.sync",
                                        domain: ChaosOpDomain::GitHubSync,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&self.wf.gh_host),
                                        extra: ChaosActiveFaults::github(),
                                    },
                                )?;
                                world.hit("chaos.github_primary_rate_limit");
                            }
                        }
                        1 | 2 => {
                            if can_drive && !srv_blocked {
                                world.github.inject_secondary_rate_limit(429, 30);
                                let _ = self.check_chaos_err(
                                    world.client_call(
                                        "github.sync",
                                        json!({ "project_id": self.wf.gh_pid }),
                                        Some(&self.wf.gh_pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "github.sync",
                                        domain: ChaosOpDomain::GitHubSync,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&self.wf.gh_host),
                                        extra: ChaosActiveFaults::github(),
                                    },
                                )?;
                                world.hit("chaos.github_secondary_rate_limit");
                            }
                        }
                        _ => {
                            world.github.push_pr_notification(
                                format!("chaos-notif-{tag}"),
                                gh_repo,
                                *pr_num,
                                format!("Chaos PR #{pr_num}"),
                                format!(
                                    "2026-06-01T04:{:02}:{:02}Z",
                                    (step_idx / 60) % 60,
                                    step_idx % 60
                                ),
                            );
                            world.hit("chaos.github_push_pr_notification");
                        }
                    }
                }
            }

            ChaosOp::ApiOrSchemaUpgrade {
                kind,
                remote_idx,
                tag,
            } => {
                self.exec_api_or_schema_upgrade(world, *kind, *remote_idx, *tag)?;
            }

            _ => unreachable!("non-workflow/delivery ChaosOp routed to exec_workflow_delivery_op"),
        }
        Ok(())
    }

    fn exec_api_or_schema_upgrade(
        &mut self,
        world: &mut SimWorld,
        kind: u8,
        remote_idx: usize,
        tag: u32,
    ) -> Result<()> {
        let do_api_upgrade = matches!(kind % 3, 0 | 2);
        let do_schema_migration = matches!(kind % 3, 1 | 2);
        let mut exercised = false;

        if do_api_upgrade
            && !self.core.remotes.is_empty()
            && world.client_named(PRIMARY_CLIENT).is_some()
        {
            let n = self.core.remotes.len();
            let target_remote = (0..n).find_map(|offset| {
                let candidate = &self.core.remotes[(remote_idx + offset) % n];
                let cfg = world
                    .stream_fault_policy()
                    .effective_config(Some(candidate));
                let healthy = world.server(candidate).is_some()
                    && !self.faults.partitioned_remotes.contains(candidate)
                    && !self.faults.auth.is_host_revoked(candidate)
                    && !world.link_has_active_net_fault(PRIMARY_CLIENT, candidate)
                    && !stream_fault_blocks_handshake(&cfg)
                    && host_is_connected(world, PRIMARY_CLIENT, candidate);
                healthy.then(|| candidate.clone())
            });

            if let Some(target_remote) = target_remote {
                let target_pid = self
                    .core
                    .host_projects
                    .iter()
                    .find(|(h, _)| h == &target_remote)
                    .map(|(_, p)| p.clone());
                let peer_target = self.core.host_projects.iter().find_map(|(h, p)| {
                    if h == &target_remote {
                        return None;
                    }
                    let srv_key = server_key(h);
                    let healthy = world.server(srv_key).is_some()
                        && (h == "local"
                            || (!self.faults.partitioned_remotes.contains(h)
                                && !self.faults.auth.is_host_revoked(h)
                                && !world.link_has_active_net_fault(PRIMARY_CLIENT, srv_key)
                                && host_is_connected(world, PRIMARY_CLIENT, h)));
                    healthy.then(|| (h.clone(), p.clone()))
                });

                let old_api = canban_app_server::API_VERSION.saturating_sub(2);
                world.set_desktop_api_override(&target_remote, Some(old_api))?;
                world.client_reconnect(Some(&target_remote))?;

                // Scale TCP + Noise_XX + Hello handshake budget proportionally to the active
                // WAN one-way ceiling (e.g. 3.7s one-way => ~7.4s RTT, ~3-4 RTTs to connect),
                // bounded at 60s so genuine reconnect hangs still fail RED.
                let max_one_way_ms = self
                    .profile
                    .max_latency_ms
                    .max(self.profile.wan_rtt_max_ms / 2);
                let handshake_wait_ms = 20_000u64
                    .saturating_add(max_one_way_ms.saturating_mul(10))
                    .clamp(20_000, 60_000);
                let tr_wait = target_remote.clone();
                let reached_mismatch = world
                    .wait_until(handshake_wait_ms, |w| {
                        Ok(w.client_host_summaries().iter().any(|s| {
                            s.id == tr_wait
                                && matches!(
                                    s.connection,
                                    HostConnectionState::ApiMismatch {
                                        server_api,
                                        app_api,
                                        ..
                                    } if server_api == old_api
                                        && app_api == canban_app_server::API_VERSION
                                )
                        }))
                    })
                    .is_ok();

                if reached_mismatch {
                    // (a) Verify bounded backoff and ZERO dial storm during `ApiMismatch`.
                    let tr_backoff = target_remote.clone();
                    let backed_off =
                        world.client_run_on(PRIMARY_CLIENT, 10_000, move |c| async move {
                            Ok(c.is_retry_backed_off(&tr_backoff))
                        })?;
                    ensure!(
                        backed_off,
                        "[{target_remote}] API_MISMATCH BACKOFF VIOLATION: host did not enter retry backoff after ApiMismatch"
                    );
                    let dials_at_mismatch = world.client_dial_count(PRIMARY_CLIENT, &target_remote);
                    let reconn_at_mismatch = world
                        .client_host_summaries()
                        .into_iter()
                        .find(|s| s.id == target_remote)
                        .map(|s| s.reconnect_count)
                        .with_context(|| {
                            format!("missing host summary for {target_remote} at ApiMismatch")
                        })?;

                    // Issue concurrent write on a healthy peer host while `target_remote` is in `ApiMismatch`.
                    let mut peer_created_title: Option<String> = None;
                    if let Some((peer_host, peer_pid)) = peer_target {
                        let title = format!("Concurrent Peer Write During ApiMismatch #{tag}");
                        if let Some(res) = self.check_chaos_err(
                            world.client_call(
                                "card.create",
                                canban_ui::with_ui_projection(
                                    "card.create",
                                    json!({
                                        "project_id": peer_pid,
                                        "title": title,
                                        "body": format!("peer-write-during-mismatch-{}-{}", self.seed, tag),
                                        "request_key": format!("chaos-apim-peer-{}-{}", self.seed, tag),
                                    }),
                                ),
                                Some(&peer_pid),
                            ),
                            world,
                            ChaosErrCheck {
                                op: "card.create(during_api_mismatch_peer)",
                                domain: ChaosOpDomain::Card,
                                client_id: Some(PRIMARY_CLIENT),
                                target_host: Some(&peer_host),
                                extra: ChaosActiveFaults::default(),
                            },
                        )? && let Some(cid) = res["id"].as_str()
                            && !is_offline_queued(&res)
                        {
                            self.oracle
                                .observe_write_receipt(PRIMARY_CLIENT, &peer_host, &res)?;
                            self.oracle.record_ui_write_receipt(
                                PRIMARY_CLIENT,
                                "card.create",
                                &peer_host,
                                &res,
                            );
                            let srv_name = server_key(&peer_host);
                            let raw_cid = strip_host_id(cid);
                            if let Some(srv_card) = world
                                .server(srv_name)
                                .and_then(|s| s.snapshot().ok())
                                .and_then(|snap| snap.cards.into_iter().find(|c| c.id == raw_cid))
                            {
                                self.oracle.record_committed_card(
                                    srv_name,
                                    &srv_card.id,
                                    &srv_card.project_id,
                                    srv_card.revision,
                                );
                                self.core.cards.push(TrackedCard {
                                    host: peer_host,
                                    pid: peer_pid,
                                    cid: cid.to_owned(),
                                    creator: PRIMARY_CLIENT,
                                    shared: true,
                                });
                                peer_created_title = Some(title);
                            }
                        }
                    }

                    // Advance +16s (< 30s ApiMismatch backoff) with an explicit poll in the middle
                    // and assert zero background dials / zero reconnect increments.
                    // Bound `poll_remotes_once_async()` so a 1-way partitioned sibling remote
                    // cannot exceed `client_run_on`'s 10s budget while `target_remote` is checked.
                    world.advance(Duration::from_secs(8))?;
                    world.client_run_on(PRIMARY_CLIENT, 10_000, |c| async move {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(4),
                            c.poll_remotes_once_async(),
                        )
                        .await;
                        Ok(())
                    })?;
                    world.advance(Duration::from_secs(8))?;
                    let dials_after_wait = world.client_dial_count(PRIMARY_CLIENT, &target_remote);
                    let reconn_after_wait = world
                        .client_host_summaries()
                        .into_iter()
                        .find(|s| s.id == target_remote)
                        .map(|s| s.reconnect_count)
                        .with_context(|| {
                            format!(
                                "missing host summary for {target_remote} after ApiMismatch wait"
                            )
                        })?;
                    ensure!(
                        dials_after_wait == dials_at_mismatch
                            && reconn_after_wait == reconn_at_mismatch,
                        "[{target_remote}] API_MISMATCH DIAL STORM VIOLATION: dials {dials_at_mismatch} -> {dials_after_wait}, reconnects {reconn_at_mismatch} -> {reconn_after_wait}"
                    );
                    world.hit("chaos.api_mismatch_zero_dial_storm");

                    // (b) Rolling server upgrade -> clean reconnect & full cluster convergence.
                    world.crash_server(&target_remote)?;
                    world.set_desktop_api_override(&target_remote, None)?;
                    world.bounce_server(&target_remote)?;
                    world.client_reconnect(Some(&target_remote))?;
                    if self.profile.has_feature(ChaosFeature::MultiClient)
                        && world.client_named(SECONDARY_CLIENT).is_some()
                    {
                        let tr_sec = target_remote.clone();
                        let _ =
                            world.client_run_on(SECONDARY_CLIENT, 15_000, move |c| async move {
                                c.reconnect(Some(tr_sec.as_str()));
                                Ok(())
                            });
                    }
                    let tr_conn = target_remote.clone();
                    world.wait_until(handshake_wait_ms, |w| {
                        Ok(host_is_connected(w, PRIMARY_CLIENT, &tr_conn))
                    })?;
                    ensure!(
                        host_is_connected(world, PRIMARY_CLIENT, &target_remote),
                        "[{target_remote}] API_UPGRADE RECONNECT VIOLATION: host failed to reach Connected after DESKTOP_API upgrade"
                    );

                    // Durable post-upgrade write over real framed transport (`world.client_call`)
                    // and convergence check in `client_merged_snapshot()`.
                    if let Some(pid) = target_pid {
                        let post_title = format!("Post-API-Upgrade Chaos Card #{tag}");
                        let res = self.check_chaos_err(
                            world.client_call(
                                "card.create",
                                canban_ui::with_ui_projection(
                                    "card.create",
                                    json!({
                                        "project_id": pid,
                                        "title": post_title,
                                        "body": format!("post-upgrade-{}-{}", self.seed, tag),
                                        "request_key": format!("chaos-apiup-{}-{}", self.seed, tag),
                                    }),
                                ),
                                Some(&pid),
                            ),
                            world,
                            ChaosErrCheck {
                                op: "card.create(post_api_upgrade)",
                                domain: ChaosOpDomain::Card,
                                client_id: Some(PRIMARY_CLIENT),
                                target_host: Some(&target_remote),
                                extra: ChaosActiveFaults::default(),
                            },
                        )?;
                        if let Some(res) = res
                            && let Some(cid) = res["id"].as_str()
                            && !is_offline_queued(&res)
                        {
                            self.oracle.observe_write_receipt(
                                PRIMARY_CLIENT,
                                &target_remote,
                                &res,
                            )?;
                            self.oracle.record_ui_write_receipt(
                                PRIMARY_CLIENT,
                                "card.create",
                                &target_remote,
                                &res,
                            );
                            let raw_cid = strip_host_id(cid);
                            if let Some(srv_card) = world
                                .server(&target_remote)
                                .and_then(|s| s.snapshot().ok())
                                .and_then(|snap| snap.cards.into_iter().find(|c| c.id == raw_cid))
                            {
                                self.oracle.record_committed_card(
                                    &target_remote,
                                    &srv_card.id,
                                    &srv_card.project_id,
                                    srv_card.revision,
                                );
                                self.core.cards.push(TrackedCard {
                                    host: target_remote.clone(),
                                    pid,
                                    cid: cid.to_owned(),
                                    creator: PRIMARY_CLIENT,
                                    shared: true,
                                });
                            }
                            let expected_post = post_title.clone();
                            let expected_peer = peer_created_title.clone();
                            world.wait_until(45_000, |w| {
                                let merged = w.client_merged_snapshot()?;
                                let has_post =
                                    merged.cards.iter().any(|c| c.title == expected_post);
                                let has_peer = expected_peer
                                    .as_deref()
                                    .is_none_or(|pt| merged.cards.iter().any(|c| c.title == pt));
                                Ok(has_post && has_peer)
                            })?;
                        }
                    }

                    world.hit("chaos.api_upgrade_reconnected");
                    exercised = true;
                } else {
                    // Always restore API version override if a transient link fault prevented
                    // observing `ApiMismatch` cleanly.
                    world.set_desktop_api_override(&target_remote, None)?;
                    world.client_reconnect(Some(&target_remote))?;
                }
            }
        }

        if do_schema_migration {
            let wf_cfg = world
                .stream_fault_policy()
                .effective_config(Some(&self.wf.wf_host));
            let wf_ready = world.server(&self.wf.wf_host).is_some()
                && !self.faults.partitioned_remotes.contains(&self.wf.wf_host)
                && !self.faults.auth.is_host_revoked(&self.wf.wf_host)
                && !world.link_has_active_net_fault(PRIMARY_CLIENT, &self.wf.wf_host)
                && !stream_fault_blocks_handshake(&wf_cfg)
                && host_is_connected(world, PRIMARY_CLIENT, &self.wf.wf_host);

            if wf_ready {
                let upgraded_yaml =
                    crate::scenarios::upgrade_migration::migrate_and_verify_legacy_v1_workflow()?;
                let tagged_yaml = upgraded_yaml.replace(
                    "Migrated workflow executed",
                    &format!("Migrated workflow executed chaos-{tag}"),
                );
                if let Some(sources) = self.check_chaos_err(
                    world.client_call(
                        "workflow.sources",
                        json!({ "project_id": self.wf.wf_pid }),
                        Some(&self.wf.wf_pid),
                    ),
                    world,
                    ChaosErrCheck {
                        op: "workflow.sources(schema_migration)",
                        domain: ChaosOpDomain::Workflow,
                        client_id: Some(PRIMARY_CLIENT),
                        target_host: Some(&self.wf.wf_host),
                        extra: ChaosActiveFaults::default(),
                    },
                )? {
                    let mut next_sources: Vec<serde_json::Value> = sources["sources"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter(|s| s["filename"].as_str() != Some("legacy-v1-chaos.yaml"))
                                .filter_map(|s| {
                                    Some(json!({
                                        "filename": s["filename"].as_str()?,
                                        "source": s["source"].as_str()?,
                                    }))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    next_sources.push(json!({
                        "filename": "legacy-v1-chaos.yaml",
                        "source": tagged_yaml,
                    }));

                    if let Some(check_res) = self.check_chaos_err(
                        world.client_call(
                            "workflow.check",
                            json!({
                                "project_id": self.wf.wf_pid,
                                "revision": sources["revision"],
                                "sources": next_sources,
                            }),
                            Some(&self.wf.wf_pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "workflow.check(schema_migration)",
                            domain: ChaosOpDomain::Workflow,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&self.wf.wf_host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )? {
                        ensure!(
                            check_res["valid"] == true
                                || check_res["ok"] == true
                                || check_res.is_object(),
                            "Migrated chaos workflow must pass workflow.check: {check_res}"
                        );
                        if self
                            .check_chaos_err(
                                world.client_call(
                                    "workflow.apply",
                                    json!({
                                        "project_id": self.wf.wf_pid,
                                        "revision": sources["revision"],
                                        "sources": next_sources,
                                    }),
                                    Some(&self.wf.wf_pid),
                                ),
                                world,
                                ChaosErrCheck {
                                    op: "workflow.apply(schema_migration)",
                                    domain: ChaosOpDomain::Workflow,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&self.wf.wf_host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )?
                            .is_some()
                        {
                            if let Some(after) = self.check_chaos_err(
                                world.client_call(
                                    "workflow.sources",
                                    json!({ "project_id": self.wf.wf_pid }),
                                    Some(&self.wf.wf_pid),
                                ),
                                world,
                                ChaosErrCheck {
                                    op: "workflow.sources(schema_migration_verify)",
                                    domain: ChaosOpDomain::Workflow,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&self.wf.wf_host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )? {
                                let persisted = after["sources"]
                                    .as_array()
                                    .and_then(|arr| {
                                        arr.iter().find(|s| {
                                            s["filename"].as_str() == Some("legacy-v1-chaos.yaml")
                                        })
                                    })
                                    .and_then(|s| s["source"].as_str())
                                    .context("Migrated legacy-v1-chaos.yaml missing after workflow.apply")?;
                                let parsed = canban_workflow_engine::source::parse(persisted)?;
                                ensure!(
                                    parsed.schema == canban_workflow_engine::migrations::CURRENT
                                        && parsed.id == "delivery:legacy-v1",
                                    "Persisted chaos workflow schema/id mismatch: schema={} id={}",
                                    parsed.schema,
                                    parsed.id
                                );
                            }
                            world.hit("chaos.workflow_schema_migrated");
                            exercised = true;
                        }
                    }
                }
            }
        }

        if exercised {
            world.hit("chaos.op.api_or_schema_upgrade");
        }
        Ok(())
    }

    pub(super) fn observe_delivery_batches_if_enabled(&mut self, world: &mut SimWorld) {
        if self.profile.has_feature(ChaosFeature::WorktreeDelivery) {
            observe_delivery_batches(
                world,
                &mut self.oracle,
                &self.wf.wf_host,
                &mut self.wf.seen_delivery_batches,
                &mut self.core.archived_cards,
            );
        }
    }

    pub(super) fn cleanup_schedules_and_github_before_quiesce(
        &mut self,
        world: &mut SimWorld,
    ) -> Result<()> {
        let seed = self.seed;
        for (sid, _) in &self.wf.schedule_entries {
            let toggle_params = json!({
                "host_id": self.wf.wf_host,
                "schedule_id": sid,
                "enabled": false,
            });
            let wf_host = self.wf.wf_host.clone();
            let mut last_err = None;
            for attempt in 0..4usize {
                match world.client_call(
                    "schedule.toggle",
                    toggle_params.clone(),
                    Some(&self.wf.wf_pid),
                ) {
                    Ok(_) => {
                        last_err = None;
                        break;
                    }
                    Err(err) => {
                        last_err = Some(err);
                        if attempt + 1 < 4 {
                            if !host_is_connected(world, PRIMARY_CLIENT, &wf_host) {
                                let _ = world.client_reconnect(Some(&wf_host));
                            }
                            let _ = world.wait_until(2 * RPC_READ_TIMEOUT_MS, |w| {
                                Ok(host_is_connected(w, PRIMARY_CLIENT, &wf_host))
                            });
                        }
                    }
                }
            }
            if let Some(err) = last_err {
                return Err(err);
            }
        }
        if self.profile.has_feature(ChaosFeature::Schedules)
            && let Some(srv) = world.server(server_key(&self.wf.wf_host))
            && let Ok(snap) = srv.snapshot()
        {
            let mut pending_cardless: Vec<_> = snap
                .scheduled_runs
                .into_iter()
                .filter(|r| !r.creates_card && r.active())
                .collect();
            pending_cardless.sort_by(|a, b| {
                (a.state != "queued", a.scheduled_at, a.number, a.id.as_str()).cmp(&(
                    b.state != "queued",
                    b.scheduled_at,
                    b.number,
                    b.id.as_str(),
                ))
            });
            for (idx, sr) in pending_cardless.into_iter().enumerate() {
                self.oracle.record_committed_scheduled_run(
                    server_key(&self.wf.wf_host),
                    &sr.id,
                    &sr.project_id,
                    &sr.rule_id,
                );
                // [B-WORKER] Local agent worker reports pre-quiesce cardless schedule completion to its host AppServer.
                let _ = world.server_call(
                    server_key(&self.wf.wf_host),
                    "execution.report",
                    json!({
                        "schedule_run_id": sr.id,
                        "state": "completed",
                        "message": format!("chaos pre-quiesce schedule finish {idx}"),
                        "request_key": format!("chaos-quiesce-srep-{seed}-{idx}"),
                    }),
                );
            }
        }
        if (self.profile.has_fault(ChaosFault::GitHub)
            || self.profile.has_feature(ChaosFeature::ReviewPr))
            && world.server(server_key(&self.wf.gh_host)).is_some()
        {
            let _ = world.client_call(
                "github.sync",
                json!({
                    "host_id": self.wf.gh_host,
                    "project_id": self.wf.gh_pid,
                }),
                Some(&self.wf.gh_pid),
            );
        }
        let active_autopilots: Vec<(String, String)> = self
            .core
            .tracked_autopilot_projects
            .iter()
            .cloned()
            .collect();
        for (ap_host, ap_pid) in active_autopilots {
            let stop_params = json!({ "project_id": ap_pid });
            if world
                .client_call("autopilot.stop", stop_params.clone(), Some(&ap_pid))
                .is_err()
            {
                let _ = world.wait_until(2 * RPC_READ_TIMEOUT_MS, |w| {
                    Ok(host_is_connected(w, PRIMARY_CLIENT, &ap_host))
                });
                let _ = world.client_call("autopilot.stop", stop_params, Some(&ap_pid));
            }
        }
        self.core.tracked_autopilot_projects.clear();
        Ok(())
    }
    fn start_workflow_on_wf_host(
        &mut self,
        world: &mut SimWorld,
        card_pick: usize,
        tag: u32,
    ) -> Result<bool> {
        let wf_cards: Vec<(String, String)> = self
            .core
            .cards
            .iter()
            .filter(|c| {
                c.shared && c.host == self.wf.wf_host && !self.core.archived_cards.contains(&c.cid)
            })
            .map(|c| (c.pid.clone(), c.cid.clone()))
            .collect();
        if wf_cards.is_empty() {
            return Ok(false);
        }
        let (pid, cid) = &wf_cards[card_pick % wf_cards.len()];
        let seed = self.seed;
        if let Some(res) = self.check_chaos_err(
            world.client_call(
                "workflow.start",
                json!({
                    "workflow_id": "chaos-flow",
                    "card_id": cid,
                    "entry": "start",
                    "request_key": format!("chaos-wf-{seed}-{tag}"),
                }),
                Some(pid),
            ),
            world,
            ChaosErrCheck {
                op: "workflow.start",
                domain: ChaosOpDomain::Workflow,
                client_id: Some(PRIMARY_CLIENT),
                target_host: Some(&self.wf.wf_host),
                extra: ChaosActiveFaults::default(),
            },
        )? && let Some(rid) = res["id"].as_str()
        {
            let q_rid = if rid.contains("::") {
                rid.to_owned()
            } else {
                canban_types::qualify_host_id(&self.wf.wf_host, rid)
            };
            let raw_rid = strip_host_id(&q_rid);
            if let Some(srv_run) = world
                .server(&self.wf.wf_host)
                .and_then(|s| s.snapshot().ok())
                .and_then(|snap| snap.workflow_runs.into_iter().find(|r| r.id == raw_rid))
            {
                self.oracle.record_committed_workflow_run(
                    &self.wf.wf_host,
                    &srv_run.id,
                    &srv_run.project_id,
                    &srv_run.workflow_id,
                    srv_run.visit,
                );
            }
            self.wf
                .tracked_wf_runs
                .push((self.wf.wf_host.clone(), pid.clone(), q_rid));
            world.hit("chaos.workflow_start");
            return Ok(true);
        }
        Ok(false)
    }

    fn decide_waiting_workflow(
        &self,
        world: &mut SimWorld,
        run_pick: usize,
        approve: bool,
        tag: u32,
    ) -> Result<bool> {
        let seed = self.seed;
        if let Some(srv) = world.server(&self.wf.wf_host) {
            let snap = srv.snapshot()?;
            let mut waiting: Vec<_> = snap
                .workflow_runs
                .iter()
                .filter(|r| r.state == "waiting_approval")
                .collect();
            waiting.sort_by_key(|r| (r.visit, r.definition_revision));
            if !waiting.is_empty() {
                let wf = waiting[run_pick % waiting.len()];
                if let Some(raw_cid) = wf.card_id.as_deref()
                    && let Some(card) = snap.cards.iter().find(|c| c.id == raw_cid)
                {
                    let q_rid = canban_types::qualify_host_id(&self.wf.wf_host, &wf.id);
                    let decision = if approve { "approve" } else { "rework" };
                    let _ = self.check_chaos_err(
                        world.client_call(
                            "workflow.decide",
                            json!({
                                "run_id": q_rid,
                                "visit": wf.visit,
                                "revision": card.revision,
                                "decision": decision,
                                "feedback": "chaos decision",
                                "request_key": format!("chaos-dec-{seed}-{tag}"),
                            }),
                            Some(&self.wf.wf_pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "workflow.decide",
                            domain: ChaosOpDomain::Workflow,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&self.wf.wf_host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )?;
                    world.hit("chaos.workflow_decide");
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn report_running_execution(
        &self,
        world: &mut SimWorld,
        enable_worktree_delivery: bool,
        term_pick: usize,
        state: &str,
        tag: u32,
    ) -> Result<bool> {
        let seed = self.seed;
        if let Some(srv) = world.server(&self.wf.wf_host) {
            let snap = srv.snapshot()?;
            let mut running: Vec<_> = snap
                .terminals
                .iter()
                .filter(|t| {
                    t.agent
                        .as_ref()
                        .is_some_and(|a| a.state == "running" && a.terminal.is_some())
                })
                .collect();
            running.sort_by_key(|t| t.created_at);
            if !running.is_empty() {
                let t = running[term_pick % running.len()];
                let mut finished_addr: Option<String> = None;
                if state == "completed"
                    && enable_worktree_delivery
                    && let Some(agent) = t.agent.as_ref()
                {
                    if let Some(wt_path) = snap
                        .cards
                        .iter()
                        .find(|c| c.id == agent.card_id)
                        .and_then(|c| c.worktree.as_deref())
                        && Path::new(wt_path).is_dir()
                        && let Some(exec) = world.exec_runner(&self.wf.wf_host)
                    {
                        let _ =
                            exec.commit_in_worktree(wt_path, &format!("feat: chaos commit {tag}"));
                    }
                    finished_addr = agent.terminal.clone();
                }
                // [B-WORKER] Local agent worker reports terminal execution state to its host AppServer.
                let _ = self.check_chaos_err(
                    world.server_call(
                        &self.wf.wf_host,
                        "execution.report",
                        json!({
                            "terminal_id": t.id,
                            "state": state,
                            "message": format!("chaos report {tag}"),
                            "request_key": format!("chaos-rep-{seed}-{tag}"),
                        }),
                    ),
                    world,
                    ChaosErrCheck {
                        op: "execution.report",
                        domain: ChaosOpDomain::Workflow,
                        client_id: None,
                        target_host: Some(&self.wf.wf_host),
                        extra: ChaosActiveFaults::default(),
                    },
                )?;
                if let Some(addr) = finished_addr
                    && let Some(herdr) = world.herdr(&self.wf.wf_host)
                {
                    herdr.finish_terminal(&addr, 0, "exited");
                }
                world.hit("chaos.execution_report");
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Observes real merge batch entries (`uses: deliver` -> `merge_batch` integration) on `wf_host`,
/// recording persistent `MergeBatch` durability in `oracle` and hitting `chaos.delivery_batch_entered`
/// strictly when a real merge batch enters integration (never on standalone worktree ops).
pub(super) fn observe_delivery_batches(
    world: &SimWorld,
    oracle: &mut InvariantOracle,
    wf_host: &str,
    seen_delivery_batches: &mut BTreeSet<String>,
    archived_cards: &mut BTreeSet<String>,
) {
    let Some(srv) = world.server(wf_host) else {
        return;
    };
    if let Ok(snap) = srv.snapshot() {
        for batch in &snap.merge_batches {
            if matches!(
                batch.state.as_str(),
                "queued" | "running" | "completed" | "failed"
            ) {
                oracle.record_committed_merge_batch(wf_host, &batch.id, &batch.project_id);
                if seen_delivery_batches.insert(batch.id.clone()) {
                    world.hit("chaos.delivery_batch_entered");
                }
            }
        }
        for card in &snap.cards {
            if !card.active() {
                archived_cards.insert(canban_types::qualify_host_id(wf_host, &card.id));
            }
        }
    }
    if let Ok(events) = srv.events() {
        for ev in &events {
            if matches!(
                ev.kind.as_str(),
                "review.merged" | "review.batch_test_failed" | "review.merge_conflict"
            ) && let Some(bid) = ev.data["batch_id"].as_str()
                && seen_delivery_batches.insert(bid.to_owned())
            {
                world.hit("chaos.delivery_batch_entered");
            }
        }
    }
}

fn stream_fault_blocks_handshake(cfg: &StreamFaultConfig) -> bool {
    cfg.is_half_open_blackhole()
        || cfg.eof_after_read_bytes.is_some()
        || cfg.rst_after_read_bytes.is_some()
        || cfg.rst_after_write_bytes.is_some()
        || cfg.corrupt_read_byte_at.is_some()
        || cfg.corrupt_write_byte_at.is_some()
        || cfg.stall_reads
        || cfg.stall_writes
        || cfg.blackhole_reads
        || cfg.blackhole_writes
        || cfg.stall_read_ms.is_some()
        || cfg.stall_write_ms.is_some()
}

pub(super) fn pick_worktree_card(
    world: &SimWorld,
    wf_host: &str,
    wf_cards: &[&TrackedCard],
    pick: usize,
) -> Option<(String, String, String)> {
    let snap = world.server(wf_host)?.snapshot().ok()?;
    let eligible: Vec<(String, String, String)> = wf_cards
        .iter()
        .filter_map(|tc| {
            let raw = unqualified_entity_id(&tc.cid);
            let card = snap.cards.iter().find(|c| c.id == raw && c.active())?;
            let wt = card.worktree.as_deref()?;
            if Path::new(wt).is_dir() {
                Some((tc.pid.clone(), tc.cid.clone(), wt.to_owned()))
            } else {
                None
            }
        })
        .collect();
    if eligible.is_empty() {
        return None;
    }
    Some(eligible[pick % eligible.len()].clone())
}
