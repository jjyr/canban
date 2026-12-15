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
    Bot, BotSchedule, BotScope, Card, CardEventSummary, CardResolution, ChannelAccountStatus,
    ChannelAccountSummary, ChannelBinding, ChannelBindingKind, ChannelPlatform,
    ChannelPolicyConfig, ChatContentPart, ChatDeltaPatch, ChatMessage, ChatMessageStatus,
    ChatSenderKind, ChatThreadSummary, HostSummary, ManagedWorktree, PairingRequest, PairingStatus,
    PendingAction, PendingActionStatus, PermissionPolicy, Project, ScheduleOverlap, ScheduleState,
    Snapshot, SourceTrust, Stage, TerminalContext, TerminalEntry, TerminalGitSync,
    TerminalGitWorktree, ThreadOwner, Workflow,
};
use canban_ui::{
    card_actions,
    chats::{DrawerTab, state as chats_state},
    files::sidebar::{self as files_sidebar, WorkbenchTab},
    frame, navigation,
    presenter::{
        Ui,
        submission::{self, CommittedWrites, InFlightMutationKind, InFlightMutations},
    },
    review, terminals,
};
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
    node_frames: HashMap<NodeId, Bounds<Points>>,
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
                        self.node_frames.remove(&id);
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
                    MountItem::Frame { id, frame } => {
                        counts.set_attrs += 1;
                        self.node_frames.insert(id, frame);
                    }
                    MountItem::Events { .. }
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

    fn abs_rect(&self, id: NodeId) -> Option<(f32, f32, f32, f32)> {
        let frame = *self.node_frames.get(&id)?;
        let mut x = frame.origin.x.0;
        let mut y = frame.origin.y.0;
        let mut cur = self.parents.get(&id).copied();
        while let Some(pid) = cur {
            if let Some(pframe) = self.node_frames.get(&pid) {
                x += pframe.origin.x.0;
                y += pframe.origin.y.0;
            }
            cur = self.parents.get(&pid).copied();
        }
        Some((x, y, frame.size.width.0, frame.size.height.0))
    }

    fn text_node_in_x_range(&self, needle: &str, min_x: f32) -> Option<NodeId> {
        self.attached.iter().copied().find(|id| {
            self.visible(*id)
                && self.texts.get(id).is_some_and(|text| text.contains(needle))
                && self.abs_rect(*id).is_some_and(|(x, _, _, _)| x >= min_x)
        })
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
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
        let _time = clock.enter();
        let _rt = runtime.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(viewport.0), px(viewport.1)));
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
            viewport_w: viewport.0.into(),
            viewport_h: viewport.1.into(),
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

fn build_optimistic_fixture(now_ms: u64) -> Snapshot {
    let mut snap = build_fixture(1, now_ms);
    let template_card = snap.cards[0].clone();
    let mk_card = |id: &str, title: &str, resolved: bool| {
        let mut c = template_card.clone();
        c.id = id.into();
        c.project_id = "proj-1".into();
        c.title = title.into();
        c.stage = "todo".into();
        c.assignee = None;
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
            last_preview: Some("hello".into()),
            active_acp_state: None,
            archived: false,
            external_channel: None,
            created_at: now_ms,
        };
    snap.chat_threads = vec![
        mk_thread("thread-opt-archive", "Archive thread", 1, 1, 0),
        mk_thread("thread-opt-rename", "Original title", 1, 1, 0),
        mk_thread("thread-opt-delete", "Delete thread", 1, 1, 0),
        mk_thread("thread-opt-read", "Unread thread", 5, 2, 3),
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
    snap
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
    // 1. TTFF = 0ms across all 22 optimistic mutations + mid-RTT zero-flicker
    // -------------------------------------------------------------------------
    let ops_to_begin: Vec<(&'static str, InFlightMutationKind)> = vec![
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
            "card-opt-assign",
            InFlightMutationKind::CardAssign {
                assignee: Some("alice".into()),
            },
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
        ("act-opt-1", InFlightMutationKind::ActionResolve),
        (
            "bot-opt-toggle",
            InFlightMutationKind::BotToggle { enabled: false },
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

    let assert_all_22_projected = |snap: &Snapshot, phase: &str| -> Result<()> {
        ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == "card-opt-archive")
                .is_some_and(|c| c.archived_at.is_some()),
            "[{phase}] card.archive not optimistically projected"
        );
        ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == "card-opt-restore")
                .is_some_and(|c| c.archived_at.is_none() && c.removed_at.is_none()),
            "[{phase}] card.restore not optimistically projected"
        );
        ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == "card-opt-remove")
                .is_some_and(|c| c.removed_at.is_some()),
            "[{phase}] card.remove not optimistically projected"
        );
        ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == "card-opt-move")
                .is_some_and(|c| c.stage == "in_progress"),
            "[{phase}] card.move not optimistically projected"
        );
        ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == "card-opt-resolve")
                .is_some_and(|c| c.resolution.is_some()),
            "[{phase}] card.resolve not optimistically projected"
        );
        ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == "card-opt-reopen")
                .is_some_and(|c| c.resolution.is_none()),
            "[{phase}] card.reopen not optimistically projected"
        );
        ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == "card-opt-hold")
                .is_some_and(|c| c.hold_auto_merge),
            "[{phase}] card.hold_auto_merge not optimistically projected"
        );
        ensure!(
            snap.cards
                .iter()
                .find(|c| c.id == "card-opt-assign")
                .is_some_and(|c| c.assignee.as_deref() == Some("alice")),
            "[{phase}] card.assign not optimistically projected"
        );
        ensure!(
            snap.chat_threads
                .iter()
                .find(|t| t.id == "thread-opt-archive")
                .is_some_and(|t| t.archived),
            "[{phase}] chat.thread.update(archive) not optimistically projected"
        );
        ensure!(
            snap.chat_threads
                .iter()
                .find(|t| t.id == "thread-opt-rename")
                .is_some_and(|t| t.title == "Renamed Optimistic"),
            "[{phase}] chat.thread.update(rename) not optimistically projected"
        );
        ensure!(
            !snap
                .chat_threads
                .iter()
                .any(|t| t.id == "thread-opt-delete"),
            "[{phase}] chat.thread.delete not optimistically projected"
        );
        ensure!(
            snap.chat_threads
                .iter()
                .find(|t| t.id == "thread-opt-read")
                .is_some_and(|t| t.unread_count == 0 && t.last_read_sequence == 5),
            "[{phase}] chat.mark_read not optimistically projected"
        );
        ensure!(
            snap.pending_actions
                .iter()
                .find(|a| a.id == "act-opt-1")
                .is_some_and(|a| a.status == PendingActionStatus::Resolved),
            "[{phase}] action.resolve not optimistically projected"
        );
        ensure!(
            snap.bots
                .iter()
                .find(|b| b.id == "bot-opt-toggle")
                .is_some_and(|b| !b.enabled),
            "[{phase}] bot.update(toggle) not optimistically projected"
        );
        ensure!(
            !snap.bots.iter().any(|b| b.id == "bot-opt-delete"),
            "[{phase}] bot.delete not optimistically projected"
        );
        ensure!(
            snap.bot_schedules
                .iter()
                .find(|s| s.id == "bsched-opt-toggle")
                .is_some_and(|s| !s.enabled),
            "[{phase}] bot.schedule.update(toggle) not optimistically projected"
        );
        ensure!(
            !snap
                .bot_schedules
                .iter()
                .any(|s| s.id == "bsched-opt-delete"),
            "[{phase}] bot.schedule.delete not optimistically projected"
        );
        ensure!(
            !snap.channel_bindings.iter().any(|b| b.id == "bind-opt-1"),
            "[{phase}] channel.binding.delete not optimistically projected"
        );
        ensure!(
            !snap
                .channel_accounts
                .iter()
                .any(|a| a.id == "acc-opt-delete"),
            "[{phase}] channel.account.delete not optimistically projected"
        );
        ensure!(
            snap.channel_pairings
                .iter()
                .find(|p| p.id == "pair-opt-resolve")
                .is_some_and(|p| p.status == PairingStatus::Approved),
            "[{phase}] channel.pairing.approve not optimistically projected"
        );
        ensure!(
            snap.schedule_states
                .iter()
                .find(|sc| sc.id == "sched-opt-toggle")
                .is_some_and(|sc| !sc.enabled),
            "[{phase}] schedule.toggle not optimistically projected"
        );
        ensure!(
            !snap
                .schedule_states
                .iter()
                .any(|sc| sc.id == "sched-opt-delete"),
            "[{phase}] schedule.delete not optimistically projected"
        );
        Ok(())
    };

    // Assert TTFF = 0ms: every entity is pending AND projected BEFORE any RPC reply!
    let (count_t0, all_pending_t0, snap_t0) = s.read(|ui| {
        let count = ui.in_flight_mutation_count();
        let all_pending = [
            "card-opt-archive",
            "card-opt-restore",
            "card-opt-remove",
            "card-opt-move",
            "card-opt-resolve",
            "card-opt-reopen",
            "card-opt-hold",
            "card-opt-assign",
            "thread-opt-archive",
            "thread-opt-rename",
            "thread-opt-delete",
            "thread-opt-read",
            "act-opt-1",
            "bot-opt-toggle",
            "bot-opt-delete",
            "bsched-opt-toggle",
            "bsched-opt-delete",
            "bind-opt-1",
            "acc-opt-delete",
            "pair-opt-resolve",
            "sched-opt-toggle",
            "sched-opt-delete",
        ]
        .iter()
        .all(|id| ui.is_entity_pending_untracked(id));
        (count, all_pending, ui.snapshot.get_untracked())
    })?;
    ensure!(
        count_t0 == 22 && all_pending_t0,
        "TTFF=0ms failed: expected 22 pending in-flight mutations, got count={count_t0}, all_pending={all_pending_t0}"
    );
    assert_all_22_projected(&snap_t0, "ttff-0ms")?;
    world.hit("ui_perf_async.optimistic_ttff_0ms_all_mutations");

    // Mid-RTT stale poll injection: inject OLD unmutated server snapshot while all 22 are in-flight.
    let stale_mid = base_snap.clone();
    s.act(move |ui| ui.accept_snapshot(stale_mid))?;
    let snap_after_mid_stale = s.read(|ui| ui.snapshot.get_untracked())?;
    assert_all_22_projected(&snap_after_mid_stale, "mid-rtt-stale-poll")?;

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

        let mut assigned_card = base_for_receipts
            .cards
            .iter()
            .find(|c| c.id == "card-opt-assign")
            .unwrap()
            .clone();
        assigned_card.assignee = Some("alice".into());
        assigned_card.revision += 1;
        ui.record_committed_write("card.update", &json!(assigned_card), "local");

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
    assert_all_22_projected(&snap_after_post_stale, "post-receipt-stale-poll")?;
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

        let mut c = b
            .cards
            .iter()
            .find(|c| c.id == "card-opt-assign")
            .unwrap()
            .clone();
        c.assignee = Some("alice".into());
        c.revision += 1;
        mirror_cw.record("card.update", &json!(c), "local");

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
        .find(|c| c.id == "card-opt-assign")
    {
        c.assignee = Some("bob".into());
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
            .find(|c| c.id == "card-opt-assign")
            .is_some_and(|c| c.assignee.as_deref() == Some("bob")),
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
            last_preview: None,
            active_acp_state: None,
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
            last_preview: None,
            active_acp_state: None,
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
        last_preview: None,
        active_acp_state: None,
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

    // Verify Tasks copy (no Cards / Open Task Bot copy in Right Workbench).
    let panel_min_x = 800.0_f32;
    ensure!(
        s.mounted
            .text_node_in_x_range("Tasks", panel_min_x)
            .is_some(),
        "expected 'Tasks' tab label inside Right Workbench"
    );
    ensure!(
        s.mounted
            .text_node_in_x_range("Chief · Tasks", panel_min_x)
            .is_some(),
        "expected 'Chief · Tasks' header inside Right Workbench"
    );
    ensure!(
        s.mounted
            .text_node_in_x_range("Open Task Bot", panel_min_x)
            .is_none(),
        "unexpected legacy 'Open Task Bot' label inside Right Workbench"
    );

    // Verify long 140-char task title, long branch, badge, and buttons stay strictly within panel_right.
    let panel_right = viewport_w;
    for (desc, needle) in [
        ("long task title", "Implement deterministic right workbench"),
        ("long branch", "feature/extremely-long-workbench-branch"),
        ("stage badge", "In Progress"),
        ("Diff action", "Diff"),
        ("Open Task action", "Open Task"),
    ] {
        let node = s
            .mounted
            .text_node_in_x_range(needle, panel_min_x)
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
        .text_node_in_x_range("Implement deterministic right workbench", panel_min_x)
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
            .text_node_in_x_range(needle, panel_min_x)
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
    let duplicate_drawer_node = s.mounted.attached.iter().copied().find(|id| {
        s.mounted
            .texts
            .get(id)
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
            .text_node_in_x_range(needle, panel_min_x)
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
            .text_node_in_x_range("Open Conversation →", panel_min_x)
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
        desktop_chat_cache_gap_and_reload_regressions(world, now_ms, seed)?;
        desktop_workbench_tasks_ux_regressions(world, now_ms, seed)?;
        InvariantOracle::default().check_quiescent_invariants(world)?;
        Ok(super::finalize_digest(world))
    })
}
