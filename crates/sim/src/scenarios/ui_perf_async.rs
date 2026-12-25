//! Headless `nsh_core::Core` DST scenario `ui_perf_async`:
//! Measures op churn, scale budgets (1x vs 5x), surface & item switching leaks,
//! and async UX oracles (pending/optimistic feedback, empty-state flash,
//! stale-response race, error rollback) across the 4 priority surfaces:
//! Board, Terminal, Git Diff (Review), and Inbox.

use crate::{
    exec::SimGitRepo,
    oracle::InvariantOracle,
    ui_probe::{OpCounts, SimMountedTree, SimPropHandle, new_headless_core},
    world::{SimWorld, SimWorldConfig, run_with_world},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use canban_types::{
    Bot, BotSchedule, BotScope, Card, CardEventSummary, CardResolution, ChannelAccountStatus,
    ChannelAccountSummary, ChannelBinding, ChannelBindingKind, ChannelPlatform,
    ChannelPolicyConfig, ChatContentPart, ChatDeltaPatch, ChatMessage, ChatMessageStatus,
    ChatSenderKind, ChatThread, ChatThreadSummary, GLOBAL_PROJECT_ID, HostConnectionState,
    HostSummary, ManagedWorktree, MergeBatch, MergeStrategy, OrchestratorConfig, PairingRequest,
    PairingStatus, PendingAction, PendingActionStatus, PermissionPolicy, Project, ResourceRef,
    ScheduleOverlap, ScheduleState, Snapshot, SourceTrust, Stage, TerminalContext, TerminalEntry,
    TerminalGitSync, TerminalGitWorktree, ThreadOwner, Workflow, qualify_host_id,
};
use canban_ui::{
    card_actions,
    chats::{DrawerTab, state as chats_state},
    files::sidebar::{self as files_sidebar, WorkbenchTab},
    frame,
    mobile::{self, MobileState, MobileTab},
    navigation,
    presenter::{
        Ui,
        submission::{
            self, CommittedWrites, InFlightMutationKind, InFlightMutations, MutationPolicy,
        },
    },
    review, terminals,
};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, NodeId, element::Root, geometry::point,
    prelude::*, time::Clock,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::oneshot;

const ACT_CONTROL: &str = "__perf_control";

struct RpcRequest {
    method: &'static str,
    params: Value,
    project: String,
    response: oneshot::Sender<Result<Value>>,
}

type UiAction = Box<dyn FnOnce(Ui) + Send>;

#[derive(Default)]
struct DriverState {
    next: Option<UiAction>,
    requests: VecDeque<RpcRequest>,
    clock: Clock,
}

type Driver = SimPropHandle<DriverState>;

#[derive(Clone, PartialEq, Props)]
struct PerfAppProps {
    #[prop(default)]
    initial_snapshot: Prop<Value>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    seed: Prop<u64>,
    #[prop(default)]
    initial_page: Prop<String>,
    #[prop(default)]
    snapshot_ready: Prop<bool>,
    #[prop(default)]
    driver: Prop<Driver>,
    #[prop(default)]
    viewport_w: Prop<f32>,
    #[prop(default)]
    viewport_h: Prop<f32>,
}

#[component]
fn PerfApp(props: PerfAppProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let driver = props.driver.get_untracked();
    let clock_ms = driver.lock().clock.clone();
    let ui = Ui::with_clock(move || clock_ms.unix_ms() as u64);
    let req_driver = driver.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(props.seed.get_untracked()),
        move |method, params, project| {
            let (response, receive) = oneshot::channel();
            req_driver.lock().requests.push_back(RpcRequest {
                method,
                params,
                project,
                response,
            });
            async move { receive.await? }
        },
    );

    let initial: Snapshot =
        serde_json::from_value(props.initial_snapshot.get_untracked()).expect("initial snapshot");
    let first_proj = initial
        .projects
        .first()
        .map(|p| p.id.clone())
        .unwrap_or_default();
    let first_term = initial
        .terminals
        .first()
        .map(|t| t.id.clone())
        .unwrap_or_default();
    let start_page = props.initial_page.get_untracked();
    let ready = props.snapshot_ready.get_untracked();

    let vw = props.viewport_w.get_untracked();
    let vh = props.viewport_h.get_untracked();
    let initial_size = if vw > 0. && vh > 0. {
        (vw, vh)
    } else {
        (1440.0, 900.0)
    };

    batch(move || {
        ui.onboarded.set(true);
        ui.window_size.set(initial_size);
        ui.narrow.set(false);
        ui.runtime_clock.set(now_ms);
        ui.project.set(first_proj);
        ui.terminal_selection.set(first_term.clone());
        if !first_term.is_empty() {
            ui.terminal_tabs.set(vec![first_term]);
        }
        ui.page.set(start_page);
        ui.snapshot.set(initial);
        ui.snapshot_ready.set(ready);
    });

    chats_state::init(ui);
    navigation::watch(ui);
    terminals::watch(ui);

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .w(px(0.))
                .h(px(0.))
                .label(ACT_CONTROL)
                .on_press(move |_: &()| {
                    let action = driver.lock().next.take().expect("queued UI action");
                    action(ui);
                }),
        )
        .child(frame::screen(ui))
}

struct PerfSession {
    core: Core<ApproxTextEngine>,
    mounted: SimMountedTree,
    clock: Clock,
    runtime: tokio::runtime::Runtime,
    driver: Driver,
}

impl PerfSession {
    fn new(
        now_ms: u64,
        seed: u64,
        initial: Snapshot,
        initial_page: &str,
        snapshot_ready: bool,
    ) -> Result<Self> {
        Self::new_with_size(
            now_ms,
            seed,
            initial,
            initial_page,
            snapshot_ready,
            (1440., 3600.),
        )
    }

    fn new_with_size(
        now_ms: u64,
        seed: u64,
        initial: Snapshot,
        initial_page: &str,
        snapshot_ready: bool,
        viewport: (f32, f32),
    ) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (mut core, clock) = new_headless_core(viewport.0, viewport.1, now_ms);
        let _time = clock.enter();
        let _rt = runtime.enter();
        core.set_tree_order_tracking(true);
        let driver = Driver::new(DriverState {
            clock: clock.clone(),
            ..Default::default()
        });
        let capture = driver.clone();
        let initial_val = serde_json::to_value(initial)?;
        let page = initial_page.to_owned();
        core.mount_root(&Root::new::<PerfApp>(move || PerfAppProps {
            initial_snapshot: initial_val.clone().into(),
            now_ms: now_ms.into(),
            seed: seed.into(),
            initial_page: page.clone().into(),
            snapshot_ready: snapshot_ready.into(),
            driver: capture.clone().into(),
            viewport_w: viewport.0.into(),
            viewport_h: viewport.1.into(),
        }));
        let mut mounted = SimMountedTree::default();
        mounted.pump_perf(&mut core, &clock)?;
        drop(_rt);
        Ok(Self {
            core,
            mounted,
            clock,
            runtime,
            driver,
        })
    }

    fn event(&mut self, node: NodeId, kind: EventKind, payload: &EventPayload) -> Result<OpCounts> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        ensure!(
            self.core.component_event(node, kind, payload),
            "{kind:?} handler missing on {node:?}"
        );
        self.mounted.pump_perf(&mut self.core, &self.clock)
    }

    fn press(&mut self, label: &str) -> Result<OpCounts> {
        let node = self
            .action_node(label)
            .with_context(|| format!("missing control {label:?}"))?;
        self.event(node, EventKind::Press, &EventPayload::None)
    }

    fn action_node(&self, label: &str) -> Option<NodeId> {
        self.mounted
            .node(label)
            .or_else(|| self.text_action(label, None))
    }

    fn text_action(&self, label: &str, within: Option<NodeId>) -> Option<NodeId> {
        self.mounted.order.iter().copied().find_map(|id| {
            if self.mounted.visible(id)
                && self.mounted.text_of(id).is_some_and(|text| text == label)
                && within.is_none_or(|root| self.mounted.ancestors(id).any(|id| id == root))
            {
                self.mounted
                    .ancestors(id)
                    .find(|id| self.core.listens(*id, EventKind::Press))
            } else {
                None
            }
        })
    }

    fn pump(&mut self) -> Result<OpCounts> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted.pump_perf(&mut self.core, &self.clock)
    }

    fn act(&mut self, action: impl FnOnce(Ui) + Send + 'static) -> Result<OpCounts> {
        self.driver.lock().next.replace(Box::new(action));
        self.press(ACT_CONTROL)
    }

    fn read<T: Send + 'static>(
        &mut self,
        read: impl FnOnce(Ui) -> T + Send + 'static,
    ) -> Result<T> {
        let result = Arc::new(Mutex::new(None));
        let out = result.clone();
        self.act(move |ui| {
            out.lock().unwrap().replace(read(ui));
        })?;
        result
            .lock()
            .unwrap()
            .take()
            .context("UI observation missing")
    }

    fn apply_snapshot(&mut self, snapshot: Snapshot) -> Result<OpCounts> {
        self.act(move |ui| ui.accept_snapshot(snapshot))
    }

    fn tick_clock(&mut self, delta_ms: u64) -> Result<OpCounts> {
        self.clock
            .advance_to(self.clock.now() + Duration::from_millis(delta_ms));
        let now = self.clock.unix_ms() as u64;
        self.act(move |ui| {
            batch(|| {
                ui.runtime_clock.set(now);
                ui.utility_clock.set(now / 1000);
            })
        })
    }

    fn navigate(&mut self, page: &'static str) -> Result<OpCounts> {
        self.act(move |ui| {
            if page == "review" {
                review::open_compare(ui)
            } else {
                ui.navigate(page)
            }
        })
    }

    fn requests(&self) -> Vec<RpcRequest> {
        self.driver.lock().requests.drain(..).collect()
    }

    fn request(&self, method: &str) -> Result<RpcRequest> {
        let mut requests = self.requests();
        ensure!(
            requests.len() == 1 && requests[0].method == method,
            "expected exactly {method}, got {:?}",
            requests.iter().map(|r| r.method).collect::<Vec<_>>()
        );
        Ok(requests.pop().unwrap())
    }

    fn respond(&mut self, request: RpcRequest, reply: Result<Value>) -> Result<OpCounts> {
        ensure!(
            request.response.send(reply).is_ok(),
            "{} response receiver dropped",
            request.method
        );
        self.pump()
    }

    fn idle(&self) -> Result<()> {
        let driver = self.driver.lock();
        ensure!(
            driver.requests.is_empty(),
            "unexpected queued RPCs: {:?}",
            driver.requests.iter().map(|r| r.method).collect::<Vec<_>>()
        );
        Ok(())
    }
}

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

fn build_fixture(scale: usize, now_ms: u64) -> Snapshot {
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
        host_summaries,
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

fn make_chat_msg(
    thread_id: &str,
    seq: u64,
    text: &str,
    status: ChatMessageStatus,
    now_ms: u64,
) -> ChatMessage {
    ChatMessage {
        id: format!("{thread_id}-msg-{seq}"),
        thread_id: thread_id.to_owned(),
        sequence: seq,
        client_request_key: None,
        sender_kind: if seq % 2 == 1 {
            ChatSenderKind::User
        } else {
            ChatSenderKind::Bot
        },
        sender_id: if seq % 2 == 1 {
            "user".into()
        } else {
            "main".into()
        },
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Text {
            text: text.to_owned(),
        }],
        status,
        created_at: now_ms + seq * 10,
        updated_at: now_ms + seq * 10,
    }
}

fn desktop_chat_cache_gap_and_reload_regressions(
    world: &mut SimWorld,
    now_ms: u64,
    seed: u64,
) -> Result<()> {
    let mut snap = build_fixture(1, now_ms);
    snap.bots.push(Bot {
        id: "main".into(),
        slug: "main".into(),
        name: "Chief".into(),
        scope: BotScope::Global,
        scope_id: None,
        profile_id: "codex".into(),
        acp_agent: "codex".into(),
        model: None,
        mode: None,
        reasoning_effort: None,
        orchestrator: None,
        role_instruction: String::new(),
        enabled_toolsets: vec!["core".into()],
        permission_policy: PermissionPolicy::default(),
        external_bindings: Default::default(),
        enabled: true,
        builtin: true,
        created_at: now_ms,
        updated_at: now_ms,
    });
    let total_lru_threads = chats_state::DESKTOP_CHAT_CACHE_MAX_THREADS + 6;
    for i in 0..total_lru_threads {
        let tid = format!("thread-lru-{i:02}");
        snap.chat_threads.push(ChatThreadSummary {
            id: tid.clone(),
            owner: ThreadOwner::Bot {
                bot_id: "main".into(),
            },
            scope_id: None,
            bot_id: Some("main".into()),
            title: format!("LRU Thread {i:02}"),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms + i as u64,
            last_sequence: 1,
            last_read_sequence: 0,
            unread_count: 1,
            has_unread_error: false,
            last_error: None,
            last_preview: None,
            active_acp_state: None,
            active_orchestration: None,
            archived: false,
            external_channel: None,
            created_at: now_ms,
        });
    }
    for (tid, title) in [
        ("thread-gap", "Gap Recovery Thread"),
        ("thread-reload", "Concurrent Reload Thread"),
    ] {
        snap.chat_threads.push(ChatThreadSummary {
            id: tid.into(),
            owner: ThreadOwner::Bot {
                bot_id: "main".into(),
            },
            scope_id: None,
            bot_id: Some("main".into()),
            title: title.into(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms,
            last_sequence: 5,
            last_read_sequence: 0,
            unread_count: 1,
            has_unread_error: false,
            last_error: None,
            last_preview: None,
            active_acp_state: None,
            active_orchestration: None,
            archived: false,
            external_channel: None,
            created_at: now_ms,
        });
    }

    let mut s = PerfSession::new(now_ms, seed + 17, snap, "chats", true)?;
    // Drain any initial bootstrap RPCs triggered by mounting Chats.
    for req in s.requests() {
        let reply = match req.method {
            "chat.messages.list" => json!({ "messages": [] }),
            "bot.acp.runtimes" => json!({ "default_acp_agent": "codex", "runtimes": [] }),
            "bot.commands" => json!({ "commands": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }

    // -------------------------------------------------------------------------
    // 1. Desktop Chat Memory / LRU Bound + Selected Thread Pinning
    // -------------------------------------------------------------------------
    let pinned_tid = "thread-lru-00".to_owned();
    let pinned_for_select = pinned_tid.clone();
    s.act(move |ui| {
        ui.chats.selected_thread.set(pinned_for_select.clone());
        chats_state::load_thread_messages(ui, pinned_for_select, false);
    })?;
    for req in s.requests() {
        let reply = if req.method == "chat.messages.list" {
            let tid = req.params["thread_id"].as_str().unwrap_or("");
            json!({
                "messages": [make_chat_msg(tid, 1, "Pinned thread msg 1", ChatMessageStatus::Completed, now_ms)]
            })
        } else {
            json!({ "ok": true })
        };
        s.respond(req, Ok(reply))?;
    }
    // Drain any follow-up mark_read RPC.
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    // Load 29 additional threads (> DESKTOP_CHAT_CACHE_MAX_THREADS = 24) while `thread-lru-00` stays selected.
    for i in 1..total_lru_threads {
        let tid = format!("thread-lru-{i:02}");
        let tid_load = tid.clone();
        s.act(move |ui| {
            chats_state::load_thread_messages(ui, tid_load, false);
        })?;
        for req in s.requests() {
            let reply = if req.method == "chat.messages.list" {
                let req_tid = req.params["thread_id"].as_str().unwrap_or("");
                json!({
                    "messages": [make_chat_msg(req_tid, 1, "Loaded thread msg 1", ChatMessageStatus::Completed, now_ms)]
                })
            } else {
                json!({ "ok": true })
            };
            s.respond(req, Ok(reply))?;
        }
        for req in s.requests() {
            s.respond(req, Ok(json!({ "ok": true })))?;
        }
        // Also exercise `apply_chat_delta_event` on the newest thread so both LRU paths are verified.
        let delta_tid = tid.clone();
        let delta_msg = make_chat_msg(
            &delta_tid,
            2,
            "Delta msg 2",
            ChatMessageStatus::Completed,
            now_ms,
        );
        s.act(move |ui| {
            chats_state::apply_chat_delta_event(
                ui,
                "local",
                &delta_tid,
                Some(
                    serde_json::to_value(ChatDeltaPatch::FullMessage { message: delta_msg })
                        .unwrap(),
                ),
                None,
            );
        })?;
        for req in s.requests() {
            s.respond(req, Ok(json!({ "ok": true })))?;
        }
    }

    let (cached_len, has_pinned, has_latest) = s.read(move |ui| {
        ui.chats.threads.with_untracked(|map| {
            let latest_tid = format!("thread-lru-{:02}", total_lru_threads - 1);
            (
                map.len(),
                map.contains_key(&pinned_tid),
                map.contains_key(&latest_tid),
            )
        })
    })?;
    ensure!(
        cached_len <= chats_state::DESKTOP_CHAT_CACHE_MAX_THREADS,
        "Desktop chat cache exceeded LRU ceiling: {cached_len} > {}",
        chats_state::DESKTOP_CHAT_CACHE_MAX_THREADS
    );
    ensure!(
        cached_len == chats_state::DESKTOP_CHAT_CACHE_MAX_THREADS,
        "expected Desktop chat cache to fill up to LRU ceiling {}, got {cached_len}",
        chats_state::DESKTOP_CHAT_CACHE_MAX_THREADS
    );
    ensure!(
        has_pinned,
        "selected thread `thread-lru-00` was evicted by LRU instead of staying pinned"
    );
    ensure!(
        has_latest,
        "most recently touched thread was unexpectedly evicted by LRU"
    );
    world.hit("desktop_ui.chat_cache_lru_bounded");

    // -------------------------------------------------------------------------
    // 2. ChatDelta Gap Recovery (Regression Lock for P0 #1)
    // -------------------------------------------------------------------------
    s.act(|ui| {
        ui.chats.selected_thread.set("thread-gap".into());
        chats_state::load_thread_messages(ui, "thread-gap".into(), false);
    })?;
    for req in s.requests() {
        let reply = if req.method == "chat.messages.list" {
            json!({
                "messages": [
                    make_chat_msg("thread-gap", 1, "msg-1", ChatMessageStatus::Completed, now_ms),
                    make_chat_msg("thread-gap", 2, "msg-2", ChatMessageStatus::Completed, now_ms),
                ]
            })
        } else {
            json!({ "ok": true })
        };
        s.respond(req, Ok(reply))?;
    }
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    // Deliver a ChatDelta FullMessage at sequence = 5 (skipping 3 and 4).
    let gap_msg_5 = make_chat_msg(
        "thread-gap",
        5,
        "msg-5",
        ChatMessageStatus::Completed,
        now_ms,
    );
    s.act(move |ui| {
        chats_state::apply_chat_delta_event(
            ui,
            "local",
            "thread-gap",
            Some(serde_json::to_value(ChatDeltaPatch::FullMessage { message: gap_msg_5 }).unwrap()),
            None,
        );
    })?;

    // Immediately verify highwater_sequence stayed at 2 (NOT 5!).
    let highwater_before_reload = s.read(|ui| {
        ui.chats
            .threads
            .with_untracked(|map| map.get("thread-gap").map(|st| st.highwater_sequence))
    })?;
    ensure!(
        highwater_before_reload == Some(2),
        "ChatDelta gap regression: highwater_sequence advanced to {:?} instead of staying 2",
        highwater_before_reload
    );

    // Find the triggered incremental reload RPC and assert after_sequence == 1.
    let gap_reqs = s.requests();
    let mut reload_req = None;
    for req in gap_reqs {
        if req.method == "chat.messages.list" && req.params["thread_id"] == "thread-gap" {
            reload_req = Some(req);
        } else {
            s.respond(req, Ok(json!({ "ok": true })))?;
        }
    }
    let reload_req = reload_req
        .context("ChatDelta gap did not trigger incremental chat.messages.list reload")?;
    ensure!(
        reload_req.params["after_sequence"] == json!(1),
        "ChatDelta gap reload requested after_sequence={}, expected 1",
        reload_req.params["after_sequence"]
    );
    s.respond(
        reload_req,
        Ok(json!({
            "messages": [
                make_chat_msg("thread-gap", 2, "msg-2", ChatMessageStatus::Completed, now_ms),
                make_chat_msg("thread-gap", 3, "msg-3", ChatMessageStatus::Completed, now_ms),
                make_chat_msg("thread-gap", 4, "msg-4", ChatMessageStatus::Completed, now_ms),
                make_chat_msg("thread-gap", 5, "msg-5", ChatMessageStatus::Completed, now_ms),
            ]
        })),
    )?;
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    let (recovered_seqs, recovered_hw) = s.read(|ui| {
        ui.chats.threads.with_untracked(|map| {
            let st = map.get("thread-gap").expect("thread-gap present");
            (
                st.messages.iter().map(|m| m.sequence).collect::<Vec<_>>(),
                st.highwater_sequence,
            )
        })
    })?;
    ensure!(
        recovered_seqs == vec![1, 2, 3, 4, 5] && recovered_hw == 5,
        "ChatDelta gap recovery failed: seqs={recovered_seqs:?} highwater={recovered_hw}"
    );
    world.hit("desktop_ui.chat_delta_gap_recovered");

    // -------------------------------------------------------------------------
    // 3. Concurrent Reload Queue (`pending_thread_reloads`)
    // -------------------------------------------------------------------------
    s.act(|ui| {
        ui.chats.selected_thread.set("thread-reload".into());
        chats_state::load_thread_messages(ui, "thread-reload".into(), false);
    })?;
    for req in s.requests() {
        let reply = if req.method == "chat.messages.list" {
            json!({
                "messages": [
                    make_chat_msg("thread-reload", 1, "seed-1", ChatMessageStatus::Completed, now_ms),
                ]
            })
        } else {
            json!({ "ok": true })
        };
        s.respond(req, Ok(reply))?;
    }
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    // Fire RPC #1 and hold it in flight.
    s.act(|ui| {
        chats_state::load_thread_messages(ui, "thread-reload".into(), true);
    })?;
    let mut rpc1 = None;
    for req in s.requests() {
        if req.method == "chat.messages.list" && req.params["thread_id"] == "thread-reload" {
            rpc1 = Some(req);
        } else {
            s.respond(req, Ok(json!({ "ok": true })))?;
        }
    }
    let rpc1 = rpc1.context("expected first chat.messages.list RPC #1")?;

    // Invoke load_thread_messages #2 while RPC #1 is still in flight.
    s.act(|ui| {
        chats_state::load_thread_messages(ui, "thread-reload".into(), true);
    })?;
    let mid_reqs = s.requests();
    ensure!(
        !mid_reqs.iter().any(|r| r.method == "chat.messages.list"),
        "concurrent load_thread_messages fired overlapping chat.messages.list instead of queueing in pending_thread_reloads"
    );
    for req in mid_reqs {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    // Resolve RPC #1 with [1, 2]; RPC #2 must fire automatically with after_sequence == 1.
    s.respond(
        rpc1,
        Ok(json!({
            "messages": [
                make_chat_msg("thread-reload", 1, "seed-1", ChatMessageStatus::Completed, now_ms),
                make_chat_msg("thread-reload", 2, "reply-2", ChatMessageStatus::Completed, now_ms),
            ]
        })),
    )?;
    let mut rpc2 = None;
    for req in s.requests() {
        if req.method == "chat.messages.list" && req.params["thread_id"] == "thread-reload" {
            rpc2 = Some(req);
        } else {
            s.respond(req, Ok(json!({ "ok": true })))?;
        }
    }
    let rpc2 = rpc2.context(
        "queued pending_thread_reloads RPC #2 did not automatically fire on RPC #1 settle",
    )?;
    ensure!(
        rpc2.params["after_sequence"] == json!(1),
        "queued follow-up reload #2 expected after_sequence=1, got {}",
        rpc2.params["after_sequence"]
    );
    s.respond(
        rpc2,
        Ok(json!({
            "messages": [
                make_chat_msg("thread-reload", 2, "reply-2", ChatMessageStatus::Completed, now_ms),
                make_chat_msg("thread-reload", 3, "queued-reply-3", ChatMessageStatus::Completed, now_ms),
            ]
        })),
    )?;
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    let (reload_seqs, has_reply_3) = s.read(|ui| {
        ui.chats.threads.with_untracked(|map| {
            let st = map.get("thread-reload").expect("thread-reload present");
            let seqs = st.messages.iter().map(|m| m.sequence).collect::<Vec<_>>();
            let found_3 = st.messages.iter().any(|m| {
                m.sequence == 3
                    && m.parts.iter().any(
                        |p| matches!(p, ChatContentPart::Text { text } if text == "queued-reply-3"),
                    )
            });
            (seqs, found_3)
        })
    })?;
    ensure!(
        reload_seqs == vec![1, 2, 3] && has_reply_3,
        "concurrent reload queue dropped reply-3: seqs={reload_seqs:?} has_reply_3={has_reply_3}"
    );
    world.hit("desktop_ui.concurrent_reload_queued");
    Ok(())
}

fn desktop_workbench_tasks_ux_regressions(
    world: &mut SimWorld,
    now_ms: u64,
    seed: u64,
) -> Result<()> {
    let viewport_w = 1360.0_f32;
    let viewport_h = 900.0_f32;
    let long_title = "Implement deterministic right workbench task title overflow protection across bot tasks and mini board rows without pushing badges or actions off screen 0123456789";
    ensure!(
        long_title.len() >= 140,
        "fixture task title must be >= 140 chars"
    );
    let long_branch = "feature/extremely-long-workbench-branch-name-that-must-truncate-cleanly-without-pushing-diff-or-open-task-off-screen-9876543210";

    let mut snap = build_fixture(1, now_ms);
    snap.bots.push(Bot {
        id: "main".into(),
        slug: "main".into(),
        name: "Chief".into(),
        scope: BotScope::Global,
        scope_id: None,
        profile_id: "codex".into(),
        acp_agent: "codex".into(),
        model: None,
        mode: None,
        reasoning_effort: None,
        orchestrator: None,
        role_instruction: String::new(),
        enabled_toolsets: vec!["core".into()],
        permission_policy: PermissionPolicy::default(),
        external_bindings: Default::default(),
        enabled: true,
        builtin: true,
        created_at: now_ms,
        updated_at: now_ms,
    });
    snap.chat_threads.push(ChatThreadSummary {
        id: "thread:bot:main".into(),
        owner: ThreadOwner::Bot {
            bot_id: "main".into(),
        },
        scope_id: None,
        bot_id: Some("main".into()),
        title: "Chief".into(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: true,
        last_message_at: now_ms,
        last_sequence: 1,
        last_read_sequence: 1,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        active_acp_state: None,
        active_orchestration: None,
        archived: false,
        external_channel: None,
        created_at: now_ms,
    });
    let long_card: Card = serde_json::from_value(json!({
        "id": "card-workbench-overflow",
        "project_id": "proj-1",
        "number": 404_u64,
        "title": long_title,
        "body": "Regression fixture for Right Workbench Tasks overflow.",
        "board_order": 500_i64,
        "stage": "in_progress",
        "revision": 1_u64,
        "created_by": "main",
        "branch": long_branch,
        "attention": Value::Null,
        "archived_at": Value::Null,
        "archive": Value::Null,
        "archive_error": Value::Null,
        "worktree": "/tmp/sim-repo-a-wt-404",
        "created_at": now_ms.saturating_sub(60_000),
        "updated_at": now_ms.saturating_sub(1_000),
    }))
    .expect("long workbench card fixture");
    snap.cards.insert(0, long_card);

    let mut s = PerfSession::new_with_size(
        now_ms,
        seed + 29,
        snap,
        "chats",
        true,
        (viewport_w, viewport_h),
    )?;
    for req in s.requests() {
        let reply = match req.method {
            "chat.messages.list" => json!({ "messages": [] }),
            "bot.acp.runtimes" => json!({ "default_acp_agent": "codex", "runtimes": [] }),
            "bot.commands" => json!({ "commands": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }

    s.act(|ui| {
        ui.chats.selected_thread.set("thread:bot:main".into());
        ui.chats.sidebar_collapsed.set(false);
    })?;
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    // Open Right Workbench (`Tasks` tab) on a 1360x900 window:
    // Left pane shrinks to ~907px (< 950px), but full window width is still 1360px,
    // so `ui.narrow` and `ui.chats.sidebar_collapsed` MUST remain false.
    s.act(|ui| {
        files_sidebar::open_tab(ui, WorkbenchTab::Board);
    })?;
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }

    let (win_size, narrow, collapsed) = s.read(|ui| {
        (
            ui.window_size.get_untracked(),
            ui.narrow.get_untracked(),
            ui.chats.sidebar_collapsed.get_untracked(),
        )
    })?;
    ensure!(
        (win_size.0 - viewport_w).abs() <= 1.0,
        "opening Right Workbench overwrote ui.window_size width: got {:.1}, expected {viewport_w:.1}",
        win_size.0
    );
    ensure!(
        !narrow && !collapsed,
        "opening Right Workbench on {viewport_w}x{viewport_h} window collapsed left sidebar: narrow={narrow} sidebar_collapsed={collapsed}"
    );

    // Verify Tasks copy & Command Center micro-toolbar (no Cards / Open Task Bot copy).
    let panel_min_x = 800.0_f32;
    ensure!(
        s.mounted
            .visible_text_node_in_x_range("Tasks", panel_min_x)
            .is_some(),
        "expected 'Tasks' tab label inside Right Workbench"
    );
    for pill in ["All", "Active", "Needs"] {
        ensure!(
            s.mounted
                .visible_text_node_in_x_range(pill, panel_min_x)
                .is_some(),
            "expected '{pill}' filter pill in Right Workbench Tasks toolbar"
        );
    }
    ensure!(
        s.mounted
            .visible_text_node_in_x_range("Open Task Bot", panel_min_x)
            .is_none(),
        "unexpected legacy 'Open Task Bot' label inside Right Workbench"
    );

    // Verify long 140-char task title, long branch, and inline actions stay strictly within panel_right
    // (redundant 'Task ↗' row button removed; inline Diff & >_ bind task worktree in-place).
    let panel_right = viewport_w;
    for (desc, needle) in [
        ("long task title", "Implement deterministic right workbench"),
        ("long branch", "feature/extremely-long-workbench-branch"),
        ("Diff action", "Diff"),
        ("Shell action", ">_"),
    ] {
        let node = s
            .mounted
            .visible_text_node_in_x_range(needle, panel_min_x)
            .with_context(|| format!("missing {desc} ({needle:?}) inside Right Workbench"))?;
        let (x, _y, w, h) = s
            .mounted
            .abs_rect(node)
            .with_context(|| format!("missing layout frame for {desc}"))?;
        ensure!(
            w > 0.0 && h > 0.0,
            "Right Workbench {desc} has degenerate frame w={w:.1} h={h:.1}"
        );
        ensure!(
            x + w <= panel_right + 1.0,
            "Right Workbench {desc} overflowed panel right edge: x={x:.1} w={w:.1} right={:.1} > {panel_right:.1}",
            x + w
        );
    }

    // Also verify Project Tasks list (MiniCardRow) on Board page with Right Workbench open.
    s.navigate("board")?;
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }
    let mini_title_node = s
        .mounted
        .visible_text_node_in_x_range("Implement deterministic right workbench", panel_min_x)
        .context("missing long task title in Right Workbench MiniCardRow")?;
    let (mx, _my, mw, mh) = s
        .mounted
        .abs_rect(mini_title_node)
        .context("missing layout frame for MiniCardRow long title")?;
    ensure!(
        mw > 0.0 && mh > 0.0 && mx + mw <= panel_right + 1.0,
        "Right Workbench MiniCardRow title overflowed panel right edge: x={mx:.1} w={mw:.1} right={:.1} > {panel_right:.1}",
        mx + mw
    );

    world.hit("desktop_ui.workbench_tasks_no_collapse_or_overflow");

    // Unified Right Workbench Task Detail checks:
    // (a) Clicking/opening a Task on Board opens Right Workbench `Task` tab directly
    //     (zero stacked second slide-over Card drawer, Left Sidebar stays uncollapsed on 1360px).
    s.act(|ui| {
        files_sidebar::close(ui);
    })?;
    for req in s.requests() {
        s.respond(req, Ok(json!({ "ok": true })))?;
    }
    s.act(|ui| {
        ui.open_card("card-workbench-overflow".into());
    })?;
    for req in s.requests() {
        let reply = match req.method {
            "card.timeline" => json!({ "events": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }
    let (board_page, board_card, board_standalone, wb_open, wb_tab, board_narrow, board_collapsed) =
        s.read(|ui| {
            (
                ui.page.get_untracked(),
                ui.card.get_untracked(),
                ui.card_standalone.get_untracked(),
                files_sidebar::is_open(ui),
                files_sidebar::active_tab(ui),
                ui.narrow.get_untracked(),
                ui.chats.sidebar_collapsed.get_untracked(),
            )
        })?;
    ensure!(
        board_page == "board"
            && board_card == "card-workbench-overflow"
            && !board_standalone
            && wb_open
            && wb_tab == WorkbenchTab::Board
            && !board_narrow
            && !board_collapsed,
        "opening Task on Board must unify into Right Workbench Task tab without stacked drawer or sidebar collapse: page={board_page:?} card={board_card:?} standalone={board_standalone} wb_open={wb_open} tab={wb_tab:?} narrow={board_narrow} collapsed={board_collapsed}"
    );
    for (desc, needle) in [
        ("Task tab label", "Task"),
        ("back to Tasks button", "← Tasks"),
        ("Task number", "#404"),
        ("Task title", "Implement deterministic right workbench"),
        ("Open Conversation button", "Open Conversation →"),
    ] {
        let node = s
            .mounted
            .visible_text_node_in_x_range(needle, panel_min_x)
            .with_context(|| {
                format!("missing {desc} ({needle:?}) inside Right Workbench Task tab")
            })?;
        let (x, _y, w, h) = s
            .mounted
            .abs_rect(node)
            .with_context(|| format!("missing layout frame for {desc}"))?;
        ensure!(
            w > 0.0 && h > 0.0 && x + w <= panel_right + 1.0,
            "Right Workbench Task tab {desc} overflowed panel right edge: x={x:.1} w={w:.1} right={:.1} > {panel_right:.1}",
            x + w
        );
    }
    let duplicate_drawer_node = s.mounted.order.iter().copied().find(|id| {
        s.mounted
            .text_of(*id)
            .is_some_and(|t| t.contains("Open Conversation →"))
            && s.mounted
                .abs_rect(*id)
                .is_some_and(|(x, _, w, h)| w > 0.0 && h > 0.0 && x < panel_min_x)
    });
    ensure!(
        duplicate_drawer_node.is_none(),
        "detected stacked duplicate Card drawer outside Right Workbench on Board"
    );

    // (b) On a `#N` Task conversation in Chats, opening Right Workbench displays `#N`'s
    //     Task detail in the `Task` tab right beside the conversation (and targets its worktree).
    s.act(|ui| {
        files_sidebar::close(ui);
        chats_state::open_card_conversation(ui, "card-workbench-overflow".into());
    })?;
    for req in s.requests() {
        let reply = match req.method {
            "chat.messages.list" => json!({ "messages": [] }),
            "card.timeline" => json!({ "events": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }
    s.act(|ui| {
        files_sidebar::toggle(ui);
    })?;
    for req in s.requests() {
        let reply = match req.method {
            "card.timeline" => json!({ "events": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }
    let (chat_page, chat_wb_open, chat_wb_tab, chat_wt, chat_narrow, chat_collapsed) =
        s.read(|ui| {
            (
                ui.page.get_untracked(),
                files_sidebar::is_open(ui),
                files_sidebar::active_tab(ui),
                files_sidebar::active_worktree_path(ui),
                ui.narrow.get_untracked(),
                ui.chats.sidebar_collapsed.get_untracked(),
            )
        })?;
    ensure!(
        chat_page == "chats"
            && chat_wb_open
            && chat_wb_tab == WorkbenchTab::Board
            && chat_wt.as_deref() == Some("/tmp/sim-repo-a-wt-404")
            && !chat_narrow
            && !chat_collapsed,
        "opening Right Workbench on #404 Task conversation must show Task tab and target its worktree: page={chat_page:?} wb_open={chat_wb_open} tab={chat_wb_tab:?} wt={chat_wt:?} narrow={chat_narrow} collapsed={chat_collapsed}"
    );
    for (desc, needle) in [
        ("Chats Task tab label", "Task"),
        ("Chats Task number", "#404"),
        (
            "Chats Task title",
            "Implement deterministic right workbench",
        ),
    ] {
        let node = s
            .mounted
            .visible_text_node_in_x_range(needle, panel_min_x)
            .with_context(|| {
                format!("missing {desc} ({needle:?}) inside Right Workbench on #404 conversation")
            })?;
        let (x, _y, w, h) = s
            .mounted
            .abs_rect(node)
            .with_context(|| format!("missing layout frame for {desc}"))?;
        ensure!(
            w > 0.0 && h > 0.0 && x + w <= panel_right + 1.0,
            "Right Workbench {desc} overflowed panel right edge: x={x:.1} w={w:.1} right={:.1} > {panel_right:.1}",
            x + w
        );
    }
    ensure!(
        s.mounted
            .visible_text_node_in_x_range("Open Conversation →", panel_min_x)
            .is_none(),
        "Open Conversation button should be hidden when already viewing that Task's conversation"
    );

    world.hit("desktop_ui.unified_workbench_task_verified");

    // (c) Archiving a Task from Chats (Right Workbench) and then clicking another conversation
    //     while `card.archive` is in flight MUST stay on Chats with the newly clicked conversation
    //     (never jump to the Archive / Archived Conversations page).
    let target_card = s
        .read(|ui| {
            ui.snapshot.with_untracked(|snap| {
                snap.cards
                    .iter()
                    .find(|c| c.id == "card-workbench-overflow")
                    .cloned()
            })
        })?
        .context("missing card-workbench-overflow before archive regression check")?;
    let archive_card_arg = target_card.clone();
    s.act(move |ui| {
        card_actions::apply(ui, archive_card_arg, card_actions::Action::Archive);
    })?;
    let mut pending_archive_req = None;
    for req in s.requests() {
        if req.method == "card.archive" {
            pending_archive_req = Some(req);
        } else {
            s.respond(req, Ok(json!({ "ok": true })))?;
        }
    }
    let archive_req = pending_archive_req
        .context("card_actions::apply(Archive) did not dispatch card.archive")?;
    let (page_mid, archived_mid) = s.read(|ui| {
        (
            ui.page.get_untracked(),
            ui.snapshot.with_untracked(|snap| {
                snap.cards
                    .iter()
                    .find(|c| c.id == "card-workbench-overflow")
                    .is_some_and(|c| c.archived_at.is_some())
            }),
        )
    })?;
    ensure!(
        page_mid == "chats" && archived_mid,
        "archiving task in Chats must stay on chats optimistically: page={page_mid:?} archived={archived_mid}"
    );

    // Click another conversation before `card.archive` completes.
    s.act(|ui| {
        chats_state::open_thread(ui, "thread:bot:main".into());
    })?;
    for req in s.requests() {
        let reply = match req.method {
            "chat.messages.list" => json!({ "messages": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }

    // Complete the in-flight `card.archive` RPC.
    let mut archived_receipt = target_card.clone();
    archived_receipt.archived_at = Some(now_ms + 50);
    archived_receipt.revision += 1;
    s.respond(archive_req, Ok(json!(archived_receipt)))?;
    for req in s.requests() {
        let reply = match req.method {
            "chat.messages.list" => json!({ "messages": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }
    let (page_after_chats_archive, thread_after_chats_archive, archived_after) = s.read(|ui| {
        (
            ui.page.get_untracked(),
            ui.chats.selected_thread.get_untracked(),
            ui.snapshot.with_untracked(|snap| {
                snap.cards
                    .iter()
                    .find(|c| c.id == "card-workbench-overflow")
                    .is_some_and(|c| c.archived_at.is_some())
            }),
        )
    })?;
    ensure!(
        page_after_chats_archive == "chats"
            && thread_after_chats_archive == "thread:bot:main"
            && archived_after,
        "completing card.archive after switching conversation must stay on Chats/target thread instead of jumping to Archive: page={page_after_chats_archive:?} thread={thread_after_chats_archive:?} archived={archived_after}"
    );

    // Also verify archiving from a standalone Card page stays on the current page without jumping.
    let restore_card_arg = archived_receipt.clone();
    s.act(move |ui| {
        card_actions::apply(ui, restore_card_arg, card_actions::Action::Restore);
    })?;
    let mut restored_receipt = archived_receipt.clone();
    restored_receipt.archived_at = None;
    restored_receipt.revision += 1;
    for req in s.requests() {
        let reply = if req.method == "card.restore" {
            json!(restored_receipt)
        } else {
            json!({ "ok": true })
        };
        s.respond(req, Ok(reply))?;
    }
    s.act(|ui| {
        ui.card.set("card-workbench-overflow".into());
        ui.card_standalone.set(true);
        ui.page.set("card".into());
    })?;
    for req in s.requests() {
        let reply = match req.method {
            "card.timeline" => json!({ "events": [] }),
            _ => json!({ "ok": true }),
        };
        s.respond(req, Ok(reply))?;
    }
    let standalone_archive_card = restored_receipt.clone();
    s.act(move |ui| {
        card_actions::apply(ui, standalone_archive_card, card_actions::Action::Archive);
    })?;
    let mut standalone_archived_receipt = restored_receipt;
    standalone_archived_receipt.archived_at = Some(now_ms + 100);
    standalone_archived_receipt.revision += 1;
    for req in s.requests() {
        let reply = if req.method == "card.archive" {
            json!(standalone_archived_receipt)
        } else {
            json!({ "ok": true })
        };
        s.respond(req, Ok(reply))?;
    }
    let (standalone_page_after, standalone_card_after) =
        s.read(|ui| (ui.page.get_untracked(), ui.card.get_untracked()))?;
    ensure!(
        standalone_page_after == "card" && standalone_card_after == "card-workbench-overflow",
        "archiving a standalone Card must stay on the current Card page: page={standalone_page_after:?} card={standalone_card_after:?}"
    );

    world.hit("desktop_ui.card_archive_stays_on_current_page");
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
    s.press("Edit")?;
    s.act(|ui| {
        let key = "card:card-wan-a".to_owned();
        if let Some(mut d) = ui.drafts.with(|all| all.get(&key).cloned()) {
            d.title = "WAN Failed Edit Title".into();
            d.body = "WAN Failed Edit Body".into();
            canban_ui::drafts::put(ui, key, d);
        }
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
        "review.run_agent",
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

fn conversation_create_multihost_feedback_and_concurrency(
    world: &mut SimWorld,
    now_ms: u64,
    seed: u64,
) -> Result<()> {
    let mut snap = build_fixture(1, now_ms);
    let local_proj = snap
        .projects
        .first()
        .context("fixture missing local project")?
        .clone();
    let local_proj_id = local_proj.id.clone();
    let local_proj_name = local_proj.name.clone();
    let remote_proj_id = "proj-remote-devpc".to_owned();
    let mut remote_proj = local_proj;
    remote_proj.id = remote_proj_id.clone();
    remote_proj.name = "RemoteApp".into();
    snap.projects.push(remote_proj);
    snap.entity_hosts
        .insert(local_proj_id.clone(), "local".into());
    snap.entity_hosts
        .insert(remote_proj_id.clone(), "devpc".into());

    let local_host = snap
        .host_summaries
        .get("local")
        .cloned()
        .context("fixture missing local host")?;
    let devpc_host_online = HostSummary {
        id: "devpc".into(),
        name: "devpc".into(),
        is_local: false,
        transport_label: "tailscale".into(),
        endpoint_label: "devpc.ts.net:9443".into(),
        ssh_target: None,
        server_id: Some("srv-devpc".into()),
        server_pubkey_fingerprint: Some("fp-devpc".into()),
        connection: HostConnectionState::Connected {
            rtt_ms: 850,
            api_version: 1,
            version: "0.1.0".into(),
            platform: "linux".into(),
        },
        active_agents: 0,
        max_agents: 4,
        project_count: 1,
        reconnect_count: 0,
        last_synced_at: Some(now_ms),
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    };
    snap.host_summaries
        .insert("devpc".into(), devpc_host_online.clone());

    let make_thread = |thread_id: &str, conv_id: &str, project_id: &str, title: &str| ChatThread {
        id: thread_id.to_owned(),
        owner: ThreadOwner::conversation(conv_id.to_owned(), project_id.to_owned()),
        scope_id: Some(project_id.to_owned()),
        bot_id: Some("main".to_owned()),
        title: title.to_owned(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms,
        last_sequence: 0,
        archived: false,
        external_channel: None,
        created_at: now_ms,
    };

    let stale_snap = snap.clone();
    let mut s = PerfSession::new(now_ms, seed ^ 0xC047_C4E8, snap, "chats", true)?;
    {
        let hosts = vec![local_host.clone(), devpc_host_online.clone()];
        s.act(move |ui| {
            ui.hosts.set(hosts);
            ui.chats.sidebar_collapsed.set(false);
        })?;
    }
    let _ = s.requests();

    // -------------------------------------------------------------------------
    // 1. Immediate creating state + silent duplicate no-op on slow remote host
    //    Triggered via real mounted sidebar button press (`rail.rs` wiring).
    // -------------------------------------------------------------------------
    s.press("New RemoteApp conversation")?;
    let (creating_remote, pending_after_first, op_err_first) = {
        let pid = remote_proj_id.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(&pid),
                ui.pending.get_untracked(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        creating_remote,
        "remote project must enter creating state immediately before RPC resolves"
    );
    ensure!(
        pending_after_first,
        "ui.pending must be true while remote chat.thread.create is in flight"
    );
    ensure!(
        op_err_first.is_empty(),
        "operation_error must stay empty on initial create_conversation, got {op_err_first:?}"
    );
    ensure!(
        s.mounted.text("Creating…"),
        "sidebar rail must immediately render 'Creating…' placeholder while in flight"
    );
    let creating_btn = s
        .mounted
        .node("Creating RemoteApp conversation…")
        .context("sidebar must mount 'Creating RemoteApp conversation…' button while in flight")?;
    ensure!(
        s.mounted.is_disabled(creating_btn),
        "sidebar create button for RemoteApp must be disabled while creating"
    );
    let local_btn_label = format!("New {local_proj_name} conversation");
    let local_btn = s
        .mounted
        .node(&local_btn_label)
        .with_context(|| format!("sibling local button {local_btn_label:?} must stay mounted"))?;
    ensure!(
        !s.mounted.is_disabled(local_btn),
        "sibling local button {local_btn_label:?} must remain enabled while devpc is creating"
    );

    let mut devpc_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        devpc_reqs.len() == 1,
        "expected exactly 1 chat.thread.create RPC for devpc, got {}",
        devpc_reqs.len()
    );
    let devpc_req = devpc_reqs.remove(0);
    ensure!(
        devpc_req.params["project_id"].as_str() == Some(remote_proj_id.as_str()),
        "devpc RPC project_id mismatch: {:?}",
        devpc_req.params
    );
    ensure!(
        devpc_req.params["host_id"].as_str() == Some("devpc"),
        "devpc RPC must route to host_id='devpc': {:?}",
        devpc_req.params
    );

    // Duplicate click on the SAME scope while still in flight must be a silent no-op.
    {
        let pid = remote_proj_id.clone();
        s.act(move |ui| {
            chats_state::create_conversation(ui, pid);
        })?;
    }
    let (creating_after_dup, op_err_dup) = {
        let pid = remote_proj_id.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(&pid),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        creating_after_dup,
        "duplicate click must keep creating state active for {remote_proj_id}"
    );
    ensure!(
        op_err_dup.is_empty(),
        "duplicate click must be a silent no-op without operation_error, got {op_err_dup:?}"
    );
    let dup_rpcs: Vec<_> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        dup_rpcs.is_empty(),
        "duplicate click while in flight must NOT dispatch a second chat.thread.create RPC (got {})",
        dup_rpcs.len()
    );
    world.hit("ui_perf_async.conv_create_immediate_feedback_and_dedup");

    // -------------------------------------------------------------------------
    // 2. Cross-host / cross-scope non-blocking concurrency (via real sibling press)
    // -------------------------------------------------------------------------
    s.press(&local_btn_label)?;
    let (creating_remote_both, creating_local_both, pending_both, op_err_both) = {
        let rpid = remote_proj_id.clone();
        let lpid = local_proj_id.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(&rpid),
                ui.is_creating_conversation(&lpid),
                ui.pending.get_untracked(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        creating_remote_both && creating_local_both,
        "both remote and local scopes must concurrently report creating=true"
    );
    ensure!(
        pending_both,
        "ui.pending must be true with 2 in-flight creates"
    );
    ensure!(
        op_err_both.is_empty(),
        "concurrent cross-host create must not produce operation_error, got {op_err_both:?}"
    );

    let mut local_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        local_reqs.len() == 1,
        "expected exactly 1 concurrent chat.thread.create RPC for local project, got {}",
        local_reqs.len()
    );
    let local_req = local_reqs.remove(0);
    ensure!(
        local_req.params["project_id"].as_str() == Some(local_proj_id.as_str()),
        "local RPC project_id mismatch: {:?}",
        local_req.params
    );
    ensure!(
        local_req.params.get("host_id").and_then(Value::as_str) == Some("local"),
        "local RPC must explicitly target host_id='local': {:?}",
        local_req.params
    );

    // Resolve local RPC while devpc RPC is STILL held in flight.
    let local_thread = make_thread(
        "thread-local-concurrent",
        "conv-local-concurrent",
        &local_proj_id,
        "Local Concurrent Chat",
    );
    let _ = local_req
        .response
        .send(Ok(json!({ "thread": local_thread })));
    s.pump()?;

    let (
        creating_local_done,
        creating_remote_still,
        pending_still,
        selected_after_local,
        has_local_thread,
        op_err_after_local,
    ) = {
        let rpid = remote_proj_id.clone();
        let lpid = local_proj_id.clone();
        s.read(move |ui| {
            let snap = ui.snapshot.get_untracked();
            (
                ui.is_creating_conversation(&lpid),
                ui.is_creating_conversation(&rpid),
                ui.pending.get_untracked(),
                ui.chats.selected_thread.get_untracked(),
                snap.chat_threads
                    .iter()
                    .any(|t| t.id == "thread-local-concurrent"),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_local_done,
        "local scope creating state must clear once local RPC finishes"
    );
    ensure!(
        creating_remote_still,
        "local create finishing must NOT clear devpc's in-flight creating state"
    );
    ensure!(
        pending_still,
        "ui.pending must stay true while devpc's create is still in flight"
    );
    ensure!(
        has_local_thread && selected_after_local == "thread-local-concurrent",
        "local create must succeed and open without waiting for devpc (has={has_local_thread}, selected={selected_after_local:?})"
    );
    ensure!(
        op_err_after_local.is_empty(),
        "unexpected operation_error after local create: {op_err_after_local:?}"
    );
    world.hit("ui_perf_async.conv_create_cross_host_concurrency");

    // -------------------------------------------------------------------------
    // 3. Completion & cleanup of delayed devpc RPC
    // -------------------------------------------------------------------------
    let devpc_thread = make_thread(
        "thread-devpc-1",
        "conv-devpc-1",
        &remote_proj_id,
        "Devpc Remote Chat",
    );
    let _ = devpc_req
        .response
        .send(Ok(json!({ "thread": devpc_thread })));
    s.pump()?;

    let (
        creating_remote_done,
        creating_scopes_empty,
        pending_all_done,
        selected_after_devpc,
        has_devpc_thread,
        devpc_entity_host,
        op_err_after_devpc,
    ) = {
        let rpid = remote_proj_id.clone();
        s.read(move |ui| {
            let snap = ui.snapshot.get_untracked();
            (
                ui.is_creating_conversation(&rpid),
                ui.creating_conversation_scopes().is_empty(),
                ui.pending.get_untracked(),
                ui.chats.selected_thread.get_untracked(),
                snap.chat_threads.iter().any(|t| t.id == "thread-devpc-1"),
                snap.entity_hosts.get("thread-devpc-1").cloned(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_remote_done && creating_scopes_empty,
        "devpc creating state must clear once RPC resolves"
    );
    ensure!(
        !pending_all_done,
        "ui.pending must return to false once all concurrent creates finish"
    );
    ensure!(
        has_devpc_thread && selected_after_devpc == "thread-devpc-1",
        "devpc thread must be inserted into snapshot and opened (has={has_devpc_thread}, selected={selected_after_devpc:?})"
    );
    ensure!(
        devpc_entity_host.as_deref() == Some("devpc"),
        "devpc thread must be mapped to entity_hosts['thread-devpc-1'] = 'devpc', got {devpc_entity_host:?}"
    );
    ensure!(
        op_err_after_devpc.is_empty(),
        "operation_error must stay empty after successful devpc create, got {op_err_after_devpc:?}"
    );
    ensure!(
        !s.mounted.text("Creating…"),
        "'Creating…' placeholder must be removed after all creates finish"
    );

    // Apply a stale snapshot (omitting thread-devpc-1) to verify committed_writes
    // overlay retains BOTH the thread AND its 'devpc' host attribution (catches
    // resolve_target_host falling back to 'local').
    s.apply_snapshot(stale_snap)?;
    let (survived_stale, stale_entity_host) = s.read(|ui| {
        let snap = ui.snapshot.get_untracked();
        (
            snap.chat_threads.iter().any(|t| t.id == "thread-devpc-1"),
            snap.entity_hosts.get("thread-devpc-1").cloned(),
        )
    })?;
    ensure!(
        survived_stale,
        "thread-devpc-1 must survive stale snapshot via committed_writes overlay"
    );
    ensure!(
        stale_entity_host.as_deref() == Some("devpc"),
        "committed_writes stale-snapshot overlay must preserve entity_hosts['thread-devpc-1'] = 'devpc', got {stale_entity_host:?}"
    );
    world.hit("ui_perf_async.conv_create_completion_and_cleanup");

    // -------------------------------------------------------------------------
    // 3b. Per-machine Local General (GLOBAL_PROJECT_ID / "") scope normalization & dedup
    // -------------------------------------------------------------------------
    ensure!(
        chats_state::general_scope_for_host("") == GLOBAL_PROJECT_ID
            && chats_state::general_scope_for_host("local") == GLOBAL_PROJECT_ID
            && chats_state::general_scope_for_host("devpc")
                == qualify_host_id("devpc", GLOBAL_PROJECT_ID)
            && chats_state::normalize_conversation_scope("") == GLOBAL_PROJECT_ID
            && chats_state::normalize_conversation_scope("__global__") == GLOBAL_PROJECT_ID
            && chats_state::normalize_conversation_scope("local::__global") == GLOBAL_PROJECT_ID
            && chats_state::normalize_conversation_scope(&qualify_host_id("local", "__global__"))
                == GLOBAL_PROJECT_ID
            && chats_state::normalize_conversation_scope(&qualify_host_id("devpc", "__global__"))
                == qualify_host_id("devpc", GLOBAL_PROJECT_ID),
        "per-host General scope normalization invariants failed"
    );

    // No legacy top-level GENERAL section or Open All-Projects Board button in Desktop sidebar.
    ensure!(
        s.mounted.node("Open All-Projects Board").is_none(),
        "Desktop sidebar must not mount removed 'Open All-Projects Board' button"
    );
    ensure!(
        !s.mounted
            .order
            .iter()
            .any(|id| s.mounted.visible(*id) && s.mounted.text_of(*id) == Some("GENERAL")),
        "Desktop sidebar must not render legacy top-level 'GENERAL' heading"
    );

    let local_gen_btn = chats_state::general_create_button_label(&local_host.name);
    let local_gen_creating_btn = chats_state::general_creating_button_label(&local_host.name, true);
    let devpc_gen_btn = chats_state::general_create_button_label(&devpc_host_online.name);
    let devpc_gen_scope = chats_state::general_scope_for_host("devpc");

    // Even when the active project belongs to remote `devpc`, pressing Local General `[+]`
    // must explicitly target `host_id: "local"` with `project_id: "__global"`.
    {
        let rpid = remote_proj_id.clone();
        s.act(move |ui| {
            ui.project.set(rpid);
        })?;
    }
    let _ = s.requests();
    s.press(&local_gen_btn)?;
    let (creating_global, creating_empty, creating_devpc_gen, op_err_general) = {
        let dgs = devpc_gen_scope.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(GLOBAL_PROJECT_ID),
                ui.is_creating_conversation(""),
                ui.is_creating_conversation(&dgs),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        creating_global && creating_empty && !creating_devpc_gen,
        "Local General create must mark GLOBAL_PROJECT_ID and '' as creating without affecting devpc General"
    );
    ensure!(
        op_err_general.is_empty(),
        "General create must not set operation_error, got {op_err_general:?}"
    );
    let general_creating_btn = s.mounted.node(&local_gen_creating_btn).with_context(|| {
        format!("sidebar must mount '{local_gen_creating_btn}' button while in flight")
    })?;
    ensure!(
        s.mounted.is_disabled(general_creating_btn),
        "General create button must be disabled while creating"
    );
    ensure!(
        s.mounted.text("Creating…"),
        "General section must render 'Creating…' placeholder while in flight"
    );
    let mut general_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        general_reqs.len() == 1,
        "expected 1 chat.thread.create RPC for General, got {}",
        general_reqs.len()
    );
    let general_req = general_reqs.remove(0);
    ensure!(
        general_req.params["project_id"] == json!(GLOBAL_PROJECT_ID)
            && general_req.params["host_id"] == json!("local"),
        "Local General create must send project_id={GLOBAL_PROJECT_ID} + host_id='local', got {}",
        general_req.params
    );

    // Calling create_conversation with "" while GLOBAL_PROJECT_ID is in flight must dedup silently.
    s.act(|ui| {
        chats_state::create_conversation(ui, String::new());
    })?;
    let dup_general_rpcs: Vec<_> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        dup_general_rpcs.is_empty(),
        "empty-string scope must dedup against in-flight GLOBAL_PROJECT_ID (got {} extra RPCs)",
        dup_general_rpcs.len()
    );
    let general_thread = make_thread(
        "thread-general-1",
        "conv-general-1",
        GLOBAL_PROJECT_ID,
        "General Chat",
    );
    let _ = general_req
        .response
        .send(Ok(json!({ "thread": general_thread })));
    s.pump()?;
    let (creating_global_done, selected_general) = s.read(|ui| {
        (
            ui.is_creating_conversation(GLOBAL_PROJECT_ID),
            ui.chats.selected_thread.get_untracked(),
        )
    })?;
    ensure!(
        !creating_global_done && selected_general == "thread-general-1",
        "General create must clear creating state and open thread-general-1 (creating={creating_global_done}, selected={selected_general:?})"
    );
    ensure!(
        s.mounted.text("General / General Chat"),
        "Local General thread header must display 'General / General Chat'"
    );
    world.hit("ui_perf_async.conv_create_general_scope_and_dedup");

    // -------------------------------------------------------------------------
    // 3c. Multi-host per-machine General isolation, empty remote machine, independent spinners,
    //     and remote General thread header attribution
    // -------------------------------------------------------------------------
    let empty_box_host = HostSummary {
        id: "empty-box".into(),
        name: "Empty Box".into(),
        is_local: false,
        transport_label: "tailscale".into(),
        endpoint_label: "empty.ts.net:9443".into(),
        ssh_target: None,
        server_id: Some("srv-empty-box".into()),
        server_pubkey_fingerprint: Some("fp-empty-box".into()),
        connection: HostConnectionState::Connected {
            rtt_ms: 420,
            api_version: 1,
            version: "0.1.0".into(),
            platform: "linux".into(),
        },
        active_agents: 0,
        max_agents: 2,
        project_count: 0,
        reconnect_count: 0,
        last_synced_at: Some(now_ms),
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    };
    // Use an UNQUALIFIED remote General thread ID so sidebar placement relies strictly on `entity_hosts`.
    let devpc_general_tid = "thread-devpc-general-seed".to_owned();
    let devpc_general_summary = ChatThreadSummary {
        id: devpc_general_tid.clone(),
        owner: ThreadOwner::conversation("conv-devpc-general-seed", GLOBAL_PROJECT_ID),
        scope_id: Some(GLOBAL_PROJECT_ID.to_owned()),
        bot_id: Some("main".to_owned()),
        title: "Devpc General Seed".to_owned(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms,
        last_sequence: 1,
        last_read_sequence: 1,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        active_acp_state: None,
        active_orchestration: None,
        archived: false,
        external_channel: None,
        created_at: now_ms,
    };
    // Seed an UNQUALIFIED remote General card thread (host attribution on card.id only -> tests card_host fallback)
    // and an UNQUALIFIED remote General merge-batch thread (host attribution on batch.id only -> tests batch fallback).
    let devpc_gen_card_id = "card-devpc-general-1".to_owned();
    let devpc_gen_card_tid = format!("thread:card:{devpc_gen_card_id}");
    let mut devpc_gen_card = s
        .read(|ui| {
            ui.snapshot
                .with_untracked(|snap| snap.cards.first().cloned())
        })?
        .context("fixture missing template card")?;
    devpc_gen_card.id = devpc_gen_card_id.clone();
    devpc_gen_card.project_id = GLOBAL_PROJECT_ID.to_owned();
    devpc_gen_card.number = 901;
    devpc_gen_card.title = "Devpc General Card Task".to_owned();
    devpc_gen_card.stage = "develop".to_owned();
    devpc_gen_card.archived_at = None;
    devpc_gen_card.removed_at = None;
    devpc_gen_card.resolution = None;
    devpc_gen_card.created_at = now_ms;
    let devpc_gen_card_thread = ChatThreadSummary {
        id: devpc_gen_card_tid,
        owner: ThreadOwner::Resource(ResourceRef::new(
            "card",
            devpc_gen_card_id.clone(),
            Some(GLOBAL_PROJECT_ID.to_owned()),
        )),
        scope_id: Some(GLOBAL_PROJECT_ID.to_owned()),
        bot_id: None,
        title: "Devpc General Card Task".to_owned(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms.saturating_sub(5_000),
        last_sequence: 1,
        last_read_sequence: 0,
        unread_count: 1,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        active_acp_state: None,
        active_orchestration: None,
        archived: false,
        external_channel: None,
        created_at: now_ms.saturating_sub(5_000),
    };
    let devpc_gen_batch_id = "batch-devpc-general-1".to_owned();
    let devpc_gen_batch_tid = format!("thread:merge_batch:{devpc_gen_batch_id}");
    let devpc_gen_batch = MergeBatch {
        id: devpc_gen_batch_id.clone(),
        project_id: GLOBAL_PROJECT_ID.to_owned(),
        profile_id: "default".to_owned(),
        provider_session_id: None,
        thread_id: Some(devpc_gen_batch_tid.clone()),
        target_branch: "main".to_owned(),
        target_head: "deadbeef".to_owned(),
        strategy: MergeStrategy::default(),
        sync_upstream: false,
        test_command: None,
        worktree: "/tmp/batch".to_owned(),
        state: "running".to_owned(),
        failure_kind: None,
        conflict_card_number: None,
        conflict_files: Vec::new(),
        test_output: None,
        items: Vec::new(),
        prompt: String::new(),
        error: None,
        queued_at: Some(now_ms),
        started_at: Some(now_ms),
        crash_retry_count: 0,
        created_at: now_ms.saturating_sub(10_000),
        updated_at: now_ms,
    };
    let devpc_gen_batch_thread = ChatThreadSummary {
        id: devpc_gen_batch_tid,
        owner: ThreadOwner::Resource(ResourceRef::new(
            "merge_batch",
            devpc_gen_batch_id.clone(),
            Some(GLOBAL_PROJECT_ID.to_owned()),
        )),
        scope_id: Some(GLOBAL_PROJECT_ID.to_owned()),
        bot_id: None,
        title: "Devpc General Merge Batch".to_owned(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms.saturating_sub(10_000),
        last_sequence: 1,
        last_read_sequence: 1,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        active_acp_state: None,
        active_orchestration: None,
        archived: false,
        external_channel: None,
        created_at: now_ms.saturating_sub(10_000),
    };
    // Include a disabled remote host in `ui.hosts` (absent from `snap.host_summaries`) to prove
    // Desktop sidebar omits disabled hosts instead of leaking a dead machine / Retry / General row.
    let disabled_box_host = HostSummary {
        id: "disabled-box".into(),
        name: "Disabled Box".into(),
        is_local: false,
        transport_label: "tailscale".into(),
        endpoint_label: "disabled.ts.net:9443".into(),
        ssh_target: None,
        server_id: None,
        server_pubkey_fingerprint: None,
        connection: HostConnectionState::Offline {
            error: "Disabled".into(),
            cached_at: None,
        },
        active_agents: 0,
        max_agents: 2,
        project_count: 0,
        reconnect_count: 0,
        last_synced_at: None,
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    };
    {
        let hosts = vec![
            local_host.clone(),
            devpc_host_online.clone(),
            empty_box_host.clone(),
            disabled_box_host,
        ];
        let eb_summary = empty_box_host.clone();
        let dgs_tid = devpc_general_tid.clone();
        let dgs_row = devpc_general_summary;
        let card_id = devpc_gen_card_id.clone();
        let batch_id = devpc_gen_batch_id.clone();
        s.act(move |ui| {
            ui.hosts.set(hosts);
            ui.snapshot.update(|snap| {
                snap.host_summaries.insert("empty-box".into(), eb_summary);
                snap.entity_hosts.insert(dgs_tid, "devpc".into());
                snap.entity_hosts.insert(card_id, "devpc".into());
                snap.entity_hosts.insert(batch_id, "devpc".into());
                snap.cards.push(devpc_gen_card);
                snap.merge_batches.push(devpc_gen_batch);
                snap.chat_threads.push(dgs_row);
                snap.chat_threads.push(devpc_gen_card_thread);
                snap.chat_threads.push(devpc_gen_batch_thread);
            });
        })?;
    }

    // Disabled remote host must NOT render a machine heading or General `[+]` button.
    ensure!(
        !s.mounted.text("DISABLED BOX")
            && s.mounted
                .node(&chats_state::general_create_button_label("Disabled Box"))
                .is_none(),
        "Desktop sidebar must omit disabled remote hosts"
    );

    // Verify strict sidebar ordering including per-machine "General" sub-headings,
    // remote General card thread, and remote General merge-batch thread.
    let local_heading_upper = local_host.name.to_uppercase();
    let sidebar_y = |s: &PerfSession, needle: &str| -> Result<f32> {
        let rect = s
            .mounted
            .order
            .iter()
            .copied()
            .filter(|id| s.mounted.visible(*id) && s.mounted.text_of(*id) == Some(needle))
            .filter_map(|id| s.mounted.abs_rect(id))
            .find(|rect| rect.0 < canban_ui::rail::WORKSPACE_SIDEBAR_WIDTH)
            .with_context(|| format!("missing Desktop sidebar text {needle:?}"))?;
        Ok(rect.1)
    };
    let mut sidebar_general_hdr_ys: Vec<f32> = s
        .mounted
        .order
        .iter()
        .copied()
        .filter(|id| s.mounted.visible(*id) && s.mounted.text_of(*id) == Some("General"))
        .filter_map(|id| s.mounted.abs_rect(id))
        .filter(|rect| rect.0 < canban_ui::rail::WORKSPACE_SIDEBAR_WIDTH)
        .map(|rect| rect.1)
        .collect();
    sidebar_general_hdr_ys.sort_by(f32::total_cmp);
    ensure!(
        sidebar_general_hdr_ys.len() == 3,
        "Desktop sidebar must render exactly 3 'General' sub-headings (Local, DEVPC, EMPTY BOX), got {sidebar_general_hdr_ys:?}"
    );
    let y_local_hdr = sidebar_y(&s, &local_heading_upper)?;
    let y_local_gen = sidebar_y(&s, "General Chat")?;
    let y_devpc_hdr = sidebar_y(&s, "DEVPC")?;
    let y_devpc_gen = sidebar_y(&s, "Devpc General Seed")?;
    let y_devpc_card = sidebar_y(&s, "Devpc General Card Task")?;
    let y_devpc_batch = sidebar_y(&s, "Devpc General Merge Batch")?;
    let y_empty_hdr = sidebar_y(&s, "EMPTY BOX")?;
    ensure!(
        sidebar_general_hdr_ys.iter().all(|&y| y > y_local_hdr)
            && y_local_hdr < sidebar_general_hdr_ys[0]
            && sidebar_general_hdr_ys[0] < y_local_gen
            && y_local_gen < y_devpc_hdr
            && y_devpc_hdr < sidebar_general_hdr_ys[1]
            && sidebar_general_hdr_ys[1] < y_devpc_gen
            && y_devpc_gen < y_devpc_card
            && y_devpc_card < y_devpc_batch
            && y_devpc_batch < y_empty_hdr
            && y_empty_hdr < sidebar_general_hdr_ys[2],
        "Desktop sidebar must isolate General convs/cards/merge-batches strictly under their owning machine's General heading: hdrs={sidebar_general_hdr_ys:?}, local_hdr={y_local_hdr}, local_gen={y_local_gen}, devpc_hdr={y_devpc_hdr}, devpc_gen={y_devpc_gen}, devpc_card={y_devpc_card}, devpc_batch={y_devpc_batch}, empty_hdr={y_empty_hdr}"
    );

    // Archive model + blank-name host fallback check for remote General threads.
    {
        let mut archive_snap = s.read(|ui| ui.snapshot.get_untracked())?;
        archive_snap.host_summaries.insert(
            "blank-host".into(),
            HostSummary {
                id: "blank-host".into(),
                name: "   ".into(),
                is_local: false,
                transport_label: "tailscale".into(),
                endpoint_label: String::new(),
                ssh_target: None,
                server_id: None,
                server_pubkey_fingerprint: None,
                connection: devpc_host_online.connection.clone(),
                active_agents: 0,
                max_agents: 2,
                project_count: 0,
                reconnect_count: 0,
                last_synced_at: Some(now_ms),
                pending_mutations: 0,
                sync_conflicts: 0,
                next_retry_at: None,
            },
        );
        archive_snap
            .entity_hosts
            .insert("thread-arch-local".into(), "local".into());
        archive_snap
            .entity_hosts
            .insert("thread-arch-devpc".into(), "devpc".into());
        archive_snap
            .entity_hosts
            .insert("thread-arch-blank".into(), "blank-host".into());
        let mk_arch = |tid: &str, cid: &str, title: &str| ChatThreadSummary {
            id: tid.to_owned(),
            owner: ThreadOwner::conversation(cid, GLOBAL_PROJECT_ID),
            scope_id: Some(GLOBAL_PROJECT_ID.to_owned()),
            bot_id: Some("main".to_owned()),
            title: title.to_owned(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms,
            last_sequence: 1,
            last_read_sequence: 1,
            unread_count: 0,
            has_unread_error: false,
            last_error: None,
            last_preview: None,
            active_acp_state: None,
            active_orchestration: None,
            archived: true,
            external_channel: None,
            created_at: now_ms,
        };
        archive_snap.chat_threads.extend([
            mk_arch("thread-arch-local", "c-arch-local", "Archived Local Gen"),
            mk_arch("thread-arch-devpc", "c-arch-devpc", "Archived Devpc Gen"),
            mk_arch("thread-arch-blank", "c-arch-blank", "Archived Blank Gen"),
        ]);
        let entries = canban_ui::archive::model::conversation_entries(&archive_snap, "");
        let label_of = |tid: &str| {
            entries
                .iter()
                .find(|e| e.thread_id == tid)
                .map(|e| e.scope_label.as_str())
        };
        ensure!(
            label_of("thread-arch-local") == Some("General")
                && label_of("thread-arch-devpc") == Some("General · devpc")
                && label_of("thread-arch-blank") == Some("General · blank-host"),
            "archive conversation_entries must format local/remote/blank-name General scope_label cleanly: local={:?} devpc={:?} blank={:?}",
            label_of("thread-arch-local"),
            label_of("thread-arch-devpc"),
            label_of("thread-arch-blank"),
        );
    }

    // Empty remote machine (`empty-box`, 0 projects) renders its General `[+]` button and
    // tracks in-flight creation independently from Local General and devpc General.
    let empty_gen_btn = chats_state::general_create_button_label(&empty_box_host.name);
    let empty_gen_creating_btn =
        chats_state::general_creating_button_label(&empty_box_host.name, true);
    let empty_gen_scope = chats_state::general_scope_for_host("empty-box");
    let _ = s.requests();
    s.press(&empty_gen_btn)?;
    let (creating_empty_box, creating_local_still_false, creating_devpc_still_false) = {
        let egs = empty_gen_scope.clone();
        let dgs = devpc_gen_scope.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(&egs),
                ui.is_creating_conversation(GLOBAL_PROJECT_ID),
                ui.is_creating_conversation(&dgs),
            )
        })?
    };
    ensure!(
        creating_empty_box && !creating_local_still_false && !creating_devpc_still_false,
        "starting General create on empty-box must NOT spin Local or devpc General"
    );
    ensure!(
        s.mounted.node(&empty_gen_creating_btn).is_some()
            && s.mounted.node(&local_gen_btn).is_some()
            && s.mounted.node(&devpc_gen_btn).is_some(),
        "empty-box General button must show creating state while Local and devpc General buttons stay idle"
    );
    let mut empty_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        empty_reqs.len() == 1,
        "expected 1 chat.thread.create RPC for empty-box General, got {}",
        empty_reqs.len()
    );
    let empty_req = empty_reqs.remove(0);
    ensure!(
        empty_req.params["project_id"] == json!(GLOBAL_PROJECT_ID)
            && empty_req.params["host_id"] == json!("empty-box"),
        "empty-box General create must send project_id={GLOBAL_PROJECT_ID} + host_id='empty-box', got {}",
        empty_req.params
    );

    // Concurrently start Local General while empty-box General is still in flight.
    s.press(&local_gen_btn)?;
    let mut conc_local_gen_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        conc_local_gen_reqs.len() == 1,
        "expected concurrent Local General create while empty-box General is in flight, got {}",
        conc_local_gen_reqs.len()
    );
    let conc_local_gen_req = conc_local_gen_reqs.remove(0);
    let conc_local_thread = make_thread(
        "thread-general-local-2",
        "conv-general-local-2",
        GLOBAL_PROJECT_ID,
        "Local Concurrent General",
    );
    let _ = conc_local_gen_req
        .response
        .send(Ok(json!({ "thread": conc_local_thread })));
    s.pump()?;
    let (local_gen_cleared, empty_box_still_creating) = {
        let egs = empty_gen_scope.clone();
        s.read(move |ui| {
            (
                !ui.is_creating_conversation(GLOBAL_PROJECT_ID),
                ui.is_creating_conversation(&egs),
            )
        })?
    };
    ensure!(
        local_gen_cleared && empty_box_still_creating,
        "completing Local General must NOT clear in-flight empty-box General spinner"
    );

    // Capture a stale snapshot (omitting the upcoming remote General thread) to verify
    // `CommittedWrites` overlay preserves BOTH the unqualified thread and `entity_hosts["..."] = "empty-box"`.
    let stale_empty_snap = s.read(|ui| ui.snapshot.get_untracked())?;

    // Now resolve empty-box General create with an UNQUALIFIED thread ID and verify host attribution.
    let empty_box_tid = "thread-empty-box-general-1".to_owned();
    let empty_box_thread = make_thread(
        &empty_box_tid,
        "conv-empty-box-general-1",
        GLOBAL_PROJECT_ID,
        "Empty Box General Chat",
    );
    let _ = empty_req
        .response
        .send(Ok(json!({ "thread": empty_box_thread })));
    s.pump()?;
    let (empty_box_done, selected_empty_box, empty_box_entity_host) = {
        let egs = empty_gen_scope.clone();
        let tid = empty_box_tid.clone();
        s.read(move |ui| {
            let snap = ui.snapshot.get_untracked();
            (
                !ui.is_creating_conversation(&egs),
                ui.chats.selected_thread.get_untracked(),
                snap.entity_hosts.get(&tid).cloned(),
            )
        })?
    };
    ensure!(
        empty_box_done
            && selected_empty_box == empty_box_tid
            && empty_box_entity_host.as_deref() == Some("empty-box"),
        "empty-box General completion must clear spinner, select thread, and stamp entity_hosts='empty-box' (done={empty_box_done}, selected={selected_empty_box:?}, host={empty_box_entity_host:?})"
    );
    ensure!(
        s.mounted
            .text("General · Empty Box / Empty Box General Chat"),
        "Remote General thread header must display 'General · Empty Box / Empty Box General Chat'"
    );

    // Apply stale snapshot omitting `empty_box_tid` and prove `CommittedWrites` retains both
    // the unqualified thread and its `empty-box` host affinity under `EMPTY BOX`.
    s.apply_snapshot(stale_empty_snap)?;
    let (empty_survived_stale, empty_stale_host) = {
        let tid = empty_box_tid.clone();
        s.read(move |ui| {
            let snap = ui.snapshot.get_untracked();
            (
                snap.chat_threads.iter().any(|t| t.id == tid),
                snap.entity_hosts.get(&tid).cloned(),
            )
        })?
    };
    ensure!(
        empty_survived_stale && empty_stale_host.as_deref() == Some("empty-box"),
        "CommittedWrites must preserve unqualified remote General thread & entity_hosts='empty-box' across stale snapshot (survived={empty_survived_stale}, host={empty_stale_host:?})"
    );
    let y_empty_hdr_after_stale = sidebar_y(&s, "EMPTY BOX")?;
    let y_empty_gen_after_stale = sidebar_y(&s, "Empty Box General Chat")?;
    ensure!(
        y_empty_hdr_after_stale < y_empty_gen_after_stale,
        "Empty Box General thread must stay under EMPTY BOX after stale snapshot (hdr={y_empty_hdr_after_stale}, thread={y_empty_gen_after_stale})"
    );
    ensure!(
        s.mounted
            .text("General · Empty Box / Empty Box General Chat"),
        "Remote General thread header must still display 'General · Empty Box / Empty Box General Chat' after stale snapshot"
    );
    world.hit("ui_perf_async.per_machine_general_multihost");

    // -------------------------------------------------------------------------
    // 4. Mid-flight failure/disconnect rollback + subsequent retry recovery
    // -------------------------------------------------------------------------
    let _ = s.requests();
    {
        let pid = remote_proj_id.clone();
        s.act(move |ui| {
            chats_state::create_conversation(ui, pid);
        })?;
    }
    let mut fail_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        fail_reqs.len() == 1,
        "expected 1 chat.thread.create RPC before injecting failure, got {}",
        fail_reqs.len()
    );
    let fail_req = fail_reqs.remove(0);
    let _ = fail_req
        .response
        .send(Err(anyhow!("devpc disconnected mid-flight")));
    s.pump()?;

    let (creating_after_fail, pending_after_fail, op_err_after_fail) = {
        let rpid = remote_proj_id.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(&rpid),
                ui.pending.get_untracked(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_after_fail,
        "mid-flight RPC failure must immediately clear creating state (no stuck spinner)"
    );
    ensure!(
        !pending_after_fail,
        "ui.pending must return to false after mid-flight failure"
    );
    ensure!(
        op_err_after_fail.contains("devpc disconnected mid-flight"),
        "operation_error must report mid-flight failure, got {op_err_after_fail:?}"
    );
    ensure!(
        !s.mounted.text("Creating…"),
        "'Creating…' placeholder must clear after mid-flight failure"
    );

    // Retry after recovery must succeed cleanly.
    {
        let pid = remote_proj_id.clone();
        s.act(move |ui| {
            chats_state::create_conversation(ui, pid);
        })?;
    }
    let mut retry_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        retry_reqs.len() == 1,
        "expected 1 retry chat.thread.create RPC after failure rollback, got {}",
        retry_reqs.len()
    );
    let retry_req = retry_reqs.remove(0);
    let retry_thread = make_thread(
        "thread-devpc-retry",
        "conv-devpc-retry",
        &remote_proj_id,
        "Devpc Retry Chat",
    );
    let _ = retry_req
        .response
        .send(Ok(json!({ "thread": retry_thread })));
    s.pump()?;

    let (creating_after_retry, pending_after_retry, selected_after_retry, op_err_after_retry) = {
        let rpid = remote_proj_id.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(&rpid),
                ui.pending.get_untracked(),
                ui.chats.selected_thread.get_untracked(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_after_retry && !pending_after_retry,
        "retry completion must leave creating=false and pending=false"
    );
    ensure!(
        selected_after_retry == "thread-devpc-retry",
        "retry create must open 'thread-devpc-retry', got {selected_after_retry:?}"
    );
    ensure!(
        op_err_after_retry.is_empty(),
        "retry create must clear previous operation_error, got {op_err_after_retry:?}"
    );
    world.hit("ui_perf_async.conv_create_failure_rollback_and_retry");

    // -------------------------------------------------------------------------
    // 5. Offline local-intent queuing for `chat.thread.create` (no hard offline rejection)
    //    + clean rollback on backend AuthFailed error
    // -------------------------------------------------------------------------
    let mut devpc_host_offline = devpc_host_online.clone();
    devpc_host_offline.connection = HostConnectionState::Offline {
        error: "connection refused".into(),
        cached_at: Some(now_ms),
    };
    {
        let hosts = vec![local_host.clone(), devpc_host_offline.clone()];
        s.act(move |ui| {
            ui.hosts.set(hosts);
            ui.snapshot.update(|snap| {
                snap.host_summaries
                    .insert("devpc".into(), devpc_host_offline);
            });
            ui.operation_error.set(String::new());
        })?;
    }
    let _ = s.requests();

    s.press("New RemoteApp conversation")?;
    let mut offline_rpcs: Vec<_> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        offline_rpcs.len() == 1,
        "offline local-intent queuing must dispatch 1 chat.thread.create RPC to MultiHostClient outbox (got {})",
        offline_rpcs.len()
    );
    let offline_req = offline_rpcs.remove(0);
    ensure!(
        offline_req.params["host_id"].as_str() == Some("devpc")
            && offline_req.params["project_id"].as_str() == Some(remote_proj_id.as_str()),
        "offline chat.thread.create params mismatch: {:?}",
        offline_req.params
    );
    let offline_thread = make_thread(
        "thread:conv-devpc-offline-1",
        "conv-devpc-offline-1",
        &remote_proj_id,
        "New conversation",
    );
    let _ = offline_req.response.send(Ok(json!({
        "offline_queued": true,
        "thread": offline_thread,
    })));
    s.pump()?;

    let (creating_offline, pending_offline, selected_offline, has_offline_thread, op_err_offline) = {
        let rpid = remote_proj_id.clone();
        s.read(move |ui| {
            let snap = ui.snapshot.get_untracked();
            (
                ui.is_creating_conversation(&rpid),
                ui.pending.get_untracked(),
                ui.chats.selected_thread.get_untracked(),
                snap.chat_threads
                    .iter()
                    .any(|t| t.id == "thread:conv-devpc-offline-1"),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_offline && !pending_offline,
        "offline-queued create must clear creating & pending once receipt returns"
    );
    ensure!(
        op_err_offline.is_empty(),
        "offline-queued create must NOT set operation_error, got {op_err_offline:?}"
    );
    ensure!(
        has_offline_thread && selected_offline == "thread:conv-devpc-offline-1",
        "offline-queued create must insert synthetic thread and open it immediately (has={has_offline_thread}, selected={selected_offline:?})"
    );
    ensure!(
        !s.mounted.text("Creating…"),
        "offline-queued create must clear 'Creating…' placeholder once receipt returns"
    );

    // Offline local-intent queuing on remote machine's General `[+]` dispatches
    // project_id=__global + host_id=devpc, opens the synthetic offline thread on devpc,
    // and leaves Local General `[+]` working cleanly while remote devpc is offline.
    s.act(|ui| {
        ui.operation_error.set(String::new());
    })?;
    let _ = s.requests();
    s.press(&devpc_gen_btn)?;
    let mut offline_gen_rpcs: Vec<_> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        offline_gen_rpcs.len() == 1
            && offline_gen_rpcs[0].params["host_id"].as_str() == Some("devpc")
            && offline_gen_rpcs[0].params["project_id"].as_str() == Some(GLOBAL_PROJECT_ID),
        "offline remote General (+) must dispatch 1 chat.thread.create with host_id=devpc + project_id=__global (got {:?})",
        offline_gen_rpcs
            .iter()
            .map(|r| &r.params)
            .collect::<Vec<_>>()
    );
    let offline_gen_thread = make_thread(
        "thread:conv-devpc-general-offline-1",
        "conv-devpc-general-offline-1",
        GLOBAL_PROJECT_ID,
        "New conversation",
    );
    let _ = offline_gen_rpcs.remove(0).response.send(Ok(json!({
        "offline_queued": true,
        "thread": offline_gen_thread,
    })));
    s.pump()?;
    let (
        creating_devpc_gen_offline,
        selected_devpc_gen_offline,
        host_devpc_gen_offline,
        op_err_devpc_gen_offline,
    ) = {
        let dgs = devpc_gen_scope.clone();
        s.read(move |ui| {
            let snap = ui.snapshot.get_untracked();
            (
                ui.is_creating_conversation(&dgs),
                ui.chats.selected_thread.get_untracked(),
                snap.entity_hosts
                    .get("thread:conv-devpc-general-offline-1")
                    .cloned(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_devpc_gen_offline
            && selected_devpc_gen_offline == "thread:conv-devpc-general-offline-1"
            && host_devpc_gen_offline.as_deref() == Some("devpc")
            && op_err_devpc_gen_offline.is_empty(),
        "offline remote General (+) must open offline-queued thread on devpc without error (creating={creating_devpc_gen_offline}, selected={selected_devpc_gen_offline:?}, host={host_devpc_gen_offline:?}, err={op_err_devpc_gen_offline:?})"
    );
    // Local General `[+]` still works while remote devpc is offline.
    s.press(&local_gen_btn)?;
    let mut local_while_remote_offline_reqs: Vec<RpcRequest> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        local_while_remote_offline_reqs.len() == 1,
        "Local General (+) must still dispatch while devpc is offline (got {})",
        local_while_remote_offline_reqs.len()
    );
    let local_offline_req = local_while_remote_offline_reqs.remove(0);
    let local_offline_thread = make_thread(
        "thread-general-local-while-offline",
        "conv-general-local-while-offline",
        GLOBAL_PROJECT_ID,
        "Local While Remote Offline",
    );
    let _ = local_offline_req
        .response
        .send(Ok(json!({ "thread": local_offline_thread })));
    s.pump()?;

    // Non-queueable backend error (e.g. AuthFailed) must roll back creating/pending and report error cleanly.
    let mut devpc_host_auth_failed = devpc_host_online;
    devpc_host_auth_failed.connection = HostConnectionState::AuthFailed {
        error: "token expired".into(),
    };
    {
        let hosts = vec![local_host, devpc_host_auth_failed.clone()];
        s.act(move |ui| {
            ui.hosts.set(hosts);
            ui.snapshot.update(|snap| {
                snap.host_summaries
                    .insert("devpc".into(), devpc_host_auth_failed);
            });
            ui.operation_error.set(String::new());
        })?;
    }
    let _ = s.requests();
    s.press("New RemoteApp conversation")?;
    let mut auth_failed_rpcs: Vec<_> = s
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        auth_failed_rpcs.len() == 1,
        "AuthFailed host must still delegate policy check to backend RPC (got {})",
        auth_failed_rpcs.len()
    );
    let _ = auth_failed_rpcs
        .remove(0)
        .response
        .send(Err(anyhow!("devpc authentication failed: token expired")));
    s.pump()?;
    let (creating_auth_failed, pending_auth_failed, op_err_auth_failed) = {
        let rpid = remote_proj_id.clone();
        s.read(move |ui| {
            (
                ui.is_creating_conversation(&rpid),
                ui.pending.get_untracked(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_auth_failed && !pending_auth_failed,
        "AuthFailed backend rejection must leave creating=false and pending=false"
    );
    ensure!(
        op_err_auth_failed.contains("authentication failed")
            && op_err_auth_failed.contains("devpc"),
        "AuthFailed backend rejection must populate operation_error for devpc, got {op_err_auth_failed:?}"
    );
    world.hit("ui_perf_async.conv_create_offline_local_intent_queue");

    Ok(())
}

type MobileUiAction = Box<dyn FnOnce(Ui, MobileState) + Send>;

#[derive(Default)]
struct MobileDriverState {
    next: Option<MobileUiAction>,
    requests: VecDeque<RpcRequest>,
    clock: Clock,
}

type MobileDriver = SimPropHandle<MobileDriverState>;

#[derive(Clone, PartialEq, Props)]
struct MobilePerfAppProps {
    #[prop(default)]
    initial_snapshot: Prop<Value>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    seed: Prop<u64>,
    #[prop(default)]
    driver: Prop<MobileDriver>,
}

#[component]
fn MobilePerfApp(props: MobilePerfAppProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let driver = props.driver.get_untracked();
    let clock_ms = driver.lock().clock.clone();
    let ui = Ui::with_clock(move || clock_ms.unix_ms() as u64);
    let state = MobileState::new();
    let req_driver = driver.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(props.seed.get_untracked()),
        move |method, params, project| {
            let (response, receive) = oneshot::channel();
            req_driver.lock().requests.push_back(RpcRequest {
                method,
                params,
                project,
                response,
            });
            async move { receive.await? }
        },
    );
    let initial: Snapshot =
        serde_json::from_value(props.initial_snapshot.get_untracked()).expect("initial snapshot");
    let hosts: Vec<HostSummary> = initial.host_summaries.values().cloned().collect();
    batch(move || {
        ui.onboarded.set(true);
        ui.window_size.set((412.0, 915.0));
        ui.narrow.set(true);
        ui.runtime_clock.set(now_ms);
        ui.apply_hosts(hosts);
        ui.snapshot.set(initial);
        ui.snapshot_ready.set(true);
    });
    state.select_tab(MobileTab::Chats);
    chats_state::init(ui);

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .w(px(0.))
                .h(px(0.))
                .label(ACT_CONTROL)
                .on_press(move |_: &()| {
                    let action = driver.lock().next.take().expect("queued mobile UI action");
                    action(ui, state);
                }),
        )
        .child(mobile::screen(ui, state))
}

struct MobilePerfSession {
    core: Core<ApproxTextEngine>,
    mounted: SimMountedTree,
    clock: Clock,
    runtime: tokio::runtime::Runtime,
    driver: MobileDriver,
}

impl MobilePerfSession {
    fn new(now_ms: u64, seed: u64, initial: Snapshot) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (mut core, clock) = new_headless_core(412.0, 1800.0, now_ms);
        let _time = clock.enter();
        let _rt = runtime.enter();
        core.set_tree_order_tracking(true);
        let driver = MobileDriver::new(MobileDriverState {
            clock: clock.clone(),
            ..Default::default()
        });
        let capture = driver.clone();
        let initial_val = serde_json::to_value(initial)?;
        core.mount_root(&Root::new::<MobilePerfApp>(move || MobilePerfAppProps {
            initial_snapshot: initial_val.clone().into(),
            now_ms: now_ms.into(),
            seed: seed.into(),
            driver: capture.clone().into(),
        }));
        let mut mounted = SimMountedTree::default();
        mounted.pump_perf(&mut core, &clock)?;
        drop(_rt);
        Ok(Self {
            core,
            mounted,
            clock,
            runtime,
            driver,
        })
    }

    fn press(&mut self, label: &str) -> Result<OpCounts> {
        let node = self
            .mounted
            .node(label)
            .with_context(|| format!("missing mobile control {label:?}"))?;
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        ensure!(
            self.core
                .component_event(node, EventKind::Press, &EventPayload::None),
            "Press handler missing on {node:?} ({label:?})"
        );
        self.mounted.pump_perf(&mut self.core, &self.clock)
    }

    fn pump(&mut self) -> Result<OpCounts> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted.pump_perf(&mut self.core, &self.clock)
    }

    fn act(&mut self, action: impl FnOnce(Ui, MobileState) + Send + 'static) -> Result<OpCounts> {
        self.driver.lock().next.replace(Box::new(action));
        self.press(ACT_CONTROL)
    }

    fn read<T: Send + 'static>(
        &mut self,
        read: impl FnOnce(Ui, MobileState) -> T + Send + 'static,
    ) -> Result<T> {
        let result = Arc::new(Mutex::new(None));
        let out = result.clone();
        self.act(move |ui, st| {
            out.lock().unwrap().replace(read(ui, st));
        })?;
        result
            .lock()
            .unwrap()
            .take()
            .context("mobile UI observation missing")
    }

    fn requests(&self) -> Vec<RpcRequest> {
        self.driver.lock().requests.drain(..).collect()
    }
}

fn mobile_conversation_create_feedback_and_concurrency(
    world: &mut SimWorld,
    now_ms: u64,
    seed: u64,
) -> Result<()> {
    let mut snap = build_fixture(1, now_ms);
    let local_proj = snap
        .projects
        .first()
        .context("fixture missing local project")?
        .clone();
    let local_proj_id = local_proj.id.clone();
    let local_proj_name = local_proj.name.clone();
    let remote_proj_id = "proj-mobile-devpc".to_owned();
    let mut remote_proj = local_proj;
    remote_proj.id = remote_proj_id.clone();
    remote_proj.name = "MobileRemote".into();
    snap.projects.push(remote_proj);
    snap.entity_hosts
        .insert(local_proj_id.clone(), "local".into());
    snap.entity_hosts
        .insert(remote_proj_id.clone(), "devpc".into());

    let local_host = snap
        .host_summaries
        .get("local")
        .cloned()
        .context("fixture missing local host")?;
    let devpc_host_online = HostSummary {
        id: "devpc".into(),
        name: "devpc".into(),
        is_local: false,
        transport_label: "tailscale".into(),
        endpoint_label: "devpc.ts.net:9443".into(),
        ssh_target: None,
        server_id: Some("srv-devpc".into()),
        server_pubkey_fingerprint: Some("fp-devpc".into()),
        connection: HostConnectionState::Connected {
            rtt_ms: 900,
            api_version: 1,
            version: "0.1.0".into(),
            platform: "linux".into(),
        },
        active_agents: 0,
        max_agents: 4,
        project_count: 1,
        reconnect_count: 0,
        last_synced_at: Some(now_ms),
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    };
    snap.host_summaries
        .insert("devpc".into(), devpc_host_online.clone());

    let make_thread = |thread_id: &str, conv_id: &str, project_id: &str, title: &str| ChatThread {
        id: thread_id.to_owned(),
        owner: ThreadOwner::conversation(conv_id.to_owned(), project_id.to_owned()),
        scope_id: Some(project_id.to_owned()),
        bot_id: Some("main".to_owned()),
        title: title.to_owned(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms,
        last_sequence: 0,
        archived: false,
        external_channel: None,
        created_at: now_ms,
    };

    let mut ms = MobilePerfSession::new(now_ms, seed ^ 0xA0B1_1E01, snap)?;
    let _ = ms.requests();

    // 1. Mobile remote create via real mounted `+` button press -> instant t=0ms optimistic
    //    navigation into `MobileRoute::Chat { thread_id: "...thread:conv-..." }` with ZERO
    //    `"Creating…"` spinner lock, and `"thread_id"` param passed to `chat.thread.create`.
    ms.press("New MobileRemote conversation")?;
    let (creating_remote, op_err_remote, route_remote_t0, has_opt_remote, opt_remote_host) = {
        let rpid = remote_proj_id.clone();
        ms.read(move |ui, st| {
            let snap = ui.snapshot.get_untracked();
            let route = st.stack.get_untracked().last().cloned();
            let (has_opt, host) = match &route {
                Some(mobile::MobileRoute::Chat { thread_id }) => (
                    snap.chat_threads.iter().any(|t| t.id == *thread_id),
                    snap.entity_hosts.get(thread_id).cloned(),
                ),
                _ => (false, None),
            };
            (
                ui.is_creating_conversation(&rpid),
                ui.operation_error.get_untracked(),
                route,
                has_opt,
                host,
            )
        })?
    };
    let opt_remote_tid = match route_remote_t0 {
        Some(mobile::MobileRoute::Chat { thread_id })
            if canban_types::unqualified_entity_id(&thread_id).starts_with("thread:conv-") =>
        {
            thread_id
        }
        other => bail!(
            "mobile remote create must immediately navigate at t=0ms to MobileRoute::Chat {{ thread_id: '...thread:conv-...' }}, got {other:?}"
        ),
    };
    ensure!(
        !creating_remote
            && op_err_remote.is_empty()
            && has_opt_remote
            && opt_remote_host.as_deref() == Some("devpc"),
        "mobile remote optimistic create must not spinner-lock and must seed snapshot+devpc host (creating={creating_remote}, err={op_err_remote:?}, has={has_opt_remote}, host={opt_remote_host:?})"
    );
    ensure!(
        !ms.mounted.text("Creating…")
            && ms
                .mounted
                .node("Creating MobileRemote conversation")
                .is_none(),
        "mobile create must NOT render 'Creating…' spinner lock"
    );
    let mut mobile_devpc_reqs: Vec<RpcRequest> = ms
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        mobile_devpc_reqs.len() == 1,
        "expected 1 mobile chat.thread.create RPC for devpc, got {}",
        mobile_devpc_reqs.len()
    );
    let mobile_devpc_req = mobile_devpc_reqs.remove(0);
    let remote_bare_tid = mobile_devpc_req.params["thread_id"]
        .as_str()
        .context("mobile remote chat.thread.create must pass 'thread_id' param")?
        .to_owned();
    ensure!(
        remote_bare_tid.starts_with("thread:conv-")
            && mobile_devpc_req.params["project_id"] == json!(remote_proj_id)
            && mobile_devpc_req.params["host_id"] == json!("devpc")
            && canban_types::qualify_host_id("devpc", &remote_bare_tid) == opt_remote_tid,
        "mobile remote chat.thread.create params mismatch: params={} opt_tid={opt_remote_tid}",
        mobile_devpc_req.params
    );

    // 2. Concurrent local create on Mobile while devpc RPC is still in flight.
    ms.act(|_, st| {
        st.pop();
        st.select_tab(MobileTab::Chats);
    })?;
    let _ = ms.requests();
    let local_mobile_label = format!("New {local_proj_name} conversation");
    let local_mobile_btn = ms.mounted.node(&local_mobile_label).with_context(|| {
        format!("mobile sibling button {local_mobile_label:?} must stay mounted")
    })?;
    ensure!(
        !ms.mounted.is_disabled(local_mobile_btn),
        "mobile sibling local button must remain enabled while devpc is in flight"
    );
    ms.press(&local_mobile_label)?;
    let route_local_t0 = ms.read(|_, st| st.stack.get_untracked().last().cloned())?;
    let opt_local_tid = match route_local_t0 {
        Some(mobile::MobileRoute::Chat { thread_id }) if thread_id.starts_with("thread:conv-") => {
            thread_id
        }
        other => bail!(
            "mobile local create must immediately navigate at t=0ms to MobileRoute::Chat {{ thread_id: 'thread:conv-...' }}, got {other:?}"
        ),
    };
    let mut mobile_local_reqs: Vec<RpcRequest> = ms
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        mobile_local_reqs.len() == 1,
        "expected 1 concurrent mobile chat.thread.create RPC for local, got {}",
        mobile_local_reqs.len()
    );
    let mobile_local_req = mobile_local_reqs.remove(0);
    ensure!(
        mobile_local_req.params["thread_id"].as_str() == Some(opt_local_tid.as_str())
            && mobile_local_req.params["project_id"] == json!(local_proj_id)
            && mobile_local_req.params["host_id"] == json!("local"),
        "mobile local chat.thread.create must pass matching client thread_id={opt_local_tid}: {}",
        mobile_local_req.params
    );
    let local_conv_id = opt_local_tid
        .strip_prefix("thread:")
        .unwrap_or("conv-mobile-local");
    let local_thread = make_thread(
        &opt_local_tid,
        local_conv_id,
        &local_proj_id,
        "Mobile Local Chat",
    );
    let _ = mobile_local_req
        .response
        .send(Ok(json!({ "thread": local_thread })));
    ms.pump()?;
    let (local_committed_count, remote_still_in_snap, route_after_local) = {
        let ltid = opt_local_tid.clone();
        let rtid = opt_remote_tid.clone();
        ms.read(move |ui, st| {
            let snap = ui.snapshot.get_untracked();
            (
                snap.chat_threads
                    .iter()
                    .filter(|t| t.id == ltid && t.title == "Mobile Local Chat")
                    .count(),
                snap.chat_threads.iter().any(|t| t.id == rtid),
                st.stack.get_untracked().last().cloned(),
            )
        })?
    };
    ensure!(
        local_committed_count == 1
            && remote_still_in_snap
            && matches!(
                route_after_local,
                Some(mobile::MobileRoute::Chat { ref thread_id }) if thread_id == &opt_local_tid
            ),
        "mobile local commit must update thread in place without disturbing in-flight remote thread (count={local_committed_count}, remote={remote_still_in_snap}, route={route_after_local:?})"
    );

    // 3. Resolve devpc RPC on Mobile (server echoes client-chosen ID -> updates in place with devpc host).
    let remote_conv_id = remote_bare_tid
        .strip_prefix("thread:")
        .unwrap_or("conv-mobile-devpc");
    let devpc_thread = make_thread(
        &opt_remote_tid,
        remote_conv_id,
        &remote_proj_id,
        "Mobile Devpc Chat",
    );
    let _ = mobile_devpc_req
        .response
        .send(Ok(json!({ "thread": devpc_thread })));
    ms.pump()?;
    let (creating_done, devpc_count, devpc_host) = {
        let rpid = remote_proj_id.clone();
        let rtid = opt_remote_tid.clone();
        ms.read(move |ui, _| {
            let snap = ui.snapshot.get_untracked();
            (
                ui.is_creating_conversation(&rpid),
                snap.chat_threads
                    .iter()
                    .filter(|t| t.id == rtid && t.title == "Mobile Devpc Chat")
                    .count(),
                snap.entity_hosts.get(&rtid).cloned(),
            )
        })?
    };
    ensure!(
        !creating_done && devpc_count == 1 && devpc_host.as_deref() == Some("devpc"),
        "mobile devpc create must complete cleanly with devpc entity_host (creating={creating_done}, count={devpc_count}, host={devpc_host:?})"
    );

    // Return to Mobile Chats list for failure rollback & offline fast-fail checks.
    ms.act(|_, st| {
        st.pop();
        st.pop();
        st.select_tab(MobileTab::Chats);
    })?;
    let _ = ms.requests();

    // 4. Mobile mid-flight genuine server `Err` rolls back empty optimistic thread + pops Chat route.
    ms.press("New MobileRemote conversation")?;
    let fail_route_t0 = ms.read(|_, st| st.stack.get_untracked().last().cloned())?;
    let fail_opt_tid = match fail_route_t0 {
        Some(mobile::MobileRoute::Chat { thread_id })
            if canban_types::unqualified_entity_id(&thread_id).starts_with("thread:conv-") =>
        {
            thread_id
        }
        other => bail!(
            "mobile create before failure must optimistically navigate into Chat, got {other:?}"
        ),
    };
    let mut mobile_fail_reqs: Vec<RpcRequest> = ms
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        mobile_fail_reqs.len() == 1
            && mobile_fail_reqs[0].params["thread_id"]
                .as_str()
                .is_some_and(|s| s.starts_with("thread:conv-")),
        "expected 1 mobile chat.thread.create RPC with thread_id before failure, got {}",
        mobile_fail_reqs.len()
    );
    let _ = mobile_fail_reqs
        .remove(0)
        .response
        .send(Err(anyhow!("mobile devpc stream reset")));
    ms.pump()?;
    let (still_in_snap, still_in_hosts, stack_after_fail, err_after_fail) = {
        let ftid = fail_opt_tid.clone();
        ms.read(move |ui, st| {
            let snap = ui.snapshot.get_untracked();
            (
                snap.chat_threads.iter().any(|t| t.id == ftid),
                snap.entity_hosts.contains_key(&ftid),
                st.stack.get_untracked(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !still_in_snap
            && !still_in_hosts
            && stack_after_fail.is_empty()
            && err_after_fail.contains("mobile devpc stream reset"),
        "mobile mid-flight failure must roll back empty optimistic thread, pop Chat route, and set operation_error (in_snap={still_in_snap}, in_hosts={still_in_hosts}, stack={stack_after_fail:?}, err={err_after_fail:?})"
    );
    ensure!(
        !ms.mounted.text("Creating…"),
        "mobile must never show 'Creating…' row"
    );

    // 4b. Mobile per-machine General concurrency & mid-flight failure rollback.
    ms.act(|ui, _| ui.operation_error.set(String::new()))?;
    let mobile_devpc_gen_btn = chats_state::general_create_button_label(&devpc_host_online.name);
    let mobile_local_gen_btn = chats_state::general_create_button_label(&local_host.name);
    let mobile_devpc_gen_scope = chats_state::general_scope_for_host("devpc");

    let _ = ms.requests();
    ms.press(&mobile_devpc_gen_btn)?;
    let m_devpc_gen_route = ms.read(|_, st| st.stack.get_untracked().last().cloned())?;
    let m_devpc_gen_opt_tid = match m_devpc_gen_route {
        Some(mobile::MobileRoute::Chat { thread_id })
            if canban_types::unqualified_entity_id(&thread_id).starts_with("thread:conv-") =>
        {
            thread_id
        }
        other => {
            bail!("mobile devpc General (+) must optimistically open Chat at t=0ms, got {other:?}")
        }
    };
    ensure!(
        !ms.mounted.text("Creating…"),
        "mobile devpc General (+) must NOT render 'Creating…' spinner lock"
    );
    let mut m_devpc_gen_reqs: Vec<RpcRequest> = ms
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        m_devpc_gen_reqs.len() == 1
            && m_devpc_gen_reqs[0].params["project_id"] == json!(GLOBAL_PROJECT_ID)
            && m_devpc_gen_reqs[0].params["host_id"] == json!("devpc")
            && m_devpc_gen_reqs[0].params["thread_id"]
                .as_str()
                .is_some_and(|s| s.starts_with("thread:conv-")),
        "mobile devpc General create must dispatch project_id=__global + host_id=devpc + thread_id, got {:?}",
        m_devpc_gen_reqs
            .iter()
            .map(|r| &r.params)
            .collect::<Vec<_>>()
    );
    let m_devpc_gen_req = m_devpc_gen_reqs.remove(0);

    // Pop back to Chats and concurrently tap local General on Mobile while devpc General is in flight.
    ms.act(|_, st| {
        st.pop();
        st.select_tab(MobileTab::Chats);
    })?;
    let _ = ms.requests();
    ms.press(&mobile_local_gen_btn)?;
    let m_local_gen_route = ms.read(|_, st| st.stack.get_untracked().last().cloned())?;
    let m_local_gen_opt_tid = match m_local_gen_route {
        Some(mobile::MobileRoute::Chat { thread_id }) if thread_id.starts_with("thread:conv-") => {
            thread_id
        }
        other => {
            bail!("mobile local General (+) must optimistically open Chat at t=0ms, got {other:?}")
        }
    };
    let mut m_local_gen_reqs: Vec<RpcRequest> = ms
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        m_local_gen_reqs.len() == 1
            && m_local_gen_reqs[0].params["project_id"] == json!(GLOBAL_PROJECT_ID)
            && m_local_gen_reqs[0].params["host_id"] == json!("local")
            && m_local_gen_reqs[0].params["thread_id"].as_str()
                == Some(m_local_gen_opt_tid.as_str()),
        "mobile concurrent local General create must dispatch project_id=__global + host_id=local + thread_id"
    );
    let m_local_gen_req = m_local_gen_reqs.remove(0);
    let m_local_gen_conv = m_local_gen_opt_tid
        .strip_prefix("thread:")
        .unwrap_or("conv-mobile-local-gen-1");
    let m_local_gen_thread = make_thread(
        &m_local_gen_opt_tid,
        m_local_gen_conv,
        GLOBAL_PROJECT_ID,
        "Mobile Local General",
    );
    let _ = m_local_gen_req
        .response
        .send(Ok(json!({ "thread": m_local_gen_thread })));
    ms.pump()?;
    let (m_local_gen_present, m_devpc_gen_present) = {
        let ltid = m_local_gen_opt_tid.clone();
        let rtid = m_devpc_gen_opt_tid.clone();
        ms.read(move |ui, _| {
            let snap = ui.snapshot.get_untracked();
            (
                snap.chat_threads
                    .iter()
                    .any(|t| t.id == ltid && t.title == "Mobile Local General"),
                snap.chat_threads.iter().any(|t| t.id == rtid),
            )
        })?
    };
    ensure!(
        m_local_gen_present && m_devpc_gen_present,
        "mobile local General completion must preserve both local General and in-flight devpc General threads"
    );

    // Inject mid-flight failure on mobile devpc General -> rolls back devpc optimistic thread
    // without touching local General thread (which stays open on stack), and reports error.
    let _ = m_devpc_gen_req
        .response
        .send(Err(anyhow!("mobile devpc general timeout")));
    ms.pump()?;
    let (m_devpc_gen_removed, m_local_still_open, m_devpc_gen_err) = {
        let rtid = m_devpc_gen_opt_tid.clone();
        let ltid = m_local_gen_opt_tid.clone();
        ms.read(move |ui, st| {
            let snap = ui.snapshot.get_untracked();
            (
                !snap.chat_threads.iter().any(|t| t.id == rtid)
                    && !snap.entity_hosts.contains_key(&rtid),
                matches!(
                    st.stack.get_untracked().last(),
                    Some(mobile::MobileRoute::Chat { thread_id }) if thread_id == &ltid
                ),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        m_devpc_gen_removed
            && m_local_still_open
            && m_devpc_gen_err.contains("mobile devpc general timeout"),
        "mobile devpc General mid-flight failure must roll back devpc optimistic thread, keep local chat open, and report error (removed={m_devpc_gen_removed}, local_open={m_local_still_open}, err={m_devpc_gen_err:?})"
    );
    ms.act(|_, st| {
        st.pop();
        st.select_tab(MobileTab::Chats);
    })?;

    // 5. Mobile offline local-intent queuing (no hard offline rejection)
    let mut devpc_offline = devpc_host_online;
    devpc_offline.connection = HostConnectionState::Offline {
        error: "unreachable".into(),
        cached_at: Some(now_ms),
    };
    {
        let hosts = vec![local_host, devpc_offline.clone()];
        ms.act(move |ui, _| {
            ui.hosts.set(hosts);
            ui.snapshot.update(|snap| {
                snap.host_summaries.insert("devpc".into(), devpc_offline);
            });
            ui.operation_error.set(String::new());
        })?;
    }
    let _ = ms.requests();
    ms.press("New MobileRemote conversation")?;
    let mut mobile_offline_rpcs: Vec<_> = ms
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        mobile_offline_rpcs.len() == 1,
        "mobile offline local-intent queuing must dispatch 1 chat.thread.create RPC (got {})",
        mobile_offline_rpcs.len()
    );
    let mobile_offline_thread = make_thread(
        "thread:conv-mobile-offline-1",
        "conv-mobile-offline-1",
        &remote_proj_id,
        "New conversation",
    );
    let _ = mobile_offline_rpcs.remove(0).response.send(Ok(json!({
        "offline_queued": true,
        "thread": mobile_offline_thread,
    })));
    ms.pump()?;
    let (
        creating_offline,
        pending_offline,
        has_mobile_offline,
        offline_host,
        pushed_route,
        err_offline,
    ) = {
        let rpid = remote_proj_id.clone();
        ms.read(move |ui, st| {
            let snap = ui.snapshot.get_untracked();
            (
                ui.is_creating_conversation(&rpid),
                ui.pending.get_untracked(),
                snap.chat_threads
                    .iter()
                    .any(|t| t.id == "thread:conv-mobile-offline-1"),
                snap.entity_hosts
                    .get("thread:conv-mobile-offline-1")
                    .cloned(),
                st.stack.get_untracked().last().cloned(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_offline
            && !pending_offline
            && has_mobile_offline
            && offline_host.as_deref() == Some("devpc")
            && matches!(
                pushed_route,
                Some(mobile::MobileRoute::Chat { ref thread_id })
                    if thread_id == "thread:conv-mobile-offline-1"
            )
            && err_offline.is_empty(),
        "mobile offline-queued create must clear creating & pending, push Chat route with devpc entity_host, and leave operation_error empty (got creating={creating_offline}, pending={pending_offline}, has={has_mobile_offline}, host={offline_host:?}, route={pushed_route:?}, err={err_offline:?})"
    );

    // Mobile offline local-intent queuing on devpc General `[+]` also dispatches
    // project_id=__global + host_id=devpc, opens the synthetic thread on devpc, and clears spinner.
    ms.act(|ui, st| {
        st.pop();
        ui.operation_error.set(String::new());
    })?;
    let _ = ms.requests();
    ms.press(&mobile_devpc_gen_btn)?;
    let mut m_offline_gen_rpcs: Vec<_> = ms
        .requests()
        .into_iter()
        .filter(|r| r.method == "chat.thread.create")
        .collect();
    ensure!(
        m_offline_gen_rpcs.len() == 1
            && m_offline_gen_rpcs[0].params["project_id"] == json!(GLOBAL_PROJECT_ID)
            && m_offline_gen_rpcs[0].params["host_id"] == json!("devpc"),
        "mobile offline devpc General (+) must dispatch 1 chat.thread.create with host_id=devpc + project_id=__global (got {:?})",
        m_offline_gen_rpcs
            .iter()
            .map(|r| &r.params)
            .collect::<Vec<_>>()
    );
    let m_offline_gen_thread = make_thread(
        "thread:conv-mobile-devpc-general-offline-1",
        "conv-mobile-devpc-general-offline-1",
        GLOBAL_PROJECT_ID,
        "New conversation",
    );
    let _ = m_offline_gen_rpcs.remove(0).response.send(Ok(json!({
        "offline_queued": true,
        "thread": m_offline_gen_thread,
    })));
    ms.pump()?;
    let (creating_gen_off, host_gen_off, route_gen_off, err_gen_off) = {
        let dgs = mobile_devpc_gen_scope;
        ms.read(move |ui, st| {
            let snap = ui.snapshot.get_untracked();
            (
                ui.is_creating_conversation(&dgs),
                snap.entity_hosts
                    .get("thread:conv-mobile-devpc-general-offline-1")
                    .cloned(),
                st.stack.get_untracked().last().cloned(),
                ui.operation_error.get_untracked(),
            )
        })?
    };
    ensure!(
        !creating_gen_off
            && host_gen_off.as_deref() == Some("devpc")
            && matches!(
                route_gen_off,
                Some(mobile::MobileRoute::Chat { ref thread_id })
                    if thread_id == "thread:conv-mobile-devpc-general-offline-1"
            )
            && err_gen_off.is_empty(),
        "mobile offline devpc General (+) must open offline-queued thread on devpc without error (creating={creating_gen_off}, host={host_gen_off:?}, route={route_gen_off:?}, err={err_gen_off:?})"
    );
    world.hit("ui_perf_async.mobile_conv_create_feedback_and_concurrency");
    Ok(())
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
        mutation_policy_exhaustiveness_gate(world)?;
        desktop_chat_cache_gap_and_reload_regressions(world, now_ms, seed)?;
        desktop_workbench_tasks_ux_regressions(world, now_ms, seed)?;
        conversation_create_multihost_feedback_and_concurrency(world, now_ms, seed)?;
        mobile_conversation_create_feedback_and_concurrency(world, now_ms, seed)?;
        transient_refresh_and_mutation_decoupling_regressions(world, now_ms, seed)?;
        committed_writes_and_settled_turns_reconcile_regressions(world, now_ms, seed)?;
        deferred_outbox_wakeup_isolation_regressions(world, seed)?;
        InvariantOracle::default().check_quiescent_invariants(world)?;
        Ok(super::finalize_digest(world))
    })
}

fn transient_refresh_and_mutation_decoupling_regressions(
    world: &mut SimWorld,
    now_ms: u64,
    seed: u64,
) -> Result<()> {
    use canban_ui::{
        mobile::chrome::{host_connection_status_for_target, offline_banner_hosts},
        presenter::{self, is_transient_connectivity_error},
    };
    use canban_ui_kit::Tone;

    // 1a. Verify `is_transient_connectivity_error` classification across transient vs permanent errors.
    for msg in [
        "Network request failed: fetch error",
        "HTTP 500: internal server error",
        "HTTP 502 Bad Gateway",
        "HTTP 502: upstream not found",
        "HTTP 503 Service Unavailable",
        "Could not refresh: HTTP 503: route not found",
        "HTTP 504 Gateway Timeout",
        "HTTP 504: upstream conflict",
        "HTTP 408 Request Timeout",
        "HTTP 429 Too Many Requests",
        "Could not refresh: request timed out",
        "Host is offline",
        "WebSocket disconnected",
    ] {
        ensure!(
            is_transient_connectivity_error(msg),
            "expected transient connectivity classification for {msg:?}"
        );
    }
    for msg in [
        "",
        "HTTP 400 Bad Request: invalid stage",
        "HTTP 401 Unauthorized",
        "HTTP 403 Forbidden",
        "HTTP 404 Not Found",
        "HTTP 404: card not found",
        "HTTP 409 Conflict: revision conflict",
        "Session expired",
        "Card revision conflict (expected 3, got 2)",
    ] {
        ensure!(
            !is_transient_connectivity_error(msg),
            "expected permanent/domain classification for {msg:?}"
        );
    }

    // 1b. Mount headless presenter with deterministic snapshot_fetcher + rpc_dispatcher.
    let snap = build_fixture(1, now_ms);
    let mut s = PerfSession::new(now_ms, seed ^ 0x51A0_0001, snap.clone(), "board", true)?;
    let _ = s.requests();

    let snap_queue: Arc<Mutex<VecDeque<Result<Option<Snapshot>>>>> =
        Arc::new(Mutex::new(VecDeque::new()));
    let fetcher_q = snap_queue.clone();
    s.act(move |ui| {
        ui.set_snapshot_fetcher(move || {
            let next = fetcher_q
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(None));
            async move { next }
        });
    })?;

    // Transient refresh error must keep `ui.operation_error` empty and leave `reconnect_epoch` at 0.
    snap_queue
        .lock()
        .unwrap()
        .push_back(Err(anyhow!("Network request failed: connection reset")));
    s.act(presenter::refresh)?;
    let (err_after_transient, transient_flag, epoch_after_transient) = s.read(|ui| {
        (
            ui.operation_error.get_untracked(),
            ui.operation_error_transient.get_untracked(),
            ui.reconnect_epoch.get_untracked(),
        )
    })?;
    ensure!(
        err_after_transient.is_empty() && !transient_flag && epoch_after_transient == 0,
        "transient refresh error must stay quiet: err={err_after_transient:?} transient={transient_flag} epoch={epoch_after_transient}"
    );

    // Subsequent successful refresh recovers and bumps `reconnect_epoch`.
    snap_queue.lock().unwrap().push_back(Ok(None));
    s.act(presenter::refresh)?;
    let epoch_after_recover = s.read(|ui| ui.reconnect_epoch.get_untracked())?;
    ensure!(
        epoch_after_recover == 1,
        "successful refresh after transient failure must bump reconnect_epoch to 1, got {epoch_after_recover}"
    );

    // Pre-existing transient `operation_error` is auto-cleared on successful refresh + bumps epoch.
    s.act(|ui| ui.set_operation_error("HTTP 503 Service Unavailable"))?;
    let (pre_err, pre_transient) = s.read(|ui| {
        (
            ui.operation_error.get_untracked(),
            ui.operation_error_transient.get_untracked(),
        )
    })?;
    ensure!(
        pre_err.contains("503") && pre_transient,
        "expected transient flag true for 503 error: err={pre_err:?} transient={pre_transient}"
    );
    snap_queue.lock().unwrap().push_back(Ok(Some(snap.clone())));
    s.act(presenter::refresh)?;
    let (cleared_err, cleared_transient, epoch_after_clear) = s.read(|ui| {
        (
            ui.operation_error.get_untracked(),
            ui.operation_error_transient.get_untracked(),
            ui.reconnect_epoch.get_untracked(),
        )
    })?;
    ensure!(
        cleared_err.is_empty() && !cleared_transient && epoch_after_clear == 2,
        "successful refresh must auto-clear transient error and bump reconnect_epoch: err={cleared_err:?} transient={cleared_transient} epoch={epoch_after_clear}"
    );

    // Permanent domain refresh error populates `ui.operation_error` with transient=false,
    // and is NOT auto-cleared by a subsequent successful refresh.
    snap_queue
        .lock()
        .unwrap()
        .push_back(Err(anyhow!("HTTP 403 Forbidden: token revoked")));
    s.act(presenter::refresh)?;
    let (dom_err, dom_transient) = s.read(|ui| {
        (
            ui.operation_error.get_untracked(),
            ui.operation_error_transient.get_untracked(),
        )
    })?;
    ensure!(
        dom_err.contains("403") && !dom_transient,
        "domain refresh error must populate operation_error with transient=false: err={dom_err:?} transient={dom_transient}"
    );
    snap_queue.lock().unwrap().push_back(Ok(None));
    s.act(presenter::refresh)?;
    let (dom_err_still, epoch_unchanged) = s.read(|ui| {
        (
            ui.operation_error.get_untracked(),
            ui.reconnect_epoch.get_untracked(),
        )
    })?;
    ensure!(
        dom_err_still.contains("403") && epoch_unchanged == 2,
        "successful refresh must not auto-clear permanent domain error or spuriously bump epoch: err={dom_err_still:?} epoch={epoch_unchanged}"
    );
    s.act(|ui| ui.clear_operation_error())?;

    // 2a. `card.move` succeeds on server while follow-up `app.state` fails transiently ->
    //     mutation stays committed (no rollback, no red failure banner).
    let mut moved_card = snap
        .cards
        .iter()
        .find(|c| c.id == "card-000")
        .context("fixture missing card-000")?
        .clone();
    moved_card.stage = "in_progress".into();
    moved_card.revision += 1;

    snap_queue
        .lock()
        .unwrap()
        .push_back(Err(anyhow!("HTTP 503 Service Unavailable")));
    s.act(|ui| presenter::move_card(ui, "card-000", "in_progress"))?;
    let move_req = s.request("card.move")?;
    s.respond(move_req, Ok(json!(moved_card)))?;
    let (card_stage, op_err_move, in_flight_move) = s.read(|ui| {
        let stage = ui.snapshot.with_untracked(|sn| {
            sn.cards
                .iter()
                .find(|c| c.id == "card-000")
                .map(|c| c.stage.clone())
                .unwrap_or_default()
        });
        (
            stage,
            ui.operation_error.get_untracked(),
            ui.in_flight_mutation_count(),
        )
    })?;
    ensure!(
        card_stage == "in_progress" && op_err_move.is_empty() && in_flight_move == 0,
        "card.move must stay committed when follow-up app.state fails transiently: stage={card_stage:?} err={op_err_move:?} in_flight={in_flight_move}"
    );
    ensure!(
        snap_queue.lock().unwrap().is_empty(),
        "follow-up refresh must have consumed the queued transient snapshot failure"
    );

    // 2b. Non-immediate mutation (`tag.create`) succeeds while inline post-mutation snapshot
    //     fetch fails transiently -> callback receives Ok, operation_error stays empty, and
    //     follow-up refresh runs and bumps reconnect_epoch.
    snap_queue
        .lock()
        .unwrap()
        .push_back(Err(anyhow!("HTTP 502 Bad Gateway")));
    snap_queue.lock().unwrap().push_back(Ok(None));
    let non_imm_outcome: Arc<Mutex<Option<Result<Value, String>>>> = Arc::new(Mutex::new(None));
    let non_imm_slot = non_imm_outcome.clone();
    s.act(move |ui| {
        presenter::dispatch_complete(
            ui,
            "tag.create",
            json!({ "name": "resilient" }),
            move |res| {
                non_imm_slot.lock().unwrap().replace(res);
            },
        );
    })?;
    let tag_req = s.request("tag.create")?;
    s.respond(tag_req, Ok(json!({ "name": "resilient" })))?;
    ensure!(
        matches!(non_imm_outcome.lock().unwrap().as_ref(), Some(Ok(_))),
        "non-immediate mutation must succeed even if inline post-mutation app.state fails transiently"
    );
    let (op_err_tag, epoch_after_tag) = s.read(|ui| {
        (
            ui.operation_error.get_untracked(),
            ui.reconnect_epoch.get_untracked(),
        )
    })?;
    ensure!(
        op_err_tag.is_empty() && epoch_after_tag == 3,
        "decoupled post-mutation refresh must keep operation_error empty and recover cleanly: err={op_err_tag:?} epoch={epoch_after_tag}"
    );
    ensure!(
        snap_queue.lock().unwrap().is_empty(),
        "follow-up refresh after transient inline snapshot failure must have drained queue"
    );

    // 3. `host_connection_status_for_target` & `offline_banner_hosts` checks (WebUI vs native).
    let local_base = snap
        .host_summaries
        .get("local")
        .cloned()
        .context("fixture missing local host")?;
    let mut local_offline = local_base.clone();
    local_offline.connection = HostConnectionState::Offline {
        error: "ws closed".into(),
        cached_at: Some(now_ms),
    };
    let mut local_reconnecting = local_base.clone();
    local_reconnecting.connection = HostConnectionState::Reconnecting {
        attempt: 2,
        error: "ws closed".into(),
    };
    let mut remote_offline = local_offline.clone();
    remote_offline.id = "devpc".into();
    remote_offline.name = "devpc".into();
    remote_offline.is_local = false;

    ensure!(
        host_connection_status_for_target(&local_offline, true)
            == ("Offline · Cached".to_owned(), Tone::Attention),
        "wasm32 local host when offline (cached) must report Offline · Cached/Attention, not Connected"
    );
    let mut local_offline_uncached = local_offline.clone();
    local_offline_uncached.connection = HostConnectionState::Offline {
        error: "ws closed".into(),
        cached_at: None,
    };
    ensure!(
        host_connection_status_for_target(&local_offline_uncached, true)
            == ("Offline".to_owned(), Tone::Attention),
        "wasm32 local host when offline (uncached) must report Offline/Attention, not Connected"
    );
    ensure!(
        host_connection_status_for_target(&local_reconnecting, true)
            == ("Reconnecting (#2)…".to_owned(), Tone::Info),
        "wasm32 local host when reconnecting must report Reconnecting (#2)…/Info"
    );
    let (conn_label, conn_tone) = host_connection_status_for_target(&local_base, true);
    ensure!(
        conn_label.starts_with("Connected") && conn_tone == Tone::Success,
        "wasm32 local host when connected must report Connected/Success, got ({conn_label:?}, {conn_tone:?})"
    );
    ensure!(
        host_connection_status_for_target(&local_offline, false)
            == ("Connected".to_owned(), Tone::Success),
        "native local host keeps Connected/Success"
    );

    ensure!(
        offline_banner_hosts(std::slice::from_ref(&local_offline), true).is_empty(),
        "wasm32 offline_sync_banner must omit local host so only ws_reconnect_banner displays"
    );
    let mixed_hosts = [local_offline, remote_offline];
    let web_mixed = offline_banner_hosts(&mixed_hosts, true);
    ensure!(
        web_mixed.len() == 1 && web_mixed[0].id == "devpc",
        "wasm32 offline_sync_banner must still display offline remote hosts, got {:?}",
        web_mixed.iter().map(|h| &h.id).collect::<Vec<_>>()
    );
    let native_mixed = offline_banner_hosts(&mixed_hosts, false);
    ensure!(
        native_mixed.len() == 1 && native_mixed[0].id == "devpc",
        "native offline_sync_banner must retain offline remote hosts, got {:?}",
        native_mixed.iter().map(|h| &h.id).collect::<Vec<_>>()
    );

    world.hit("ui_perf_async.transient_refresh_and_mutation_decoupled");
    Ok(())
}

fn committed_writes_and_settled_turns_reconcile_regressions(
    world: &mut SimWorld,
    now_ms: u64,
    seed: u64,
) -> Result<()> {
    use canban_types::{AcpSessionRecord, AcpSessionState, EnvEntryMeta, ProjectAgentOverride};
    use canban_ui::{chats::state::SettledTurnMarker, presenter};
    use std::collections::BTreeMap;

    let make_thread = |id: &str, title: &str, last_seq: u64| ChatThreadSummary {
        id: id.into(),
        owner: ThreadOwner::Resource(ResourceRef::new(
            "conversation",
            format!("conv-{id}"),
            Some("proj-1".into()),
        )),
        scope_id: Some("proj-1".into()),
        bot_id: None,
        title: title.into(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms,
        last_sequence: last_seq,
        last_read_sequence: last_seq,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        archived: false,
        active_acp_state: None,
        active_orchestration: None,
        external_channel: None,
        created_at: now_ms,
    };

    // -------------------------------------------------------------------------
    // 1. Direct `CommittedWrites::reconcile_at` across all 5 equality-reconciled
    //    maps + `chat_activity` on brand-new threads + remote-host cache safety.
    // -------------------------------------------------------------------------
    let mut base_snap = build_fixture(1, now_ms);
    base_snap.default_acp_agent = Some("default-orig".into());
    base_snap.chat_threads = vec![
        make_thread("t-rename", "Original Title", 2),
        make_thread("t-delete", "Original Delete", 2),
    ];

    let mut cw = CommittedWrites::default();
    let pre_epoch = cw.write_epoch();

    // Client A records updates across all 5 equality-reconciled maps + brand-new thread & message.
    let mut thread_a = make_thread("t-rename", "Title A", 2);
    thread_a.pinned = true;
    cw.record(
        "chat.thread.update",
        &json!({ "thread": thread_a }),
        "local",
    );

    let thread_del_a = make_thread("t-delete", "ToDelete A", 2);
    cw.record(
        "chat.thread.update",
        &json!({ "thread": thread_del_a }),
        "local",
    );

    let thread_new = make_thread("t-brand-new", "Brand New Thread", 0);
    cw.record(
        "chat.thread.create",
        &json!({ "thread": thread_new }),
        "local",
    );
    let first_msg = ChatMessage {
        id: "msg-brand-new-1".into(),
        thread_id: "t-brand-new".into(),
        sequence: 1,
        client_request_key: Some("rk-new-1".into()),
        sender_kind: ChatSenderKind::User,
        sender_id: "user".into(),
        profile_id: None,
        external_sender: None,
        status: ChatMessageStatus::Completed,
        parts: vec![ChatContentPart::Text {
            text: "First message".into(),
        }],
        created_at: now_ms + 10,
        updated_at: now_ms + 10,
    };
    cw.record(
        "chat.send",
        &json!({
            "message": first_msg,
            "assistant_message_id": "msg-brand-new-2"
        }),
        "local",
    );

    let mut proj_a = base_snap.projects[0].clone();
    proj_a.agent_overrides.insert(
        "default".into(),
        ProjectAgentOverride {
            agent: Some("codex".into()),
            model: Some("model-a".into()),
            ..Default::default()
        },
    );
    cw.record("project.agents", &json!(proj_a), "local");

    let mut env_a: BTreeMap<String, EnvEntryMeta> = BTreeMap::new();
    env_a.insert(
        "API_KEY".into(),
        EnvEntryMeta::Plain {
            value: "val-a".into(),
        },
    );
    cw.record(
        "env.save",
        &json!({ "scope": "global", "target_id": "", "snapshot_key": "global", "env": env_a }),
        "local",
    );

    let mut term_a = base_snap.terminals[0].clone();
    term_a.name = Some("Shell A".into());
    cw.record("terminal.rename", &json!(term_a), "local");

    cw.record(
        "acp.runtimes.set_default",
        &json!({ "default_acp_agent": "codex" }),
        "local",
    );

    let post_epoch = cw.write_epoch();
    ensure!(
        post_epoch > pre_epoch,
        "CommittedWrites::write_epoch must advance on equality-reconciled writes"
    );

    // 1a. Stale pre-write snapshot (`Some(pre_epoch)`) MUST preserve all committed overlays,
    //     including `chat_activity` on `t-brand-new` even though `stale_snap` omits `t-brand-new`!
    let mut stale_snap = base_snap.clone();
    cw.reconcile_at(&mut stale_snap, Some(pre_epoch));
    ensure!(
        stale_snap
            .chat_threads
            .iter()
            .find(|t| t.id == "t-rename")
            .is_some_and(|t| t.title == "Title A" && t.pinned),
        "stale pre-write snapshot must preserve committed chat_thread overlay 'Title A'"
    );
    ensure!(
        stale_snap
            .chat_threads
            .iter()
            .find(|t| t.id == "t-delete")
            .is_some_and(|t| t.title == "ToDelete A"),
        "stale pre-write snapshot must preserve committed chat_thread overlay 'ToDelete A'"
    );
    let stale_new = stale_snap
        .chat_threads
        .iter()
        .find(|t| t.id == "t-brand-new")
        .context("stale pre-write snapshot must overlay newly created t-brand-new")?;
    ensure!(
        stale_new.last_sequence == 1
            && stale_new.last_preview.as_deref() == Some("First message")
            && stale_new.active_acp_state == Some(AcpSessionState::Starting),
        "stale pre-write snapshot must NOT prematurely drop chat_activity for brand-new thread: got seq={} preview={:?} state={:?}",
        stale_new.last_sequence,
        stale_new.last_preview,
        stale_new.active_acp_state
    );
    ensure!(
        stale_snap.projects[0]
            .agent_overrides
            .get("default")
            .and_then(|o| o.model.as_deref())
            == Some("model-a"),
        "stale pre-write snapshot must preserve committed project.agents overlay"
    );
    ensure!(
        stale_snap.global_env.contains_key("API_KEY"),
        "stale pre-write snapshot must preserve committed env.save overlay"
    );
    ensure!(
        stale_snap.terminals[0].name.as_deref() == Some("Shell A"),
        "stale pre-write snapshot must preserve committed terminal.rename overlay"
    );
    ensure!(
        stale_snap.default_acp_agent.as_deref() == Some("codex"),
        "stale pre-write snapshot must preserve committed default_acp_agent overlay"
    );
    ensure!(
        cw.pending_chat_thread_count() >= 4
            && cw.pending_project_count() == 1
            && cw.pending_env_update_count() == 1
            && cw.pending_terminal_rename_count() == 1
            && cw.pending_default_acp_agent() == Some("codex"),
        "stale pre-write snapshot must retain pending receipts until a post-write snapshot arrives"
    );

    // 1b. Authoritative post-write snapshot (`Some(post_epoch)`) where Client B concurrently
    //     edited/deleted every entity MUST reconcile CommittedWrites cleanly to 0 with zero
    //     clobbering and zero resurrection!
    let mut fresh_snap = base_snap.clone();
    fresh_snap.chat_threads = vec![
        make_thread("t-rename", "Title B", 3),
        make_thread("t-brand-new", "Brand New Thread", 1),
    ]; // t-delete was concurrently deleted by Client B!
    fresh_snap.projects[0].agent_overrides.insert(
        "default".into(),
        ProjectAgentOverride {
            agent: Some("claude".into()),
            model: Some("model-b".into()),
            ..Default::default()
        },
    );
    fresh_snap.global_env.insert(
        "OTHER_KEY".into(),
        EnvEntryMeta::Plain {
            value: "val-b".into(),
        },
    );
    fresh_snap.terminals[0].name = Some("Shell B".into());
    fresh_snap.default_acp_agent = Some("claude".into());

    cw.reconcile_at(&mut fresh_snap, Some(post_epoch));
    ensure!(
        fresh_snap
            .chat_threads
            .iter()
            .find(|t| t.id == "t-rename")
            .is_some_and(|t| t.title == "Title B" && !t.pinned),
        "post-write snapshot must NOT clobber Client B's concurrent rename 'Title B' back to 'Title A'"
    );
    ensure!(
        !fresh_snap.chat_threads.iter().any(|t| t.id == "t-delete"),
        "post-write snapshot must NOT resurrect concurrently deleted thread 't-delete'"
    );
    ensure!(
        fresh_snap.projects[0]
            .agent_overrides
            .get("default")
            .and_then(|o| o.model.as_deref())
            == Some("model-b"),
        "post-write snapshot must NOT clobber Client B's project.agents override 'model-b'"
    );
    ensure!(
        fresh_snap.global_env.contains_key("OTHER_KEY")
            && !fresh_snap.global_env.contains_key("API_KEY"),
        "post-write snapshot must NOT clobber Client B's global_env back to 'API_KEY'"
    );
    ensure!(
        fresh_snap.terminals[0].name.as_deref() == Some("Shell B"),
        "post-write snapshot must NOT clobber Client B's terminal rename 'Shell B'"
    );
    ensure!(
        fresh_snap.default_acp_agent.as_deref() == Some("claude"),
        "post-write snapshot must NOT clobber Client B's default_acp_agent 'claude'"
    );
    ensure!(
        cw.pending_chat_thread_count() == 0
            && cw.pending_project_count() == 0
            && cw.pending_env_update_count() == 0
            && cw.pending_terminal_rename_count() == 0
            && cw.pending_default_acp_agent().is_none(),
        "CommittedWrites must drain cleanly to 0 after post-write snapshot: threads={} projects={} env={} term_renames={} default_agent={:?}",
        cw.pending_chat_thread_count(),
        cw.pending_project_count(),
        cw.pending_env_update_count(),
        cw.pending_terminal_rename_count(),
        cw.pending_default_acp_agent()
    );

    // 1c. Fail-closed RYW safety across real `MultiHostClient` remote hosts, heartbeat-bumped
    //     `last_synced_at`, `None` `last_synced_at`, missing `host_summaries`, and offline local
    //     snapshots: non-local hosts and disconnected/missing local hosts MUST NEVER drop a
    //     committed receipt via epoch causality!
    let mut live_merged = world.client_merged_snapshot()?;
    ensure!(
        live_merged
            .host_summaries
            .get("local")
            .is_some_and(|h| h.is_local && h.connection.is_connected())
            && live_merged
                .host_summaries
                .get("remote-a")
                .is_some_and(|h| !h.is_local && h.connection.is_connected()),
        "expected real SimWorld MultiHostClient snapshot with connected local + remote-a hosts"
    );
    live_merged
        .chat_threads
        .push(make_thread("t-remote", "Remote Orig", 1));
    live_merged
        .entity_hosts
        .insert("t-remote".into(), "remote-a".into());

    let mut remote_cw = CommittedWrites::default();
    remote_cw.record(
        "chat.thread.update",
        &json!({ "thread": make_thread("t-remote", "Remote A", 1) }),
        "remote-a",
    );
    let after_remote_epoch = remote_cw.write_epoch();

    // Case i: Real MultiHostClient snapshot where `remote-a.last_synced_at` advanced (e.g. from
    // `PushFrame::Heartbeat` or `refresh_host_runtime_now_async`), while `slot.cached.snapshot`
    // is still stale ("Remote Orig") -> MUST preserve "Remote A"!
    let mut remote_heartbeat_snap = live_merged.clone();
    remote_heartbeat_snap
        .host_summaries
        .get_mut("remote-a")
        .unwrap()
        .last_synced_at = Some(now_ms + 500);
    remote_cw.reconcile_at(&mut remote_heartbeat_snap, Some(after_remote_epoch));
    ensure!(
        remote_heartbeat_snap
            .chat_threads
            .iter()
            .find(|t| t.id == "t-remote")
            .is_some_and(|t| t.title == "Remote A")
            && remote_cw.pending_chat_thread_count() == 1,
        "remote-a write must fail closed and survive heartbeat/runtime last_synced_at bump"
    );

    // Case ii: `remote-a.last_synced_at == None` -> MUST preserve "Remote A"!
    let mut remote_none_sync = live_merged.clone();
    remote_none_sync
        .host_summaries
        .get_mut("remote-a")
        .unwrap()
        .last_synced_at = None;
    remote_cw.reconcile_at(&mut remote_none_sync, Some(after_remote_epoch));
    ensure!(
        remote_none_sync
            .chat_threads
            .iter()
            .find(|t| t.id == "t-remote")
            .is_some_and(|t| t.title == "Remote A")
            && remote_cw.pending_chat_thread_count() == 1,
        "remote-a write must fail closed when last_synced_at is None"
    );

    // Case iii: `remote-a` absent from `host_summaries` -> MUST preserve "Remote A"!
    let mut remote_missing_summary = live_merged.clone();
    remote_missing_summary.host_summaries.remove("remote-a");
    remote_cw.reconcile_at(&mut remote_missing_summary, Some(after_remote_epoch));
    ensure!(
        remote_missing_summary
            .chat_threads
            .iter()
            .find(|t| t.id == "t-remote")
            .is_some_and(|t| t.title == "Remote A")
            && remote_cw.pending_chat_thread_count() == 1,
        "remote-a write must fail closed when host_summaries omits remote-a"
    );

    // Case iv: Remote-host receipt still drains cleanly once remote snapshot actually converges.
    let mut remote_converged = live_merged.clone();
    remote_converged
        .chat_threads
        .iter_mut()
        .find(|t| t.id == "t-remote")
        .unwrap()
        .title = "Remote A".into();
    remote_cw.reconcile_at(&mut remote_converged, Some(after_remote_epoch));
    ensure!(
        remote_cw.pending_chat_thread_count() == 0,
        "remote-a write must drain cleanly via field convergence once remote snapshot catches up"
    );

    // Case v: Local host offline or remote-only client (no "local" in non-empty `host_summaries`)
    // MUST fail closed and preserve committed local writes!
    let mut offline_cw = CommittedWrites::default();
    offline_cw.record(
        "chat.thread.update",
        &json!({ "thread": make_thread("t-rename", "Offline Local A", 2) }),
        "local",
    );
    let after_offline_epoch = offline_cw.write_epoch();
    let mut offline_local_snap = base_snap.clone();
    offline_local_snap
        .host_summaries
        .get_mut("local")
        .unwrap()
        .connection = HostConnectionState::Offline {
        error: "ws closed".into(),
        cached_at: Some(now_ms),
    };
    offline_cw.reconcile_at(&mut offline_local_snap, Some(after_offline_epoch));
    ensure!(
        offline_local_snap
            .chat_threads
            .iter()
            .find(|t| t.id == "t-rename")
            .is_some_and(|t| t.title == "Offline Local A")
            && offline_cw.pending_chat_thread_count() == 1,
        "offline local snapshot must fail closed and preserve committed write"
    );
    let mut remote_only_snap = live_merged.clone();
    remote_only_snap.host_summaries.remove("local");
    remote_only_snap
        .chat_threads
        .push(make_thread("t-rename", "Original Title", 2));
    offline_cw.reconcile_at(&mut remote_only_snap, Some(after_offline_epoch));
    ensure!(
        remote_only_snap
            .chat_threads
            .iter()
            .find(|t| t.id == "t-rename")
            .is_some_and(|t| t.title == "Offline Local A")
            && offline_cw.pending_chat_thread_count() == 1,
        "remote-only snapshot (non-empty host_summaries without local) must fail closed"
    );

    // -------------------------------------------------------------------------
    // 1d. Exact Remote-Host Full-Snapshot Causality Watermark against REAL
    //     `SimWorld` + `MultiHostClient` + `remote-a` `AppServer`:
    //     (a) Real `PushFrame::Heartbeat` AND real `refresh_host_runtime_async`
    //         do NOT drop a freshly committed remote write.
    //     (b) Real in-flight pre-write `refresh_host_now_async` (which applies a
    //         newer pre-write snapshot to `slot.cached.snapshot`) does NOT drop
    //         a freshly committed remote write.
    //     (c) Real post-write `refresh_host_now_async` DOES reconcile
    //         `CommittedWrites` cleanly to 0 even when Client B concurrently
    //         renamed the remote thread (and also works end-to-end through
    //         `PerfSession` + `ClientBackend(world.client())`).
    //     (d) Fail-closed when `HostSummary` is missing/offline, watermark is
    //         missing, or `reconcile_runtime_at` runs.
    // -------------------------------------------------------------------------
    {
        use crate::world::PRIMARY_CLIENT;
        use canban_types::FailpointAction;
        use canban_ui::backend::ClientBackend;

        let remote_repo_dir = world.project_dir("remote-wm-repo")?;
        std::fs::create_dir_all(format!("{remote_repo_dir}/.git"))?;
        if let Some(exec) = world.exec_runner("remote-a") {
            exec.register_git_repo(&remote_repo_dir, SimGitRepo::default());
        }
        let remote_proj: Project = serde_json::from_value(world.server_call(
            "remote-a",
            "project.create",
            json!({
                "directory": remote_repo_dir,
                "name": "Remote Watermark Project",
                "target_branch": "main"
            }),
        )?)?;
        let created_wm_thread = world.server_call(
            "remote-a",
            "chat.thread.create",
            json!({
                "scope_id": remote_proj.id,
                "title": "Remote Orig",
            }),
        )?;
        let raw_wm_thread_id = created_wm_thread["thread"]["id"]
            .as_str()
            .context("remote-a chat.thread.create missing thread.id")?
            .to_owned();
        let created_remote_term = world.server_call(
            "remote-a",
            "terminal.create",
            json!({
                "project_id": remote_proj.id,
                "name": "Runtime Refresh Probe",
            }),
        )?;
        let raw_term_id = created_remote_term["id"]
            .as_str()
            .context("remote-a terminal.create missing id")?
            .to_owned();
        let raw_pty_addr = created_remote_term["runtime"]["terminal"]
            .as_str()
            .context("remote-a terminal.create missing runtime.terminal")?
            .to_owned();
        world.heal_and_quiesce(5_000)?;

        let client = world.client();
        let initial_remote_snap = world.client_merged_snapshot()?;
        let merged_wm_thread_id = initial_remote_snap
            .chat_threads
            .iter()
            .find(|t| {
                canban_types::unqualified_entity_id(&t.id) == raw_wm_thread_id
                    && initial_remote_snap.host_of(&t.id) == "remote-a"
            })
            .map(|t| t.id.clone())
            .context("remote-a initial merged snapshot missing created thread")?;
        let w0 = client
            .remote_write_gen("remote-a")
            .context("expected remote-a remote_write_gen")?;
        let covered0 = initial_remote_snap
            .host_snapshot_watermarks
            .get("remote-a")
            .copied()
            .context("connected remote-a must expose host_snapshot_watermarks")?;
        ensure!(
            covered0 == w0,
            "quiescent remote-a watermark must equal remote_write_gen: covered0={covered0} w0={w0}"
        );

        let client_fp = world.client_failpoints(PRIMARY_CLIENT);

        // (b) Trigger a REAL pre-write `refresh_host_now_async` on `remote-a` by creating an
        //     unrelated thread on `remote-a` server directly, and hold its commit in flight via
        //     `client.refresh_host_now.delay_before_commit` (500ms virtual time) while Client A
        //     commits `chat.thread.update` ("Remote A") on `remote-a`!
        client_fp.arm(
            "client.refresh_host_now.delay_before_commit",
            FailpointAction::FailOnce("500".into()),
        );
        let benign_other = world.server_call(
            "remote-a",
            "chat.thread.create",
            json!({
                "scope_id": remote_proj.id,
                "title": "Pre-Write Benign Sibling",
            }),
        )?;
        let raw_other_id = benign_other["thread"]["id"]
            .as_str()
            .context("benign sibling missing thread.id")?
            .to_owned();

        // Advance 100ms so push debounce (30ms) fires Refresh #1, `app.state` returns the
        // pre-write snapshot (containing `raw_other_id` and `Remote Orig`), and Refresh #1 is
        // now parked inside `delay_before_commit` before committing to `slot.cached.snapshot`.
        world.advance(Duration::from_millis(100))?;

        // Client A commits `chat.thread.update` ("Remote A") via REAL `MultiHostClient` while
        // Refresh #1 is in flight!
        let update_receipt = world.client_call(
            "chat.thread.update",
            json!({
                "host_id": "remote-a",
                "thread_id": merged_wm_thread_id,
                "title": "Remote A",
            }),
            Some(&remote_proj.id),
        )?;
        let w1 = client
            .remote_write_gen("remote-a")
            .context("missing remote_write_gen after remote chat.thread.update")?;
        ensure!(
            w1 > w0,
            "online remote mutation must advance remote_write_gen: w0={w0} w1={w1}"
        );

        // Pause any NEW full `app.state` RPCs (post-write Refresh #2) while we verify (b) the
        // completing in-flight pre-write Refresh #1 and (a) real Heartbeat + runtime refresh.
        client_fp.arm(
            "client.refresh_host_now.before_rpc",
            FailpointAction::FailAlways("pause-post-write-full-refresh".into()),
        );

        // Record Client A's receipt in BOTH a direct `CommittedWrites` AND a headless
        // `PerfSession` wired to real `ClientBackend(world.client())`.
        let mut real_remote_cw = CommittedWrites::default();
        real_remote_cw.record_with_remote_gen(
            "chat.thread.update",
            &update_receipt,
            "remote-a",
            Some(w1),
        );
        let post_remote_write_epoch = real_remote_cw.write_epoch();

        let mut remote_ui = PerfSession::new(
            now_ms,
            seed ^ 0xC0AA_0002,
            initial_remote_snap.clone(),
            "board",
            true,
        )?;
        let _ = remote_ui.requests();
        let backend_for_ui = Arc::new(ClientBackend::new(Arc::clone(&client)));
        let receipt_for_ui = update_receipt.clone();
        remote_ui.act(move |ui| {
            ui.set_backend(backend_for_ui);
            ui.record_committed_write("chat.thread.update", &receipt_for_ui, "remote-a");
        })?;

        // Advance 600ms virtual time so in-flight pre-write Refresh #1 wakes up and APPLIES
        // its pre-write snapshot (`raw_other_id` present, `raw_wm_thread_id` still `"Remote Orig"`).
        world.advance(Duration::from_millis(600))?;

        let mut snap_after_inflight = world.client_merged_snapshot()?;
        ensure!(
            snap_after_inflight
                .chat_threads
                .iter()
                .any(|t| canban_types::unqualified_entity_id(&t.id) == raw_other_id),
            "in-flight pre-write Refresh #1 must have actually applied to remote-a cached snapshot"
        );
        ensure!(
            snap_after_inflight
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote Orig"),
            "raw cached snapshot after pre-write Refresh #1 must still hold 'Remote Orig'"
        );
        let covered_after_inflight = snap_after_inflight
            .host_snapshot_watermarks
            .get("remote-a")
            .copied()
            .unwrap_or(u64::MAX);
        ensure!(
            covered_after_inflight < w1,
            "in-flight pre-write Refresh #1 must NOT advance full_snapshot_covered_write_gen to w1: covered={covered_after_inflight} w1={w1}"
        );

        let snap_for_ui_inflight = snap_after_inflight.clone();
        real_remote_cw.reconcile_at(&mut snap_after_inflight, Some(post_remote_write_epoch));
        ensure!(
            snap_after_inflight
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote A")
                && real_remote_cw.pending_chat_thread_count() == 1,
            "REMOTE WATERMARK VIOLATION (b): in-flight pre-write full refresh must NOT drop committed remote write 'Remote A'"
        );
        remote_ui.act(move |ui| {
            ui.accept_snapshot_at(snap_for_ui_inflight, Some(post_remote_write_epoch));
        })?;
        let ui_title_inflight = remote_ui.read({
            let tid = merged_wm_thread_id.clone();
            move |ui| {
                ui.snapshot.with_untracked(|s| {
                    s.chat_threads
                        .iter()
                        .find(|t| t.id == tid)
                        .map(|t| t.title.clone())
                })
            }
        })?;
        ensure!(
            ui_title_inflight.as_deref() == Some("Remote A"),
            "PerfSession+ClientBackend must preserve 'Remote A' across in-flight pre-write refresh, got {ui_title_inflight:?}"
        );

        // (a) Real `PushFrame::Heartbeat` AND real `refresh_host_runtime_async`:
        //     Advance 16s virtual time so:
        //     - any queued full-refresh retries exhaust while `before_rpc` is armed (without
        //       disconnecting `remote-a`), AND
        //     - remote-a sends a real `PushFrame::Heartbeat` (15s interval), advancing
        //       `HostSummary.last_synced_at`.
        let last_synced_before_hb = snap_after_inflight
            .host_summaries
            .get("remote-a")
            .and_then(|h| h.last_synced_at)
            .unwrap_or(0);
        world.advance(Duration::from_millis(16_000))?;
        let mut snap_after_hb = world.client_merged_snapshot()?;
        let last_synced_after_hb = snap_after_hb
            .host_summaries
            .get("remote-a")
            .and_then(|h| h.last_synced_at)
            .unwrap_or(0);
        ensure!(
            snap_after_hb
                .host_summaries
                .get("remote-a")
                .is_some_and(|h| h.connection.is_connected())
                && last_synced_after_hb > last_synced_before_hb,
            "real PushFrame::Heartbeat must advance remote-a last_synced_at while connected: before={last_synced_before_hb} after={last_synced_after_hb}"
        );
        ensure!(
            snap_after_hb
                .host_snapshot_watermarks
                .get("remote-a")
                .copied()
                .unwrap_or(u64::MAX)
                < w1,
            "real PushFrame::Heartbeat must NOT advance host_snapshot_watermarks"
        );
        real_remote_cw.reconcile_at(&mut snap_after_hb, Some(post_remote_write_epoch));
        ensure!(
            snap_after_hb
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote A")
                && real_remote_cw.pending_chat_thread_count() == 1,
            "REMOTE WATERMARK VIOLATION (a-heartbeat): real PushFrame::Heartbeat must NOT drop committed remote write 'Remote A'"
        );

        // Now trigger a REAL `refresh_host_runtime_async` on `remote-a` via a pure `"terminals"`
        // push (Herdr terminal exit on `remote-a` -> `AppServer` emits ONLY topic `"terminals"`)
        // while `before_rpc` still blocks full `app.state`!
        world
            .herdr("remote-a")
            .context("missing SimHerdr for remote-a")?
            .finish_terminal(&raw_pty_addr, 0, "exited");
        world.advance(Duration::from_millis(600))?;
        let mut snap_after_runtime = world.client_merged_snapshot()?;
        let last_synced_after_rt = snap_after_runtime
            .host_summaries
            .get("remote-a")
            .and_then(|h| h.last_synced_at)
            .unwrap_or(0);
        ensure!(
            snap_after_runtime.terminals.iter().any(|t| {
                canban_types::unqualified_entity_id(&t.id) == raw_term_id
                    && t.runtime.as_ref().is_some_and(|r| r.state == "finished")
            }) && last_synced_after_rt > last_synced_after_hb,
            "real refresh_host_runtime_async must have synced remote-a terminal {raw_term_id} state='finished' and bumped last_synced_at without running full app.state (hb={last_synced_after_hb} rt={last_synced_after_rt})"
        );
        ensure!(
            snap_after_runtime
                .host_snapshot_watermarks
                .get("remote-a")
                .copied()
                .unwrap_or(u64::MAX)
                < w1,
            "real refresh_host_runtime_async must NOT advance host_snapshot_watermarks"
        );
        real_remote_cw.reconcile_at(&mut snap_after_runtime, Some(post_remote_write_epoch));
        ensure!(
            snap_after_runtime
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote A")
                && real_remote_cw.pending_chat_thread_count() == 1,
            "REMOTE WATERMARK VIOLATION (a-runtime): real refresh_host_runtime_async must NOT drop committed remote write 'Remote A'"
        );

        // (c) Concurrent Client B rename on `remote-a` ("Remote B") followed by a REAL post-write
        //     full `app.state` refresh -> watermark advances to >= w1 and `CommittedWrites` MUST
        //     reconcile cleanly to 0 with `"Remote B"` winning!
        world.server_call(
            "remote-a",
            "chat.thread.update",
            json!({
                "thread_id": raw_wm_thread_id,
                "title": "Remote B",
            }),
        )?;
        client_fp.disarm("client.refresh_host_now.before_rpc");
        world.heal_and_quiesce(5_000)?;

        let post_write_snap = world.client_merged_snapshot()?;
        let covered_after_post = post_write_snap
            .host_snapshot_watermarks
            .get("remote-a")
            .copied()
            .unwrap_or(0);
        ensure!(
            covered_after_post >= w1,
            "post-write full app.state refresh must advance remote-a watermark to >= w1: covered={covered_after_post} w1={w1}"
        );

        // (d) Fail-closed checks BEFORE running the real post-write reconcile:
        //     - Offline remote `HostSummary` (even with covered watermark) MUST NOT drop write.
        //     - Missing remote `HostSummary` MUST NOT drop write.
        //     - Missing `host_snapshot_watermarks["remote-a"]` MUST NOT drop write.
        let mut offline_remote_snap = post_write_snap.clone();
        offline_remote_snap
            .host_summaries
            .get_mut("remote-a")
            .unwrap()
            .connection = HostConnectionState::Offline {
            error: "disconnected".into(),
            cached_at: Some(now_ms),
        };
        real_remote_cw.reconcile_at(&mut offline_remote_snap, Some(post_remote_write_epoch));
        ensure!(
            offline_remote_snap
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote A")
                && real_remote_cw.pending_chat_thread_count() == 1,
            "offline remote-a HostSummary must fail closed even when watermark >= w1"
        );

        let mut missing_summary_snap = post_write_snap.clone();
        missing_summary_snap.host_summaries.remove("remote-a");
        real_remote_cw.reconcile_at(&mut missing_summary_snap, Some(post_remote_write_epoch));
        ensure!(
            missing_summary_snap
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote A")
                && real_remote_cw.pending_chat_thread_count() == 1,
            "missing remote-a HostSummary must fail closed even when watermark >= w1"
        );

        let mut missing_wm_snap = post_write_snap.clone();
        missing_wm_snap.host_snapshot_watermarks.remove("remote-a");
        real_remote_cw.reconcile_at(&mut missing_wm_snap, Some(post_remote_write_epoch));
        ensure!(
            missing_wm_snap
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote A")
                && real_remote_cw.pending_chat_thread_count() == 1,
            "missing host_snapshot_watermarks entry for remote-a must fail closed"
        );

        // Runtime-only reconcile (`reconcile_runtime_at`) must NEVER drop a remote terminal rename
        // via full-snapshot watermark!
        let mut rt_rename_cw = CommittedWrites::default();
        let mut renamed_remote_term: TerminalEntry =
            serde_json::from_value(created_remote_term.clone())?;
        renamed_remote_term.id = post_write_snap
            .terminals
            .iter()
            .find(|t| canban_types::unqualified_entity_id(&t.id) == raw_term_id)
            .map(|t| t.id.clone())
            .unwrap_or_else(|| raw_term_id.clone());
        renamed_remote_term.name = Some("Remote Shell A".into());
        rt_rename_cw.record_with_remote_gen(
            "terminal.rename",
            &json!(renamed_remote_term),
            "remote-a",
            Some(w1),
        );
        let rt_epoch = rt_rename_cw.write_epoch();
        let mut rt_only_snap = post_write_snap.clone();
        rt_rename_cw.reconcile_runtime_at(&mut rt_only_snap, Some(rt_epoch));
        ensure!(
            rt_rename_cw.pending_terminal_rename_count() == 1,
            "reconcile_runtime_at must NOT drop remote terminal.rename via full-snapshot watermark"
        );

        // Now run the REAL connected post-write reconcile (both direct & `PerfSession+ClientBackend`)!
        let mut reconciled_post = post_write_snap.clone();
        real_remote_cw.reconcile_at(&mut reconciled_post, Some(post_remote_write_epoch));
        ensure!(
            reconciled_post
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .is_some_and(|t| t.title == "Remote B")
                && real_remote_cw.pending_chat_thread_count() == 0,
            "REMOTE WATERMARK VIOLATION (c): post-write remote full refresh must reconcile CommittedWrites cleanly to 0 with Client B's 'Remote B' winning (pending={}, title={:?})",
            real_remote_cw.pending_chat_thread_count(),
            reconciled_post
                .chat_threads
                .iter()
                .find(|t| t.id == merged_wm_thread_id)
                .map(|t| t.title.as_str())
        );

        remote_ui.act(move |ui| {
            ui.accept_snapshot_at(post_write_snap, Some(post_remote_write_epoch));
        })?;
        let ui_title_post = remote_ui.read({
            let tid = merged_wm_thread_id.clone();
            move |ui| {
                ui.snapshot.with_untracked(|s| {
                    s.chat_threads
                        .iter()
                        .find(|t| t.id == tid)
                        .map(|t| t.title.clone())
                })
            }
        })?;
        ensure!(
            ui_title_post.as_deref() == Some("Remote B"),
            "REMOTE WATERMARK VIOLATION (c-ui): PerfSession+ClientBackend must reconcile remote write to Client B's 'Remote B', got {ui_title_post:?}"
        );
    }

    // -------------------------------------------------------------------------
    // 2. End-to-end headless `PerfSession` (`presenter::refresh` + mid-RTT race)
    //    verifying stale pre-write refresh preserves write and post-write refresh
    //    quiesces cleanly under concurrent Client B rename/delete.
    // -------------------------------------------------------------------------
    let mut s = PerfSession::new(now_ms, seed ^ 0xC0AA_0001, base_snap.clone(), "board", true)?;
    let _ = s.requests();

    type FetchReply = oneshot::Sender<Result<Option<Snapshot>>>;
    let pending_fetches: Arc<Mutex<VecDeque<FetchReply>>> = Arc::new(Mutex::new(VecDeque::new()));
    let fetches_for_ui = pending_fetches.clone();
    s.act(move |ui| {
        ui.set_snapshot_fetcher(move || {
            let (tx, rx) = oneshot::channel();
            fetches_for_ui.lock().unwrap().push_back(tx);
            async move { rx.await? }
        });
    })?;

    // Start Refresh 1 BEFORE Client A's writes complete (captures pre-write epoch).
    s.act(presenter::refresh)?;
    let refresh1_tx = pending_fetches
        .lock()
        .unwrap()
        .pop_front()
        .context("expected in-flight refresh 1")?;

    // While Refresh 1 is in flight, Client A commits two thread updates directly.
    let ta_ui = make_thread("t-rename", "Title A", 2);
    let td_ui = make_thread("t-delete", "ToDelete A", 2);
    s.act(move |ui| {
        ui.record_committed_write("chat.thread.update", &json!({ "thread": ta_ui }), "local");
        ui.record_committed_write("chat.thread.update", &json!({ "thread": td_ui }), "local");
    })?;

    // Resolve Refresh 1 with the stale pre-write snapshot -> Client A's writes MUST survive!
    let _ = refresh1_tx.send(Ok(Some(base_snap.clone())));
    s.pump()?;
    let (after_stale_rename, after_stale_del) = s.read(|ui| {
        let snap = ui.snapshot.get_untracked();
        (
            snap.chat_threads
                .iter()
                .find(|t| t.id == "t-rename")
                .map(|t| t.title.clone()),
            snap.chat_threads
                .iter()
                .find(|t| t.id == "t-delete")
                .map(|t| t.title.clone()),
        )
    })?;
    ensure!(
        after_stale_rename.as_deref() == Some("Title A")
            && after_stale_del.as_deref() == Some("ToDelete A"),
        "presenter::refresh started before write must preserve committed overlays: rename={after_stale_rename:?} del={after_stale_del:?}"
    );

    // Start Refresh 2 AFTER Client A's writes -> resolves with Client B's rename & delete.
    s.act(presenter::refresh)?;
    let refresh2_tx = pending_fetches
        .lock()
        .unwrap()
        .pop_front()
        .context("expected in-flight refresh 2")?;
    let mut client_b_snap = base_snap.clone();
    client_b_snap.state_hash = Some("hash-client-b".into());
    client_b_snap.chat_threads = vec![make_thread("t-rename", "Title B", 3)];
    let _ = refresh2_tx.send(Ok(Some(client_b_snap)));
    s.pump()?;
    let (after_fresh_rename, after_fresh_has_del) = s.read(|ui| {
        let snap = ui.snapshot.get_untracked();
        (
            snap.chat_threads
                .iter()
                .find(|t| t.id == "t-rename")
                .map(|t| t.title.clone()),
            snap.chat_threads.iter().any(|t| t.id == "t-delete"),
        )
    })?;
    ensure!(
        after_fresh_rename.as_deref() == Some("Title B") && !after_fresh_has_del,
        "post-write presenter::refresh must let Client B rename/delete win cleanly: rename={after_fresh_rename:?} has_del={after_fresh_has_del}"
    );

    // -------------------------------------------------------------------------
    // 3. P1-3: `reconcile_settled_turns_with_snapshot` must prune deleted thread
    //    IDs from `ui.chats.settled_turns` while keeping catching-up live threads
    //    and strictly preserving `schedule:`/`System` non-suppression.
    // -------------------------------------------------------------------------
    let mut settled_base = base_snap.clone();
    settled_base.chat_threads = vec![
        make_thread("t-settled-del", "Soon Deleted", 5),
        make_thread("t-settled-live", "Catching Up", 4),
        make_thread("t-settled-sched", "Scheduled Thread", 5),
    ];
    s.apply_snapshot(settled_base.clone())?;
    s.act(|ui| {
        ui.chats.settled_turns.update(|m| {
            m.insert(
                "t-settled-del".into(),
                SettledTurnMarker {
                    message_id: "m-del-5".into(),
                    sequence: 5,
                },
            );
            m.insert(
                "t-settled-live".into(),
                SettledTurnMarker {
                    message_id: "m-live-5".into(),
                    sequence: 5,
                },
            );
            m.insert(
                "t-settled-sched".into(),
                SettledTurnMarker {
                    message_id: "m-sched-5".into(),
                    sequence: 5,
                },
            );
            m.insert(
                "t-settled-del-active".into(),
                SettledTurnMarker {
                    message_id: "m-del-act-5".into(),
                    sequence: 5,
                },
            );
        });
    })?;

    // Apply snapshot where:
    // - `t-settled-del` is DELETED (absent from `chat_threads` & `acp_sessions`) -> MUST be pruned!
    // - `t-settled-live` is present with `last_sequence = 4 < 5` -> MUST stay retained!
    // - `t-settled-sched` advanced to `last_sequence = 6 > 5` with active schedule turn -> MUST
    //   clear marker and report `thread_is_streaming_reactive == true`!
    // - `t-settled-del-active` is absent from `chat_threads` yet still has an active `acp_sessions`
    //   entry -> MUST stay retained until `acp_sessions` settles, then prune!
    let mut after_delete_snap = settled_base.clone();
    let mut sched_running = make_thread("t-settled-sched", "Scheduled Thread", 6);
    sched_running.active_acp_state = Some(AcpSessionState::Running);
    after_delete_snap.chat_threads = vec![
        make_thread("t-settled-live", "Catching Up", 4),
        sched_running,
    ];
    after_delete_snap.acp_sessions = vec![AcpSessionRecord {
        id: "sess-del-active".into(),
        thread_id: "t-settled-del-active".into(),
        profile_id: "codex".into(),
        backend_kind: "acp".into(),
        provider_session_id: None,
        cwd: "/tmp/sim-repo-a".into(),
        state: AcpSessionState::Running,
        owner: ThreadOwner::Resource(ResourceRef::new(
            "conversation",
            "conv-t-settled-del-active",
            Some("proj-1".into()),
        )),
        generation: 1,
        last_error: None,
        created_at: now_ms,
        updated_at: now_ms,
    }];
    s.apply_snapshot(after_delete_snap.clone())?;

    let (has_del, has_live, has_sched, sched_streaming, has_del_active) = s.read(|ui| {
        ui.chats.settled_turns.with_untracked(|m| {
            (
                m.contains_key("t-settled-del"),
                m.contains_key("t-settled-live"),
                m.contains_key("t-settled-sched"),
                chats_state::thread_is_streaming_reactive(ui, "t-settled-sched"),
                m.contains_key("t-settled-del-active"),
            )
        })
    })?;
    ensure!(
        !has_del,
        "P1-3 VIOLATION: deleted thread 't-settled-del' leaked in ui.chats.settled_turns after reconcile_settled_turns_with_snapshot"
    );
    ensure!(
        has_live,
        "live catching-up thread 't-settled-live' (snap_seq=4 < marker=5) must stay in settled_turns"
    );
    ensure!(
        !has_sched && sched_streaming,
        "schedule/System post-settlement turn on 't-settled-sched' must clear marker and remain streaming (has_sched={has_sched}, streaming={sched_streaming})"
    );
    ensure!(
        has_del_active,
        "deleted thread with stale active acp_sessions must stay suppressed until session clears"
    );

    // Once `acp_sessions` clears for `t-settled-del-active`, it must be pruned too.
    after_delete_snap.acp_sessions.clear();
    s.apply_snapshot(after_delete_snap)?;
    let has_del_active_after = s.read(|ui| {
        ui.chats
            .settled_turns
            .with_untracked(|m| m.contains_key("t-settled-del-active"))
    })?;
    ensure!(
        !has_del_active_after,
        "P1-3 VIOLATION: 't-settled-del-active' must be pruned once stale acp_sessions entry clears"
    );

    world.hit("ui_perf_async.committed_writes_and_settled_turns_reconcile");
    Ok(())
}

/// Real-Turmoil DST contract for `DrainReport.deferred`, `RemoteHostSlot.refresh_requested`,
/// and `wake_host_for_outbox_drain` on a connected remote host with an active push stream:
///
/// 1. Deferred busy `chat.send` outbox retries (`100 -> 200 -> 400 -> 800 -> 1600 -> 2000ms`)
///    execute multiple retry attempts via `wake_host_for_outbox_drain` while triggering ZERO
///    redundant `app.state` RPCs on `remote-a`.
/// 2. An explicit `MultiHostClient::wake_host("remote-a")` while the outbox item is STILL
///    deferred (`Queued`) is NEVER swallowed and executes an `app.state` refresh.
/// 3. Resolving the blocking ACP permission allows Turn 1 to finish and Turn 2's deferred
///    outbox `chat.send` to drain automatically (`outbox` count == 0), with both turns
///    present on both client and server and `WireDedupAudit::assert_all_clean()` passing.
fn deferred_outbox_wakeup_isolation_regressions(world: &mut SimWorld, seed: u64) -> Result<()> {
    use crate::{
        acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn},
        world::PRIMARY_CLIENT,
    };
    use canban_sync::outbox::{MutationKind, MutationState, Outbox};
    use canban_types::{AcpSessionState, SyncItemState, unqualified_entity_id};

    const TARGET_HOST: &str = "remote-a";

    world.heal_and_quiesce(10_000)?;

    let repo_dir = world.project_dir("remote-outbox-wakeup-repo")?;
    std::fs::create_dir_all(format!("{repo_dir}/.git"))?;
    if let Some(exec) = world.exec_runner(TARGET_HOST) {
        exec.register_git_repo(&repo_dir, SimGitRepo::default());
    }

    // Create project & chat thread on `remote-a` through the real `MultiHostClient` over Turmoil TCP.
    let remote_proj: Project = serde_json::from_value(world.client_call(
        "project.create",
        json!({
            "host_id": TARGET_HOST,
            "directory": repo_dir,
            "name": "Deferred Outbox Wakeup Project",
            "target_branch": "main",
        }),
        None,
    )?)?;
    let created_thread = world.client_call(
        "chat.thread.create",
        json!({
            "host_id": TARGET_HOST,
            "project_id": remote_proj.id,
            "title": "Deferred Outbox Wakeup Thread",
        }),
        Some(&remote_proj.id),
    )?;
    let merged_thread_id = created_thread["thread"]["id"]
        .as_str()
        .context("remote-a chat.thread.create missing thread.id")?
        .to_owned();
    let raw_thread_id = unqualified_entity_id(&merged_thread_id).to_owned();

    // Script Turn 1 to pause in `WaitingPermission` (keeping the thread legitimately busy),
    // and Turn 2 to complete cleanly once the deferred outbox `chat.send` drains.
    let acp = world
        .acp(TARGET_HOST)
        .context("remote-a SimAcpTransport missing")?;
    acp.enqueue_turn(SimAcpScriptedTurn {
        updates: vec![
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Turn 1 waiting on permission. " }
            }),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Turn 1 completed after approval." }
            }),
        ],
        permission_request: Some(SimAcpPermissionSpec {
            tool_call: json!({
                "toolCallId": format!("tc-outbox-wakeup-{seed}"),
                "title": "Hold remote-a turn in WaitingPermission",
                "kind": "execute",
            }),
            ..SimAcpPermissionSpec::default()
        }),
        stop_reason: "end_turn".to_owned(),
        inter_chunk_delay_ms: 40,
        ..SimAcpScriptedTurn::default()
    });
    acp.enqueue_turn(SimAcpScriptedTurn {
        updates: vec![json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "Turn 2 deferred outbox reply completed." }
        })],
        stop_reason: "end_turn".to_owned(),
        ..SimAcpScriptedTurn::default()
    });

    // Start Turn 1 via real `MultiHostClient` and wait until `WaitingPermission` + open PendingAction.
    let send1_text = format!("Turn 1 permission gate {seed}");
    let _ = world.client_call(
        "chat.send",
        json!({
            "host_id": TARGET_HOST,
            "thread_id": merged_thread_id,
            "text": send1_text,
            "client_request_key": format!("outbox-wakeup-send1-{seed}"),
        }),
        Some(&remote_proj.id),
    )?;
    world.wait_until(10_000, |w| {
        let snap = w.client_merged_snapshot()?;
        let waiting = snap.chat_threads.iter().any(|t| {
            t.id == merged_thread_id
                && t.active_acp_state == Some(AcpSessionState::WaitingPermission)
        });
        let has_open_perm = snap.pending_actions.iter().any(|a| {
            a.status == PendingActionStatus::Open
                && snap.host_of(&a.id) == TARGET_HOST
                && unqualified_entity_id(&a.thread_id) == raw_thread_id
        });
        Ok(waiting && has_open_perm)
    })?;
    let open_perm_id = world
        .client_merged_snapshot()?
        .pending_actions
        .into_iter()
        .find(|a| {
            a.status == PendingActionStatus::Open
                && unqualified_entity_id(&a.thread_id) == raw_thread_id
        })
        .map(|a| a.id)
        .context("expected open permission PendingAction on remote-a")?;

    // Partition `remote-a` briefly so the second `chat.send` enters the client outbox cleanly.
    world.partition(PRIMARY_CLIENT, TARGET_HOST);
    world.client_reconnect(Some(TARGET_HOST))?;
    world.wait_until(10_000, |w| {
        Ok(w.client_host_summaries()
            .into_iter()
            .any(|h| h.id == TARGET_HOST && !h.is_connected()))
    })?;

    let send2_text = format!("Turn 2 queued while offline {seed}");
    let send2_key = format!("outbox-wakeup-send2-{seed}");
    let send2_receipt = world.client_call(
        "chat.send",
        json!({
            "host_id": TARGET_HOST,
            "thread_id": merged_thread_id,
            "text": send2_text,
            "client_request_key": send2_key,
        }),
        Some(&remote_proj.id),
    )?;
    ensure!(
        send2_receipt.get("offline_queued").and_then(Value::as_bool) == Some(true),
        "chat.send while remote-a is partitioned must return offline_queued=true: {send2_receipt}"
    );

    // Repair the link and wait for natural reconnect (push stream active, refresh_requested=false)
    // and for the initial deferred replay attempt to settle back to `Queued`.
    world.repair(PRIMARY_CLIENT, TARGET_HOST);
    world.wait_until(10_000, |w| {
        Ok(w.client_host_summaries()
            .into_iter()
            .any(|h| h.id == TARGET_HOST && h.is_connected()))
    })?;

    let read_send2_outbox_entry = |w: &SimWorld| -> Result<(MutationState, u32)> {
        let data_dir = w
            .client_data_dir_named(PRIMARY_CLIENT)
            .context("missing primary client data_dir")?;
        let outbox = Outbox::load(
            data_dir
                .join("cache/hosts")
                .join(format!("{TARGET_HOST}.outbox.json")),
        );
        let op = outbox
            .ops
            .iter()
            .find(|op| {
                op.kind == MutationKind::ChatSend
                    && op.params.get("client_request_key").and_then(Value::as_str)
                        == Some(send2_key.as_str())
            })
            .context("expected deferred chat.send mutation in remote-a outbox")?;
        Ok((op.state.clone(), op.attempts))
    };

    // Wait until initial connect/handshake sync AND at least one deferred busy retry settle
    // cleanly back to `Queued` (past the 100ms + 200ms initial retries so connect sync is quiet).
    world.advance(Duration::from_millis(350))?;
    world.wait_until(2_000, |w| {
        let queued_in_view = w.client_sync_items().iter().any(|it| {
            it.host_id == TARGET_HOST
                && it.mutation_id == send2_key
                && it.state == SyncItemState::Queued
        });
        if !queued_in_view {
            return Ok(false);
        }
        let (state, attempts) = read_send2_outbox_entry(w)?;
        Ok(matches!(state, MutationState::Queued) && attempts >= 1)
    })?;
    let (state_before, attempts_before) = read_send2_outbox_entry(world)?;
    ensure!(
        matches!(state_before, MutationState::Queued) && attempts_before >= 1,
        "expected queued deferred chat.send with attempts >= 1 before window, got state={state_before:?} attempts={attempts_before}"
    );

    // [B-ORACLE] Read server RPC counters to verify live push stream and zero poll storm.
    let srv = world
        .server(TARGET_HOST)
        .context("missing remote-a server handle")?;
    ensure!(
        srv.subscribe_rejection_count() == 0,
        "expected active push stream on remote-a (subscribe_rejections={})",
        srv.subscribe_rejection_count()
    );
    let app_state_before = srv.app_state_call_count();

    // -------------------------------------------------------------------------
    // Invariant 1: Zero redundant `app.state` poll storm across multiple deferred
    //              outbox retry cycles (covering 100/200/400/800/1600/2000ms backoff).
    // -------------------------------------------------------------------------
    world.advance(Duration::from_millis(6_000))?;
    // If a deferred retry RPC happened to be mid-flight at the exact 6_000ms tick, wait briefly
    // for that RPC to return to `Queued` without failing or conflicting.
    world.wait_until(1_000, |w| {
        Ok(w.client_sync_items().iter().any(|it| {
            it.host_id == TARGET_HOST
                && it.mutation_id == send2_key
                && it.state == SyncItemState::Queued
        }))
    })?;

    ensure!(
        world
            .client_host_summaries()
            .into_iter()
            .any(|h| h.id == TARGET_HOST && h.is_connected()),
        "remote-a must remain Connected during deferred busy outbox retries"
    );
    let (state_after, attempts_after) = read_send2_outbox_entry(world)?;
    ensure!(
        matches!(state_after, MutationState::Queued),
        "deferred chat.send must remain Queued while Turn 1 holds WaitingPermission, got {state_after:?}"
    );
    ensure!(
        attempts_after >= attempts_before + 3,
        "expected >= 3 additional deferred retry cycles via wake_host_for_outbox_drain over 6000ms (before={attempts_before}, after={attempts_after})"
    );
    let app_state_after_deferred = srv.app_state_call_count();
    ensure!(
        app_state_after_deferred == app_state_before,
        "DEFERRED OUTBOX POLL STORM VIOLATION: deferred busy chat.send retries ({attempts_before} -> {attempts_after} attempts over 6000ms) triggered redundant app.state polls while push stream is live (before={app_state_before}, after={app_state_after_deferred})"
    );

    // -------------------------------------------------------------------------
    // Invariant 2: Explicit `wake_host("remote-a")` refresh is NEVER swallowed
    //              while an outbox mutation is deferred (`rep.deferred > 0`).
    // -------------------------------------------------------------------------
    world.client().wake_host(TARGET_HOST);
    world.advance(Duration::from_millis(1_000))?;
    world.wait_until(1_000, |w| {
        Ok(w.client_sync_items().iter().any(|it| {
            it.host_id == TARGET_HOST
                && it.mutation_id == send2_key
                && it.state == SyncItemState::Queued
        }))
    })?;
    let app_state_after_explicit_wake = srv.app_state_call_count();
    ensure!(
        app_state_after_explicit_wake > app_state_before,
        "EXPLICIT REFRESH SWALLOWED VIOLATION: wake_host(\"{TARGET_HOST}\") while outbox op is deferred must execute an app.state refresh (before={app_state_before}, after={app_state_after_explicit_wake})"
    );

    // -------------------------------------------------------------------------
    // Invariant 3: Resolve blocking permission -> automatic outbox drain ->
    //              both turns converge on client & server + WireDedupAudit clean.
    // -------------------------------------------------------------------------
    let _ = world.client_call(
        "action.resolve",
        json!({
            "host_id": TARGET_HOST,
            "action_id": open_perm_id,
            "resolution": { "option_id": "allow_once", "approved": true },
            "request_key": format!("outbox-wakeup-resolve-perm-{seed}"),
        }),
        Some(&remote_proj.id),
    )?;

    world.wait_until(15_000, |w| {
        let outbox_empty = !w
            .client_sync_items()
            .iter()
            .any(|it| it.host_id == TARGET_HOST);
        if !outbox_empty {
            return Ok(false);
        }
        let snap = w.client_merged_snapshot()?;
        let thread_settled = snap.chat_threads.iter().any(|t| {
            t.id == merged_thread_id
                && t.last_sequence >= 4
                && !t.active_acp_state.is_some_and(|s| s.is_active())
        });
        let perm_closed = !snap.pending_actions.iter().any(|a| {
            a.status == PendingActionStatus::Open
                && snap.host_of(&a.id) == TARGET_HOST
                && unqualified_entity_id(&a.thread_id) == raw_thread_id
        });
        Ok(thread_settled && perm_closed)
    })?;

    world.heal_and_quiesce(10_000)?;
    ensure!(
        world.client_sync_items().is_empty(),
        "expected client outbox empty after deferred chat.send drained, got {:?}",
        world.client_sync_items()
    );

    let msg_text = |m: &ChatMessage| -> String {
        m.parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>()
    };
    let assert_both_turns_present = |label: &str, msgs: &[ChatMessage]| -> Result<()> {
        ensure!(
            msgs.iter()
                .any(|m| m.sender_kind == ChatSenderKind::User && msg_text(m).contains(&send1_text)),
            "{label} missing Turn 1 user message"
        );
        ensure!(
            msgs.iter()
                .any(|m| m.sender_kind == ChatSenderKind::User && msg_text(m).contains(&send2_text)),
            "{label} missing Turn 2 deferred user message"
        );
        ensure!(
            msgs.iter().any(|m| {
                m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains("Turn 1 completed after approval.")
            }),
            "{label} missing completed Turn 1 assistant reply"
        );
        ensure!(
            msgs.iter().any(|m| {
                m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains("Turn 2 deferred outbox reply completed.")
            }),
            "{label} missing completed Turn 2 assistant reply"
        );
        Ok(())
    };

    let client_msgs_val = world.client_call(
        "chat.messages.list",
        json!({
            "host_id": TARGET_HOST,
            "thread_id": merged_thread_id,
            "limit": 50,
        }),
        Some(&remote_proj.id),
    )?;
    let client_msgs: Vec<ChatMessage> = serde_json::from_value(
        client_msgs_val
            .get("messages")
            .cloned()
            .unwrap_or_else(|| json!([])),
    )?;
    assert_both_turns_present("client", &client_msgs)?;

    // [B-ORACLE] Cross-check authoritative server transcript on `remote-a`.
    let server_msgs_val = world.server_call(
        TARGET_HOST,
        "chat.messages.list",
        json!({
            "thread_id": raw_thread_id,
            "limit": 50,
        }),
    )?;
    let server_msgs: Vec<ChatMessage> = serde_json::from_value(
        server_msgs_val
            .get("messages")
            .cloned()
            .unwrap_or_else(|| json!([])),
    )?;
    assert_both_turns_present("server", &server_msgs)?;

    world
        .wire_dedup_audit()
        .assert_all_clean()
        .map_err(|msg| anyhow!("deferred outbox wakeup WireDedupAudit violation: {msg}"))?;

    world.hit("ui_perf_async.deferred_outbox_wakeup_isolation_verified");
    Ok(())
}
