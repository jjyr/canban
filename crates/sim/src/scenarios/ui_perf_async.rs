//! Headless `nsh_core::Core` DST scenario `ui_perf_async`:
//! Measures op churn, scale budgets (1x vs 5x), surface & item switching leaks,
//! and async UX oracles (pending/optimistic feedback, empty-state flash,
//! stale-response race, error rollback) across the 4 priority surfaces:
//! Board, Terminal, Git Diff (Review), and Inbox.

use super::ui_conversation_create_async::make_chat_msg;
use super::ui_harness::{PerfDesktopSession as PerfSession, StandaloneRpcRequest as RpcRequest};
use crate::{
    exec::SimGitRepo,
    oracle::InvariantOracle,
    ui_probe::OpCounts,
    world::{SimWorld, SimWorldConfig, run_with_world},
};
use anyhow::{Context, Result, anyhow, ensure};
use canban_types::{
    Bot, BotSchedule, BotScope, Card, CardEventSummary, CardResolution, ChannelAccountStatus,
    ChannelAccountSummary, ChannelBinding, ChannelBindingKind, ChannelPlatform,
    ChannelPolicyConfig, ChatMessageStatus, ChatThreadSummary, HostSummary, ManagedWorktree,
    OrchestratorConfig, PairingRequest, PairingStatus, PendingAction, PendingActionStatus,
    PermissionPolicy, Project, ScheduleOverlap, ScheduleState, Snapshot, SourceTrust, Stage,
    TerminalContext, TerminalEntry, TerminalGitSync, TerminalGitWorktree, ThreadOwner, Workflow,
};
use canban_ui::{
    chats::{DrawerTab, state as chats_state},
    files::sidebar::{self as files_sidebar, WorkbenchTab},
    presenter::submission::{
        self, CommittedWrites, InFlightMutationKind, InFlightMutations, MutationPolicy,
    },
    review,
};
use nsh_core::{EventKind, EventPayload, NodeId, geometry::point, prelude::*};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

struct GitFixture {
    project_id: String,
    root: String,
    worktrees: [ManagedWorktree; 2],
}

impl GitFixture {
    fn new(world: &mut SimWorld, label: &str, count: usize) -> Result<Self> {
        let root = world.project_dir(label)?;
        let exec = world
            .exec_runner("local")
            .context("missing simulated Git host")?;
        std::fs::create_dir_all(format!("{root}/.git"))?;
        exec.register_git_repo(&root, SimGitRepo::default());
        let project: Project = serde_json::from_value(world.client_call(
            "project.create",
            json!({"host_id":"local", "directory":root, "name":label, "target_branch":"main"}),
            None,
        )?)?;
        let mut create_checkout = |branch| -> Result<ManagedWorktree> {
            let receipt = world.client_call(
                "worktree.create",
                json!({"project_id":project.id, "branch":branch, "launch":"none"}),
                Some(&project.id),
            )?;
            Ok(serde_json::from_value(receipt["worktree"].clone())?)
        };
        let worktrees = [
            create_checkout("fixture-alpha")?,
            create_checkout("fixture-beta")?,
        ];
        for (path, prefix) in [
            (&root, "base"),
            (&worktrees[0].path, "alpha"),
            (&worktrees[1].path, "beta"),
        ] {
            let mut paths = Vec::new();
            for i in 0..count {
                let file = format!("{prefix}_{i:02}.txt");
                exec.write_worktree_file(
                    path,
                    &file,
                    &format!(
                        "fixture {prefix} {i:02}
"
                    ),
                )?;
                if i % 2 == 0 {
                    paths.push(file);
                }
            }
            world.client_call(
                "git.stage",
                json!({"host_id":"local", "project_id":project.id, "cwd":path, "paths":paths}),
                Some(&project.id),
            )?;
        }
        Ok(Self {
            project_id: project.id,
            root,
            worktrees,
        })
    }

    fn snapshot(&self, scale: usize, now_ms: u64) -> Snapshot {
        let mut fixture = build_fixture_at(scale, now_ms, &self.project_id, &self.root);
        fixture.worktrees = self.worktrees.to_vec();
        fixture
    }

    fn call(&self, world: &mut SimWorld, request: &RpcRequest) -> Result<Value> {
        ensure!(
            matches!(
                request.method,
                "git.refs" | "git.compare" | "git.log" | "git.stage" | "git.unstage"
            ),
            "unexpected Git request {}",
            request.method
        );
        ensure!(
            request.project == self.project_id
                && request.params["project_id"] == self.project_id
                && request.params["repository_path"].is_null()
                && request
                    .params
                    .get("host_id")
                    .is_none_or(|host| host == "local"),
            "wrong Git route for {}: {} {}",
            request.method,
            request.project,
            request.params
        );
        world.client_call(
            request.method,
            request.params.clone(),
            Some(&request.project),
        )
    }

    fn drain(&self, world: &mut SimWorld, session: &mut PerfSession) -> Result<OpCounts> {
        let mut total = OpCounts::default();
        for _ in 0..16 {
            let requests = session.requests();
            if requests.is_empty() {
                return Ok(total);
            }
            for request in requests {
                let response = self.call(world, &request)?;
                total.add_assign(&session.respond(request, Ok(response))?);
            }
        }
        anyhow::bail!("Git RPC chain did not settle")
    }
}

fn make_stage(id: &str, name: &str) -> Stage {
    Stage {
        id: id.to_owned(),
        name: name.to_owned(),
        execute: false,
        profile: None,
        instruction: String::new(),
        on_completed: None,
        require_human_review: false,
    }
}

pub(super) fn build_fixture(scale: usize, now_ms: u64) -> Snapshot {
    build_fixture_at(scale, now_ms, "proj-1", "/tmp/sim-repo-a")
}

fn build_fixture_at(scale: usize, now_ms: u64, project_id: &str, root: &str) -> Snapshot {
    let stages = vec![
        make_stage("backlog", "Backlog"),
        make_stage("in_progress", "In Progress"),
        make_stage("review", "Review"),
        make_stage("done", "Done"),
    ];
    let workflow = Workflow {
        stages: stages.clone(),
        ..Default::default()
    };

    let proj1 = Project {
        id: project_id.into(),
        name: "Alpha Core".into(),
        directory: root.into(),
        workflow: workflow.clone(),
        target_branch: Some("main".into()),
        autopilot_card_cap: None,
        created_at: now_ms.saturating_sub(86_400_000),
        github: Some(
            serde_json::from_value(json!({
                "repository":"acme/perf", "repository_id":1, "generation":"fixture",
                "intake":"off", "synced_at":now_ms
            }))
            .expect("GitHub source fixture"),
        ),
        detected_github: None,
        github_disconnected: false,
        delivery_mode: Default::default(),
        agent_overrides: Default::default(),
        tags: vec!["perf".into(), "ui".into()],
    };
    let proj2 = Project {
        id: "proj-2".into(),
        name: "Beta Auxiliary".into(),
        directory: "/tmp/sim-repo-b".into(),
        workflow,
        target_branch: Some("main".into()),
        autopilot_card_cap: None,
        created_at: now_ms.saturating_sub(86_400_000),
        github: None,
        detected_github: None,
        github_disconnected: false,
        delivery_mode: Default::default(),
        agent_overrides: Default::default(),
        tags: vec![],
    };

    let stage_ids = ["backlog", "in_progress", "review", "done"];
    let mut cards = Vec::new();
    let mut card_summaries = std::collections::BTreeMap::new();
    let card_count = 12 * scale;
    for i in 0..card_count {
        let id = format!("card-{i:03}");
        let stage = stage_ids[i % stage_ids.len()];
        let needs_attention = i % 3 == 0;
        let card: Card = serde_json::from_value(json!({
            "id": id,
            "project_id": project_id,
            "number": (i + 1) as u64,
            "title": format!("Implement deterministic feature #{i:03}"),
            "body": format!("Detailed spec for card #{i:03}."),
            "board_order": ((i + 1) * 1000) as i64,
            "stage": stage,
            "revision": 1_u64,
            "attention": if needs_attention { json!("Waiting for human review") } else { Value::Null },
            "archived_at": Value::Null,
            "archive": Value::Null,
            "archive_error": Value::Null,
            "worktree": Value::Null,
            "created_at": now_ms.saturating_sub(3_600_000 + (i as u64) * 1000),
            "updated_at": now_ms.saturating_sub(60_000 + (i as u64) * 500),
        }))
        .expect("card fixture");
        if needs_attention {
            let summary = CardEventSummary {
                last_event_seq: 3,
                reply_count: 2,
                last_activity_at: now_ms.saturating_sub(30_000 + (i as u64) * 500),
                last_user_activity_at: now_ms.saturating_sub(60_000 + (i as u64) * 500),
            };
            card_summaries.insert(card.id.clone(), summary);
        }
        cards.push(card);
    }

    // One unrelated card in proj-2 for unrelated-update churn testing.
    let unrelated_card: Card = serde_json::from_value(json!({
        "id": "card-other-proj",
        "project_id": "proj-2",
        "number": 999_u64,
        "title": "Unrelated background card",
        "body": "Lives in proj-2.",
        "board_order": 1000_i64,
        "stage": "backlog",
        "revision": 1_u64,
        "attention": Value::Null,
        "archived_at": Value::Null,
        "archive": Value::Null,
        "archive_error": Value::Null,
        "worktree": Value::Null,
        "created_at": now_ms.saturating_sub(3_600_000),
        "updated_at": now_ms.saturating_sub(120_000),
    }))
    .expect("unrelated card");
    cards.push(unrelated_card);

    // Managed worktrees for Review checkout switching.
    let worktrees = vec![
        ManagedWorktree {
            id: "wt-a".into(),
            project_id: project_id.into(),
            branch: "feat/alpha".into(),
            base_branch: "main".into(),
            base_commit: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into()),
            path: format!("{root}/wt-a"),
            directory: root.into(),
            created_by_thread_id: None,
            created_at: now_ms.saturating_sub(3_600_000),
        },
        ManagedWorktree {
            id: "wt-b".into(),
            project_id: project_id.into(),
            branch: "feat/beta".into(),
            base_branch: "main".into(),
            base_commit: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into()),
            path: format!("{root}/wt-b"),
            directory: root.into(),
            created_by_thread_id: None,
            created_at: now_ms.saturating_sub(3_500_000),
        },
    ];

    // Populated Terminals across proj-1 and proj-2.
    let term_count = 4 * scale;
    let mut terminals = Vec::new();
    let mut terminal_contexts = Vec::new();
    for i in 0..term_count {
        let tid = format!("term-{i:03}");
        let status = match i % 3 {
            0 => "working",
            1 => "blocked",
            _ => "idle",
        };
        let entry: TerminalEntry = serde_json::from_value(json!({
            "id": tid,
            "conversation_id": Value::Null,
            "number": (i + 1) as u64,
            "name": format!("Workspace shell #{i:02}"),
            "agent_engine": if i % 2 == 0 { json!("codex") } else { Value::Null },
            "runtime": {
                "core_id": "core-local",
                "terminal": format!("pty-{i:03}"),
                "state": "running",
                "connection": "connected",
                "agent_status": status,
                "agent_turn": 1_u64,
            },
            "created_at": now_ms.saturating_sub(1_800_000 + (i as u64) * 1000),
        }))
        .expect("terminal entry");
        terminals.push(entry);
        terminal_contexts.push(TerminalContext {
            terminal_id: format!("term-{i:03}"),
            core_id: "core-local".into(),
            terminal: format!("pty-{i:03}"),
            cwd: Some(root.into()),
            directory_root: Some(root.into()),
            git: Some(TerminalGitWorktree {
                root: root.into(),
                sync: TerminalGitSync::Ready,
            }),
            project_id: Some(project_id.into()),
            card_id: None,
            worktree_id: None,
            branch: Some("main".into()),
            dirty: i % 2 == 0,
            additions: 12,
            deletions: 3,
            ahead: 1,
            behind: 0,
        });
    }

    // One unrelated terminal in proj-2 for unrelated-heartbeat churn testing.
    let unrelated_term: TerminalEntry = serde_json::from_value(json!({
        "id": "term-other-proj",
        "conversation_id": Value::Null,
        "number": 999_u64,
        "name": "Background heartbeat shell",
        "runtime": {
            "core_id": "core-local",
            "terminal": "pty-other",
            "state": "running",
            "connection": "connected",
            "agent_status": "working",
            "agent_turn": 1_u64,
        },
        "created_at": now_ms.saturating_sub(1_800_000),
    }))
    .expect("unrelated terminal");
    terminals.push(unrelated_term);
    terminal_contexts.push(TerminalContext {
        terminal_id: "term-other-proj".into(),
        core_id: "core-local".into(),
        terminal: "pty-other".into(),
        cwd: Some("/tmp/sim-repo-b".into()),
        directory_root: Some("/tmp/sim-repo-b".into()),
        git: None,
        project_id: Some("proj-2".into()),
        card_id: None,
        worktree_id: None,
        branch: None,
        dirty: false,
        additions: 0,
        deletions: 0,
        ahead: 0,
        behind: 0,
    });

    let mut host_summaries = std::collections::BTreeMap::new();
    let local_host = HostSummary {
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
            platform: "macos".into(),
        },
        active_agents: 0,
        max_agents: 4,
        project_count: 2,
        reconnect_count: 0,
        last_synced_at: Some(now_ms),
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    };
    host_summaries.insert("local".into(), local_host);

    Snapshot {
        client: canban_types::ClientSnapshotMeta {
            host_summaries,
            ..Default::default()
        },
        projects: vec![proj1, proj2],
        cards,
        card_summaries,
        worktrees,
        terminals,
        terminal_contexts,
        ..Default::default()
    }
}

fn card_title(i: usize) -> String {
    format!("Implement deterministic feature #{i:03}")
}

fn review_file_path(i: usize) -> String {
    format!("base_{i:02}.txt")
}

fn measure_surface(
    world: &mut SimWorld,
    seed: u64,
    now_ms: u64,
    scale: usize,
    page: &'static str,
) -> Result<(usize, usize)> {
    let git = if page == "review" {
        Some(GitFixture::new(
            world,
            &format!("review-scale-{scale}"),
            6 * scale,
        )?)
    } else {
        None
    };
    let snapshot = git.as_ref().map_or_else(
        || build_fixture(scale, now_ms),
        |git| git.snapshot(scale, now_ms),
    );
    let initial_page = if git.is_some() { "board" } else { page };
    let mut s = PerfSession::new(now_ms, seed, snapshot.clone(), initial_page, true)?;
    if let Some(git) = &git {
        s.navigate("review")?;
        git.drain(world, &mut s)?;
        let first = review_file_path(0);
        let tail = review_file_path(6 * scale - 1);
        for label in [
            format!("Unstage file {first}"),
            format!("Stage file {tail}"),
        ] {
            ensure!(
                s.mounted.node(&label).is_some(),
                "Review {scale}x missing {label}; labels={:?}",
                s.mounted
                    .nodes
                    .values()
                    .filter_map(|n| n.label.as_deref())
                    .filter(|l| l.contains(" file "))
                    .take(12)
                    .collect::<Vec<_>>()
            );
        }
        for text in [
            format!("Staged ({})", 3 * scale),
            format!("Unstaged ({})", 3 * scale),
            "fixture base 00".into(),
        ] {
            ensure!(
                s.mounted.text(&text),
                "Review {scale}x fixture missing {text:?}"
            );
        }
    }
    if page == "board" {
        ensure!(s.mounted.text(&card_title(0)), "empty Board fixture");
    }

    let live = s.mounted.live_nodes();
    let idle = s.pump()?;
    ensure!(
        idle.structural() == 0,
        "{page} idle structural work: {idle:?}"
    );
    let clock = s.tick_clock(5_000)?;
    let mut snapshot = snapshot;
    let ctx = snapshot.terminal_contexts.last_mut().unwrap();
    ctx.branch = Some("foreign-branch".into());
    ctx.dirty = true;
    let foreign_terminal = s.apply_snapshot(snapshot.clone())?;
    ensure!(
        s.read(|ui| ui.snapshot.with(
            |s| s.terminal_contexts.last().unwrap().branch.as_deref() == Some("foreign-branch")
        ))?,
        "foreign Terminal context failed to hydrate"
    );
    let foreign = snapshot.cards.last_mut().unwrap();
    foreign.revision += 1;
    foreign.body = "Updated foreign body".into();
    let foreign_card = s.apply_snapshot(snapshot)?;
    let mut interaction = match page {
        "board" => {
            let mut ops = s.act(|ui| ui.show_search(true))?;
            ops.add_assign(&s.act(|ui| ui.show_search(false))?);
            ops
        }
        "review" => {
            let (section, idx) = if scale == 1 {
                ("unstaged", 5)
            } else {
                ("staged", 8)
            };
            let target = review_file_path(idx);
            let expected = format!("fixture base {idx:02}");
            let focus_key = format!("{section}\0{target}");
            let mut ops = s.act(move |ui| review::focus_file(ui, focus_key))?;
            if let Some(ref git) = git {
                ops.add_assign(&git.drain(world, &mut s)?);
            }
            ensure!(
                s.mounted.text(&expected),
                "Review {scale}x target file {target} did not reveal its hunk"
            );
            ops
        }
        _ => unreachable!(),
    };
    if let Some(git) = git {
        interaction.add_assign(&git.drain(world, &mut s)?);
    }
    s.idle()?;
    for (kind, counts, max) in [
        ("clock", &clock, 20),
        ("foreign-terminal", &foreign_terminal, 40),
        ("foreign-card", &foreign_card, 40),
    ] {
        ensure!(
            counts.structural() <= max
                && counts.inserts + counts.removes <= max
                && counts.set_attrs <= 250,
            "{page} {scale}x {kind} churn: {counts:?}"
        );
    }
    ensure!(
        interaction.structural() <= 1200 && interaction.set_attrs <= 6000,
        "{page} {scale}x interaction churn: {interaction:?}"
    );
    println!(
        "{page:9} {scale}x nodes={live} clock={clock:?} foreign_terminal={foreign_terminal:?} foreign_card={foreign_card:?} interaction={interaction:?}"
    );
    world.hit(&format!("ui_perf_async.{page}_fixture_{scale}x"));
    let counts = s.mounted.counts;
    for quantity in [
        live,
        counts.creates,
        counts.deletes,
        counts.inserts,
        counts.removes,
        counts.set_attrs,
    ] {
        world.trace.mix_u64(quantity as u64);
    }
    Ok((live, interaction.structural()))
}

fn board_regression(world: &mut SimWorld, now_ms: u64, seed: u64) -> Result<()> {
    let mut fixture = build_fixture(1, now_ms);
    let mut s = PerfSession::new(now_ms, seed, fixture.clone(), "board", true)?;
    let board_row = |s: &PerfSession, number: usize| -> Result<NodeId> {
        let prefix = format!("Card #{} {}", number + 1, card_title(number));
        s.mounted
            .order
            .iter()
            .copied()
            .find(|id| {
                s.mounted
                    .label_of(*id)
                    .is_some_and(|label| label.starts_with(&prefix))
            })
            .with_context(|| format!("Board row missing {prefix}"))
    };
    let source = board_row(&s, 0)?;
    let destination = board_row(&s, 1)?;
    let origin = s.core.measure(source).context("Board source layout")?.page;
    let target = s
        .core
        .measure(destination)
        .context("Board destination layout")?
        .page;
    let origin = point(origin.x + px(24.), origin.y + px(18.));
    let translation = point(target.x + px(24.) - origin.x, target.y + px(8.) - origin.y);
    s.event(
        source,
        EventKind::PressDown,
        &EventPayload::Press(nsh_core::PressEvent {
            page_position: origin,
            position: point(px(24.), px(18.)),
            clicks: 1,
            ..Default::default()
        }),
    )?;
    let pan = |translation| EventPayload::Pan {
        origin,
        translation,
        velocity_x: 0.,
        velocity_y: 0.,
        value_x: None,
        value_y: None,
    };
    s.event(source, EventKind::PanStart, &pan(point(px(0.), px(0.))))?;
    let ghost = s
        .mounted
        .visible_text_node(&card_title(0))
        .context("drag ghost did not appear")?;
    let column = s
        .mounted
        .visible_text_node("In Progress")
        .context("Board column missing")?;
    fixture.projects[0]
        .github
        .as_mut()
        .context("GitHub source fixture")?
        .synced_at = Some(now_ms + 1);
    s.apply_snapshot(fixture)?;
    ensure!(
        s.read(move |ui| ui
            .current_project()
            .and_then(|p| p.github)
            .and_then(|gh| gh.synced_at)
            == Some(now_ms + 1))?,
        "GitHub sync metadata did not hydrate"
    );
    ensure!(
        board_row(&s, 0)? == source
            && board_row(&s, 1)? == destination
            && s.mounted.visible_text_node("In Progress") == Some(column)
            && s.mounted.visible_text_node(&card_title(0)) == Some(ghost),
        "Board metadata rebuild interrupted a real drag"
    );
    s.event(source, EventKind::PanEnd, &pan(translation))?;
    let movement = s.request("card.move")?;
    ensure!(
        movement.params["card_id"] == "card-000"
            && movement.params["revision"] == 1
            && movement.params["stage"] == "in_progress"
            && movement.params["before_card_id"] == "card-001",
        "wrong ranked drop payload: {}",
        movement.params
    );
    let pending_x = s
        .core
        .measure(board_row(&s, 0)?)
        .context("pending row")?
        .page
        .x;
    ensure!(
        pending_x == target.x,
        "dragged card did not move to target column while RPC held"
    );
    s.respond(movement, Err(anyhow!("rejected ranked drop")))?;
    let rolled_back = s
        .core
        .measure(board_row(&s, 0)?)
        .context("rolled-back row")?
        .page
        .x;
    ensure!(
        rolled_back == origin.x - px(24.),
        "ranked drop rejection left optimistic column active"
    );
    s.idle()?;
    world.hit("ui_perf_async.board_drag_metadata_and_rejection");
    Ok(())
}

fn review_regressions(world: &mut SimWorld, now_ms: u64, seed: u64) -> Result<()> {
    let git = GitFixture::new(world, "review-async", 6)?;
    let mut s = PerfSession::new(now_ms, seed, git.snapshot(1, now_ms), "board", true)?;
    s.navigate("review")?;
    git.drain(world, &mut s)?;
    let hunk = s
        .mounted
        .visible_text_node("fixture base 00")
        .context("initial Review hunk missing")?;
    // Exercise the supported refs fallback with a settled compare response.
    s.act(|ui| {
        ui.review_state.compare_data.update(|data| {
            data.as_object_mut().unwrap().remove("status_files");
        })
    })?;
    let hunk = s
        .mounted
        .visible_text_node("fixture base 00")
        .unwrap_or(hunk);
    let ops = s.act(|ui| {
        ui.review_state.refs_data.update(|data| {
            data["ahead"] = json!(9);
            data["status_files"][0]["worktree_code"] = json!("R");
        })
    })?;
    ensure!(
        s.read(|ui| ui.review_state.refs_data.with(|data| data["ahead"] == 9))?
            && s.mounted.visible_text_node("fixture base 00") == Some(hunk),
        "refs-only update remounted diff content: {ops:?}"
    );
    world.hit("ui_perf_async.review_refs_identity");

    s.press("Stage file base_01.txt")?;
    let stage = s.request("git.stage")?;
    ensure!(
        stage.params["paths"] == json!(["base_01.txt"]) && stage.params["all"] == false,
        "wrong stage target: {}",
        stage.params
    );
    ensure!(
        s.mounted.node("Staging base_01.txt").is_some()
            && s.mounted
                .node("Stage file base_03.txt")
                .is_some_and(|id| s.mounted.is_disabled(id))
            && s.mounted
                .visible_text_node("+ Stage All")
                .is_some_and(|id| s.mounted.is_disabled(id))
            && s.mounted
                .node("Unstage file base_00.txt")
                .is_some_and(|id| !s.mounted.is_disabled(id)),
        "Stage did not disable matching controls while preserving row-specific feedback"
    );
    let sibling = s.mounted.node("Stage file base_03.txt").unwrap();
    ensure!(
        !s.core.listens(sibling, EventKind::Press),
        "disabled sibling still exposes a Stage press"
    );
    s.idle()?;
    s.respond(stage, Err(anyhow!("rejected stage")))?;
    ensure!(
        s.mounted.node("Stage file base_01.txt").is_some()
            && s.read(|ui| ui
                .operation_error
                .get_untracked()
                .contains("rejected stage"))?,
        "Stage rejection did not restore control and report error"
    );
    s.press("Stage file base_01.txt")?;
    let stage = s.request("git.stage")?;
    let receipt = git.call(world, &stage)?;
    s.respond(stage, Ok(receipt))?;
    git.drain(world, &mut s)?;
    ensure!(
        s.mounted.node("Unstage file base_01.txt").is_some(),
        "accepted stage did not hydrate"
    );
    s.press("Unstage file base_01.txt")?;
    let unstage = s.request("git.unstage")?;
    ensure!(
        s.mounted.node("Unstaging base_01.txt").is_some()
            && s.mounted
                .node("Unstage file base_00.txt")
                .is_some_and(|id| s.mounted.is_disabled(id))
            && s.mounted
                .visible_text_node("− Unstage All")
                .is_some_and(|id| s.mounted.is_disabled(id)),
        "Unstage did not disable matching controls while preserving row-specific feedback"
    );
    s.respond(unstage, Err(anyhow!("rejected unstage")))?;
    world.hit("ui_perf_async.review_stage_pending_and_outcomes");

    s.act(|ui| review::select_git_pair(ui, "HEAD", "STAGED"))?;
    s.mounted.no_flash(&[
        "No file changes",
        "Working tree is clean",
        "Working tree clean",
    ])?;
    ensure!(
        s.mounted.text("Loading diff…"),
        "warm uncached comparison did not show loading"
    );
    let compare = s.request("git.compare")?;
    ensure!(
        compare.params["compare"] == "STAGED" || compare.params["compare_ref"] == "STAGED",
        "wrong same-checkout compare request: {}",
        compare.params
    );
    let result = git.call(world, &compare)?;
    s.respond(compare, Ok(result))?;
    s.mounted
        .no_flash(&["No file changes", "Working tree is clean"])?;
    ensure!(
        s.mounted.text("fixture base 00") && !s.mounted.text("Loading diff…"),
        "warm comparison did not resolve"
    );
    world.hit("ui_perf_async.review_warm_loading");

    let checkout_a = git.worktrees[0].path.clone();
    s.act(move |ui| review::git_ops::select_checkout(ui, checkout_a))?;
    let mut late = Vec::new();
    for request in s.requests() {
        if request.method == "git.compare" {
            late.push(request);
        } else {
            let value = git.call(world, &request)?;
            s.respond(request, Ok(value))?;
        }
    }
    late.extend(s.requests());
    ensure!(
        late.iter()
            .any(|r| r.method == "git.compare" && r.params["cwd"] == git.worktrees[0].path),
        "checkout A compare was not held"
    );
    let checkout_b = git.worktrees[1].path.clone();
    s.act(move |ui| review::git_ops::select_checkout(ui, checkout_b))?;
    git.drain(world, &mut s)?;
    let b = s
        .mounted
        .visible_text_node("fixture beta 00")
        .context("checkout B hunk did not mount")?;
    for request in late {
        let value = git.call(world, &request)?;
        s.respond(request, Ok(value))?;
        ensure!(
            s.mounted.visible_text_node("fixture beta 00") == Some(b)
                && !s.mounted.text("fixture alpha 00"),
            "stale checkout A changed B's diff"
        );
    }
    s.idle()?;
    world.hit("ui_perf_async.review_stale_checkout");
    Ok(())
}

fn startup_regressions(world: &mut SimWorld, now_ms: u64, seed: u64) -> Result<()> {
    let (page, loading, forbidden, hydrated) = (
        "board",
        "Loading workspace…",
        &["Create a Project"][..],
        "Implement deterministic feature #000",
    );
    let mut s = PerfSession::new(now_ms, seed, Snapshot::default(), page, false)?;
    s.mounted.no_flash(forbidden)?;
    ensure!(
        s.mounted.text(loading),
        "{page} missing startup state {loading:?}"
    );
    let fixture = build_fixture(1, now_ms);
    s.act(move |ui| {
        batch(|| {
            ui.project.set("proj-1".into());
            ui.accept_snapshot(fixture);
            ui.snapshot_ready.set(true);
        })
    })?;
    s.mounted.no_flash(forbidden)?;
    ensure!(
        s.mounted.text(hydrated),
        "{page} did not hydrate to {hydrated:?}"
    );
    s.idle()?;
    world.hit(&format!("ui_perf_async.{page}_startup"));
    Ok(())
}

fn surface_switch_retention(world: &mut SimWorld, now_ms: u64, seed: u64) -> Result<()> {
    let git = GitFixture::new(world, "surface-switch", 6)?;
    let mut session = PerfSession::new(now_ms, seed, git.snapshot(1, now_ms), "board", true)?;
    let surfaces = [
        ("board", "Implement deterministic feature #000"),
        ("review", "fixture base 00"),
    ];
    let mut baseline = [0; 2];
    for round in 0..5 {
        for (index, (page, content)) in surfaces.iter().enumerate() {
            session.navigate(page)?;
            if *page == "review" {
                git.drain(world, &mut session)?;
            }
            // Let exit transitions and any delayed cleanup finish on the manual clock.
            session.tick_clock(1_000)?;
            ensure!(
                session.mounted.text(content),
                "round {round}: {page} did not mount"
            );
            session.idle()?;
            let live = session.mounted.live_nodes();
            if round == 1 {
                baseline[index] = live;
            } else if round > 1 {
                ensure!(
                    live == baseline[index],
                    "round {round}: {page} retained {live} live nodes; warm baseline was {}",
                    baseline[index]
                );
            }
            world.trace.mix_u64(live as u64);
        }
    }
    println!("Surface switch retained nodes after warm-up: {baseline:?}");
    world.hit("ui_perf_async.surface_switch_retention");
    Ok(())
}

fn build_optimistic_fixture(now_ms: u64) -> Snapshot {
    let mut snap = build_fixture(1, now_ms);
    let template_card = snap.cards[0].clone();
    let mk_card = |id: &str, title: &str, resolved: bool| {
        let mut c = template_card.clone();
        c.id = id.into();
        c.project_id = "proj-1".into();
        c.title = title.into();
        c.stage = "todo".into();
        c.archived_at = None;
        c.removed_at = None;
        c.hold_auto_merge = false;
        c.revision = 1;
        c.resolution = resolved.then(|| CardResolution {
            resolved_at: now_ms.saturating_sub(1_000),
            kind: "manual".into(),
            reason: None,
            actor: "user".into(),
        });
        c
    };
    let mut restore_card = mk_card("card-opt-restore", "Restore target", false);
    restore_card.archived_at = Some(now_ms.saturating_sub(500));
    snap.cards.extend([
        mk_card("card-opt-archive", "Archive target", false),
        restore_card,
        mk_card("card-opt-remove", "Remove target", false),
        mk_card("card-opt-move", "Move target", false),
        mk_card("card-opt-resolve", "Resolve target", false),
        mk_card("card-opt-reopen", "Reopen target", true),
        mk_card("card-opt-hold", "Hold auto-merge target", false),
        mk_card("card-opt-assign", "Assign target", false),
        mk_card("card-opt-update", "Original Update Title", false),
        mk_card("card-opt-read", "Unread Card", false),
        mk_card("card-opt-read-all", "Unread All Card", false),
    ]);

    let mk_thread =
        |id: &str, title: &str, last_seq: u64, read_seq: u64, unread: u64| ChatThreadSummary {
            id: id.into(),
            owner: ThreadOwner::Bot {
                bot_id: "main".into(),
            },
            scope_id: Some("proj-1".into()),
            bot_id: Some("main".into()),
            title: title.into(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms,
            last_sequence: last_seq,
            last_read_sequence: read_seq,
            unread_count: unread,
            has_unread_error: false,
            last_error: None,
            last_preview: Some("hello".into()),
            active_acp_state: None,
            active_orchestration: None,
            archived: false,
            external_channel: None,
            selected_worktree_path: None,
            created_at: now_ms,
        };
    snap.chat_threads = vec![
        mk_thread("thread-opt-archive", "Archive thread", 1, 1, 0),
        mk_thread("thread-opt-rename", "Original title", 1, 1, 0),
        mk_thread("thread-opt-delete", "Delete thread", 1, 1, 0),
        mk_thread("thread-opt-read", "Unread thread", 5, 2, 3),
        mk_thread("thread-opt-orch", "Orchestrator thread", 1, 1, 0),
        mk_thread("thread-opt-effort", "Effort thread", 1, 1, 0),
        mk_thread("thread-opt-settings", "Settings thread", 1, 1, 0),
    ];

    snap.pending_actions = vec![PendingAction {
        id: "act-opt-1".into(),
        host_id: "local".into(),
        kind: "bot_ask".into(),
        status: PendingActionStatus::Open,
        thread_id: "thread-opt-archive".into(),
        message_id: None,
        bot_id: Some("main".into()),
        scope_id: Some("proj-1".into()),
        resource_ref: None,
        acp_session_id: None,
        source_trust: SourceTrust::TrustedOwner,
        title: "Approve deployment?".into(),
        payload: json!({}),
        expires_at: None,
        created_at: now_ms,
        resolved_at: None,
        resolved_by: None,
        resolution_request_key: None,
        resolution: None,
        host_offline: false,
    }];

    let mk_bot = |id: &str, slug: &str, name: &str| Bot {
        id: id.into(),
        slug: slug.into(),
        name: name.into(),
        scope: BotScope::Specialist,
        scope_id: None,
        profile_id: "agy".into(),
        acp_agent: "agy".into(),
        model: None,
        mode: None,
        reasoning_effort: None,
        orchestrator: None,
        role_instruction: "Specialist".into(),
        enabled_toolsets: vec!["core".into()],
        permission_policy: PermissionPolicy::default(),
        external_bindings: Default::default(),
        enabled: true,
        builtin: false,
        created_at: now_ms,
        updated_at: now_ms,
    };
    snap.bots = vec![
        mk_bot("bot-opt-toggle", "toggle-bot", "Toggle Bot"),
        mk_bot("bot-opt-delete", "delete-bot", "Delete Bot"),
        mk_bot("bot-opt-acp", "acp-bot", "ACP Bot"),
        mk_bot("bot-opt-orch", "orch-bot", "Orch Bot"),
        mk_bot("bot-opt-settings", "settings-bot", "Settings Bot"),
    ];

    let mk_bot_sched = |id: &str, name: &str| BotSchedule {
        id: id.into(),
        bot_id: "bot-opt-toggle".into(),
        scope_id: Some("proj-1".into()),
        name: name.into(),
        cron: "0 9 * * *".into(),
        timezone: None,
        prompt: "Daily summary".into(),
        enabled: true,
        next_run_at: Some(now_ms + 60_000),
        last_run_at: None,
        last_status: None,
        created_at: now_ms,
        updated_at: now_ms,
    };
    snap.bot_schedules = vec![
        mk_bot_sched("bsched-opt-toggle", "Toggle Bot Schedule"),
        mk_bot_sched("bsched-opt-delete", "Delete Bot Schedule"),
    ];

    let mk_channel_acc = |id: &str, name: &str| ChannelAccountSummary {
        id: id.into(),
        platform: ChannelPlatform::Telegram,
        name: name.into(),
        bot_username: Some("sim_bot".into()),
        bot_user_id: Some("1001".into()),
        token_hint: Some("****1234".into()),
        app_id: None,
        app_token_hint: None,
        app_secret_hint: None,
        default_bot_id: "bot-opt-toggle".into(),
        policy: ChannelPolicyConfig::default(),
        status: ChannelAccountStatus::Connected,
        last_error: None,
        enabled: true,
        created_at: now_ms,
        updated_at: now_ms,
    };
    snap.channel_accounts = vec![
        mk_channel_acc("acc-opt-1", "Keep Account"),
        mk_channel_acc("acc-opt-delete", "Delete Account"),
    ];

    snap.channel_bindings = vec![ChannelBinding {
        id: "bind-opt-1".into(),
        account_id: "acc-opt-1".into(),
        bot_id: "bot-opt-toggle".into(),
        kind: ChannelBindingKind::default(),
        chat_id: None,
        topic_id: None,
        chat_title: None,
        policy_override: None,
        enabled: true,
        created_at: now_ms,
        updated_at: now_ms,
    }];

    snap.channel_pairings = vec![PairingRequest {
        id: "pair-opt-resolve".into(),
        account_id: "acc-opt-1".into(),
        platform: ChannelPlatform::Telegram,
        peer_user_id: "peer-1".into(),
        peer_chat_id: "chat-1".into(),
        peer_username: Some("alice".into()),
        peer_display_name: Some("Alice".into()),
        code: "123456".into(),
        status: PairingStatus::Pending,
        expires_at: now_ms + 300_000,
        created_at: now_ms,
        resolved_at: None,
    }];

    let mk_sched = |id: &str, rule_id: &str| ScheduleState {
        host_id: "local".into(),
        id: id.into(),
        project_id: "proj-1".into(),
        workflow_id: "wf-1".into(),
        workflow_name: "Daily Flow".into(),
        filename: "daily.yaml".into(),
        rule_id: rule_id.into(),
        cron: "0 9 * * *".into(),
        timezone: None,
        overlap: ScheduleOverlap::Skip,
        creates_card: true,
        starts_with_script: false,
        target_column: None,
        profile_id: None,
        enabled: true,
        last_scheduled_at: None,
        next_run_at: Some(now_ms + 60_000),
        last_run_id: None,
        run_count: 0,
        queued_triggers: 0,
        updated_at: now_ms,
    };
    snap.schedule_states = vec![
        mk_sched("sched-opt-toggle", "rule-toggle"),
        mk_sched("sched-opt-delete", "rule-delete"),
    ];
    snap.terminals.push(
        serde_json::from_value::<TerminalEntry>(json!({
            "id": "term-opt-rename",
            "number": 1,
            "name": "Old Shell",
            "created_at": now_ms,
        }))
        .expect("terminal fixture"),
    );
    snap
}

/// Exhaustive projection oracle over EVERY [`InFlightMutationKind`] variant.
/// Adding a new variant to `InFlightMutationKind` without updating this match
/// is a compile-time error.
fn assert_in_flight_kind_projected(
    kind: &InFlightMutationKind,
    entity_id: &str,
    snap: &Snapshot,
    phase: &str,
) -> Result<()> {
    match kind {
        InFlightMutationKind::CardUpdate { title, body } => ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == entity_id)
                .is_some_and(|c| c.title == *title && c.body == *body),
            "[{phase}] card.update not optimistically projected"
        ),
        InFlightMutationKind::CardArchive { .. } => ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == entity_id)
                .is_some_and(|c| c.archived_at.is_some()),
            "[{phase}] card.archive not optimistically projected"
        ),
        InFlightMutationKind::CardRestore => ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == entity_id)
                .is_some_and(|c| c.archived_at.is_none() && c.removed_at.is_none()),
            "[{phase}] card.restore not optimistically projected"
        ),
        InFlightMutationKind::CardRemove { .. } => ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == entity_id)
                .is_some_and(|c| c.removed_at.is_some()),
            "[{phase}] card.remove not optimistically projected"
        ),
        InFlightMutationKind::CardMove { stage } => ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == entity_id)
                .is_some_and(|c| c.stage == *stage),
            "[{phase}] card.move not optimistically projected"
        ),
        InFlightMutationKind::CardResolve { .. } => ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == entity_id)
                .is_some_and(|c| c.resolution.is_some()),
            "[{phase}] card.resolve not optimistically projected"
        ),
        InFlightMutationKind::CardReopen => ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == entity_id)
                .is_some_and(|c| c.resolution.is_none()),
            "[{phase}] card.reopen not optimistically projected"
        ),
        InFlightMutationKind::CardHoldAutoMerge { hold } => ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == entity_id)
                .is_some_and(|c| c.hold_auto_merge == *hold),
            "[{phase}] card.hold_auto_merge not optimistically projected"
        ),
        InFlightMutationKind::ThreadArchive { archived } => ensure!(
            snap.chat_threads
                .iter()
                .find(|t| t.id == entity_id)
                .is_some_and(|t| t.archived == *archived),
            "[{phase}] chat.thread.update(archive) not optimistically projected"
        ),
        InFlightMutationKind::ThreadRename { title } => ensure!(
            snap.chat_threads
                .iter()
                .find(|t| t.id == entity_id)
                .is_some_and(|t| t.title == *title),
            "[{phase}] chat.thread.update(rename) not optimistically projected"
        ),
        InFlightMutationKind::ThreadDelete => ensure!(
            !snap.chat_threads.iter().any(|t| t.id == entity_id),
            "[{phase}] chat.thread.delete not optimistically projected"
        ),
        InFlightMutationKind::ThreadMarkRead => ensure!(
            snap.chat_threads
                .iter()
                .find(|t| t.id == entity_id)
                .is_some_and(|t| t.unread_count == 0 && t.last_read_sequence >= t.last_sequence),
            "[{phase}] chat.mark_read not optimistically projected"
        ),
        InFlightMutationKind::ThreadOrchestrator { orchestrator } => ensure!(
            snap.chat_threads
                .iter()
                .find(|t| t.id == entity_id)
                .is_some_and(|t| t.orchestrator == *orchestrator),
            "[{phase}] chat.thread.update(orchestrator) not optimistically projected"
        ),
        InFlightMutationKind::ThreadEffort { reasoning_effort } => ensure!(
            snap.chat_threads
                .iter()
                .find(|t| t.id == entity_id)
                .is_some_and(|t| t.reasoning_effort == *reasoning_effort),
            "[{phase}] chat.thread.update(effort) not optimistically projected"
        ),
        InFlightMutationKind::ThreadWorktree {
            selected_worktree_path,
        } => ensure!(
            snap.chat_threads
                .iter()
                .find(|t| t.id == entity_id)
                .is_some_and(|t| t.selected_worktree_path == *selected_worktree_path),
            "[{phase}] chat.thread.update(selected_worktree_path) not optimistically projected"
        ),
        InFlightMutationKind::ThreadSettingsUpdate {
            title,
            acp_agent,
            acp_model,
            reasoning_effort,
            orchestrator,
        } => ensure!(
            snap.chat_threads
                .iter()
                .find(|t| t.id == entity_id)
                .is_some_and(|t| {
                    title.as_ref().is_none_or(|v| t.title == *v)
                        && acp_agent
                            .as_ref()
                            .is_none_or(|v| t.acp_agent.as_deref() == Some(v.as_str()))
                        && acp_model.as_ref().is_none_or(|v| t.acp_model == *v)
                        && reasoning_effort
                            .as_ref()
                            .is_none_or(|v| t.reasoning_effort == *v)
                        && orchestrator.as_ref().is_none_or(|v| t.orchestrator == *v)
                }),
            "[{phase}] chat.thread.update(settings) not optimistically projected"
        ),
        InFlightMutationKind::ActionResolve => ensure!(
            snap.pending_actions
                .iter()
                .find(|a| a.id == entity_id)
                .is_some_and(|a| a.status == PendingActionStatus::Resolved),
            "[{phase}] action.resolve not optimistically projected"
        ),
        InFlightMutationKind::BotToggle { enabled } => ensure!(
            snap.bots
                .iter()
                .find(|b| b.id == entity_id)
                .is_some_and(|b| b.enabled == *enabled),
            "[{phase}] bot.update(toggle) not optimistically projected"
        ),
        InFlightMutationKind::BotAcpConfig { acp_agent, .. } => ensure!(
            snap.bots
                .iter()
                .find(|b| b.id == entity_id)
                .is_some_and(|b| acp_agent.as_ref().is_none_or(|a| b.acp_agent == *a)),
            "[{phase}] bot.update(acp) not optimistically projected"
        ),
        InFlightMutationKind::BotOrchestrator { orchestrator } => ensure!(
            snap.bots
                .iter()
                .find(|b| b.id == entity_id)
                .is_some_and(|b| b.orchestrator == *orchestrator),
            "[{phase}] bot.update(orchestrator) not optimistically projected"
        ),
        InFlightMutationKind::BotSettingsUpdate {
            name,
            role_instruction,
            ..
        } => ensure!(
            snap.bots
                .iter()
                .find(|b| b.id == entity_id)
                .is_some_and(|b| b.name == *name && b.role_instruction == *role_instruction),
            "[{phase}] bot.update(settings) not optimistically projected"
        ),
        InFlightMutationKind::BotDelete => ensure!(
            !snap.bots.iter().any(|b| b.id == entity_id),
            "[{phase}] bot.delete not optimistically projected"
        ),
        InFlightMutationKind::BotScheduleToggle { enabled } => ensure!(
            snap.bot_schedules
                .iter()
                .find(|s| s.id == entity_id)
                .is_some_and(|s| s.enabled == *enabled),
            "[{phase}] bot.schedule.update(toggle) not optimistically projected"
        ),
        InFlightMutationKind::BotScheduleDelete => ensure!(
            !snap.bot_schedules.iter().any(|s| s.id == entity_id),
            "[{phase}] bot.schedule.delete not optimistically projected"
        ),
        InFlightMutationKind::ChannelBindingDelete => ensure!(
            !snap.channel_bindings.iter().any(|b| b.id == entity_id),
            "[{phase}] channel.binding.delete not optimistically projected"
        ),
        InFlightMutationKind::ChannelAccountDelete => ensure!(
            !snap.channel_accounts.iter().any(|a| a.id == entity_id),
            "[{phase}] channel.account.delete not optimistically projected"
        ),
        InFlightMutationKind::PairingResolve { approved } => ensure!(
            snap.channel_pairings
                .iter()
                .find(|p| p.id == entity_id)
                .is_some_and(|p| {
                    p.status
                        == if *approved {
                            PairingStatus::Approved
                        } else {
                            PairingStatus::Rejected
                        }
                }),
            "[{phase}] channel.pairing resolve not optimistically projected"
        ),
        InFlightMutationKind::ScheduleToggle { enabled } => ensure!(
            snap.schedule_states
                .iter()
                .find(|sc| sc.id == entity_id)
                .is_some_and(|sc| sc.enabled == *enabled),
            "[{phase}] schedule.toggle not optimistically projected"
        ),
        InFlightMutationKind::ScheduleDelete => ensure!(
            !snap.schedule_states.iter().any(|sc| sc.id == entity_id),
            "[{phase}] schedule.delete not optimistically projected"
        ),
        InFlightMutationKind::TerminalRename { name } => ensure!(
            snap.terminals
                .iter()
                .find(|t| t.id == entity_id)
                .is_some_and(|t| t.name == *name),
            "[{phase}] terminal.rename not optimistically projected"
        ),
        InFlightMutationKind::NotificationsRead { sequence, .. } => ensure!(
            snap.card_reads
                .iter()
                .find(|r| r.card_id == entity_id)
                .is_some_and(|r| r.sequence >= *sequence),
            "[{phase}] notifications.read not optimistically projected"
        ),
        InFlightMutationKind::NotificationsReadAll { reads } => ensure!(
            reads.iter().all(|(cid, _, seq)| snap
                .card_reads
                .iter()
                .find(|r| r.card_id == *cid)
                .is_some_and(|r| r.sequence >= *seq)),
            "[{phase}] notifications.read_all not optimistically projected"
        ),
        InFlightMutationKind::SnippetUpdate {
            title,
            body,
            scope,
            project_id,
            pinned,
        } => ensure!(
            snap.prompt_snippets
                .iter()
                .find(|s| s.id == entity_id)
                .is_some_and(|s| {
                    title.as_ref().is_none_or(|t| &s.title == t)
                        && body.as_ref().is_none_or(|b| &s.body == b)
                        && scope.is_none_or(|sc| s.scope == sc)
                        && project_id.as_ref().is_none_or(|pid| &s.project_id == pid)
                        && pinned.is_none_or(|p| s.pinned == p)
                }),
            "[{phase}] snippet.update not optimistically projected"
        ),
        InFlightMutationKind::SnippetDelete => ensure!(
            !snap.prompt_snippets.iter().any(|s| s.id == entity_id),
            "[{phase}] snippet.delete not optimistically projected"
        ),
        InFlightMutationKind::WorkflowQueueCancel => ensure!(
            !snap
                .queued_workflows
                .iter()
                .any(|q| q.thread_id == entity_id),
            "[{phase}] workflow.queue.cancel not optimistically projected"
        ),
        InFlightMutationKind::AutopilotTransition {
            project_id,
            status,
            pause_acknowledged,
        } => ensure!(
            snap.project_autopilots
                .iter()
                .find(|a| a.project_id == *project_id)
                .is_some_and(|a| {
                    status.is_none_or(|s| a.status == s)
                        && pause_acknowledged.is_none_or(|ack| a.pause_acknowledged == ack)
                }),
            "[{phase}] autopilot transition not optimistically projected"
        ),
    }
    Ok(())
}

fn optimistic_ux_and_desktop_invariants(
    world: &mut SimWorld,
    now_ms: u64,
    seed: u64,
) -> Result<()> {
    // 0. Verify `submission::immediate` covers every optimistic write method.
    for method in [
        "card.archive",
        "card.restore",
        "card.move",
        "card.resolve",
        "card.reopen",
        "card.hold_auto_merge",
        "card.update",
        "card.remove",
        "chat.thread.create",
        "chat.thread.update",
        "chat.thread.delete",
        "chat.mark_read",
        "action.resolve",
        "bot.update",
        "bot.delete",
        "bot.schedule.update",
        "bot.schedule.delete",
        "channel.account.delete",
        "channel.binding.upsert",
        "channel.binding.delete",
        "channel.pairing.approve",
        "channel.pairing.reject",
        "schedule.toggle",
        "schedule.delete",
        "schedule.run",
        "workflow.decide",
        "workflow.deliver",
    ] {
        ensure!(
            submission::immediate(method),
            "submission::immediate({method:?}) must be true for optimistic read-your-writes"
        );
    }

    let base_snap = build_optimistic_fixture(now_ms);
    let mut s = PerfSession::new(now_ms, seed, base_snap.clone(), "board", true)?;

    // Ensure `base_snapshot` inside `Ui` is populated via `accept_snapshot`.
    let init_snap = base_snap.clone();
    s.act(move |ui| ui.accept_snapshot(init_snap))?;

    // -------------------------------------------------------------------------
    // 1. TTFF = 0ms across ALL InFlightMutationKind variants + mid-RTT zero-flicker
    // -------------------------------------------------------------------------
    let sample_orch = Some(OrchestratorConfig {
        planner_model: Some("gpt-5".into()),
        planner_effort: Some("high".into()),
        worker_model: Some("gpt-5-mini".into()),
        worker_effort: Some("medium".into()),
    });
    let ops_to_begin: Vec<(&'static str, InFlightMutationKind)> = vec![
        (
            "card-opt-update",
            InFlightMutationKind::CardUpdate {
                title: "Optimistic Updated Title".into(),
                body: "Optimistic Updated Body".into(),
            },
        ),
        (
            "card-opt-archive",
            InFlightMutationKind::CardArchive {
                archived_at: now_ms + 10,
            },
        ),
        ("card-opt-restore", InFlightMutationKind::CardRestore),
        (
            "card-opt-remove",
            InFlightMutationKind::CardRemove {
                removed_at: now_ms + 13,
            },
        ),
        (
            "card-opt-move",
            InFlightMutationKind::CardMove {
                stage: "in_progress".into(),
            },
        ),
        (
            "card-opt-resolve",
            InFlightMutationKind::CardResolve {
                resolved_at: now_ms + 11,
            },
        ),
        ("card-opt-reopen", InFlightMutationKind::CardReopen),
        (
            "card-opt-hold",
            InFlightMutationKind::CardHoldAutoMerge { hold: true },
        ),
        (
            "thread-opt-archive",
            InFlightMutationKind::ThreadArchive { archived: true },
        ),
        (
            "thread-opt-rename",
            InFlightMutationKind::ThreadRename {
                title: "Renamed Optimistic".into(),
            },
        ),
        ("thread-opt-delete", InFlightMutationKind::ThreadDelete),
        ("thread-opt-read", InFlightMutationKind::ThreadMarkRead),
        (
            "thread-opt-orch",
            InFlightMutationKind::ThreadOrchestrator {
                orchestrator: sample_orch.clone(),
            },
        ),
        (
            "thread-opt-effort",
            InFlightMutationKind::ThreadEffort {
                reasoning_effort: Some("high".into()),
            },
        ),
        (
            "thread-opt-settings",
            InFlightMutationKind::ThreadSettingsUpdate {
                title: Some("Updated Settings Thread".into()),
                acp_agent: Some("codex".into()),
                acp_model: Some(Some("gpt-5".into())),
                reasoning_effort: Some(Some("medium".into())),
                orchestrator: Some(None),
            },
        ),
        ("act-opt-1", InFlightMutationKind::ActionResolve),
        (
            "bot-opt-toggle",
            InFlightMutationKind::BotToggle { enabled: false },
        ),
        (
            "bot-opt-acp",
            InFlightMutationKind::BotAcpConfig {
                acp_agent: Some("codex".into()),
                model: Some(Some("gpt-5".into())),
                reasoning_effort: Some(Some("high".into())),
                clear_orchestrator: true,
            },
        ),
        (
            "bot-opt-orch",
            InFlightMutationKind::BotOrchestrator {
                orchestrator: sample_orch.clone(),
            },
        ),
        (
            "bot-opt-settings",
            InFlightMutationKind::BotSettingsUpdate {
                name: "Renamed Settings Bot".into(),
                role_instruction: "Updated instructions".into(),
                acp_agent: Some("codex".into()),
                model: Some(Some("gpt-5".into())),
                reasoning_effort: Some(Some("medium".into())),
                orchestrator: Some(None),
            },
        ),
        ("bot-opt-delete", InFlightMutationKind::BotDelete),
        (
            "bsched-opt-toggle",
            InFlightMutationKind::BotScheduleToggle { enabled: false },
        ),
        ("bsched-opt-delete", InFlightMutationKind::BotScheduleDelete),
        ("bind-opt-1", InFlightMutationKind::ChannelBindingDelete),
        ("acc-opt-delete", InFlightMutationKind::ChannelAccountDelete),
        (
            "pair-opt-resolve",
            InFlightMutationKind::PairingResolve { approved: true },
        ),
        (
            "sched-opt-toggle",
            InFlightMutationKind::ScheduleToggle { enabled: false },
        ),
        ("sched-opt-delete", InFlightMutationKind::ScheduleDelete),
        (
            "term-opt-rename",
            InFlightMutationKind::TerminalRename {
                name: Some("Renamed Shell".into()),
            },
        ),
        (
            "card-opt-read",
            InFlightMutationKind::NotificationsRead {
                project_id: "proj-1".into(),
                sequence: 7,
            },
        ),
        (
            "notifications:all:proj-1",
            InFlightMutationKind::NotificationsReadAll {
                reads: vec![("card-opt-read-all".into(), "proj-1".into(), 9)],
            },
        ),
    ];

    let op_ids: Arc<Mutex<Vec<(&'static str, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let op_ids_rec = op_ids.clone();
    let ops_clone = ops_to_begin.clone();
    s.act(move |ui| {
        let mut recorded = op_ids_rec.lock().unwrap();
        for (entity_id, kind) in ops_clone {
            let op_id = ui.begin_in_flight(entity_id, kind);
            recorded.push((entity_id, op_id));
        }
    })?;

    let assert_all_projected = |snap: &Snapshot, phase: &str| -> Result<()> {
        for (entity_id, kind) in &ops_to_begin {
            assert_in_flight_kind_projected(kind, entity_id, snap, phase)?;
        }
        Ok(())
    };

    // Assert TTFF = 0ms: every entity is pending AND projected BEFORE any RPC reply!
    let expected_count = ops_to_begin.len();
    let expected_entities: Vec<&'static str> = ops_to_begin.iter().map(|(id, _)| *id).collect();
    let (count_t0, all_pending_t0, snap_t0) = s.read(move |ui| {
        let count = ui.in_flight_mutation_count();
        let all_pending = expected_entities
            .iter()
            .all(|id| ui.is_entity_pending_untracked(id));
        (count, all_pending, ui.snapshot.get_untracked())
    })?;
    ensure!(
        count_t0 == expected_count && all_pending_t0,
        "TTFF=0ms failed: expected {expected_count} pending in-flight mutations, got count={count_t0}, all_pending={all_pending_t0}"
    );
    assert_all_projected(&snap_t0, "ttff-0ms")?;
    world.hit("ui_perf_async.optimistic_ttff_0ms_all_mutations");

    // Mid-RTT stale poll injection: inject OLD unmutated server snapshot while all are in-flight.
    let stale_mid = base_snap.clone();
    s.act(move |ui| ui.accept_snapshot(stale_mid))?;
    let snap_after_mid_stale = s.read(|ui| ui.snapshot.get_untracked())?;
    assert_all_projected(&snap_after_mid_stale, "mid-rtt-stale-poll")?;

    // -------------------------------------------------------------------------
    // 2. Receipt handoff (InFlightMutations -> CommittedWrites) + post-receipt zero-flicker
    // -------------------------------------------------------------------------
    let recorded_ops = op_ids.lock().unwrap().clone();
    let base_for_receipts = base_snap.clone();
    s.act(move |ui| {
        // Record server receipts into Layer 2 (`CommittedWrites`) before finishing Layer 1 (`InFlightMutations`).
        let mut archived_card = base_for_receipts
            .cards
            .iter()
            .find(|c| c.id == "card-opt-archive")
            .unwrap()
            .clone();
        archived_card.archived_at = Some(now_ms + 10);
        archived_card.revision += 1;
        ui.record_committed_write("card.archive", &json!(archived_card), "local");

        let mut restored_card = base_for_receipts
            .cards
            .iter()
            .find(|c| c.id == "card-opt-restore")
            .unwrap()
            .clone();
        restored_card.archived_at = None;
        restored_card.removed_at = None;
        restored_card.revision += 1;
        ui.record_committed_write("card.restore", &json!(restored_card), "local");

        ui.record_committed_write(
            "card.remove",
            &json!({ "removed": true, "card_id": "card-opt-remove" }),
            "local",
        );

        let mut moved_card = base_for_receipts
            .cards
            .iter()
            .find(|c| c.id == "card-opt-move")
            .unwrap()
            .clone();
        moved_card.stage = "in_progress".into();
        moved_card.revision += 1;
        ui.record_committed_write("card.move", &json!(moved_card), "local");

        let mut resolved_card = base_for_receipts
            .cards
            .iter()
            .find(|c| c.id == "card-opt-resolve")
            .unwrap()
            .clone();
        resolved_card.resolution = Some(CardResolution {
            resolved_at: now_ms + 11,
            kind: "manual".into(),
            reason: None,
            actor: "user".into(),
        });
        resolved_card.revision += 1;
        ui.record_committed_write("card.resolve", &json!(resolved_card), "local");

        let mut reopened_card = base_for_receipts
            .cards
            .iter()
            .find(|c| c.id == "card-opt-reopen")
            .unwrap()
            .clone();
        reopened_card.resolution = None;
        reopened_card.revision += 1;
        ui.record_committed_write("card.reopen", &json!(reopened_card), "local");

        let mut held_card = base_for_receipts
            .cards
            .iter()
            .find(|c| c.id == "card-opt-hold")
            .unwrap()
            .clone();
        held_card.hold_auto_merge = true;
        held_card.revision += 1;
        ui.record_committed_write("card.hold_auto_merge", &json!(held_card), "local");

        let mut archived_thread = base_for_receipts
            .chat_threads
            .iter()
            .find(|t| t.id == "thread-opt-archive")
            .unwrap()
            .clone();
        archived_thread.archived = true;
        ui.record_committed_write(
            "chat.thread.update",
            &json!({ "thread": archived_thread }),
            "local",
        );

        let mut renamed_thread = base_for_receipts
            .chat_threads
            .iter()
            .find(|t| t.id == "thread-opt-rename")
            .unwrap()
            .clone();
        renamed_thread.title = "Renamed Optimistic".into();
        ui.record_committed_write(
            "chat.thread.update",
            &json!({ "thread": renamed_thread }),
            "local",
        );

        ui.record_committed_write(
            "chat.thread.delete",
            &json!({ "deleted": true, "thread_id": "thread-opt-delete" }),
            "local",
        );

        ui.record_committed_write(
            "chat.mark_read",
            &json!({ "read_cursor": { "thread_id": "thread-opt-read", "last_read_sequence": 5 } }),
            "local",
        );

        let mut resolved_action = base_for_receipts.pending_actions[0].clone();
        resolved_action.status = PendingActionStatus::Resolved;
        resolved_action.resolved_at = Some(now_ms + 12);
        ui.record_committed_write(
            "action.resolve",
            &json!({ "action": resolved_action }),
            "local",
        );

        let mut toggled_bot = base_for_receipts
            .bots
            .iter()
            .find(|b| b.id == "bot-opt-toggle")
            .unwrap()
            .clone();
        toggled_bot.enabled = false;
        toggled_bot.updated_at = now_ms + 12;
        ui.record_committed_write("bot.update", &json!({ "bot": toggled_bot }), "local");

        ui.record_committed_write(
            "bot.delete",
            &json!({ "deleted": true, "bot_id": "bot-opt-delete" }),
            "local",
        );

        let mut toggled_bot_sched = base_for_receipts
            .bot_schedules
            .iter()
            .find(|s| s.id == "bsched-opt-toggle")
            .unwrap()
            .clone();
        toggled_bot_sched.enabled = false;
        toggled_bot_sched.updated_at = now_ms + 12;
        ui.record_committed_write(
            "bot.schedule.update",
            &json!({ "schedule": toggled_bot_sched }),
            "local",
        );

        ui.record_committed_write(
            "bot.schedule.delete",
            &json!({ "deleted": true, "id": "bsched-opt-delete" }),
            "local",
        );

        ui.record_committed_write(
            "channel.binding.delete",
            &json!({ "deleted": true, "binding_id": "bind-opt-1" }),
            "local",
        );

        ui.record_committed_write(
            "channel.account.delete",
            &json!({ "deleted": true, "account_id": "acc-opt-delete" }),
            "local",
        );

        let mut approved_pairing = base_for_receipts
            .channel_pairings
            .iter()
            .find(|p| p.id == "pair-opt-resolve")
            .unwrap()
            .clone();
        approved_pairing.status = PairingStatus::Approved;
        approved_pairing.resolved_at = Some(now_ms + 12);
        ui.record_committed_write(
            "channel.pairing.approve",
            &json!({ "pairing": approved_pairing }),
            "local",
        );

        let mut toggled_sched = base_for_receipts
            .schedule_states
            .iter()
            .find(|sc| sc.id == "sched-opt-toggle")
            .unwrap()
            .clone();
        toggled_sched.enabled = false;
        toggled_sched.updated_at = now_ms + 12;
        ui.record_committed_write("schedule.toggle", &json!(toggled_sched), "local");

        ui.record_committed_write(
            "schedule.delete",
            &json!({
                "deleted": true,
                "project_id": "proj-1",
                "filename": "daily.yaml",
                "rule_id": "rule-delete",
            }),
            "local",
        );

        let mut updated_card = base_for_receipts
            .cards
            .iter()
            .find(|c| c.id == "card-opt-update")
            .unwrap()
            .clone();
        updated_card.title = "Optimistic Updated Title".into();
        updated_card.body = "Optimistic Updated Body".into();
        updated_card.revision += 1;
        ui.record_committed_write("card.update", &json!(updated_card), "local");

        let mut orch_thread = base_for_receipts
            .chat_threads
            .iter()
            .find(|t| t.id == "thread-opt-orch")
            .unwrap()
            .clone();
        orch_thread.orchestrator = sample_orch.clone();
        ui.record_committed_write(
            "chat.thread.update",
            &json!({ "thread": orch_thread }),
            "local",
        );

        let mut effort_thread = base_for_receipts
            .chat_threads
            .iter()
            .find(|t| t.id == "thread-opt-effort")
            .unwrap()
            .clone();
        effort_thread.reasoning_effort = Some("high".into());
        ui.record_committed_write(
            "chat.thread.update",
            &json!({ "thread": effort_thread }),
            "local",
        );

        let mut settings_thread = base_for_receipts
            .chat_threads
            .iter()
            .find(|t| t.id == "thread-opt-settings")
            .unwrap()
            .clone();
        settings_thread.title = "Updated Settings Thread".into();
        settings_thread.acp_agent = Some("codex".into());
        settings_thread.acp_model = Some("gpt-5".into());
        settings_thread.reasoning_effort = Some("medium".into());
        settings_thread.orchestrator = None;
        ui.record_committed_write(
            "chat.thread.update",
            &json!({ "thread": settings_thread }),
            "local",
        );

        let mut acp_bot = base_for_receipts
            .bots
            .iter()
            .find(|b| b.id == "bot-opt-acp")
            .unwrap()
            .clone();
        acp_bot.acp_agent = "codex".into();
        acp_bot.profile_id = "codex".into();
        acp_bot.model = Some("gpt-5".into());
        acp_bot.reasoning_effort = Some("high".into());
        acp_bot.orchestrator = None;
        acp_bot.updated_at = now_ms + 12;
        ui.record_committed_write("bot.update", &json!({ "bot": acp_bot }), "local");

        let mut orch_bot = base_for_receipts
            .bots
            .iter()
            .find(|b| b.id == "bot-opt-orch")
            .unwrap()
            .clone();
        orch_bot.orchestrator = sample_orch.clone();
        orch_bot.updated_at = now_ms + 12;
        ui.record_committed_write("bot.update", &json!({ "bot": orch_bot }), "local");

        let mut settings_bot = base_for_receipts
            .bots
            .iter()
            .find(|b| b.id == "bot-opt-settings")
            .unwrap()
            .clone();
        settings_bot.name = "Renamed Settings Bot".into();
        settings_bot.role_instruction = "Updated instructions".into();
        settings_bot.acp_agent = "codex".into();
        settings_bot.profile_id = "codex".into();
        settings_bot.model = Some("gpt-5".into());
        settings_bot.reasoning_effort = Some("medium".into());
        settings_bot.orchestrator = None;
        settings_bot.updated_at = now_ms + 12;
        ui.record_committed_write("bot.update", &json!({ "bot": settings_bot }), "local");

        let mut renamed_term = base_for_receipts
            .terminals
            .iter()
            .find(|t| t.id == "term-opt-rename")
            .unwrap()
            .clone();
        renamed_term.name = Some("Renamed Shell".into());
        ui.record_committed_write("terminal.rename", &json!(renamed_term), "local");

        ui.record_committed_write(
            "notifications.read",
            &json!({
                "id": "card-opt-read",
                "project_id": "proj-1",
                "card_id": "card-opt-read",
                "sequence": 7
            }),
            "local",
        );
        ui.record_committed_write(
            "notifications.read",
            &json!({
                "id": "card-opt-read-all",
                "project_id": "proj-1",
                "card_id": "card-opt-read-all",
                "sequence": 9
            }),
            "local",
        );

        for (_, op_id) in recorded_ops {
            ui.finish_in_flight(op_id, true, None);
        }
    })?;

    // Inject ANOTHER stale server snapshot after receipt handoff (CommittedWrites must hold!).
    let stale_post = base_snap.clone();
    s.act(move |ui| ui.accept_snapshot(stale_post))?;
    let (in_flight_after_ok, snap_after_post_stale) =
        s.read(|ui| (ui.in_flight_mutation_count(), ui.snapshot.get_untracked()))?;
    ensure!(
        in_flight_after_ok == 0,
        "expected 0 in-flight mutations after receipts, got {in_flight_after_ok}"
    );
    assert_all_projected(&snap_after_post_stale, "post-receipt-stale-poll")?;
    world.hit("ui_perf_async.optimistic_zero_flicker_monotonicity");

    // Feed a converged server snapshot reflecting all 22 mutations and verify CommittedWrites drains to 0.
    let converged_snap = snap_after_post_stale.clone();
    {
        let mut mirror_cw = CommittedWrites::default();
        let b = &base_snap;
        let mut c = b
            .cards
            .iter()
            .find(|c| c.id == "card-opt-archive")
            .unwrap()
            .clone();
        c.archived_at = Some(now_ms + 10);
        c.revision += 1;
        mirror_cw.record("card.archive", &json!(c), "local");

        let mut c = b
            .cards
            .iter()
            .find(|c| c.id == "card-opt-restore")
            .unwrap()
            .clone();
        c.archived_at = None;
        c.removed_at = None;
        c.revision += 1;
        mirror_cw.record("card.restore", &json!(c), "local");

        mirror_cw.record(
            "card.remove",
            &json!({ "removed": true, "card_id": "card-opt-remove" }),
            "local",
        );

        let mut c = b
            .cards
            .iter()
            .find(|c| c.id == "card-opt-move")
            .unwrap()
            .clone();
        c.stage = "in_progress".into();
        c.revision += 1;
        mirror_cw.record("card.move", &json!(c), "local");

        let mut c = b
            .cards
            .iter()
            .find(|c| c.id == "card-opt-resolve")
            .unwrap()
            .clone();
        c.resolution = Some(CardResolution {
            resolved_at: now_ms + 11,
            kind: "manual".into(),
            reason: None,
            actor: "user".into(),
        });
        c.revision += 1;
        mirror_cw.record("card.resolve", &json!(c), "local");

        let mut c = b
            .cards
            .iter()
            .find(|c| c.id == "card-opt-reopen")
            .unwrap()
            .clone();
        c.resolution = None;
        c.revision += 1;
        mirror_cw.record("card.reopen", &json!(c), "local");

        let mut c = b
            .cards
            .iter()
            .find(|c| c.id == "card-opt-hold")
            .unwrap()
            .clone();
        c.hold_auto_merge = true;
        c.revision += 1;
        mirror_cw.record("card.hold_auto_merge", &json!(c), "local");

        let mut t = b
            .chat_threads
            .iter()
            .find(|t| t.id == "thread-opt-archive")
            .unwrap()
            .clone();
        t.archived = true;
        mirror_cw.record("chat.thread.update", &json!({ "thread": t }), "local");

        let mut t = b
            .chat_threads
            .iter()
            .find(|t| t.id == "thread-opt-rename")
            .unwrap()
            .clone();
        t.title = "Renamed Optimistic".into();
        mirror_cw.record("chat.thread.update", &json!({ "thread": t }), "local");

        mirror_cw.record(
            "chat.thread.delete",
            &json!({ "deleted": true, "thread_id": "thread-opt-delete" }),
            "local",
        );
        mirror_cw.record(
            "chat.mark_read",
            &json!({ "read_cursor": { "thread_id": "thread-opt-read", "last_read_sequence": 5 } }),
            "local",
        );

        let mut a = b.pending_actions[0].clone();
        a.status = PendingActionStatus::Resolved;
        a.resolved_at = Some(now_ms + 12);
        mirror_cw.record("action.resolve", &json!({ "action": a }), "local");

        let mut bot = b
            .bots
            .iter()
            .find(|x| x.id == "bot-opt-toggle")
            .unwrap()
            .clone();
        bot.enabled = false;
        bot.updated_at = now_ms + 12;
        mirror_cw.record("bot.update", &json!({ "bot": bot }), "local");
        mirror_cw.record(
            "bot.delete",
            &json!({ "deleted": true, "bot_id": "bot-opt-delete" }),
            "local",
        );

        let mut bs = b
            .bot_schedules
            .iter()
            .find(|x| x.id == "bsched-opt-toggle")
            .unwrap()
            .clone();
        bs.enabled = false;
        bs.updated_at = now_ms + 12;
        mirror_cw.record("bot.schedule.update", &json!({ "schedule": bs }), "local");
        mirror_cw.record(
            "bot.schedule.delete",
            &json!({ "deleted": true, "id": "bsched-opt-delete" }),
            "local",
        );

        mirror_cw.record(
            "channel.binding.delete",
            &json!({ "deleted": true, "binding_id": "bind-opt-1" }),
            "local",
        );
        mirror_cw.record(
            "channel.account.delete",
            &json!({ "deleted": true, "account_id": "acc-opt-delete" }),
            "local",
        );

        let mut p = b
            .channel_pairings
            .iter()
            .find(|x| x.id == "pair-opt-resolve")
            .unwrap()
            .clone();
        p.status = PairingStatus::Approved;
        p.resolved_at = Some(now_ms + 12);
        mirror_cw.record("channel.pairing.approve", &json!({ "pairing": p }), "local");

        let mut sc = b
            .schedule_states
            .iter()
            .find(|x| x.id == "sched-opt-toggle")
            .unwrap()
            .clone();
        sc.enabled = false;
        sc.updated_at = now_ms + 12;
        mirror_cw.record("schedule.toggle", &json!(sc), "local");
        mirror_cw.record(
            "schedule.delete",
            &json!({
                "deleted": true,
                "project_id": "proj-1",
                "filename": "daily.yaml",
                "rule_id": "rule-delete",
            }),
            "local",
        );

        let mut converged_check = converged_snap.clone();
        mirror_cw.reconcile(&mut converged_check);
        ensure!(
            mirror_cw.pending_card_count() == 0
                && mirror_cw.pending_card_revisions().is_empty()
                && mirror_cw.pending_comment_count() == 0
                && mirror_cw.pending_deleted_comment_count() == 0
                && mirror_cw.pending_terminal_count() == 0
                && mirror_cw.pending_card_read_count() == 0
                && mirror_cw.pending_schedule_state_count() == 0
                && mirror_cw.pending_review_draft_count() == 0
                && mirror_cw.pending_worktree_count() == 0
                && mirror_cw.pending_env_update_count() == 0
                && mirror_cw.pending_chat_thread_count() == 0
                && mirror_cw.pending_bot_count() == 0
                && mirror_cw.pending_bot_schedule_count() == 0
                && mirror_cw.pending_action_count() == 0
                && mirror_cw.pending_channel_count() == 0,
            "CommittedWrites did not drain to 0 after converged server snapshot: cards={} schedules={} chat_threads={} bots={} bot_schedules={} actions={} channels={}",
            mirror_cw.pending_card_count(),
            mirror_cw.pending_schedule_state_count(),
            mirror_cw.pending_chat_thread_count(),
            mirror_cw.pending_bot_count(),
            mirror_cw.pending_bot_schedule_count(),
            mirror_cw.pending_action_count(),
            mirror_cw.pending_channel_count(),
        );
    }
    let converged_for_ui = converged_snap.clone();
    s.act(move |ui| ui.accept_snapshot(converged_for_ui))?;
    // Verify subsequent authoritative server edits are NOT clobbered by drained CommittedWrites.
    let mut post_converged = converged_snap.clone();
    if let Some(t) = post_converged
        .chat_threads
        .iter_mut()
        .find(|t| t.id == "thread-opt-rename")
    {
        t.title = "Server Post-Converge Title".into();
        t.last_message_at = now_ms + 50;
    }
    if let Some(c) = post_converged
        .cards
        .iter_mut()
        .find(|c| c.id == "card-opt-hold")
    {
        c.title = "Server Post-Converge Card Title".into();
        c.revision += 1;
    }
    s.act(move |ui| ui.accept_snapshot(post_converged))?;
    let snap_post_converged = s.read(|ui| ui.snapshot.get_untracked())?;
    ensure!(
        snap_post_converged
            .chat_threads
            .iter()
            .find(|t| t.id == "thread-opt-rename")
            .is_some_and(|t| t.title == "Server Post-Converge Title"),
        "drained CommittedWrites clobbered subsequent server chat thread update"
    );
    ensure!(
        snap_post_converged
            .cards
            .iter()
            .find(|c| c.id == "card-opt-hold")
            .is_some_and(|c| c.title == "Server Post-Converge Card Title"),
        "drained CommittedWrites clobbered subsequent server card update"
    );

    // -------------------------------------------------------------------------
    // 3. Rollback + Explicit Failure Notification Oracle
    // -------------------------------------------------------------------------
    let mut s_err = PerfSession::new(now_ms, seed + 1, base_snap.clone(), "board", true)?;
    let init_err_snap = base_snap.clone();
    s_err.act(move |ui| {
        ui.accept_snapshot(init_err_snap);
        ui.operation_error.set(String::new());
    })?;

    let err_ops: Arc<Mutex<Vec<(&'static str, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let err_ops_rec = err_ops.clone();
    s_err.act(move |ui| {
        let mut list = err_ops_rec.lock().unwrap();
        for (eid, kind) in [
            (
                "card-opt-archive",
                InFlightMutationKind::CardArchive {
                    archived_at: now_ms + 20,
                },
            ),
            ("thread-opt-delete", InFlightMutationKind::ThreadDelete),
            ("bot-opt-delete", InFlightMutationKind::BotDelete),
            ("bind-opt-1", InFlightMutationKind::ChannelBindingDelete),
            ("sched-opt-delete", InFlightMutationKind::ScheduleDelete),
        ] {
            list.push((eid, ui.begin_in_flight(eid, kind)));
        }
    })?;

    let pre_fail_count = s_err.read(|ui| ui.in_flight_mutation_count())?;
    ensure!(
        pre_fail_count == 5,
        "expected 5 in-flight ops before failure"
    );

    // Fail all 5 RPCs with explicit failure notices.
    let err_ops_to_fail = err_ops.lock().unwrap().clone();
    s_err.act(move |ui| {
        for (eid, op_id) in err_ops_to_fail {
            ui.finish_in_flight(op_id, false, Some(format!("RPC failed for {eid}")));
        }
    })?;

    let (post_fail_count, any_still_pending, err_msg, reverted_snap) = s_err.read(|ui| {
        let still_pending = [
            "card-opt-archive",
            "thread-opt-delete",
            "bot-opt-delete",
            "bind-opt-1",
            "sched-opt-delete",
        ]
        .iter()
        .any(|id| ui.is_entity_pending_untracked(id));
        (
            ui.in_flight_mutation_count(),
            still_pending,
            ui.operation_error.get_untracked(),
            ui.snapshot.get_untracked(),
        )
    })?;
    ensure!(
        post_fail_count == 0 && !any_still_pending,
        "failed mutations leaked pending state: count={post_fail_count}, still_pending={any_still_pending}"
    );
    ensure!(
        !err_msg.is_empty() && err_msg.contains("RPC failed"),
        "expected non-empty failure notice in ui.operation_error, got {err_msg:?}"
    );
    ensure!(
        s_err.mounted.text("RPC failed"),
        "expected visible failure notice banner to render in PerfMounted after failed async mutation"
    );
    ensure!(
        reverted_snap
            .cards
            .iter()
            .find(|c| c.id == "card-opt-archive")
            .is_some_and(|c| c.archived_at.is_none()),
        "failed card.archive did not cleanly revert to authoritative server state"
    );
    ensure!(
        reverted_snap
            .chat_threads
            .iter()
            .any(|t| t.id == "thread-opt-delete"),
        "failed chat.thread.delete did not cleanly restore thread"
    );
    ensure!(
        reverted_snap.bots.iter().any(|b| b.id == "bot-opt-delete"),
        "failed bot.delete did not cleanly restore bot"
    );
    ensure!(
        reverted_snap
            .channel_bindings
            .iter()
            .any(|b| b.id == "bind-opt-1"),
        "failed channel.binding.delete did not cleanly restore binding"
    );
    ensure!(
        reverted_snap
            .schedule_states
            .iter()
            .any(|sc| sc.id == "sched-opt-delete"),
        "failed schedule.delete did not cleanly restore schedule"
    );

    // Also verify `ui.notify_error` directly populates `ui.operation_error`.
    s_err.act(|ui| {
        ui.operation_error.set(String::new());
        ui.notify_error("explicit-notify-error-check");
    })?;
    let direct_err = s_err.read(|ui| ui.operation_error.get_untracked())?;
    ensure!(
        direct_err == "explicit-notify-error-check",
        "ui.notify_error did not set ui.operation_error: got {direct_err:?}"
    );
    ensure!(
        s_err.mounted.text("explicit-notify-error-check"),
        "ui.notify_error did not render visible error notice in PerfMounted"
    );

    // Verify standalone `InFlightMutations` + `CommittedWrites` unit-level contracts (no #[test]).
    let mut standalone_inflight = InFlightMutations::default();
    let op = standalone_inflight.begin(
        "thread-opt-archive",
        InFlightMutationKind::ThreadArchive { archived: true },
    );
    ensure!(standalone_inflight.is_entity_pending("thread-opt-archive"));
    ensure!(standalone_inflight.len() == 1);
    let mut standalone_snap = base_snap.clone();
    standalone_inflight.overlay(&mut standalone_snap);
    ensure!(
        standalone_snap
            .chat_threads
            .iter()
            .find(|t| t.id == "thread-opt-archive")
            .is_some_and(|t| t.archived),
        "standalone InFlightMutations::overlay failed"
    );
    ensure!(standalone_inflight.finish(op).is_some());
    ensure!(standalone_inflight.is_empty());

    let mut standalone_cw = CommittedWrites::default();
    standalone_cw.record(
        "chat.thread.delete",
        &json!({ "deleted": true, "thread_id": "thread-opt-delete" }),
        "local",
    );
    ensure!(standalone_cw.pending_chat_thread_count() == 1);
    // Verify CommittedWrites covers `chat.send`, `chat.steer`, and `chat.cancel` honestly:
    // online receipts overlay onto stale snapshots and reconcile to 0 on converged snapshots,
    // while `offline_queued: true` receipts do NOT pollute CommittedWrites.
    {
        let mut chat_cw = CommittedWrites::default();
        let send_msg = make_chat_msg(
            "thread-opt-read",
            9,
            "Committed send preview",
            ChatMessageStatus::Completed,
            now_ms,
        );
        // Offline-queued receipts must NOT create phantom CommittedWrites entries.
        chat_cw.record(
            "chat.send",
            &json!({ "offline_queued": true, "message": send_msg }),
            "local",
        );
        chat_cw.record(
            "chat.cancel",
            &json!({ "offline_queued": true, "cancelled": true, "thread_id": "thread-opt-read" }),
            "local",
        );
        ensure!(
            chat_cw.pending_chat_thread_count() == 0,
            "offline_queued chat receipts must not pollute CommittedWrites"
        );
        // Online `chat.send` with `assistant_message_id` overlays sequence, preview, and active ACP state.
        chat_cw.record(
            "chat.send",
            &json!({ "message": send_msg, "assistant_message_id": "asst-msg-10" }),
            "local",
        );
        ensure!(chat_cw.pending_chat_thread_count() == 1);
        let mut stale_chat = base_snap.clone();
        chat_cw.overlay(&mut stale_chat);
        let overlaid = stale_chat
            .chat_threads
            .iter()
            .find(|t| t.id == "thread-opt-read")
            .context("missing thread-opt-read in stale snapshot")?;
        ensure!(
            overlaid.last_sequence == 9
                && overlaid.last_preview.as_deref() == Some("Committed send preview")
                && overlaid
                    .active_acp_state
                    .is_some_and(canban_types::AcpSessionState::is_active),
            "CommittedWrites::overlay for chat.send did not project activity/streaming: {overlaid:?}"
        );
        // Online `chat.steer` advances sequence and keeps turn active.
        let steer_msg = make_chat_msg(
            "thread-opt-read",
            11,
            "Committed steer preview",
            ChatMessageStatus::Completed,
            now_ms + 20,
        );
        chat_cw.record(
            "chat.steer",
            &json!({ "message": steer_msg, "assistant_message_id": "asst-msg-12" }),
            "local",
        );
        let mut stale_steer = base_snap.clone();
        chat_cw.overlay(&mut stale_steer);
        let steered = stale_steer
            .chat_threads
            .iter()
            .find(|t| t.id == "thread-opt-read")
            .unwrap();
        ensure!(
            steered.last_sequence == 11
                && steered.last_preview.as_deref() == Some("Committed steer preview"),
            "CommittedWrites::overlay for chat.steer did not advance sequence/preview: {steered:?}"
        );
        // Online `chat.cancel` clears active_acp_state on stale snapshot and reconciles cleanly.
        chat_cw.record(
            "chat.cancel",
            &json!({ "cancelled": true, "thread_id": "thread-opt-read" }),
            "local",
        );
        let mut stale_cancel = stale_steer.clone();
        chat_cw.overlay(&mut stale_cancel);
        let cancelled = stale_cancel
            .chat_threads
            .iter()
            .find(|t| t.id == "thread-opt-read")
            .unwrap();
        ensure!(
            cancelled.active_acp_state.is_none(),
            "CommittedWrites::overlay for chat.cancel must clear active_acp_state"
        );
        // Converged server snapshot drains both chat_activity and chat_cancelled_turns to 0.
        let mut converged_chat = base_snap.clone();
        if let Some(t) = converged_chat
            .chat_threads
            .iter_mut()
            .find(|t| t.id == "thread-opt-read")
        {
            t.last_sequence = 11;
            t.active_acp_state = None;
        }
        chat_cw.reconcile(&mut converged_chat);
        ensure!(
            chat_cw.pending_chat_thread_count() == 0,
            "CommittedWrites for chat.send/steer/cancel did not drain to 0 on converged snapshot (remaining={})",
            chat_cw.pending_chat_thread_count()
        );
    }
    standalone_cw.record(
        "bot.delete",
        &json!({ "deleted": true, "bot_id": "bot-opt-delete" }),
        "local",
    );
    ensure!(standalone_cw.pending_bot_count() == 1);
    standalone_cw.record(
        "channel.binding.delete",
        &json!({ "deleted": true, "binding_id": "bind-opt-1" }),
        "local",
    );
    ensure!(standalone_cw.pending_channel_count() == 1);
    world.hit("ui_perf_async.optimistic_rollback_and_failure_notice");

    // -------------------------------------------------------------------------
    // 4. Desktop UX Invariants: DrawerTab::Channels + wide window files sidebar
    // -------------------------------------------------------------------------
    s_err.act(|ui| {
        chats_state::switch_drawer_tab(ui, DrawerTab::Channels);
        ui.narrow.set(false);
        ui.chats.sidebar_collapsed.set(false);
        files_sidebar::open_tab(ui, WorkbenchTab::Files);
    })?;
    let (drawer_tab, narrow, chats_collapsed) = s_err.read(|ui| {
        (
            ui.chats.drawer_tab.get_untracked(),
            ui.narrow.get_untracked(),
            ui.chats.sidebar_collapsed.get_untracked(),
        )
    })?;
    ensure!(
        drawer_tab == DrawerTab::Channels,
        "DrawerTab::Channels must be selectable, got {drawer_tab:?}"
    );
    ensure!(
        !narrow && !chats_collapsed,
        "opening files workbench sidebar on wide window (narrow={narrow}) must NOT collapse chats.sidebar_collapsed (chats_collapsed={chats_collapsed})"
    );
    world.hit("ui_perf_async.desktop_ux_invariants");
    Ok(())
}

/// Real End-to-End 15,000ms WAN-Latency Headless UI Test for `card.update`:
/// Mounts the real Board + Right Workbench `Task` tab (`card::render` / `drafts::save_card`),
/// simulates a 15,000ms WAN RPC delay, verifies t=0ms optimistic projection + edit-mode exit +
/// zero blocking of unrelated controls, verifies t=5,000ms stale snapshot zero-flicker,
/// verifies t=15,000ms `Ok` handoff to `CommittedWrites`, and verifies t=15,000ms `Err` rollback
/// with preserved user draft and failure toast.
fn wan_card_edit_optimistic_and_unblocked(
    world: &mut SimWorld,
    now_ms: u64,
    seed: u64,
) -> Result<()> {
    let mut snap = build_fixture(1, now_ms);
    let card_a: Card = serde_json::from_value(json!({
        "id": "card-wan-a",
        "project_id": "proj-1",
        "number": 501_u64,
        "title": "WAN Task Original Title",
        "body": "WAN Task Original Body",
        "board_order": 100_i64,
        "stage": "in_progress",
        "revision": 1_u64,
        "created_by": "main",
        "created_at": now_ms.saturating_sub(60_000),
        "updated_at": now_ms.saturating_sub(1_000),
    }))
    .expect("wan card A");
    let card_b: Card = serde_json::from_value(json!({
        "id": "card-wan-b",
        "project_id": "proj-1",
        "number": 502_u64,
        "title": "Unrelated Resolved Task B",
        "body": "Body B",
        "board_order": 200_i64,
        "stage": "done",
        "revision": 1_u64,
        "resolution": {
            "resolved_at": now_ms.saturating_sub(10_000),
            "kind": "manual",
            "reason": Value::Null,
            "actor": "user"
        },
        "created_by": "main",
        "created_at": now_ms.saturating_sub(60_000),
        "updated_at": now_ms.saturating_sub(1_000),
    }))
    .expect("wan card B");
    snap.cards.insert(0, card_b);
    snap.cards.insert(0, card_a.clone());

    let mut s = PerfSession::new_with_size(
        now_ms,
        seed + 41,
        snap.clone(),
        "board",
        true,
        (1440.0, 900.0),
    )?;
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    // Populate `base_snapshot` and open Card A in the Right Workbench `Task` tab.
    let init_snap = snap.clone();
    s.act(move |ui| {
        ui.accept_snapshot(init_snap);
        ui.open_card("card-wan-a".into());
    })?;
    for req in s.requests() {
        let reply = match req.method {
            "card.timeline" => json!({ "events": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }

    ensure!(
        s.mounted.text("WAN Task Original Title") && s.mounted.text("WAN Task Original Body"),
        "expected initial Card A title and body rendered in Right Workbench Task tab"
    );

    // 1. Click Edit -> modify title & body -> Save (hold RPC in flight for 15,000ms).
    s.press("Edit")?;
    s.act(|ui| {
        let key = "card:card-wan-a".to_owned();
        if let Some(mut d) = ui.drafts.with(|all| all.get(&key).cloned()) {
            d.title = "WAN Task Optimistic Title".into();
            d.body = "WAN Task Optimistic Body".into();
            canban_ui::drafts::put(ui, key, d);
        }
    })?;
    s.press("Save")?;

    // Find the in-flight `card.update` RPC and DO NOT reply yet (simulating 15,000ms WAN latency).
    let mut update_req = None;
    for req in s.requests() {
        if req.method == "card.update" {
            update_req = Some(req);
        } else {
            s.respond(req, Ok(json!({ "ok": true })))?;
        }
    }
    let update_req = update_req.context("Save did not dispatch card.update RPC")?;

    // At t=0ms (before RPC reply):
    // (a) Global `ui.pending` is true (proving an RPC is in flight),
    // (b) Edit mode closed immediately (`!editing`),
    // (c) New title & body are rendered immediately (Task tab + Card header + Board tile),
    // (d) Unrelated Archive button on Card B on the Board remains ENABLED (not disabled by global ui.pending!).
    let (global_pending, card_a_pending, card_b_pending, draft_editing) = s.read(|ui| {
        let editing = ui
            .drafts
            .with(|all| all.get("card:card-wan-a").is_some_and(|d| d.editing));
        (
            ui.pending.get_untracked(),
            ui.is_entity_pending_untracked("card-wan-a"),
            ui.is_entity_pending_untracked("card-wan-b"),
            editing,
        )
    })?;
    ensure!(
        global_pending && card_a_pending && !card_b_pending,
        "expected global_pending=true card_a_pending=true card_b_pending=false, got ({global_pending}, {card_a_pending}, {card_b_pending})"
    );
    ensure!(
        !draft_editing,
        "t=0ms: Save must close edit mode immediately without waiting for 15s WAN RTT"
    );
    ensure!(
        s.mounted.text("WAN Task Optimistic Title")
            && s.mounted.text("WAN Task Optimistic Body")
            && !s.mounted.text("WAN Task Original Body"),
        "t=0ms: optimistic title and body must appear immediately in rendered UI"
    );
    // Board tile (left of Right Workbench x < 800) must also show the optimistic title at t=0ms!
    let board_tile_has_new_title = s.mounted.order.iter().copied().any(|id| {
        s.mounted.visible(id)
            && s.mounted
                .text_of(id)
                .is_some_and(|t| t.contains("WAN Task Optimistic Title"))
            && s.mounted
                .abs_rect(id)
                .is_some_and(|(x, _, w, _)| w > 0.0 && x < 800.0)
    });
    ensure!(
        board_tile_has_new_title,
        "t=0ms: Board tile did not reflect optimistic CardUpdate title"
    );
    // Unrelated "Archive Card" button on Card B on the Board must remain enabled!
    let archive_btn = s
        .action_node("Archive Card")
        .context("expected Archive Card button on unrelated resolved Card B")?;
    ensure!(
        !s.mounted.is_disabled(archive_btn),
        "t=0ms: unrelated Archive Card button on Card B was disabled by global ui.pending during card.update on Card A"
    );

    // 2. At t=5,000ms: inject stale snapshot carrying old title/body -> ZERO flicker!
    s.clock
        .advance_to(s.clock.now() + Duration::from_millis(5_000));
    let stale_mid = snap.clone();
    s.act(move |ui| ui.accept_snapshot(stale_mid))?;
    s.mounted
        .no_flash(&["WAN Task Original Title", "WAN Task Original Body"])?;
    ensure!(
        s.mounted.text("WAN Task Optimistic Title") && s.mounted.text("WAN Task Optimistic Body"),
        "t=5,000ms: stale snapshot poll clobbered optimistic card.update projection"
    );

    // 3. At t=15,000ms (`Ok`): clean handoff to CommittedWrites, zero flicker!
    s.clock
        .advance_to(s.clock.now() + Duration::from_millis(10_000));
    let mut updated_card_v2 = card_a.clone();
    updated_card_v2.title = "WAN Task Optimistic Title".into();
    updated_card_v2.body = "WAN Task Optimistic Body".into();
    updated_card_v2.revision = 2;
    s.respond(update_req, Ok(json!(updated_card_v2)))?;
    s.mounted
        .no_flash(&["WAN Task Original Title", "WAN Task Original Body"])?;

    // Inject another stale poll (revision 1) after Ok -> CommittedWrites must hold revision 2!
    let stale_post = snap.clone();
    s.act(move |ui| ui.accept_snapshot(stale_post))?;
    s.mounted
        .no_flash(&["WAN Task Original Title", "WAN Task Original Body"])?;
    let (pending_after_ok, dirty_after_ok) = s.read(|ui| {
        let dirty = ui
            .drafts
            .with(|all| all.get("card:card-wan-a").is_some_and(|d| d.dirty()));
        (ui.is_entity_pending_untracked("card-wan-a"), dirty)
    })?;
    ensure!(
        !pending_after_ok && !dirty_after_ok,
        "t=15,000ms Ok: expected pending=false dirty=false, got ({pending_after_ok}, {dirty_after_ok})"
    );
    ensure!(
        s.mounted.text("WAN Task Optimistic Title") && s.mounted.text("WAN Task Optimistic Body"),
        "t=15,000ms Ok: CommittedWrites handoff lost updated title/body"
    );

    // 4. Repeat with `Err` at t=15,000ms: rollback + preserve draft + re-open edit mode + failure toast!
    //    Also clear `sidebar_focused` right before clicking Save (simulating editor blur /
    //    `workbench_ref.on_focus_out`) to prove clicking Save in the Right Workbench Task panel
    //    always dispatches `card.update` regardless of sidebar focus state.
    s.press("Edit")?;
    s.act(|ui| {
        let key = "card:card-wan-a".to_owned();
        if let Some(mut d) = ui.drafts.with(|all| all.get(&key).cloned()) {
            d.title = "WAN Failed Edit Title".into();
            d.body = "WAN Failed Edit Body".into();
            canban_ui::drafts::put(ui, key, d);
        }
        canban_ui::files::sidebar::set_focused(ui, false);
    })?;
    s.press("Save")?;

    let mut fail_req = None;
    for req in s.requests() {
        if req.method == "card.update" {
            fail_req = Some(req);
        } else {
            s.respond(req, Ok(json!({ "ok": true })))?;
        }
    }
    let fail_req = fail_req.context("second Save did not dispatch card.update RPC")?;

    // At t=0ms of second save: optimistic title/body shown and edit mode closed.
    ensure!(
        s.mounted.text("WAN Failed Edit Title") && s.mounted.text("WAN Failed Edit Body"),
        "second save t=0ms: optimistic title/body not rendered"
    );

    // Advance 15,000ms and fail the RPC.
    s.clock
        .advance_to(s.clock.now() + Duration::from_millis(15_000));
    s.respond(fail_req, Err(anyhow!("WAN gateway timeout 504")))?;

    let (rolled_back_card, draft_after_err, toast_msg) = s.read(|ui| {
        let card = ui
            .snapshot
            .with_untracked(|sn| sn.cards.iter().find(|c| c.id == "card-wan-a").cloned());
        let draft = ui.drafts.with(|all| all.get("card:card-wan-a").cloned());
        let toast = ui.toast.get_untracked();
        (card, draft, toast)
    })?;
    let rolled_back_card = rolled_back_card.context("card-wan-a missing after rollback")?;
    let draft_after_err = draft_after_err.context("draft missing after rollback")?;
    ensure!(
        rolled_back_card.title == "WAN Task Optimistic Title"
            && rolled_back_card.body == "WAN Task Optimistic Body",
        "t=15,000ms Err: card did not roll back to pre-edit state: title={:?} body={:?}",
        rolled_back_card.title,
        rolled_back_card.body
    );
    ensure!(
        draft_after_err.editing
            && draft_after_err.title == "WAN Failed Edit Title"
            && draft_after_err.body == "WAN Failed Edit Body"
            && !draft_after_err.error.is_empty(),
        "t=15,000ms Err: draft must re-open edit mode and preserve user edits with error message"
    );
    ensure!(
        toast_msg.contains("Failed to save task") && toast_msg.contains("504"),
        "t=15,000ms Err: expected failure toast containing 'Failed to save task' and '504', got {toast_msg:?}"
    );

    world.hit("ui_perf_async.wan_card_edit_optimistic_and_unblocked");
    Ok(())
}

/// Mechanical `MutationPolicy` exhaustiveness gate:
/// Ensures every mutating RPC method is explicitly classified in `submission::MUTATION_POLICIES`
/// with no duplicates, non-empty `ExplicitAsync` reasons, and every P0 interactive mutation
/// classified as `MutationPolicy::Optimistic`.
fn mutation_policy_exhaustiveness_gate(world: &mut SimWorld) -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for (method, policy) in submission::MUTATION_POLICIES {
        ensure!(
            seen.insert(*method),
            "duplicate method {method:?} in submission::MUTATION_POLICIES"
        );
        if let MutationPolicy::ExplicitAsync { reason } = policy {
            ensure!(
                !reason.trim().is_empty(),
                "ExplicitAsync policy for {method:?} must have a non-empty reason"
            );
        }
    }

    // Every P0 interactive mutation MUST be Optimistic.
    for method in [
        "card.update",
        "card.move",
        "card.archive",
        "card.restore",
        "card.remove",
        "card.resolve",
        "card.reopen",
        "card.hold_auto_merge",
        "comment.add",
        "comment.update",
        "comment.delete",
        "notifications.read",
        "notifications.read_all",
        "terminal.rename",
        "terminal.close",
        "chat.thread.update",
        "chat.thread.delete",
        "chat.mark_read",
        "chat.send",
        "chat.steer",
        "chat.cancel",
        "action.resolve",
        "bot.update",
        "bot.delete",
        "bot.schedule.update",
        "bot.schedule.delete",
        "channel.account.delete",
        "channel.binding.delete",
        "channel.pairing.approve",
        "channel.pairing.reject",
        "schedule.toggle",
        "schedule.delete",
    ] {
        ensure!(
            submission::mutation_policy(method) == Some(MutationPolicy::Optimistic),
            "interactive mutation {method:?} MUST be classified as MutationPolicy::Optimistic"
        );
    }

    // Every immediate and config_only write method MUST have an explicit MutationPolicy entry.
    for method in [
        "card.create",
        "card.update",
        "card.move",
        "card.archive",
        "card.restore",
        "card.remove",
        "card.resolve",
        "card.reopen",
        "card.hold_auto_merge",
        "card.continue",
        "comment.add",
        "comment.update",
        "comment.delete",
        "notifications.read",
        "notifications.read_all",
        "schedule.create",
        "schedule.toggle",
        "schedule.delete",
        "schedule.run",
        "schedule.trigger",
        "github.issue.add",
        "github.item.add",
        "github.pr.merge",
        "github.pr.refresh",
        "github.reference.add",
        "github.remote.review",
        "github.remote.comment.update",
        "github.remote.comment.delete",
        "github.notification.read",
        "github.notification.done",
        "github.auth.begin",
        "github.auth.cancel",
        "github.auth.disconnect",
        "github.cache.clear",
        "github.cli.login",
        "github.source.disconnect",
        "github.sync.request",
        "terminal.create",
        "terminal.rename",
        "terminal.close",
        "terminal.interrupt",
        "terminal.send",
        "review.ask",
        "review.ask.cancel",
        "review.send_agent",
        "review.draft.set",
        "review.draft.clear",
        "review.merge",
        "git.stage",
        "git.unstage",
        "git.commit",
        "git.push",
        "git.discard",
        "agent.open",
        "agent.interrupt",
        "agent.setup",
        "execution.retry",
        "configuration.open",
        "worktree.create",
        "worktree.promote",
        "worktree.remove",
        "env.save",
        "tag.create",
        "attachment.add",
        "project.create",
        "project.update",
        "project.archive",
        "project.restore",
        "project.agents",
        "project.github",
        "bot.create",
        "bot.update",
        "bot.delete",
        "bot.memory.update",
        "bot.schedule.create",
        "bot.schedule.update",
        "bot.schedule.delete",
        "acp.runtimes.set_default",
        "chat.thread.create",
        "chat.thread.update",
        "chat.thread.delete",
        "chat.send",
        "chat.steer",
        "chat.cancel",
        "chat.mark_read",
        "action.resolve",
        "channel.account.create",
        "channel.account.update",
        "channel.account.delete",
        "channel.account.test",
        "channel.account.verify",
        "channel.binding.upsert",
        "channel.binding.delete",
        "channel.pairing.approve",
        "channel.pairing.reject",
        "host.set_primary",
        "host.env.refresh",
        "config.agents.save",
        "config.reload",
        "scheduler.configure",
        "utilities.configure",
        "utilities.awake",
        "update.check",
        "update.install",
        "workflow.apply",
        "workflow.decide",
        "workflow.deliver",
        "workflow.start",
        "workflow.stop",
        "workflow.default.set",
        "workflow.default.reset",
    ] {
        ensure!(
            submission::mutation_policy(method).is_some(),
            "mutating RPC {method:?} is missing from submission::MUTATION_POLICIES"
        );
    }

    world.hit("ui_perf_async.mutation_policy_exhaustive");
    Ok(())
}

/// Regression coverage for:
/// (a) New-card modal explicit `Create` direct submit vs global `card_submit` popup gating,
/// (b) Right-sidebar focus robustness across non-code inputs/buttons, inline editor unmount,
///     sidebar keyboard shortcuts (`alt+2`), `main_ref` focus handoff, and sidebar close.
fn new_card_submit_and_sidebar_focus_regressions(
    world: &mut SimWorld,
    now_ms: u64,
    seed: u64,
) -> Result<()> {
    let snap = build_fixture_at(1, now_ms, "p1", "/tmp/sim-direct-submit");
    let first_card_id = snap
        .cards
        .first()
        .map(|c| c.id.clone())
        .context("expected at least one card in fixture")?;

    let mut s = PerfSession::new_with_size(
        now_ms,
        seed + 53,
        snap.clone(),
        "board",
        true,
        (1440.0, 900.0),
    )?;
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    // --- (a) New-card modal direct submit vs global shortcut gate ---
    let init_snap = snap.clone();
    s.act(move |ui| {
        ui.accept_snapshot(init_snap);
        ui.new_card();
    })?;
    let draft_key = s.read(|ui| {
        ensure_eq_or_none(ui.page.get_untracked() == "new-card").and_then(|_| {
            ui.drafts
                .with(|all| all.keys().find(|k| k.starts_with("new-card:")).cloned())
        })
    })?;
    let draft_key = draft_key.context("expected new-card draft key after ui.new_card()")?;

    let draft_key_fill = draft_key.clone();
    s.act(move |ui| {
        let mut d = ui
            .drafts
            .with(|all| all.get(&draft_key_fill).cloned())
            .unwrap_or_default();
        d.project_id = "p1".into();
        d.title = "Direct Submit Task".into();
        d.body = "Created with popup open".into();
        canban_ui::drafts::put(ui, draft_key_fill, d);
        canban_ui::utilities::open(ui, "card-project");
        files_sidebar::set_focused(ui, false);
    })?;

    let (popup_open, sidebar_focused_before) = s.read(|ui| {
        (
            canban_ui::utilities::is_open(ui),
            files_sidebar::is_focused(ui),
        )
    })?;
    ensure!(
        popup_open && !sidebar_focused_before,
        "expected utility_bar.popup non-empty and sidebar unfocused before submit checks"
    );

    // Global keyboard shortcut (`SUBMIT_KEY`) MUST remain gated by `utility_bar.popup`.
    let submit_stroke =
        nsh_core::keymap::Keystroke::parse_with(canban_ui::commands::shortcuts::SUBMIT_KEY, true)
            .context("invalid SUBMIT_KEY keystroke")?;
    if let nsh_core::keymap::KeyMatch::Fire(cmd_id) =
        s.mounted.keymap.find(submit_stroke, true, false)
    {
        s.event(
            nsh_core::ROOT_ID,
            EventKind::KeyCommand,
            &EventPayload::Value(nsh_core::PayloadValue::Number(cmd_id as f64)),
        )?;
    }
    let gated_rpcs: Vec<_> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "card.create")
        .collect();
    ensure!(
        gated_rpcs.is_empty(),
        "global card_submit shortcut must remain gated while utility_bar.popup is open"
    );

    // Explicit `Create` button MUST dispatch `card.create` directly even while
    // `utility_bar.popup` is non-empty and the sidebar is unfocused.
    s.press("Create")?;
    let mut create_req = None;
    for req in s.requests() {
        if req.method == "card.create" {
            create_req = Some(req);
        } else {
            s.respond(req, Ok(json!({ "ok": true })))?;
        }
    }
    let create_req = create_req.context("pressing Create did not dispatch card.create")?;
    ensure!(
        create_req.params["title"] == "Direct Submit Task"
            && create_req.params["body"] == "Created with popup open"
            && create_req.params["project_id"] == "p1",
        "unexpected card.create params: {:?}",
        create_req.params
    );

    // Double-submit protection while `card.create` is still pending:
    // `is_method_pending("card.create")` is true, so `Create` is mounted and disabled,
    // and a second press cannot dispatch a duplicate RPC.
    ensure!(
        s.read(|ui| ui.is_method_pending("card.create"))?,
        "expected card.create to be tracked as pending while in flight"
    );
    let create_label = s
        .mounted
        .order
        .iter()
        .copied()
        .find(|&id| {
            s.mounted.visible(id) && s.mounted.text_of(id).is_some_and(|t| t.trim() == "Create")
        })
        .context("expected mounted Create button while card.create is in flight")?;
    ensure!(
        s.mounted.is_disabled(create_label),
        "Create button must be disabled while card.create is in flight"
    );
    if let Some(create_btn) = s.action_node("Create") {
        let _ = s.event(create_btn, EventKind::Press, &EventPayload::None);
    }
    let duplicate_creates: Vec<_> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "card.create")
        .collect();
    ensure!(
        duplicate_creates.is_empty(),
        "Create button must not double-submit while card.create is pending"
    );

    // Complete `card.create` and verify draft cleanup.
    let mut created_card = snap.cards[0].clone();
    created_card.id = "card-created-direct".into();
    created_card.title = "Direct Submit Task".into();
    created_card.body = "Created with popup open".into();
    s.respond(create_req, Ok(json!(created_card)))?;
    let draft_key_check = draft_key.clone();
    let draft_still_present =
        s.read(move |ui| ui.drafts.with(|all| all.contains_key(&draft_key_check)))?;
    ensure!(
        !draft_still_present,
        "expected new-card draft to be cleared after successful card.create"
    );
    world.hit("ui_perf_async.new_card_direct_submit_with_popup_open");

    // --- (b) Right-sidebar focus robustness ---
    let card_to_open = first_card_id.clone();
    s.act(move |ui| {
        canban_ui::utilities::close(ui);
        ui.navigate("board");
        ui.open_card(card_to_open);
        files_sidebar::open_tab(ui, WorkbenchTab::Board);
    })?;
    for req in s.requests() {
        let reply = match req.method {
            "card.timeline" => json!({ "events": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }

    let (open_now, focused_now, tab_now) = s.read(|ui| {
        (
            files_sidebar::is_open(ui),
            files_sidebar::is_focused(ui),
            files_sidebar::active_tab(ui),
        )
    })?;
    ensure!(
        open_now && focused_now && tab_now == WorkbenchTab::Board,
        "expected sidebar open+focused on Board tab, got ({open_now}, {focused_now}, {tab_now:?})"
    );

    // Enter inline Task edit mode (`MarkdownInput`) inside the Right Workbench, focus an
    // input inside the workbench, then click `Close` to unmount the inline editor (which
    // fires `workbench_ref.on_focus_out`). `sidebar_focused` must stay true!
    s.press("Edit")?;
    let editor_node = s
        .mounted
        .order
        .iter()
        .copied()
        .find(|&id| {
            s.mounted.visible(id)
                && s.mounted
                    .abs_rect(id)
                    .is_some_and(|(x, _, w, h)| x >= 800.0 && w > 0.0 && h > 0.0)
                && s.mounted
                    .nodes
                    .get(&id)
                    .is_some_and(|n| matches!(n.kind, Some(nsh_core::ViewKind::Input)))
        })
        .context("expected visible editor Input inside Right Workbench Task editor")?;
    s.core
        .set_states(editor_node, nsh_core::tailwind::state::FOCUSED);
    s.event(editor_node, EventKind::Focus, &EventPayload::None)?;
    // Click the Task editor's `Close` button (inside Right Workbench) to unmount the editor.
    let close_btn = s
        .mounted
        .order
        .iter()
        .copied()
        .rev()
        .find_map(|id| {
            if s.mounted.visible(id)
                && s.mounted
                    .abs_rect(id)
                    .is_some_and(|(x, _, w, _)| x >= 800.0 && w > 0.0)
                && s.mounted.text_of(id).is_some_and(|t| t.trim() == "Close")
            {
                s.mounted
                    .ancestors(id)
                    .find(|anc| s.core.listens(*anc, EventKind::Press))
            } else {
                None
            }
        })
        .context("expected pressable Close button inside Right Workbench Task editor")?;
    s.event(close_btn, EventKind::Press, &EventPayload::None)?;
    // Advance frames so `workbench_ref.on_focus_out`'s `next_frame().await` task runs.
    s.tick_clock(32)?;
    s.pump()?;

    ensure!(
        !s.mounted.nodes.contains_key(&editor_node),
        "expected inline Task editor Input to unmount after pressing Close"
    );

    let focused_after_unmount = s.read(files_sidebar::is_focused)?;
    ensure!(
        focused_after_unmount,
        "unmounting inline Task editor / clicking Close inside Right Workbench must preserve sidebar_focused"
    );

    // Sidebar keyboard shortcut `alt+2` must remain active and switch Board -> Diff.
    let alt2 = nsh_core::keymap::Keystroke::parse_with("alt+2", true)
        .context("invalid keystroke alt+2")?;
    let nsh_core::keymap::KeyMatch::Fire(alt2_id) = s.mounted.keymap.find(alt2, true, false) else {
        return Err(anyhow!(
            "expected alt+2 sidebar shortcut to remain active while sidebar_focused=true"
        ));
    };
    s.event(
        nsh_core::ROOT_ID,
        EventKind::KeyCommand,
        &EventPayload::Value(nsh_core::PayloadValue::Number(alt2_id as f64)),
    )?;
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }
    let tab_after_alt2 = s.read(files_sidebar::active_tab)?;
    ensure!(
        tab_after_alt2 == WorkbenchTab::Diff,
        "expected alt+2 to switch Right Workbench to Diff, got {tab_after_alt2:?}"
    );

    // Pressing inside `main_ref` (left pane, x < 600) MUST clear `sidebar_focused`.
    let main_press_node = s
        .mounted
        .order
        .iter()
        .copied()
        .find_map(|id| {
            if s.mounted.visible(id)
                && s.mounted
                    .abs_rect(id)
                    .is_some_and(|(x, y, w, h)| x < 600.0 && y > 60.0 && w > 40.0 && h > 20.0)
            {
                s.mounted
                    .ancestors(id)
                    .find(|anc| s.core.listens(*anc, EventKind::PressDown))
            } else {
                None
            }
        })
        .context("expected main_ref PressDown target in left pane")?;
    s.event(main_press_node, EventKind::PressDown, &EventPayload::None)?;
    s.tick_clock(32)?;
    s.pump()?;

    let focused_after_main = s.read(files_sidebar::is_focused)?;
    ensure!(
        !focused_after_main,
        "pressing main_ref must clear sidebar_focused"
    );

    // Sidebar `alt+3` shortcut must no longer switch tabs when `sidebar_focused == false`.
    let alt3 = nsh_core::keymap::Keystroke::parse_with("alt+3", true)
        .context("invalid keystroke alt+3")?;
    if let nsh_core::keymap::KeyMatch::Fire(alt3_id) = s.mounted.keymap.find(alt3, true, false) {
        s.event(
            nsh_core::ROOT_ID,
            EventKind::KeyCommand,
            &EventPayload::Value(nsh_core::PayloadValue::Number(alt3_id as f64)),
        )?;
    }
    let tab_after_main_alt3 = s.read(files_sidebar::active_tab)?;
    ensure!(
        tab_after_main_alt3 == WorkbenchTab::Diff,
        "alt+3 must not switch sidebar tab after main_ref cleared sidebar_focused, got {tab_after_main_alt3:?}"
    );

    // Focusing a focusable element inside `main_ref` via keyboard focus (`on_focus_in`) also clears `sidebar_focused`.
    s.act(|ui| {
        files_sidebar::open_tab(ui, WorkbenchTab::Board);
    })?;
    ensure!(
        s.read(files_sidebar::is_focused)?,
        "re-opening sidebar tab must set sidebar_focused=true"
    );
    let main_focus_node = s
        .mounted
        .order
        .iter()
        .copied()
        .find(|&id| {
            s.mounted.visible(id)
                && s.mounted
                    .abs_rect(id)
                    .is_some_and(|(x, _, w, h)| x < 600.0 && w > 0.0 && h > 0.0)
                && s.core.listens(id, EventKind::Focus)
        })
        .context("expected focusable node inside main_ref")?;
    s.core
        .set_states(main_focus_node, nsh_core::tailwind::state::FOCUSED);
    s.event(main_focus_node, EventKind::Focus, &EventPayload::None)?;
    s.tick_clock(32)?;
    s.pump()?;
    ensure!(
        !s.read(files_sidebar::is_focused)?,
        "focusing main_ref via on_focus_in must clear sidebar_focused"
    );

    // Closing the sidebar also clears `sidebar_focused`.
    s.act(|ui| {
        files_sidebar::open_tab(ui, WorkbenchTab::Board);
    })?;
    ensure!(
        s.read(files_sidebar::is_focused)?,
        "re-opening sidebar tab must set sidebar_focused=true"
    );
    s.act(files_sidebar::close)?;
    let (open_closed, focused_closed) =
        s.read(|ui| (files_sidebar::is_open(ui), files_sidebar::is_focused(ui)))?;
    ensure!(
        !open_closed && !focused_closed,
        "closing sidebar must clear both sidebar_open and sidebar_focused"
    );

    world.hit("ui_perf_async.right_sidebar_focus_robustness");
    Ok(())
}

fn ensure_eq_or_none(cond: bool) -> Option<()> {
    cond.then_some(())
}

pub fn run(seed: u64) -> Result<u64> {
    let config = SimWorldConfig::desktop_default(seed, "ui_perf_async");
    run_with_world(config, |world| {
        let now_ms = world.now_ms();
        for page in ["board", "review"] {
            let (small, _) = measure_surface(world, seed, now_ms, 1, page)?;
            let (large, _) = measure_surface(world, seed, now_ms, 5, page)?;
            let ratio = large as f64 / small as f64;
            println!("{page} 1x/5x node ratio {ratio:.2}");
        }
        board_regression(world, now_ms, seed)?;
        review_regressions(world, now_ms, seed)?;
        startup_regressions(world, now_ms, seed)?;
        surface_switch_retention(world, now_ms, seed)?;
        optimistic_ux_and_desktop_invariants(world, now_ms, seed)?;
        wan_card_edit_optimistic_and_unblocked(world, now_ms, seed)?;
        new_card_submit_and_sidebar_focus_regressions(world, now_ms, seed)?;
        mutation_policy_exhaustiveness_gate(world)?;
        super::ui_conversation_create_async::desktop_chat_cache_gap_and_reload_regressions(
            world, now_ms, seed,
        )?;
        super::ui_conversation_create_async::desktop_workbench_tasks_ux_regressions(
            world, now_ms, seed,
        )?;
        super::ui_conversation_create_async::conversation_create_multihost_feedback_and_concurrency(world, now_ms, seed)?;
        super::ui_conversation_create_async::mobile_conversation_create_feedback_and_concurrency(
            world, now_ms, seed,
        )?;
        super::ui_reconcile_outbox_async::transient_refresh_and_mutation_decoupling_regressions(
            world, now_ms, seed,
        )?;
        super::ui_reconcile_outbox_async::committed_writes_and_settled_turns_reconcile_regressions(
            world, now_ms, seed,
        )?;
        super::ui_reconcile_outbox_async::deferred_outbox_wakeup_isolation_regressions(
            world, seed,
        )?;
        InvariantOracle::default().check_quiescent_invariants(world)?;
        Ok(super::finalize_digest(world))
    })
}
