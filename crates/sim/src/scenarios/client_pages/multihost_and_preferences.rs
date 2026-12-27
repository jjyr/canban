//! Sections 13–14 of `client_pages`: remote `last_project` desktop preference persistence &
//! deferred UI restore (including mounted selection-remember and usage-lifecycle probes), plus
//! cross-host entity scoping (unified shared-ID remapping across terminals/sessions/batches/runs,
//! `human_gate.terminal_id`, `event_subscriptions`, workflow config lookup, column automation
//! isolation, and `entries()` worktree host scoping).

use super::{
    DesktopFixtures,
    ui_probes::{verify_selection_remember_coalescing, verify_usage_lifecycle_ui},
};
use crate::world::SimWorld;
use anyhow::{Context, Result, ensure};
use canban_types::{HostConnectionState, HumanGate, Snapshot, TerminalContext};
use canban_ui::projects::selection::{PendingRemoteRestore, restore as restore_project_selection};
use serde_json::{Value, json};

pub(super) fn verify(world: &mut SimWorld, fx: &DesktopFixtures) -> Result<()> {
    let seed = fx.seed;
    let pid_local = fx.pid_local.clone();
    let pid_a = fx.pid_a.clone();
    // 13. Remote `last_project` desktop preference persistence & deferred UI restore.
    {
        // Both unqualified remote IDs (non-colliding) and qualified remote IDs (colliding with
        // local) must be accepted by the local AppServer.
        let saved_remote_unqualified = world.client_call(
            "utilities.configure",
            json!({ "host_id": "local", "last_project": pid_a }),
            None,
        )?;
        ensure!(
            saved_remote_unqualified["preferences"]["last_project"].as_str()
                == Some(pid_a.as_str()),
            "local AppServer must accept non-colliding remote last_project IDs: {saved_remote_unqualified}"
        );
        let qualified_remote_pid = canban_types::qualify_host_id("remote-a", &pid_local);
        let saved_remote_qualified = world.client_call(
            "utilities.configure",
            json!({ "host_id": "local", "last_project": qualified_remote_pid }),
            None,
        )?;
        ensure!(
            saved_remote_qualified["preferences"]["last_project"].as_str()
                == Some(qualified_remote_pid.as_str()),
            "local AppServer must accept qualified remote last_project IDs: {saved_remote_qualified}"
        );
        let fetched_state =
            world.client_call("utilities.state", json!({ "host_id": "local" }), None)?;
        ensure!(
            fetched_state["preferences"]["last_project"].as_str()
                == Some(qualified_remote_pid.as_str()),
            "utilities.state must reflect saved remote last_project: {fetched_state}"
        );

        // Reject empty, control-char, oversized, and malformed `host::` IDs.
        let oversized = format!("host::remote-a::{}", "x".repeat(520));
        for invalid in [
            "",
            "bad\nid",
            "host::no-separator",
            "host::local::abc",
            "host::::abc",
            "host::remote-a::",
            "host::remote-a::host::remote-b::abc",
            "host::remote-a::bad\nid",
            oversized.as_str(),
        ] {
            let err = world.client_call(
                "utilities.configure",
                json!({ "host_id": "local", "last_project": invalid }),
                None,
            );
            ensure!(
                err.is_err(),
                "utilities.configure must reject invalid last_project {invalid:?}"
            );
        }

        // Local project ID and null clearing remain valid, then restore remote preference.
        let saved_local = world.client_call(
            "utilities.configure",
            json!({ "host_id": "local", "last_project": pid_local }),
            None,
        )?;
        ensure!(
            saved_local["preferences"]["last_project"].as_str() == Some(pid_local.as_str()),
            "local last_project must still save: {saved_local}"
        );
        let cleared = world.client_call(
            "utilities.configure",
            json!({ "host_id": "local", "last_project": Value::Null }),
            None,
        )?;
        ensure!(
            cleared["preferences"]["last_project"].is_null(),
            "null last_project must clear preference: {cleared}"
        );
        let re_saved = world.client_call(
            "utilities.configure",
            json!({ "host_id": "local", "last_project": pid_a }),
            None,
        )?;
        ensure!(
            re_saved["preferences"]["last_project"].as_str() == Some(pid_a.as_str()),
            "re-saving remote last_project must succeed: {re_saved}"
        );

        // Deferred UI restore: startup sees only local projects, waits while remote-a is
        // Connecting, and restores pid_a once remote-a connects with its merged snapshot.
        let merged_snap = world.client_merged_snapshot()?;
        let live_hosts = world.client_host_summaries();
        let local_only_projects: Vec<_> = merged_snap
            .projects
            .iter()
            .filter(|p| merged_snap.project_host(&p.id) == "local")
            .cloned()
            .collect();
        let fallback = restore_project_selection(&local_only_projects, Some(&pid_a))
            .context("local fallback project expected")?;
        ensure!(fallback != pid_a);
        let mut pending = PendingRemoteRestore::from_bootstrap(
            &local_only_projects,
            Some(&pid_a),
            Some(&fallback),
        );
        ensure!(
            pending.is_some(),
            "startup with missing remote saved_project must arm PendingRemoteRestore"
        );

        let connecting_hosts: Vec<_> = live_hosts
            .iter()
            .cloned()
            .map(|mut h| {
                if h.id == "remote-a" {
                    h.connection = HostConnectionState::Connecting;
                }
                h
            })
            .collect();
        ensure!(
            PendingRemoteRestore::resolve(
                &mut pending,
                &fallback,
                &local_only_projects,
                &connecting_hosts,
            )
            .is_none()
                && pending.is_some(),
            "PendingRemoteRestore must wait while remote host is still Connecting"
        );

        let restored_remote = PendingRemoteRestore::resolve(
            &mut pending,
            &fallback,
            &merged_snap.projects,
            &live_hosts,
        );
        ensure!(
            restored_remote.as_deref() == Some(pid_a.as_str()) && pending.is_none(),
            "PendingRemoteRestore must restore remote project once merged: {restored_remote:?}"
        );

        // Manual user switch before remote connects cancels deferred restore.
        let mut pending_manual = PendingRemoteRestore::from_bootstrap(
            &local_only_projects,
            Some(&pid_a),
            Some(&fallback),
        );
        ensure!(
            PendingRemoteRestore::resolve(
                &mut pending_manual,
                "user-picked-other",
                &merged_snap.projects,
                &live_hosts,
            )
            .is_none()
                && pending_manual.is_none(),
            "manual user selection must cancel PendingRemoteRestore"
        );

        // Connected remote host missing a deleted project clears PendingRemoteRestore cleanly.
        let mut pending_deleted = PendingRemoteRestore::from_bootstrap(
            &local_only_projects,
            Some("host::remote-a::deleted-proj"),
            Some(&fallback),
        );
        ensure!(
            PendingRemoteRestore::resolve(
                &mut pending_deleted,
                &fallback,
                &merged_snap.projects,
                &live_hosts,
            )
            .is_none()
                && pending_deleted.is_none(),
            "connected remote host without saved project must clear PendingRemoteRestore"
        );

        // Immediate bootstrap resolution when all hosts (or single local host) are already
        // connected and saved_project was deleted/archived: must NOT arm PendingRemoteRestore
        // so `selection::remember` is never suppressed until a second refresh.
        let single_local_host: Vec<_> = live_hosts.iter().filter(|h| h.is_local).cloned().collect();
        ensure!(
            PendingRemoteRestore::from_bootstrap_with_hosts(
                &merged_snap.projects,
                Some("deleted-unqualified-proj"),
                Some(&fallback),
                &live_hosts,
            )
            .is_none(),
            "all-connected multi-host bootstrap with deleted unqualified saved_project must clear immediately"
        );
        ensure!(
            PendingRemoteRestore::from_bootstrap_with_hosts(
                &local_only_projects,
                Some("deleted-single-host-proj"),
                Some(&fallback),
                &single_local_host,
            )
            .is_none(),
            "single-host bootstrap with deleted saved_project must clear immediately"
        );
        ensure!(
            PendingRemoteRestore::from_bootstrap_with_hosts(
                &merged_snap.projects,
                Some("host::remote-a::deleted-proj"),
                Some(&fallback),
                &live_hosts,
            )
            .is_none(),
            "all-connected bootstrap with deleted qualified saved_project must clear immediately"
        );
        ensure!(
            PendingRemoteRestore::from_bootstrap_with_hosts(
                &local_only_projects,
                Some(&pid_a),
                Some(&fallback),
                &connecting_hosts,
            )
            .is_some(),
            "bootstrap while remote-a is still Connecting must arm PendingRemoteRestore"
        );

        // Headless `selection::remember(ui)` DST verification: `snapshot_ready` +
        // `pending_remote_project` gating, in-flight async write coalescing, transient
        // error suppression + reconnect retry, and permanent error reporting.
        verify_selection_remember_coalescing(world.now_ms(), seed, &merged_snap)?;

        // Headless `utilities::init(ui)` + `handle_backend_events` DST regression:
        // reactive host tracking across project switches & snapshot arrival, cross-host
        // push filtering, push-vs-RPC race immunity, and active-host `resync` recovery.
        verify_usage_lifecycle_ui(world.now_ms(), seed, &merged_snap)?;

        // Cross-host archive blocker scoping: a remote configuration/merge/scheduled terminal
        // sharing the same raw project ID as a local project must ONLY block the remote host's
        // qualified project, never the local project.
        {
            let mut collision_snap = merged_snap.clone();
            let shared_raw_pid = pid_local.clone();
            let remote_shared_pid = canban_types::qualify_host_id("remote-a", &shared_raw_pid);
            if let Some(mut local_proj) = collision_snap
                .projects
                .iter()
                .find(|p| p.id == shared_raw_pid)
                .cloned()
            {
                local_proj.id = remote_shared_pid.clone();
                collision_snap.projects.push(local_proj);
                collision_snap
                    .client
                    .entity_hosts
                    .insert(remote_shared_pid.clone(), "remote-a".into());
            }
            let remote_cfg_tid = format!("configuration:{shared_raw_pid}:sess-1");
            let remote_term: canban_types::TerminalEntry = serde_json::from_value(json!({
                "id": remote_cfg_tid,
                "conversation_id": null,
                "number": 1,
                "name": "Remote Config",
                "runtime": {
                    "state": "running",
                    "connection": "connected",
                    "terminal": "term-remote-cfg"
                },
                "created_at": 1
            }))?;
            collision_snap.terminals.push(remote_term);
            collision_snap
                .client
                .entity_hosts
                .insert(remote_cfg_tid, "remote-a".into());
            let baseline_local =
                canban_ui::projects::active_blockers(&merged_snap, &shared_raw_pid);
            let local_blockers =
                canban_ui::projects::active_blockers(&collision_snap, &shared_raw_pid);
            let remote_blockers =
                canban_ui::projects::active_blockers(&collision_snap, &remote_shared_pid);
            ensure!(
                local_blockers.live_terminals == baseline_local.live_terminals,
                "remote terminal with colliding raw project ID must not block local archive: before={baseline_local:?} after={local_blockers:?}"
            );
            ensure!(
                remote_blockers.live_terminals == 1,
                "remote terminal must block its own remote project archive: {remote_blockers:?}"
            );
        }

        world.hit("client_pages.remote_last_project_preference");
    }

    // 14. Cross-host entity scoping: unified shared-ID remapping across terminals/sessions/
    //     batches/runs, `human_gate.terminal_id` & `event_subscriptions` remapping, qualified
    //     special-session recognition, workflow config lookup, column automation isolation,
    //     and `entries()` worktree host scoping.
    {
        let wf_snap = world.client_merged_snapshot()?;
        let base_proj = wf_snap
            .projects
            .first()
            .context("project expected in merged snapshot")?;
        let base_card = wf_snap
            .cards
            .first()
            .context("card expected in merged snapshot")?;
        let mut local_snap = Snapshot::default();
        let mut local_proj = base_proj.clone();
        local_proj.id = "p-shared".into();
        local_proj.name = "Shared Proj".into();
        local_proj.directory = "/shared/proj".into();
        local_snap.projects.push(local_proj);
        let mut local_card = base_card.clone();
        local_card.id = "c-shared".into();
        local_card.project_id = "p-shared".into();
        local_card.number = 1;
        local_card.title = "Local Shared Card".into();
        local_card.stage = "develop".into();
        local_card.human_gate = None;
        local_snap.cards.push(local_card);
        local_snap.worktrees.push(canban_types::ManagedWorktree {
            id: "wt-local".into(),
            project_id: "p-shared".into(),
            branch: "feat/local".into(),
            base_branch: "main".into(),
            base_commit: None,
            path: "/shared/wt".into(),
            directory: "/shared/proj".into(),
            created_by_thread_id: None,
            created_at: 1,
        });
        local_snap.terminals.push(serde_json::from_value(json!({
            "id": "term-shared",
            "conversation_id": null,
            "number": 1,
            "name": "Local Term",
            "runtime": { "state": "running", "connection": "connected", "terminal": "pty-l1" },
            "created_at": 1
        }))?);
        local_snap
            .configuration_sessions
            .push(canban_types::ConfigurationSession {
                id: "configuration:p-shared:workflows:claude".into(),
                project_id: "p-shared".into(),
                profile_id: "claude".into(),
                provider_session_id: None,
                generation: 1,
                state: "finished".into(),
                prompt: "local".into(),
                error: None,
            });
        local_snap.merge_batches.push(canban_types::MergeBatch {
            id: "merge-queue:p-shared:b1".into(),
            project_id: "p-shared".into(),
            profile_id: "claude".into(),
            provider_session_id: None,
            thread_id: Some("thread:merge_batch:merge-queue:p-shared:b1".into()),
            target_branch: "main".into(),
            target_head: "abc".into(),
            strategy: Default::default(),
            sync_upstream: false,
            test_command: None,
            worktree: "/shared/wt-merge".into(),
            state: "completed".into(),
            failure_kind: None,
            conflict_card_number: None,
            conflict_files: Vec::new(),
            test_output: None,
            items: Vec::new(),
            prompt: String::new(),
            error: None,
            queued_at: None,
            started_at: None,
            crash_retry_count: 0,
            created_at: 1,
            updated_at: 1,
        });
        local_snap
            .chat_threads
            .push(canban_types::ChatThreadSummary {
                id: "thread:merge_batch:merge-queue:p-shared:b1".into(),
                owner: canban_types::ThreadOwner::Resource(canban_types::ResourceRef::new(
                    "merge_batch",
                    "merge-queue:p-shared:b1",
                    Some("p-shared".into()),
                )),
                scope_id: Some("p-shared".into()),
                bot_id: None,
                title: "Merge batch (#1)".into(),
                acp_agent: None,
                acp_model: None,
                reasoning_effort: None,
                orchestrator: None,
                pinned: false,
                archived: false,
                last_message_at: 1,
                last_sequence: 1,
                last_read_sequence: 1,
                created_at: 1,
                last_preview: None,
                unread_count: 0,
                has_unread_error: false,
                last_error: None,
                active_acp_state: None,
                active_orchestration: None,
                external_channel: None,
                selected_worktree_path: None,
            });
        let base_src = wf_snap
            .workflow_sources
            .iter()
            .find(|ws| ws.filename == "development.yaml")
            .context("default development.yaml workflow source expected")?;
        let base_rev = wf_snap
            .workflow_revisions
            .iter()
            .find(|wr| wr.id == base_src.revision_id)
            .context("default development.yaml workflow revision expected")?;
        let mut local_src = base_src.clone();
        local_src.host_id = "local".into();
        local_src.id = "ws-shared".into();
        local_src.project_id = "p-shared".into();
        local_src.workflow_id = "development".into();
        local_src.revision = 1;
        local_src.revision_id = "wr-shared".into();
        local_src.enabled = true;
        let mut local_rev = base_rev.clone();
        local_rev.host_id = "local".into();
        local_rev.id = "wr-shared".into();
        local_rev.project_id = "p-shared".into();
        local_rev.workflow_id = "development".into();
        local_rev.revision = 1;
        local_rev.definition.name = "Local Flow".into();
        local_snap.workflow_sources.push(local_src);
        local_snap.workflow_revisions.push(local_rev);
        local_snap
            .event_subscriptions
            .push(serde_json::from_value(json!({
                "id": "sub-shared",
                "revision": 1,
                "selector": { "project_id": "p-shared", "column": "develop", "types": ["card.updated"] },
                "target": { "type": "workflow", "workflow_id": "development", "entry": "develop", "card_id": "c-shared" },
                "enabled": true,
                "cursor": 0,
                "created_at": 1
            }))?);
        local_snap.register_host_entities("local");

        let mut remote_snap = Snapshot::default();
        let mut remote_proj = base_proj.clone();
        remote_proj.id = "p-shared".into();
        remote_proj.name = "Shared Proj".into();
        remote_proj.directory = "/shared/proj".into();
        remote_snap.projects.push(remote_proj);
        let mut remote_card_src = base_card.clone();
        remote_card_src.id = "c-shared".into();
        remote_card_src.project_id = "p-shared".into();
        remote_card_src.number = 1;
        remote_card_src.title = "Remote Shared Card".into();
        remote_card_src.stage = "develop".into();
        remote_card_src.human_gate = Some(HumanGate {
            reason: "Approve".into(),
            next_stage: Some("review".into()),
            terminal_id: Some("term-shared".into()),
        });
        remote_snap.cards.push(remote_card_src);
        remote_snap.terminals.push(serde_json::from_value(json!({
            "id": "term-shared",
            "conversation_id": null,
            "number": 1,
            "name": "Remote Shared Term",
            "runtime": { "state": "running", "connection": "connected", "terminal": "pty-r1" },
            "created_at": 2
        }))?);
        // Remote special sessions whose IDs collide with local session/batch rows (not terminals)
        // plus a remote __global scheduled run + matching terminal.
        remote_snap
            .configuration_sessions
            .push(canban_types::ConfigurationSession {
                id: "configuration:p-shared:workflows:claude".into(),
                project_id: "p-shared".into(),
                profile_id: "claude".into(),
                provider_session_id: None,
                generation: 2,
                state: "running".into(),
                prompt: "remote".into(),
                error: None,
            });
        remote_snap.terminals.push(serde_json::from_value(json!({
            "id": "configuration:p-shared:workflows:claude",
            "conversation_id": null,
            "number": 2,
            "name": "Remote Config",
            "runtime": { "state": "running", "connection": "connected", "terminal": "pty-rcfg" },
            "created_at": 2
        }))?);
        remote_snap.merge_batches.push(canban_types::MergeBatch {
            id: "merge-queue:p-shared:b1".into(),
            project_id: "p-shared".into(),
            profile_id: "claude".into(),
            provider_session_id: None,
            thread_id: Some("thread:merge_batch:merge-queue:p-shared:b1".into()),
            target_branch: "main".into(),
            target_head: "def".into(),
            strategy: Default::default(),
            sync_upstream: false,
            test_command: None,
            worktree: "/shared/wt-merge".into(),
            state: "running".into(),
            failure_kind: None,
            conflict_card_number: None,
            conflict_files: Vec::new(),
            test_output: None,
            items: Vec::new(),
            prompt: String::new(),
            error: None,
            queued_at: None,
            started_at: None,
            crash_retry_count: 0,
            created_at: 2,
            updated_at: 2,
        });
        remote_snap
            .chat_threads
            .push(canban_types::ChatThreadSummary {
                id: "thread:merge_batch:merge-queue:p-shared:b1".into(),
                owner: canban_types::ThreadOwner::Resource(canban_types::ResourceRef::new(
                    "merge_batch",
                    "merge-queue:p-shared:b1",
                    Some("p-shared".into()),
                )),
                scope_id: Some("p-shared".into()),
                bot_id: None,
                title: "Merge batch (#2)".into(),
                acp_agent: None,
                acp_model: None,
                reasoning_effort: None,
                orchestrator: None,
                pinned: false,
                archived: false,
                last_message_at: 2,
                last_sequence: 1,
                last_read_sequence: 1,
                created_at: 2,
                last_preview: None,
                unread_count: 0,
                has_unread_error: false,
                last_error: None,
                active_acp_state: Some(canban_types::AcpSessionState::Running),
                active_orchestration: None,
                external_channel: None,
                selected_worktree_path: None,
            });
        remote_snap.terminals.push(serde_json::from_value(json!({
            "id": "merge-queue:p-shared:b1",
            "conversation_id": null,
            "number": 3,
            "name": "Remote Merge",
            "runtime": { "state": "running", "connection": "connected", "terminal": "pty-rmb" },
            "created_at": 2
        }))?);
        remote_snap.scheduled_runs.push(canban_types::ScheduledRun {
            host_id: String::new(),
            id: "scheduled:__global:r1".into(),
            schedule_id: "schedule:__global:wf:r1".into(),
            project_id: "__global".into(),
            workflow_id: "global:wf".into(),
            workflow_name: "Remote Global".into(),
            filename: "gc.yaml".into(),
            rule_id: "schedule".into(),
            cron: "0 * * * *".into(),
            number: 1,
            trigger_kind: "cron".into(),
            creates_card: false,
            card_id: None,
            card_number: None,
            workflow_run_id: None,
            start_step: None,
            current_step: None,
            profile_id: None,
            provider_session_id: None,
            terminal_id: Some("scheduled:__global:r1".into()),
            cwd: "/shared/proj".into(),
            state: "running".into(),
            summary: None,
            report_path: None,
            output_path: None,
            error: None,
            steps: Vec::new(),
            scheduled_at: 2,
            started_at: None,
            completed_at: None,
            close_requested_at: None,
            updated_at: 2,
        });
        remote_snap.terminals.push(serde_json::from_value(json!({
            "id": "scheduled:__global:r1",
            "conversation_id": null,
            "number": 4,
            "name": "Remote Global Sched",
            "runtime": { "state": "running", "connection": "connected", "terminal": "pty-rsched" },
            "created_at": 2
        }))?);
        let mut remote_src = base_src.clone();
        remote_src.host_id = "remote-a".into();
        remote_src.id = "ws-shared".into();
        remote_src.project_id = "p-shared".into();
        remote_src.workflow_id = "development".into();
        remote_src.revision = 1;
        remote_src.revision_id = "wr-shared".into();
        remote_src.enabled = true;
        let mut remote_rev = base_rev.clone();
        remote_rev.host_id = "remote-a".into();
        remote_rev.id = "wr-shared".into();
        remote_rev.project_id = "p-shared".into();
        remote_rev.workflow_id = "development".into();
        remote_rev.revision = 1;
        remote_rev.definition.name = "Remote Flow".into();
        remote_snap.workflow_sources.push(remote_src);
        remote_snap.workflow_revisions.push(remote_rev);
        remote_snap
            .event_subscriptions
            .push(serde_json::from_value(json!({
                "id": "sub-shared",
                "revision": 1,
                "selector": { "project_id": "p-shared", "card_id": "c-shared", "column": "develop", "types": ["remote.custom_event"] },
                "target": { "type": "workflow", "workflow_id": "development", "entry": "develop", "card_id": "c-shared" },
                "enabled": true,
                "cursor": 0,
                "created_at": 2
            }))?);

        let remote_summary = world
            .client_host_summaries()
            .into_iter()
            .find(|h| h.id == "remote-a")
            .context("remote-a host summary expected")?;
        local_snap.merge_remote_snapshot(remote_snap, remote_summary);

        // 14a. Shared-ID alignment across terminals / sessions / merge batches / global runs.
        let q_cfg = "host::remote-a::configuration:p-shared:workflows:claude";
        let q_mb = "host::remote-a::merge-queue:p-shared:b1";
        let q_sched = "host::remote-a::scheduled:__global:r1";
        ensure!(
            local_snap
                .configuration_sessions
                .iter()
                .any(|c| c.id == q_cfg)
                && local_snap.terminals.iter().any(|t| t.id == q_cfg),
            "remote configuration session and its terminal must stay ID-aligned"
        );
        let q_mb_tid = "host::remote-a::thread:merge_batch:merge-queue:p-shared:b1";
        ensure!(
            local_snap
                .merge_batches
                .iter()
                .any(|b| b.id == q_mb && b.thread_id.as_deref() == Some(q_mb_tid))
                && local_snap.chat_threads.iter().any(|t| {
                    t.id == q_mb_tid
                        && matches!(
                            &t.owner,
                            canban_types::ThreadOwner::Resource(r)
                                if r.kind == "merge_batch" && r.id == q_mb
                        )
                })
                && local_snap.terminals.iter().any(|t| t.id == q_mb),
            "remote merge batch, its thread_id, and its terminal must stay ID-aligned"
        );
        ensure!(
            local_snap.scheduled_runs.iter().any(|r| r.id == q_sched)
                && local_snap.terminals.iter().any(|t| t.id == q_sched),
            "remote __global scheduled run and its terminal must stay ID-aligned"
        );

        // 14b. Card human_gate.terminal_id and event_subscriptions remapping.
        let remote_card = local_snap
            .cards
            .iter()
            .find(|c| c.id == "host::remote-a::c-shared")
            .context("qualified remote card expected")?;
        ensure!(
            remote_card
                .human_gate
                .as_ref()
                .and_then(|g| g.terminal_id.as_deref())
                == Some("host::remote-a::term-shared"),
            "remote card human_gate.terminal_id must be remapped on collision: {:?}",
            remote_card.human_gate
        );
        let remote_sub = local_snap
            .event_subscriptions
            .iter()
            .find(|sub| sub.id == "host::remote-a::sub-shared")
            .context("qualified remote event_subscription expected")?;
        ensure!(
            remote_sub.selector.project_id.as_deref() == Some("host::remote-a::p-shared")
                && remote_sub.selector.card_id.as_deref() == Some("host::remote-a::c-shared")
                && local_snap.host_of(&remote_sub.id) == "remote-a",
            "remote event_subscription refs/host must be remapped: {remote_sub:?}"
        );

        // 14c. Qualified special-session & automated-terminal recognition.
        for (tid, expected_kind) in [
            (q_cfg, canban_types::ManagedTerminalKind::Configuration),
            (q_mb, canban_types::ManagedTerminalKind::MergeQueue),
            (q_sched, canban_types::ManagedTerminalKind::Scheduled),
        ] {
            let term = local_snap
                .terminals
                .iter()
                .find(|t| t.id == tid)
                .context("qualified special terminal expected")?;
            ensure!(
                term.is_special_session()
                    && term.managed_kind() == Some(expected_kind)
                    && canban_ui::activity::is_automated_terminal(&local_snap, tid),
                "qualified special terminal {tid} must be recognized as {expected_kind:?}"
            );
        }

        // 14d. Workflow configuration session lookup by host/project.
        let local_cfg = canban_ui::workflows::find_workflow_configuration_session(
            &local_snap,
            "p-shared",
            "claude",
        )
        .context("local workflow config session expected")?;
        let remote_cfg = canban_ui::workflows::find_workflow_configuration_session(
            &local_snap,
            "host::remote-a::p-shared",
            "claude",
        )
        .context("remote workflow config session expected")?;
        ensure!(
            local_cfg.state == "finished" && remote_cfg.state == "running",
            "workflow config session lookup must isolate local vs remote colliding projects"
        );

        // 14e. Column automation isolation across hosts with identical workflow_id/revision.
        let local_auto =
            canban_ui::workflows::project_column_automation(&local_snap, "p-shared", "develop")
                .context("local develop automation expected")?;
        let remote_auto = canban_ui::workflows::project_column_automation(
            &local_snap,
            "host::remote-a::p-shared",
            "develop",
        )
        .context("remote develop automation expected")?;
        ensure!(
            local_auto.tooltip.contains("Local Flow")
                && !local_auto.tooltip.contains("Remote Flow")
                && !local_auto.tooltip.contains("remote.custom_event"),
            "local column automation leaked remote workflow/subscription: {}",
            local_auto.tooltip
        );
        ensure!(
            remote_auto.tooltip.contains("Remote Flow")
                && !remote_auto.tooltip.contains("Local Flow")
                && remote_auto.tooltip.contains("remote.custom_event"),
            "remote column automation did not use remote workflow/subscription: {}",
            remote_auto.tooltip
        );

        // 14f. `entries()` must not match a remote terminal's cwd against a local managed worktree
        //      even when the remote terminal ID is not yet in `entity_hosts`.
        let optimistic_remote_tid = "shell-remote-optimistic".to_owned();
        local_snap.terminals.push(serde_json::from_value(json!({
            "id": optimistic_remote_tid,
            "conversation_id": null,
            "number": 99,
            "name": "Remote Optimistic",
            "runtime": { "state": "running", "connection": "connected", "terminal": "pty-opt" },
            "created_at": 3
        }))?);
        local_snap.terminal_contexts.push(TerminalContext {
            terminal_id: optimistic_remote_tid.clone(),
            core_id: "core-remote".into(),
            terminal: "pty-opt".into(),
            cwd: Some("/shared/wt".into()),
            directory_root: Some("/shared/wt".into()),
            project_id: Some("host::remote-a::p-shared".into()),
            card_id: Some("host::remote-a::c-shared".into()),
            ..Default::default()
        });
        let entries_now = canban_ui::terminals::entries(&local_snap);
        let opt_entry = entries_now
            .iter()
            .find(|e| e.saved.id == optimistic_remote_tid)
            .context("optimistic remote terminal entry expected")?;
        ensure!(
            opt_entry.host_id == "remote-a"
                && opt_entry.card.as_ref().map(|c| c.id.as_str())
                    == Some("host::remote-a::c-shared"),
            "remote terminal cwd matching local worktree path must not drop remote card association: host={} card={:?}",
            opt_entry.host_id,
            opt_entry.card.as_ref().map(|c| &c.id)
        );

        // 14g. Remote Card Agent terminal live-binding routing must use `Entry::host_id`
        //      instead of re-looking up `binding()["id"]` (`"{core_id}:{terminal}"`), which
        //      previously fell back to `"local"` and triggered `Relay error: Original core
        //      identity changed` against the local AppServer.
        let remote_agent_tid = "host::remote-a::c-shared:developer".to_owned();
        local_snap
            .client
            .entity_hosts
            .insert(remote_agent_tid.clone(), "remote-a".into());
        local_snap.conversations.push(serde_json::from_value(json!({
            "id": remote_agent_tid,
            "project_id": "host::remote-a::p-shared",
            "card_id": "host::remote-a::c-shared",
            "profile_id": "developer",
            "provider": "codex",
            "created_at": 4
        }))?);
        local_snap.terminals.push(serde_json::from_value(json!({
            "id": remote_agent_tid,
            "conversation_id": remote_agent_tid,
            "number": 100,
            "name": "Remote Agent",
            "runtime": null,
            "agent": {
                "project_id": "host::remote-a::p-shared",
                "card_id": "host::remote-a::c-shared",
                "card_number": 1,
                "number": 1,
                "stage": "develop",
                "state": "running",
                "core_id": "core-remote-agent",
                "terminal": "pty-remote-agent",
                "connection_state": "connected",
                "profile": {
                    "id": "developer",
                    "preset": "codex"
                }
            },
            "created_at": 4
        }))?);
        let entries_with_agent = canban_ui::terminals::entries(&local_snap);
        let remote_agent_entry = entries_with_agent
            .iter()
            .find(|e| e.saved.id == remote_agent_tid)
            .context("remote card agent terminal entry expected")?;
        let raw_binding = remote_agent_entry
            .binding()
            .context("remote card agent binding expected")?;
        let raw_binding_id = raw_binding["id"].as_str().unwrap_or_default();
        ensure!(
            raw_binding_id == "core-remote-agent:pty-remote-agent"
                && local_snap.terminal_host(raw_binding_id) == "local",
            "regression precondition: agent binding id `{raw_binding_id}` should not resolve via Snapshot::terminal_host"
        );
        let live_target = remote_agent_entry
            .live_binding_target()
            .context("remote card agent live_binding_target expected")?;
        ensure!(
            live_target.host_id == "remote-a"
                && live_target.core_id == "core-remote-agent"
                && live_target.terminal == "pty-remote-agent"
                && !live_target.read_only,
            "remote card agent live_binding_target must route to remote-a: {live_target:?}"
        );
        world.hit("client_pages.remote_agent_terminal_host_routing");

        world.hit("client_pages.cross_host_entity_scoping");
    }

    Ok(())
}
