//! Headless `nsh_core::Core` DST scenario `ui_perf_async`:
//! Measures op churn, scale budgets (1x vs 5x), surface & item switching leaks,
//! and async UX oracles (pending/optimistic feedback, empty-state flash,
//! stale-response race, error rollback) across the 4 priority surfaces:
//! Board, Terminal, Git Diff (Review), and Inbox.

use crate::{
    exec::SimGitRepo,
    oracle::InvariantOracle,
    world::{SimWorld, SimWorldConfig, run_with_world},
};
use anyhow::{Context, Result, anyhow, ensure};
use canban_types::{
    Card, CardEventSummary, HostSummary, ManagedWorktree, Project, Snapshot, Stage,
    TerminalContext, TerminalEntry, TerminalGitSync, TerminalGitWorktree, Workflow,
};
use canban_ui::{frame, navigation, presenter::Ui, review, terminals};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, MountItem, NodeId, ViewKind,
    element::{JsEvent, JsHost, JsIn, JsOwned, JsValue, Local, PropError, Root, TsTypes},
    geometry::{point, size},
    prelude::*,
    time::Clock,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, UNIX_EPOCH},
};
use tokio::sync::oneshot;

const ACT_CONTROL: &str = "__perf_control";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct OpCounts {
    creates: usize,
    deletes: usize,
    removes: usize,
    inserts: usize,
    set_attrs: usize,
    text_updates: usize,
    total_items: usize,
    frames: usize,
}

impl OpCounts {
    fn add_assign(&mut self, other: &OpCounts) {
        self.creates += other.creates;
        self.deletes += other.deletes;
        self.removes += other.removes;
        self.inserts += other.inserts;
        self.set_attrs += other.set_attrs;
        self.text_updates += other.text_updates;
        self.total_items += other.total_items;
        self.frames += other.frames;
    }

    fn structural(&self) -> usize {
        self.creates + self.deletes
    }
}

#[derive(Default)]
struct PerfMounted {
    kinds: HashMap<NodeId, ViewKind>,
    labels: HashMap<NodeId, String>,
    disabled: HashMap<NodeId, bool>,
    texts: HashMap<NodeId, String>,
    attached: Vec<NodeId>,
    parents: HashMap<NodeId, NodeId>,
    transparent: HashMap<NodeId, bool>,
    frames: Vec<Vec<String>>,
    counts: OpCounts,
}

impl PerfMounted {
    fn pump(&mut self, core: &mut Core<ApproxTextEngine>, clock: &Clock) -> Result<OpCounts> {
        self.frames.clear();
        let mut counts = OpCounts::default();
        let mut quiet = 0;
        let mut events = Vec::new();
        for _ in 0..120 {
            clock.advance_to(clock.now() + Duration::from_millis(16));
            core.run_frame(clock.now());
            // Deliver Core's generated layout and scroll events as the window host does.
            core.take_events(&mut events);
            for event in events.drain(..) {
                match event {
                    JsEvent::Event(id, kind, payload) => {
                        core.component_event(id, kind, &payload);
                    }
                    JsEvent::LayoutListener {
                        host,
                        id,
                        listener,
                        frame,
                    } => {
                        core.component_layout(host, id, &listener, frame);
                    }
                    _ => {}
                }
            }
            core.run_component_tasks();
            let Some(batch) = core.commit() else {
                quiet += 1;
                if quiet == 3 {
                    self.counts.add_assign(&counts);
                    return Ok(counts);
                }
                continue;
            };
            quiet = 0;
            counts.frames += 1;
            for item in batch.items {
                counts.total_items += 1;
                match item {
                    MountItem::TreeOrder(order) => self.attached = order,
                    MountItem::Create { id, kind } => {
                        counts.creates += 1;
                        self.kinds.insert(id, kind);
                    }
                    MountItem::Delete { id } => {
                        counts.deletes += 1;
                        self.kinds.remove(&id);
                        self.parents.remove(&id);
                        self.transparent.remove(&id);
                        self.labels.remove(&id);
                        self.disabled.remove(&id);
                        self.texts.remove(&id);
                    }
                    MountItem::Remove { id } => {
                        counts.removes += 1;
                        self.parents.remove(&id);
                    }
                    MountItem::Insert { parent, child, .. } => {
                        counts.inserts += 1;
                        self.parents.insert(child, parent);
                    }
                    MountItem::Text { id, text, .. } => {
                        counts.set_attrs += 1;
                        counts.text_updates += 1;
                        self.texts.insert(id, text.text.clone());
                    }
                    MountItem::ViewProps { id, props } => {
                        counts.set_attrs += 1;
                        self.disabled.insert(id, props.accessibility.state.disabled);
                        self.labels.remove(&id);
                        if let Some(label) = &props.accessibility.label {
                            self.labels.insert(id, label.to_string());
                        }
                    }
                    MountItem::AccessibilityLabel { id, label } => {
                        counts.set_attrs += 1;
                        self.labels.remove(&id);
                        if let Some(label) = label {
                            self.labels.insert(id, label.to_string());
                        }
                    }
                    MountItem::ViewStyle { id, style } => {
                        counts.set_attrs += 1;
                        self.transparent
                            .insert(id, style.opacity == 0. || style.hidden);
                    }
                    MountItem::Frame { .. }
                    | MountItem::Events { .. }
                    | MountItem::Image { .. }
                    | MountItem::ScrollConfig { .. }
                    | MountItem::ScrollContent { .. }
                    | MountItem::Input { .. }
                    | MountItem::InputValue { .. }
                    | MountItem::TrackStates { .. }
                    | MountItem::ProjectStates { .. }
                    | MountItem::Overflow { .. }
                    | MountItem::Refreshing { .. } => {
                        counts.set_attrs += 1;
                    }
                    _ => {}
                }
            }
            self.frames.push(
                self.attached
                    .iter()
                    .filter(|id| self.visible(**id))
                    .filter_map(|id| self.texts.get(id).cloned())
                    .collect(),
            );
        }
        anyhow::bail!("UI did not settle within 120 manual frames")
    }

    fn visible(&self, mut id: NodeId) -> bool {
        loop {
            if self.transparent.get(&id) == Some(&true) {
                return false;
            }
            let Some(parent) = self.parents.get(&id) else {
                return true;
            };
            id = *parent;
        }
    }

    fn live_nodes(&self) -> usize {
        self.kinds.len()
    }

    fn is_disabled(&self, id: NodeId) -> bool {
        self.ancestors(id)
            .any(|id| self.disabled.get(&id) == Some(&true))
    }

    fn ancestors(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(Some(id), |id| self.parents.get(id).copied())
    }

    fn node(&self, label: &str) -> Option<NodeId> {
        self.attached
            .iter()
            .copied()
            .find(|id| self.visible(*id) && self.labels.get(id).is_some_and(|found| found == label))
    }

    fn text_node(&self, needle: &str) -> Option<NodeId> {
        self.attached.iter().copied().find(|id| {
            self.visible(*id) && self.texts.get(id).is_some_and(|text| text.contains(needle))
        })
    }

    fn text(&self, needle: &str) -> bool {
        self.text_node(needle).is_some()
    }

    fn no_flash(&self, needles: &[&str]) -> Result<()> {
        for frame in &self.frames {
            for needle in needles {
                ensure!(
                    !frame.iter().any(|text| text == needle),
                    "flashed {needle:?}"
                );
            }
        }
        Ok(())
    }
}

struct RpcRequest {
    method: &'static str,
    params: Value,
    project: String,
    response: oneshot::Sender<Result<Value>>,
}

type UiAction = Box<dyn FnOnce(Ui) + Send>;

#[derive(Clone, Default)]
struct Driver {
    next: Arc<Mutex<Option<UiAction>>>,
    requests: Arc<Mutex<VecDeque<RpcRequest>>>,
    clock: Clock,
}

impl PartialEq for Driver {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.next, &other.next)
    }
}

impl Local for Driver {}

impl JsValue for Driver {
    fn ts_type(_: &mut TsTypes) -> String {
        "never".into()
    }
    fn from_js(_: JsIn<'_>) -> std::result::Result<Self, PropError> {
        Err(PropError("Rust-only perf probe".into()))
    }
    fn to_js<'a>(&self, _: &'a dyn JsHost) -> std::result::Result<JsOwned<'a>, PropError> {
        Err(PropError("Rust-only perf probe".into()))
    }
}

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
}

#[component]
fn PerfApp(props: PerfAppProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let driver = props.driver.get_untracked();
    let clock_ms = driver.clock.clone();
    let ui = Ui::with_clock(move || clock_ms.unix_ms() as u64);
    let requests = driver.requests.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(props.seed.get_untracked()),
        move |method, params, project| {
            let (response, receive) = oneshot::channel();
            requests.lock().unwrap().push_back(RpcRequest {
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

    batch(move || {
        ui.onboarded.set(true);
        ui.window_size.set((1440.0, 900.0));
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
                    let action = driver
                        .next
                        .lock()
                        .unwrap()
                        .take()
                        .expect("queued UI action");
                    action(ui);
                }),
        )
        .child(frame::screen(ui))
}

struct PerfSession {
    core: Core<ApproxTextEngine>,
    mounted: PerfMounted,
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
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
        let _time = clock.enter();
        let _rt = runtime.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(1440.), px(3600.)));
        core.set_components(nsh_base::registry());
        core.set_tree_order_tracking(true);
        let driver = Driver {
            clock: clock.clone(),
            ..Default::default()
        };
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
        }));
        let mut mounted = PerfMounted::default();
        mounted.pump(&mut core, &clock)?;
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
        self.mounted.pump(&mut self.core, &self.clock)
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
        self.mounted.attached.iter().copied().find_map(|id| {
            if self.mounted.visible(id)
                && self
                    .mounted
                    .texts
                    .get(&id)
                    .is_some_and(|text| text == label)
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
        self.mounted.pump(&mut self.core, &self.clock)
    }

    fn act(&mut self, action: impl FnOnce(Ui) + Send + 'static) -> Result<OpCounts> {
        self.driver.next.lock().unwrap().replace(Box::new(action));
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
        self.driver.requests.lock().unwrap().drain(..).collect()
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
        let requests = self.driver.requests.lock().unwrap();
        ensure!(
            requests.is_empty(),
            "unexpected queued RPCs: {:?}",
            requests.iter().map(|r| r.method).collect::<Vec<_>>()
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
                    .labels
                    .values()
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
            .attached
            .iter()
            .copied()
            .find(|id| {
                s.mounted
                    .labels
                    .get(id)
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
        .text_node(&card_title(0))
        .context("drag ghost did not appear")?;
    let column = s
        .mounted
        .text_node("In Progress")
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
            && s.mounted.text_node("In Progress") == Some(column)
            && s.mounted.text_node(&card_title(0)) == Some(ghost),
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
        .text_node("fixture base 00")
        .context("initial Review hunk missing")?;
    // Exercise the supported refs fallback with a settled compare response.
    s.act(|ui| {
        ui.review_state.compare_data.update(|data| {
            data.as_object_mut().unwrap().remove("status_files");
        })
    })?;
    let hunk = s.mounted.text_node("fixture base 00").unwrap_or(hunk);
    let ops = s.act(|ui| {
        ui.review_state.refs_data.update(|data| {
            data["ahead"] = json!(9);
            data["status_files"][0]["worktree_code"] = json!("R");
        })
    })?;
    ensure!(
        s.read(|ui| ui.review_state.refs_data.with(|data| data["ahead"] == 9))?
            && s.mounted.text_node("fixture base 00") == Some(hunk),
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
                .text_node("+ Stage All")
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
                .text_node("− Unstage All")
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
        .text_node("fixture beta 00")
        .context("checkout B hunk did not mount")?;
    for request in late {
        let value = git.call(world, &request)?;
        s.respond(request, Ok(value))?;
        ensure!(
            s.mounted.text_node("fixture beta 00") == Some(b)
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
        InvariantOracle::default().check_quiescent_invariants(world)?;
        Ok(super::finalize_digest(world))
    })
}
