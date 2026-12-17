//! End-to-End Mounted `canban-ui` <-> `MultiHostClient` <-> `SimWorld` (`turmoil`) DST scenario
//! (`multihost_ui_interaction`) for Card #207 ("Direct remote project & conversation UX fixes").
//!
//! Connects real headless `nsh_core::Core` mounting BOTH Desktop (`frame::screen(ui)`) and
//! Mobile (`mobile::screen(ui, state)`) directly to a live `SimWorld` (`"local"` + remote
//! `"devpc"` over `turmoil` with 1500ms-3000ms WAN RTT, real `AppServer`, real `SimAcpTransport`,
//! real `MultiHostClient` with persistent `ReadCache` & `Outbox`), using per-`Ui` injectable
//! `Ui::set_backend(...)` (zero `OnceLock` global backend usage) and async RPC dispatch onto
//! `SimWorld::client_spawn`.
//!
//! Strictly verifies all 5 #207 interaction contracts end-to-end:
//! 1. Zero-lag remote conversation (`t=0ms` optimistic streaming -> Stop/Queue + rapid follow-up
//!    queueing) + real `PushFrame::ChatDelta` delivery for both non-colliding (`thread:conv-*`)
//!    and colliding (`host::devpc::thread:bot:main`) remote threads without `app.state` refresh.
//! 2. Desktop composer Up/Down input history, WIP draft stash/restore, duplicate dedup,
//!    multi-line `caret_on_first_line`/`caret_on_last_line`, and queued-head pull coexistence.
//! 3. Offline remote local-intent queuing (`cancel_streaming`, `chat.send`, `chat.steer`,
//!    `chat.mark_read`, `chat.thread.create`, unattributed `thread:card:<id>`) + automatic
//!    per-thread FIFO replay on reconnect + idempotent cancel replay after remote completion.
//! 4. Cache-first instant conversation switching under 3s WAN RTT from persistent `ReadCache`
//!    after in-memory eviction (0ms render, no `"Loading…"`, <= 1 RPC on stale switch, 0 RPCs on
//!    up-to-date switch, offline cache display without error banner, incremental background sync).
//! 5. Removal of Desktop `offline_banner` and Mobile `offline_sync_banner` / `ws_reconnect_banner`,
//!    verified alongside Desktop sidebar (`rail`) status + `"Retry"` and Mobile header compact
//!    reconnect indicator (`MOBILE_HEADER_RECONNECT_A11Y_LABEL` + `compute_mobile_header_reconnect_status`).

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use canban_types::{
    ChatMessage, ChatMessageStatus, HostConnectionState, HostSummary, Snapshot, SyncAction,
    SyncItemView,
};
use canban_ui::{
    backend::{BackendEvent, ClientBackend, UiBackend},
    chats::state::{self as chats_state, AcpRuntimesState},
    components::composer as composer_ui,
    frame,
    mobile::{
        self, CardSegment, MOBILE_HEADER_RECONNECT_A11Y_LABEL, MobileReconnectAction, MobileSheet,
        MobileState, MobileTab, compute_mobile_header_reconnect_status,
    },
    navigation,
    presenter::Ui,
    review, terminals,
};
use canban_ui_kit::Tone;
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventMask, EventPayload, InputConfig, MountItem, NodeId,
    ViewKind,
    element::{JsEvent, JsHost, JsIn, JsOwned, JsValue, Local, PropError, Root, TsTypes},
    geometry::size,
    prelude::*,
    time::Clock,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::{
    acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn},
    oracle::InvariantOracle,
    oracle_bots::check_bots_invariants,
    scenarios::finalize_digest,
    world::{ClientCallHandle, PRIMARY_CLIENT, SimWorld, SimWorldConfig, run_with_world},
};

const ACT_CONTROL: &str = "__multihost_ui_control";

/// Thin `UiBackend` wrapper around real `ClientBackend(world.client())` that keeps
/// `poll_remotes_once()` non-blocking (avoiding `block_on` inside single-threaded `turmoil`)
/// while recording `reconnect_host` invocations for strict UI assertion.
struct SimUiBackend {
    inner: ClientBackend,
    reconnect_calls: Arc<Mutex<Vec<Option<String>>>>,
    blocking_done: Arc<(Mutex<u64>, Condvar)>,
}

impl SimUiBackend {
    fn new(client: Arc<canban_client::MultiHostClient>) -> Self {
        Self {
            inner: ClientBackend::new(client),
            reconnect_calls: Arc::new(Mutex::new(Vec::new())),
            blocking_done: Arc::new((Mutex::new(0), Condvar::new())),
        }
    }

    fn take_reconnect_calls(&self) -> Vec<Option<String>> {
        self.reconnect_calls.lock().unwrap().drain(..).collect()
    }

    fn blocking_epoch(&self) -> u64 {
        *self.blocking_done.0.lock().unwrap()
    }

    fn notify_blocking_done(&self) {
        let mut epoch = self.blocking_done.0.lock().unwrap();
        *epoch = epoch.wrapping_add(1);
        self.blocking_done.1.notify_all();
    }

    fn wait_blocking_tick(&self, seen: &mut u64, wait: Duration) {
        let guard = self.blocking_done.0.lock().unwrap();
        if *guard != *seen {
            *seen = *guard;
            return;
        }
        let (next, _) = self.blocking_done.1.wait_timeout(guard, wait).unwrap();
        *seen = *next;
    }
}

impl UiBackend for SimUiBackend {
    fn call_routed(
        &self,
        method: &str,
        params: Value,
        active_project_id: Option<&str>,
    ) -> Result<Value> {
        self.inner.call_routed(method, params, active_project_id)
    }

    fn call_local(&self, method: &str, params: Value) -> Result<Value> {
        self.inner.call_local(method, params)
    }

    fn call_all_hosts(&self, method: &str, params: Value) -> Vec<(String, Result<Value>)> {
        self.inner.call_all_hosts(method, params)
    }

    fn merged_snapshot(&self) -> Result<Snapshot> {
        let res = self.inner.merged_snapshot();
        self.notify_blocking_done();
        res
    }

    fn merged_runtime_state(&self) -> Result<Option<canban_types::RuntimeState>> {
        let res = self.inner.merged_runtime_state();
        self.notify_blocking_done();
        res
    }

    fn host_summaries(&self) -> Vec<HostSummary> {
        let res = self.inner.host_summaries();
        self.notify_blocking_done();
        res
    }

    fn config_for_host(&self, host_id: &str) -> canban_types::Config {
        self.inner.config_for_host(host_id)
    }

    fn resolve_target_host(
        &self,
        method: &str,
        params: &Value,
        active_project_id: Option<&str>,
    ) -> String {
        self.inner
            .resolve_target_host(method, params, active_project_id)
    }

    fn cached_read(
        &self,
        method: &str,
        params: &Value,
        active_project_id: Option<&str>,
    ) -> Option<Value> {
        self.inner.cached_read(method, params, active_project_id)
    }

    fn server_notice(&self) -> Option<String> {
        self.inner.server_notice()
    }

    fn subscribe(&self) -> mpsc::UnboundedReceiver<BackendEvent> {
        self.inner.subscribe()
    }

    fn home_for(&self, host_id: &str) -> String {
        self.inner.home_for(host_id)
    }

    fn local_home(&self) -> Option<PathBuf> {
        self.inner.local_home()
    }

    fn has_host_registry(&self) -> bool {
        self.inner.has_host_registry()
    }

    fn saved_hosts(&self) -> Vec<canban_types::SavedHost> {
        self.inner.saved_hosts()
    }

    fn reconnect_host(&self, host_id: Option<&str>) {
        self.reconnect_calls
            .lock()
            .unwrap()
            .push(host_id.map(str::to_owned));
        self.inner.reconnect_host(host_id);
        self.notify_blocking_done();
    }

    fn poll_remotes_once(&self) {
        // Deliberately non-blocking in `turmoil`: `SimWorld::step_once()` advances the
        // supervisor woken by `reconnect_host()`.
    }

    fn sync_items(&self) -> Vec<SyncItemView> {
        self.inner.sync_items()
    }

    fn sync_action(
        &self,
        host_id: &str,
        mutation_id: &str,
        action: canban_types::SyncAction,
    ) -> Result<()> {
        self.inner.sync_action(host_id, mutation_id, action)
    }

    fn capabilities(&self) -> canban_client::ClientCapabilities {
        self.inner.capabilities()
    }

    fn on_foreground(&self) {
        self.inner.on_foreground();
    }

    fn remote_client(&self) -> Option<Arc<canban_client::RemoteClient>> {
        self.inner.remote_client()
    }
}

#[derive(Default)]
struct MountedTree {
    keymap: Arc<nsh_core::keymap::Keymap>,
    kinds: HashMap<NodeId, ViewKind>,
    labels: HashMap<NodeId, String>,
    disabled: HashMap<NodeId, bool>,
    texts: HashMap<NodeId, String>,
    events: HashMap<NodeId, EventMask>,
    input_configs: HashMap<NodeId, InputConfig>,
    input_values: HashMap<NodeId, String>,
    attached: Vec<NodeId>,
    parents: HashMap<NodeId, NodeId>,
    transparent: HashMap<NodeId, bool>,
}

impl MountedTree {
    fn pump(&mut self, core: &mut Core<ApproxTextEngine>, clock: &Clock) -> Result<()> {
        self.pump_impl(core, clock, true)
    }

    fn pump_at_now(&mut self, core: &mut Core<ApproxTextEngine>, clock: &Clock) -> Result<()> {
        self.pump_impl(core, clock, false)
    }

    fn pump_impl(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
        advance_clock: bool,
    ) -> Result<()> {
        let mut quiet = 0;
        let mut events = Vec::new();
        for _ in 0..160 {
            if advance_clock {
                clock.advance_to(clock.now() + Duration::from_millis(16));
            }
            core.run_frame(clock.now());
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
                    return Ok(());
                }
                continue;
            };
            quiet = 0;
            for item in batch.items {
                match item {
                    MountItem::Keymap(keys) => self.keymap = keys,
                    MountItem::TreeOrder(order) => self.attached = order,
                    MountItem::Create { id, kind } => {
                        self.kinds.insert(id, kind);
                    }
                    MountItem::Delete { id } => {
                        self.kinds.remove(&id);
                        self.parents.remove(&id);
                        self.transparent.remove(&id);
                        self.labels.remove(&id);
                        self.disabled.remove(&id);
                        self.texts.remove(&id);
                        self.events.remove(&id);
                        self.input_configs.remove(&id);
                        self.input_values.remove(&id);
                    }
                    MountItem::Remove { id } => {
                        self.parents.remove(&id);
                    }
                    MountItem::Insert { parent, child, .. } => {
                        self.parents.insert(child, parent);
                    }
                    MountItem::Text { id, text, .. } => {
                        self.texts.insert(id, text.text.clone());
                    }
                    MountItem::Events { id, events } => {
                        self.events.insert(id, events);
                    }
                    MountItem::Input { id, config } => {
                        self.input_configs.insert(id, *config);
                    }
                    MountItem::InputValue { id, text, .. } => {
                        self.input_values.insert(id, text);
                    }
                    MountItem::ViewProps { id, props } => {
                        self.disabled.insert(id, props.accessibility.state.disabled);
                        self.labels.remove(&id);
                        if let Some(label) = &props.accessibility.label {
                            self.labels.insert(id, label.to_string());
                        }
                    }
                    MountItem::AccessibilityLabel { id, label } => {
                        self.labels.remove(&id);
                        if let Some(label) = label {
                            self.labels.insert(id, label.to_string());
                        }
                    }
                    MountItem::ViewStyle { id, style } => {
                        self.transparent
                            .insert(id, style.opacity == 0. || style.hidden);
                    }
                    _ => {}
                }
            }
        }
        bail!("Mounted UI did not settle within 160 manual frames")
    }

    fn focusable_nodes(&self) -> Vec<NodeId> {
        self.attached
            .iter()
            .copied()
            .filter(|id| {
                self.visible(*id)
                    && self
                        .events
                        .get(id)
                        .is_some_and(|mask| mask.contains(EventKind::Focus))
            })
            .collect()
    }

    fn input_by_placeholder(&self, needle: &str) -> Option<NodeId> {
        self.attached.iter().copied().find(|id| {
            self.visible(*id)
                && self
                    .input_configs
                    .get(id)
                    .is_some_and(|cfg| cfg.placeholder.contains(needle))
        })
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

    fn node(&self, label: &str) -> Option<NodeId> {
        self.attached
            .iter()
            .copied()
            .find(|id| self.visible(*id) && self.labels.get(id).is_some_and(|found| found == label))
    }

    fn node_prefix(&self, prefix: &str) -> Option<NodeId> {
        self.attached.iter().copied().find(|id| {
            self.visible(*id)
                && self
                    .labels
                    .get(id)
                    .is_some_and(|found| found.starts_with(prefix))
        })
    }

    fn text(&self, needle: &str) -> bool {
        self.attached
            .iter()
            .copied()
            .any(|id| self.visible(id) && self.texts.get(&id).is_some_and(|t| t.contains(needle)))
    }

    fn all_visible_texts(&self) -> Vec<String> {
        self.attached
            .iter()
            .copied()
            .filter(|id| self.visible(*id))
            .filter_map(|id| self.texts.get(&id).cloned())
            .collect()
    }
}

struct RpcRequest {
    method: &'static str,
    params: Value,
    project: String,
    response: oneshot::Sender<Result<Value>>,
}

struct InFlightRpc {
    method: &'static str,
    started_at_ms: u64,
    handle: ClientCallHandle,
    response: oneshot::Sender<Result<Value>>,
}

#[derive(Clone, Debug)]
struct RecordedRpc {
    method: &'static str,
    params: Value,
}

#[derive(Clone, Debug)]
struct CompletedRpc {
    method: &'static str,
    elapsed_ms: u64,
}

type DesktopAction = Box<dyn FnOnce(Ui) + Send>;

#[derive(Clone, Default)]
struct DesktopDriver {
    backend: Option<Arc<SimUiBackend>>,
    next: Arc<Mutex<Option<DesktopAction>>>,
    requests: Arc<Mutex<VecDeque<RpcRequest>>>,
    backend_rx: Arc<Mutex<Option<mpsc::UnboundedReceiver<BackendEvent>>>>,
    world_now_ms: Arc<AtomicU64>,
}

impl PartialEq for DesktopDriver {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.next, &other.next)
    }
}

impl Local for DesktopDriver {}

impl JsValue for DesktopDriver {
    fn ts_type(_: &mut TsTypes) -> String {
        "never".into()
    }
    fn from_js(_: JsIn<'_>) -> std::result::Result<Self, PropError> {
        Err(PropError("Rust-only DST driver".into()))
    }
    fn to_js<'a>(&self, _: &'a dyn JsHost) -> std::result::Result<JsOwned<'a>, PropError> {
        Err(PropError("Rust-only DST driver".into()))
    }
}

#[derive(Clone, PartialEq, Props)]
struct DesktopAppProps {
    #[prop(default)]
    initial_snapshot: Prop<Value>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    seed: Prop<u64>,
    driver: Prop<DesktopDriver>,
}

#[component]
fn DesktopSimApp(props: DesktopAppProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let driver = props.driver.get_untracked();
    let world_now_ms = driver.world_now_ms.clone();
    let ui = Ui::with_clock(move || world_now_ms.load(Ordering::SeqCst));
    let backend = driver
        .backend
        .clone()
        .expect("DesktopDriver backend initialized");
    let backend_arc: Arc<dyn UiBackend> = backend.clone();
    ui.set_backend(backend_arc);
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
    if let Some(rx) = ui.subscribe_backend() {
        *driver.backend_rx.lock().unwrap() = Some(rx);
    }

    let initial: Snapshot =
        serde_json::from_value(props.initial_snapshot.get_untracked()).expect("initial snapshot");
    let first_proj = initial
        .projects
        .first()
        .map(|p| p.id.clone())
        .unwrap_or_default();
    let hosts = backend.host_summaries();

    batch(move || {
        ui.onboarded.set(true);
        ui.window_size.set((1440.0, 900.0));
        ui.narrow.set(false);
        ui.runtime_clock.set(now_ms);
        ui.utility_clock.set(now_ms / 1000);
        ui.project.set(first_proj);
        ui.hosts.set(hosts);
        ui.page.set("chats".into());
        ui.chats.sidebar_collapsed.set(false);
        ui.chats
            .acp_runtimes
            .set(AcpRuntimesState::fallback_preview());
        ui.snapshot.set(initial);
        ui.snapshot_ready.set(true);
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
                        .expect("queued Desktop UI action");
                    action(ui);
                }),
        )
        .child(frame::screen(ui))
}

struct DesktopSimSession {
    core: Core<ApproxTextEngine>,
    mounted: MountedTree,
    clock: Clock,
    runtime: tokio::runtime::Runtime,
    driver: DesktopDriver,
    in_flight: Vec<InFlightRpc>,
    rpc_log: Vec<RecordedRpc>,
    completed_rpcs: Vec<CompletedRpc>,
    chat_deltas_delivered: usize,
}

impl DesktopSimSession {
    fn new(world: &SimWorld, seed: u64) -> Result<Self> {
        let now_ms = world.now_ms();
        let initial = world.client_merged_snapshot()?;
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
        let _time = clock.enter();
        let _rt = runtime.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(1440.), px(1800.)));
        core.set_components(nsh_base::registry());
        core.set_tree_order_tracking(true);
        let backend = Arc::new(SimUiBackend::new(world.client()));
        let driver = DesktopDriver {
            backend: Some(backend),
            next: Arc::new(Mutex::new(None)),
            requests: Arc::new(Mutex::new(VecDeque::new())),
            backend_rx: Arc::new(Mutex::new(None)),
            world_now_ms: Arc::new(AtomicU64::new(now_ms)),
        };
        let capture = driver.clone();
        let initial_val = serde_json::to_value(initial)?;
        core.mount_root(&Root::new::<DesktopSimApp>(move || DesktopAppProps {
            initial_snapshot: initial_val.clone().into(),
            now_ms: now_ms.into(),
            seed: seed.into(),
            driver: capture.clone().into(),
        }));
        let mut mounted = MountedTree::default();
        mounted.pump(&mut core, &clock)?;
        drop(_rt);
        Ok(Self {
            core,
            mounted,
            clock,
            runtime,
            driver,
            in_flight: Vec::new(),
            rpc_log: Vec::new(),
            completed_rpcs: Vec::new(),
            chat_deltas_delivered: 0,
        })
    }

    fn pump(&mut self) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted.pump(&mut self.core, &self.clock)
    }

    fn pump_at_now(&mut self) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted.pump_at_now(&mut self.core, &self.clock)
    }

    fn event(&mut self, node: NodeId, kind: EventKind, payload: &EventPayload) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        ensure!(
            self.core.component_event(node, kind, payload),
            "{kind:?} handler missing on {node:?}"
        );
        self.mounted.pump(&mut self.core, &self.clock)
    }

    fn event_at_now(
        &mut self,
        node: NodeId,
        kind: EventKind,
        payload: &EventPayload,
    ) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        ensure!(
            self.core.component_event(node, kind, payload),
            "{kind:?} handler missing on {node:?}"
        );
        self.mounted.pump_at_now(&mut self.core, &self.clock)
    }

    fn press(&mut self, label: &str) -> Result<()> {
        let node = self
            .mounted
            .node(label)
            .with_context(|| format!("missing desktop control {label:?}"))?;
        self.event(node, EventKind::Press, &EventPayload::None)
    }

    fn press_prefix(&mut self, prefix: &str) -> Result<()> {
        let node = self
            .mounted
            .node_prefix(prefix)
            .with_context(|| format!("missing desktop control prefix {prefix:?}"))?;
        self.event(node, EventKind::Press, &EventPayload::None)
    }

    fn act(&mut self, action: impl FnOnce(Ui) + Send + 'static) -> Result<()> {
        self.driver.next.lock().unwrap().replace(Box::new(action));
        self.press(ACT_CONTROL)
    }

    fn act_at_now(&mut self, action: impl FnOnce(Ui) + Send + 'static) -> Result<()> {
        self.driver.next.lock().unwrap().replace(Box::new(action));
        let node = self
            .mounted
            .node(ACT_CONTROL)
            .context("missing desktop ACT_CONTROL")?;
        self.event_at_now(node, EventKind::Press, &EventPayload::None)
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
            .context("Desktop UI observation missing")
    }

    fn read_at_now<T: Send + 'static>(
        &mut self,
        read: impl FnOnce(Ui) -> T + Send + 'static,
    ) -> Result<T> {
        let result = Arc::new(Mutex::new(None));
        let out = result.clone();
        self.act_at_now(move |ui| {
            out.lock().unwrap().replace(read(ui));
        })?;
        result
            .lock()
            .unwrap()
            .take()
            .context("Desktop UI observation missing")
    }

    fn focus_composer(&mut self) -> Result<()> {
        self.act(|ui| {
            ui.chats.composer_focus.update(|n| *n = n.wrapping_add(1));
        })?;
        let focusable = self.mounted.focusable_nodes();
        {
            let _time = self.clock.enter();
            let _rt = self.runtime.enter();
            for id in focusable {
                let _ = self
                    .core
                    .component_event(id, EventKind::Focus, &EventPayload::None);
            }
        }
        self.pump()
    }

    fn dispatch_key(&mut self, chord: &str) -> Result<()> {
        let stroke = nsh_core::keymap::Keystroke::parse_with(chord, true)
            .with_context(|| format!("invalid keystroke {chord:?}"))?;
        let nsh_core::keymap::KeyMatch::Fire(id) = self.mounted.keymap.find(stroke, true, false)
        else {
            bail!("shortcut {chord:?} did not match any active desktop keymap binding");
        };
        self.event(
            nsh_core::ROOT_ID,
            EventKind::KeyCommand,
            &EventPayload::Value(nsh_core::PayloadValue::Number(id as f64)),
        )
    }

    fn clear_rpc_log(&mut self) {
        self.rpc_log.clear();
        self.completed_rpcs.clear();
    }

    fn rpc_count(&self, method: &str) -> usize {
        self.rpc_log.iter().filter(|r| r.method == method).count()
    }

    fn last_completed_rpc_elapsed(&self, method: &str) -> Option<u64> {
        self.completed_rpcs
            .iter()
            .rev()
            .find(|r| r.method == method)
            .map(|r| r.elapsed_ms)
    }

    fn queued_rpc_count(&self, method: &str) -> usize {
        self.driver
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == method)
            .count()
    }

    fn flush_queued_rpcs_to_world(&mut self, world: &mut SimWorld) -> Result<usize> {
        let queued: Vec<RpcRequest> = self.driver.requests.lock().unwrap().drain(..).collect();
        let count = queued.len();
        let now_ms = world.now_ms();
        for req in queued {
            self.rpc_log.push(RecordedRpc {
                method: req.method,
                params: req.params.clone(),
            });
            let active = (!req.project.is_empty()).then_some(req.project.as_str());
            let projected = canban_ui::with_ui_projection(req.method, req.params);
            let handle = world.client_spawn(req.method, projected, active)?;
            self.in_flight.push(InFlightRpc {
                method: req.method,
                started_at_ms: now_ms,
                handle,
                response: req.response,
            });
        }
        Ok(count)
    }

    fn drain_backend_events(&mut self, include_host_events: bool) -> Result<usize> {
        let mut drained = Vec::new();
        {
            let mut guard = self.driver.backend_rx.lock().unwrap();
            if let Some(rx) = guard.as_mut() {
                while let Ok(ev) = rx.try_recv() {
                    if matches!(ev, BackendEvent::ChatDelta { .. }) {
                        self.chat_deltas_delivered += 1;
                        drained.push(ev);
                    } else if include_host_events {
                        drained.push(ev);
                    }
                }
            }
        }
        let count = drained.len();
        if !drained.is_empty() {
            self.act(move |ui| {
                canban_ui::handle_backend_events(ui, drained);
            })?;
            // Deterministically settle any `spawn_blocking` refresh triggered by `Host` events
            // BEFORE returning to `SimWorld::step_once()`.
            if include_host_events {
                self.wait_refresh_settled()?;
            }
        }
        Ok(count)
    }

    fn wait_refresh_settled(&mut self) -> Result<()> {
        let backend = self
            .driver
            .backend
            .clone()
            .context("Desktop backend missing")?;
        let mut seen = backend.blocking_epoch();
        for _ in 0..500 {
            self.pump_at_now()?;
            if !self.read_at_now(|ui| ui.refreshing.get_untracked())? {
                return Ok(());
            }
            backend.wait_blocking_tick(&mut seen, Duration::from_millis(10));
        }
        bail!("Desktop UI refresh task did not settle deterministically within 5s")
    }

    fn sync_clock_to(&self, target_ms: u64) {
        self.driver.world_now_ms.store(target_ms, Ordering::SeqCst);
        let cur = self.clock.unix_ms() as u64;
        if target_ms > cur {
            self.clock
                .advance_to(self.clock.now() + Duration::from_millis(target_ms - cur));
        }
    }

    fn step_world(&mut self, world: &mut SimWorld, include_host_events: bool) -> Result<()> {
        self.flush_queued_rpcs_to_world(world)?;
        world.step_once()?;
        self.sync_clock_to(world.now_ms());

        let now_ms = world.now_ms();
        let mut completed = Vec::new();
        let mut remaining = Vec::new();
        for mut item in self.in_flight.drain(..) {
            if let Some(res) = item.handle.try_recv() {
                self.completed_rpcs.push(CompletedRpc {
                    method: item.method,
                    elapsed_ms: now_ms.saturating_sub(item.started_at_ms),
                });
                completed.push((item.response, res));
            } else {
                remaining.push(item);
            }
        }
        self.in_flight = remaining;
        for (tx, res) in completed {
            let _ = tx.send(res);
        }
        self.pump()?;
        self.drain_backend_events(include_host_events)?;
        self.flush_queued_rpcs_to_world(world)?;
        Ok(())
    }

    fn pump_until<F>(
        &mut self,
        world: &mut SimWorld,
        timeout_ms: u64,
        include_host_events: bool,
        mut pred: F,
    ) -> Result<()>
    where
        F: FnMut(&mut Self, &SimWorld) -> Result<bool>,
    {
        let start = world.now_ms();
        loop {
            if pred(self, world)? {
                return Ok(());
            }
            if world.now_ms().saturating_sub(start) >= timeout_ms {
                bail!("DesktopSimSession::pump_until timed out after {timeout_ms}ms virtual time");
            }
            self.step_world(world, include_host_events)?;
        }
    }

    fn sync_world_snapshot(&mut self, world: &SimWorld) -> Result<()> {
        let snap = world.client_merged_snapshot()?;
        let hosts = world.client_host_summaries();
        let now_ms = world.now_ms();
        self.sync_clock_to(now_ms);
        self.act(move |ui| {
            ui.hosts.set(hosts);
            ui.runtime_clock.set(now_ms);
            ui.utility_clock.set(now_ms / 1000);
            ui.accept_snapshot(snap);
        })
    }
}

type MobileAction = Box<dyn FnOnce(Ui, MobileState) + Send>;

#[derive(Clone, Default)]
struct MobileDriver {
    backend: Option<Arc<SimUiBackend>>,
    next: Arc<Mutex<Option<MobileAction>>>,
    requests: Arc<Mutex<VecDeque<RpcRequest>>>,
    backend_rx: Arc<Mutex<Option<mpsc::UnboundedReceiver<BackendEvent>>>>,
    world_now_ms: Arc<AtomicU64>,
}

impl PartialEq for MobileDriver {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.next, &other.next)
    }
}

impl Local for MobileDriver {}

impl JsValue for MobileDriver {
    fn ts_type(_: &mut TsTypes) -> String {
        "never".into()
    }
    fn from_js(_: JsIn<'_>) -> std::result::Result<Self, PropError> {
        Err(PropError("Rust-only Mobile DST driver".into()))
    }
    fn to_js<'a>(&self, _: &'a dyn JsHost) -> std::result::Result<JsOwned<'a>, PropError> {
        Err(PropError("Rust-only Mobile DST driver".into()))
    }
}

#[derive(Clone, PartialEq, Props)]
struct MobileAppProps {
    #[prop(default)]
    initial_snapshot: Prop<Value>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    seed: Prop<u64>,
    driver: Prop<MobileDriver>,
}

#[component]
fn MobileSimApp(props: MobileAppProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let driver = props.driver.get_untracked();
    let world_now_ms = driver.world_now_ms.clone();
    let ui = Ui::with_clock(move || world_now_ms.load(Ordering::SeqCst));
    let state = MobileState::new();
    let backend = driver
        .backend
        .clone()
        .expect("MobileDriver backend initialized");
    let backend_arc: Arc<dyn UiBackend> = backend.clone();
    ui.set_backend(backend_arc);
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
    if let Some(rx) = ui.subscribe_backend() {
        *driver.backend_rx.lock().unwrap() = Some(rx);
    }

    let initial: Snapshot =
        serde_json::from_value(props.initial_snapshot.get_untracked()).expect("initial snapshot");
    let first_proj = initial
        .projects
        .first()
        .map(|p| p.id.clone())
        .unwrap_or_default();
    let hosts = backend.host_summaries();

    batch(move || {
        ui.onboarded.set(true);
        ui.window_size.set((393.0, 852.0));
        ui.narrow.set(true);
        ui.runtime_clock.set(now_ms);
        ui.utility_clock.set(now_ms / 1000);
        ui.project.set(first_proj);
        ui.hosts.set(hosts);
        ui.chats
            .acp_runtimes
            .set(AcpRuntimesState::fallback_preview());
        ui.snapshot.set(initial);
        ui.snapshot_ready.set(true);
        state.select_tab(MobileTab::Chats);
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
                        .expect("queued Mobile UI action");
                    action(ui, state);
                }),
        )
        .child(mobile::screen(ui, state))
}

struct MobileSimSession {
    core: Core<ApproxTextEngine>,
    mounted: MountedTree,
    clock: Clock,
    runtime: tokio::runtime::Runtime,
    driver: MobileDriver,
    in_flight: Vec<InFlightRpc>,
    rpc_log: Vec<RecordedRpc>,
    completed_rpcs: Vec<&'static str>,
    chat_deltas_delivered: usize,
    text_input_seq: u32,
}

impl MobileSimSession {
    fn new(world: &SimWorld, seed: u64) -> Result<Self> {
        let now_ms = world.now_ms();
        let initial = world.client_merged_snapshot()?;
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
        let _time = clock.enter();
        let _rt = runtime.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(393.), px(852.)));
        core.set_components(nsh_base::registry());
        core.set_tree_order_tracking(true);
        let backend = Arc::new(SimUiBackend::new(world.client()));
        let driver = MobileDriver {
            backend: Some(backend),
            next: Arc::new(Mutex::new(None)),
            requests: Arc::new(Mutex::new(VecDeque::new())),
            backend_rx: Arc::new(Mutex::new(None)),
            world_now_ms: Arc::new(AtomicU64::new(now_ms)),
        };
        let capture = driver.clone();
        let initial_val = serde_json::to_value(initial)?;
        core.mount_root(&Root::new::<MobileSimApp>(move || MobileAppProps {
            initial_snapshot: initial_val.clone().into(),
            now_ms: now_ms.into(),
            seed: seed.into(),
            driver: capture.clone().into(),
        }));
        let mut mounted = MountedTree::default();
        mounted.pump(&mut core, &clock)?;
        drop(_rt);
        Ok(Self {
            core,
            mounted,
            clock,
            runtime,
            driver,
            in_flight: Vec::new(),
            rpc_log: Vec::new(),
            completed_rpcs: Vec::new(),
            chat_deltas_delivered: 0,
            text_input_seq: 0,
        })
    }

    fn pump(&mut self) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted.pump(&mut self.core, &self.clock)
    }

    fn pump_at_now(&mut self) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted.pump_at_now(&mut self.core, &self.clock)
    }

    fn event(&mut self, node: NodeId, kind: EventKind, payload: &EventPayload) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        ensure!(
            self.core.component_event(node, kind, payload),
            "{kind:?} handler missing on {node:?}"
        );
        self.mounted.pump(&mut self.core, &self.clock)
    }

    fn event_at_now(
        &mut self,
        node: NodeId,
        kind: EventKind,
        payload: &EventPayload,
    ) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        ensure!(
            self.core.component_event(node, kind, payload),
            "{kind:?} handler missing on {node:?}"
        );
        self.mounted.pump_at_now(&mut self.core, &self.clock)
    }

    fn press(&mut self, label: &str) -> Result<()> {
        let node = self
            .mounted
            .node(label)
            .with_context(|| format!("missing mobile control {label:?}"))?;
        self.event(node, EventKind::Press, &EventPayload::None)
    }

    fn type_composer(&mut self, text: &str) -> Result<()> {
        let input = self
            .mounted
            .input_by_placeholder("Message #Task")
            .or_else(|| self.mounted.input_by_placeholder("Reply as @"))
            .context("missing mounted Mobile chat composer input")?;
        self.text_input_seq = self.text_input_seq.wrapping_add(1);
        self.mounted.input_values.insert(input, text.to_owned());
        self.event(
            input,
            EventKind::ChangeText,
            &EventPayload::Text {
                text: text.to_owned(),
                count: self.text_input_seq,
            },
        )
    }

    fn act(&mut self, action: impl FnOnce(Ui, MobileState) + Send + 'static) -> Result<()> {
        self.driver.next.lock().unwrap().replace(Box::new(action));
        self.press(ACT_CONTROL)
    }

    fn act_at_now(&mut self, action: impl FnOnce(Ui, MobileState) + Send + 'static) -> Result<()> {
        self.driver.next.lock().unwrap().replace(Box::new(action));
        let node = self
            .mounted
            .node(ACT_CONTROL)
            .context("missing mobile ACT_CONTROL")?;
        self.event_at_now(node, EventKind::Press, &EventPayload::None)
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
            .context("Mobile UI observation missing")
    }

    fn read_at_now<T: Send + 'static>(
        &mut self,
        read: impl FnOnce(Ui, MobileState) -> T + Send + 'static,
    ) -> Result<T> {
        let result = Arc::new(Mutex::new(None));
        let out = result.clone();
        self.act_at_now(move |ui, st| {
            out.lock().unwrap().replace(read(ui, st));
        })?;
        result
            .lock()
            .unwrap()
            .take()
            .context("Mobile UI observation missing")
    }

    fn clear_rpc_log(&mut self) {
        self.rpc_log.clear();
    }

    fn rpc_count(&self, method: &str) -> usize {
        self.rpc_log.iter().filter(|r| r.method == method).count()
    }

    fn completed_rpc_count(&self, method: &str) -> usize {
        self.completed_rpcs.iter().filter(|m| **m == method).count()
    }

    fn flush_queued_rpcs_to_world(&mut self, world: &mut SimWorld) -> Result<usize> {
        let queued: Vec<RpcRequest> = self.driver.requests.lock().unwrap().drain(..).collect();
        let count = queued.len();
        let now_ms = world.now_ms();
        for req in queued {
            self.rpc_log.push(RecordedRpc {
                method: req.method,
                params: req.params.clone(),
            });
            let active = (!req.project.is_empty()).then_some(req.project.as_str());
            let projected = canban_ui::with_ui_projection(req.method, req.params);
            let handle = world.client_spawn(req.method, projected, active)?;
            self.in_flight.push(InFlightRpc {
                method: req.method,
                started_at_ms: now_ms,
                handle,
                response: req.response,
            });
        }
        Ok(count)
    }

    fn drain_backend_events(&mut self, include_host_events: bool) -> Result<usize> {
        let mut drained = Vec::new();
        {
            let mut guard = self.driver.backend_rx.lock().unwrap();
            if let Some(rx) = guard.as_mut() {
                while let Ok(ev) = rx.try_recv() {
                    if matches!(ev, BackendEvent::ChatDelta { .. }) {
                        self.chat_deltas_delivered += 1;
                        drained.push(ev);
                    } else if include_host_events {
                        drained.push(ev);
                    }
                }
            }
        }
        let count = drained.len();
        if !drained.is_empty() {
            self.act(move |ui, _| {
                canban_ui::handle_backend_events(ui, drained);
            })?;
            if include_host_events {
                self.wait_refresh_settled()?;
            }
        }
        Ok(count)
    }

    fn wait_refresh_settled(&mut self) -> Result<()> {
        let backend = self
            .driver
            .backend
            .clone()
            .context("Mobile backend missing")?;
        let mut seen = backend.blocking_epoch();
        for _ in 0..500 {
            self.pump_at_now()?;
            if !self.read_at_now(|ui, _| ui.refreshing.get_untracked())? {
                return Ok(());
            }
            backend.wait_blocking_tick(&mut seen, Duration::from_millis(10));
        }
        bail!("Mobile UI refresh task did not settle deterministically within 5s")
    }

    fn sync_clock_to(&self, target_ms: u64) {
        self.driver.world_now_ms.store(target_ms, Ordering::SeqCst);
        let cur = self.clock.unix_ms() as u64;
        if target_ms > cur {
            self.clock
                .advance_to(self.clock.now() + Duration::from_millis(target_ms - cur));
        }
    }

    fn step_world(&mut self, world: &mut SimWorld, include_host_events: bool) -> Result<()> {
        self.flush_queued_rpcs_to_world(world)?;
        world.step_once()?;
        self.sync_clock_to(world.now_ms());

        let mut completed = Vec::new();
        let mut remaining = Vec::new();
        for mut item in self.in_flight.drain(..) {
            if let Some(res) = item.handle.try_recv() {
                self.completed_rpcs.push(item.method);
                completed.push((item.response, res));
            } else {
                remaining.push(item);
            }
        }
        self.in_flight = remaining;
        for (tx, res) in completed {
            let _ = tx.send(res);
        }
        self.pump()?;
        self.drain_backend_events(include_host_events)?;
        self.flush_queued_rpcs_to_world(world)?;
        Ok(())
    }

    fn pump_until<F>(
        &mut self,
        world: &mut SimWorld,
        timeout_ms: u64,
        include_host_events: bool,
        mut pred: F,
    ) -> Result<()>
    where
        F: FnMut(&mut Self, &SimWorld) -> Result<bool>,
    {
        let start = world.now_ms();
        loop {
            if pred(self, world)? {
                return Ok(());
            }
            if world.now_ms().saturating_sub(start) >= timeout_ms {
                bail!("MobileSimSession::pump_until timed out after {timeout_ms}ms virtual time");
            }
            self.step_world(world, include_host_events)?;
        }
    }

    fn sync_world_snapshot(&mut self, world: &SimWorld) -> Result<()> {
        let snap = world.client_merged_snapshot()?;
        let hosts = world.client_host_summaries();
        let now_ms = world.now_ms();
        self.sync_clock_to(now_ms);
        self.act(move |ui, _| {
            ui.hosts.set(hosts);
            ui.runtime_clock.set(now_ms);
            ui.utility_clock.set(now_ms / 1000);
            ui.accept_snapshot(snap);
        })
    }
}

fn msg_text(msg: &ChatMessage) -> String {
    msg.parts
        .iter()
        .filter_map(|p| match p {
            canban_types::ChatContentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn wait_reconnect_recorded(
    backend: &SimUiBackend,
    pump_and_toast: &mut impl FnMut() -> Result<String>,
) -> Result<Vec<Option<String>>> {
    let mut recorded = Vec::new();
    let mut seen = backend.blocking_epoch();
    for _ in 0..500 {
        recorded.extend(backend.take_reconnect_calls());
        let toast = pump_and_toast()?;
        if !recorded.is_empty() && toast.contains("Reconnecting") {
            return Ok(recorded);
        }
        backend.wait_blocking_tick(&mut seen, Duration::from_millis(10));
    }
    bail!("reconnect_host task did not settle deterministically within 5s (recorded={recorded:?})")
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "multihost_ui_interaction");
    cfg.remote_hosts = vec!["devpc".into()];
    cfg.min_latency_ms = 2;
    cfg.max_latency_ms = 10;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // Register simulated ACP binaries on both hosts so host-scoped `acp.runtimes.list`
        // (triggered when selecting remote `devpc` threads) reports installed runtimes matching
        // the attached `SimAcpTransport`.
        for host_name in ["local-server", "devpc"] {
            if let Some(exec) = world.exec_runner(host_name) {
                exec.register_executable("agy", "/sim/bin/agy");
            }
        }

        world.heal_and_quiesce(15_000)?;

        // Create local + remote projects and a remote card (for `thread:card:<id>` offline test).
        let local_dir = world.project_dir("ui-int-local")?;
        let local_proj = world.client_call(
            "project.create",
            json!({
                "host_id": "local",
                "name": "LocalDesk",
                "directory": local_dir,
            }),
            None,
        )?["id"]
            .as_str()
            .context("local project.create missing id")?
            .to_owned();

        let devpc_dir = world.project_dir("ui-int-devpc")?;
        let devpc_proj = world.client_call(
            "project.create",
            json!({
                "host_id": "devpc",
                "name": "DevPCRemote",
                "directory": devpc_dir,
            }),
            None,
        )?["id"]
            .as_str()
            .context("devpc project.create missing id")?
            .to_owned();

        let devpc_card_id = world.client_call(
            "card.create",
            json!({
                "host_id": "devpc",
                "project_id": devpc_proj,
                "title": "Remote Card For Offline Thread",
                "body": "Card body",
            }),
            Some(&devpc_proj),
        )?["id"]
            .as_str()
            .context("devpc card.create missing id")?
            .to_owned();

        // Create a non-colliding remote conversation on `devpc`.
        let remote_conv_tid = world.client_call(
            "chat.thread.create",
            json!({
                "host_id": "devpc",
                "project_id": devpc_proj,
                "title": "DevPC Direct Conversation",
            }),
            Some(&devpc_proj),
        )?["thread"]["id"]
            .as_str()
            .context("devpc chat.thread.create missing thread.id")?
            .to_owned();
        ensure!(
            remote_conv_tid.starts_with("thread:conv-"),
            "expected non-colliding thread:conv-* id, got {remote_conv_tid:?}"
        );

        world.heal_and_quiesce(15_000)?;

        // Set WAN RTT to 1500ms-3000ms (one-way 750ms..=1500ms).
        let wan_one_way_ms = 750 + (seed % 3) * 375;
        let wan_rtt_ms = wan_one_way_ms * 2;
        world.set_link_latency(
            PRIMARY_CLIENT,
            "devpc",
            Duration::from_millis(wan_one_way_ms),
        );

        // Mount real Desktop `frame::screen(ui)` wired directly to `SimWorld`'s `MultiHostClient`.
        let mut s = DesktopSimSession::new(world, seed ^ 0x207_D357)?;

        // Verify zero `OnceLock` global backend leakage: `canban_ui::backend::get()` stays None.
        ensure!(
            canban_ui::backend::get().is_none(),
            "DST must NEVER populate global OnceLock backend::BACKEND"
        );

        // =====================================================================
        // ISSUE 1: Zero-lag remote conversation + real `ChatDelta` + Stop/Queue
        // =====================================================================
        {
            let tid = remote_conv_tid.clone();
            s.act(move |ui| {
                chats_state::open_thread(ui, tid);
            })?;
        }
        // Pump initial `chat.messages.list` to initialize the thread cleanly.
        s.pump_until(world, 15_000, false, |sess, _| {
            let tid = remote_conv_tid.clone();
            sess.read(move |ui| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
            })
        })?;
        s.clear_rpc_log();

        // Enqueue a scripted multi-chunk ACP turn on `devpc`.
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "DeltaChunkOne-" }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "DeltaChunkTwo" }
                    }),
                ],
                cancel_race_yields: 24,
                ..SimAcpScriptedTurn::default()
            });
        }

        // Trigger `send_message(ui)` -> assert AT t=0ms (BEFORE advancing `world` / WAN RTT!).
        let t_send_start = world.now_ms();
        s.act(|ui| {
            ui.chats.draft.set("Hello remote devpc at t0".into());
            chats_state::send_message(ui);
        })?;
        ensure!(
            world.now_ms() == t_send_start,
            "Issue 1 t=0ms check must run before advancing SimWorld virtual clock"
        );
        let (streaming_t0, has_pending_turn, draft_cleared_t0) = {
            let tid = remote_conv_tid.clone();
            s.read(move |ui| {
                (
                    chats_state::is_selected_thread_streaming(ui),
                    ui.chats
                        .pending_turns
                        .with_untracked(|m| m.contains_key(&tid)),
                    ui.chats.draft.get_untracked().is_empty(),
                )
            })?
        };
        ensure!(
            streaming_t0 && has_pending_turn && draft_cleared_t0,
            "Issue 1 t=0ms failed: streaming={streaming_t0}, pending_turn={has_pending_turn}, draft_cleared={draft_cleared_t0}"
        );
        ensure!(
            s.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
            "Issue 1 t=0ms: mounted composer MUST show Stop button immediately before WAN RTT"
        );
        ensure!(
            s.mounted.node_prefix("Send (").is_none(),
            "Issue 1 t=0ms: mounted composer MUST NOT show disabled Send button while streaming"
        );

        // Type a rapid follow-up message while `chat.send` is STILL in flight -> Queue button must appear,
        // and pressing the mounted Queue button must enqueue with NO "already in progress" error!
        s.act(|ui| {
            ui.chats.draft.set("Rapid follow-up queued".into());
        })?;
        ensure!(
            s.mounted.node_prefix("Queue (").is_some(),
            "Issue 1 t=0ms: mounted composer MUST show Queue button when typing during in-flight turn"
        );
        s.press_prefix("Queue (")?;
        let (queued_len, queued_text, op_err_after_rapid) = {
            let tid = remote_conv_tid.clone();
            s.read(move |ui| {
                let items = ui
                    .chats
                    .queued_messages
                    .with_untracked(|q| q.get(&tid).cloned().unwrap_or_default());
                (
                    items.len(),
                    items.first().map(|i| i.text.clone()).unwrap_or_default(),
                    ui.operation_error.get_untracked(),
                )
            })?
        };
        ensure!(
            queued_len == 1 && queued_text == "Rapid follow-up queued",
            "Issue 1 t=0ms: rapid follow-up Enter must enqueue message, got len={queued_len} text={queued_text:?}"
        );
        ensure!(
            op_err_after_rapid.is_empty(),
            "Issue 1 t=0ms: rapid follow-up must NOT produce 'already in progress' error, got {op_err_after_rapid:?}"
        );
        ensure!(
            s.queued_rpc_count("chat.send") == 1,
            "Issue 1 t=0ms: expected exactly 1 pending chat.send RPC (rapid follow-up must queue locally)"
        );
        // Remove the queued follow-up so it doesn't auto-fire a second turn during our delta assertion.
        {
            let tid = remote_conv_tid.clone();
            s.act(move |ui| {
                chats_state::remove_queued_head(ui, tid);
            })?;
        }

        // Now step `SimWorld` delivering ONLY `BackendEvent::ChatDelta` (include_host_events = false,
        // so NO `app.state` / `refresh(ui)` runs!) and verify assistant delta text renders in mounted UI!
        let deltas_before = s.chat_deltas_delivered;
        s.pump_until(world, 20_000, false, |sess, _| {
            let tid = remote_conv_tid.clone();
            let has_delta_text = sess.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid).is_some_and(|st| {
                        st.messages.iter().any(|msg| {
                            let body = msg_text(msg);
                            body.contains("DeltaChunkOne-") && body.contains("DeltaChunkTwo")
                        })
                    })
                })
            })?;
            Ok(has_delta_text && sess.mounted.text("DeltaChunkOne-"))
        })?;
        ensure!(
            s.chat_deltas_delivered > deltas_before,
            "Issue 1: expected real BackendEvent::ChatDelta deliveries from devpc without app.state refresh"
        );
        // Strictly enforce 1-RTT (< 1.5 * RTT) for UI-driven remote `chat.send` receipt!
        let ui_send_elapsed = s
            .last_completed_rpc_elapsed("chat.send")
            .context("Issue 1: expected completed UI-driven chat.send RPC")?;
        let max_ui_send_ms = wan_rtt_ms * 3 / 2;
        ensure!(
            ui_send_elapsed >= wan_rtt_ms.saturating_sub(50) && ui_send_elapsed < max_ui_send_ms,
            "Issue 1: UI-driven remote chat.send receipt took {ui_send_elapsed}ms (expected 1 RTT in {}..{max_ui_send_ms}ms)",
            wan_rtt_ms.saturating_sub(50)
        );

        // Colliding remote thread (`thread:bot:main` -> `host::devpc::thread:bot:main`):
        // verify `resolve_chat_delta_thread_key` + real `PushFrame::ChatDelta` updates the qualified
        // remote thread cleanly without polluting local `thread:bot:main`.
        let devpc_main_tid = canban_types::qualify_host_id("devpc", canban_types::MAIN_THREAD_ID);
        s.sync_world_snapshot(world)?;
        {
            let tid = devpc_main_tid.clone();
            let resolved_key = s.read(move |ui| {
                let snap = ui.snapshot.get_untracked();
                let threads = ui.chats.threads.get_untracked();
                chats_state::resolve_chat_delta_thread_key(
                    &snap,
                    &threads,
                    &tid,
                    "devpc",
                    canban_types::MAIN_THREAD_ID,
                )
            })?;
            ensure!(
                resolved_key == devpc_main_tid,
                "Issue 1: colliding remote main thread must resolve to {devpc_main_tid:?}, got {resolved_key:?}"
            );
        }
        {
            let tid = devpc_main_tid.clone();
            s.act(move |ui| {
                chats_state::open_thread(ui, tid);
            })?;
        }
        s.pump_until(world, 15_000, false, |sess, _| {
            let tid = devpc_main_tid.clone();
            sess.read(move |ui| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
            })
        })?;
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "CollidingMainDeltaOK" }
                })],
                ..SimAcpScriptedTurn::default()
            });
        }
        s.act(|ui| {
            ui.chats.draft.set("Ping colliding devpc main".into());
            chats_state::send_message(ui);
        })?;
        s.pump_until(world, 20_000, false, |sess, _| {
            let tid = devpc_main_tid.clone();
            let arrived = sess.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid).is_some_and(|st| {
                        st.messages
                            .iter()
                            .any(|msg| msg_text(msg).contains("CollidingMainDeltaOK"))
                    })
                })
            })?;
            Ok(arrived && sess.mounted.text("CollidingMainDeltaOK"))
        })?;
        let local_main_polluted = s.read(|ui| {
            ui.chats.threads.with_untracked(|m| {
                m.get(canban_types::MAIN_THREAD_ID).is_some_and(|st| {
                    st.messages
                        .iter()
                        .any(|msg| msg_text(msg).contains("CollidingMainDeltaOK"))
                })
            })
        })?;
        ensure!(
            !local_main_polluted,
            "Issue 1: devpc ChatDelta leaked into local thread:bot:main!"
        );
        world.hit("multihost_ui.issue1_zero_lag_remote_chat_and_deltas");

        // =====================================================================
        // ISSUE 2: Composer Up/Down input history (real send + mounted key events)
        // =====================================================================
        {
            // BEFORE resetting `input_history`, strictly assert Issue 1's REAL `send_message`
            // prompts were recorded automatically (kills Sabotage 2B!).
            let real_sent_history = s.read(|ui| {
                ui.chats
                    .input_history
                    .with(|h| h.entries().iter().cloned().collect::<Vec<_>>())
            })?;
            ensure!(
                real_sent_history
                    .iter()
                    .any(|entry| entry == "Hello remote devpc at t0")
                    && real_sent_history
                        .iter()
                        .any(|entry| entry == "Ping colliding devpc main"),
                "Issue 2 (Sabotage 2B guard): real send_message prompts from Issue 1 MUST be recorded in ui.chats.input_history, got {real_sent_history:?}"
            );

            let multi_entry = "History multi A\nHistory multi B\nHistory multi C";
            let tid = remote_conv_tid.clone();
            s.act(move |ui| {
                chats_state::open_thread(ui, tid);
                ui.chats
                    .input_history
                    .with(|h| *h = chats_state::InputHistory::new());
                chats_state::push_input_history(ui, "History prompt 1");
                chats_state::push_input_history(ui, multi_entry);
                // Consecutive duplicate must be deduplicated.
                chats_state::push_input_history(ui, multi_entry);
                chats_state::push_input_history(ui, "History prompt 3");
                ui.chats.draft.set("My WIP draft text".into());
            })?;

            let hist_entries = s.read(|ui| {
                ui.chats
                    .input_history
                    .with(|h| h.entries().iter().cloned().collect::<Vec<_>>())
            })?;
            ensure!(
                hist_entries
                    == vec![
                        "History prompt 1".to_owned(),
                        multi_entry.to_owned(),
                        "History prompt 3".to_owned(),
                    ],
                "Issue 2: consecutive duplicates must be deduplicated, got {hist_entries:?}"
            );

            // Focus the REAL mounted Desktop composer and drive keyboard `"up"` / `"down"` events!
            s.focus_composer()?;

            // 1. First Up recalls newest single-line entry (`"History prompt 3"`).
            s.dispatch_key("up")?;
            let (draft_u1, browsing_u1) = s.read(|ui| {
                (
                    ui.chats.draft.get_untracked(),
                    chats_state::is_browsing_input_history(ui),
                )
            })?;
            ensure!(
                draft_u1 == "History prompt 3" && browsing_u1,
                "Issue 2 mounted Up #1 mismatch: draft={draft_u1:?} browsing={browsing_u1}"
            );

            // 2. Second Up recalls multi-line entry (caret placed at end of line 0).
            s.dispatch_key("up")?;
            let draft_u2 = s.read(|ui| ui.chats.draft.get_untracked())?;
            ensure!(
                draft_u2 == multi_entry,
                "Issue 2 mounted Up #2 must recall multi-line entry, got {draft_u2:?}"
            );

            // 3. Down inside multi-line entry (line 0 -> line 1 -> line 2) moves caret without leaving entry.
            s.dispatch_key("down")?;
            ensure!(
                s.read(|ui| ui.chats.draft.get_untracked())? == multi_entry,
                "Issue 2: Down from line 0 of multi-line entry must move caret to line 1, not leave entry"
            );
            s.dispatch_key("down")?;
            ensure!(
                s.read(|ui| ui.chats.draft.get_untracked())? == multi_entry,
                "Issue 2: Down from line 1 of multi-line entry must move caret to line 2, not leave entry"
            );

            // 4. Up from line 2 (and line 1) inside multi-line entry MUST move caret UP inside
            //    the entry instead of jumping to `"History prompt 1"` (directly tests #13 #7 fix!).
            s.dispatch_key("up")?;
            let draft_after_up_l2 = s.read(|ui| ui.chats.draft.get_untracked())?;
            ensure!(
                draft_after_up_l2 == multi_entry,
                "Issue 2 (#13 #7): Up on line 2 of multi-line entry must move caret to line 1 instead of recalling older entry, got {draft_after_up_l2:?}"
            );
            s.dispatch_key("up")?;
            let draft_after_up_l1 = s.read(|ui| ui.chats.draft.get_untracked())?;
            ensure!(
                draft_after_up_l1 == multi_entry,
                "Issue 2 (#13 #7): Up on line 1 of multi-line entry must move caret to line 0 instead of recalling older entry, got {draft_after_up_l1:?}"
            );

            // 5. Up NOW (from line 0) recalls `"History prompt 1"`; another Up stays at oldest boundary.
            s.dispatch_key("up")?;
            ensure!(
                s.read(|ui| ui.chats.draft.get_untracked())? == "History prompt 1",
                "Issue 2: Up on line 0 of multi-line entry must recall oldest entry"
            );
            s.dispatch_key("up")?;
            ensure!(
                s.read(|ui| ui.chats.draft.get_untracked())? == "History prompt 1",
                "Issue 2: Up at oldest boundary must stay at oldest entry"
            );

            // 6. Walk Down across entries back to stashed WIP draft and exit browsing.
            s.dispatch_key("down")?;
            let draft_d1 = s.read(|ui| ui.chats.draft.get_untracked())?;
            ensure!(
                draft_d1 == multi_entry,
                "Issue 2 mounted Down #1 must recall multi-line entry (caret at end), got {draft_d1:?}"
            );
            s.dispatch_key("down")?;
            let draft_d2 = s.read(|ui| ui.chats.draft.get_untracked())?;
            ensure!(
                draft_d2 == "History prompt 3",
                "Issue 2 mounted Down #2 from last line of multi-line entry must recall prompt 3, got {draft_d2:?}"
            );
            s.dispatch_key("down")?;
            let (draft_restored, still_browsing) = s.read(|ui| {
                (
                    ui.chats.draft.get_untracked(),
                    chats_state::is_browsing_input_history(ui),
                )
            })?;
            ensure!(
                draft_restored == "My WIP draft text" && !still_browsing,
                "Issue 2: mounted Down restore mismatch: draft={draft_restored:?} browsing={still_browsing}"
            );

            // 7. Manual draft edit resets history cursor via `on_draft_changed`.
            s.dispatch_key("up")?;
            ensure!(
                s.read(chats_state::is_browsing_input_history)?,
                "Issue 2: expected browsing=true after Up recall"
            );
            s.act(|ui| {
                ui.chats.draft.set("History prompt 3 edited".into());
            })?;
            ensure!(
                !s.read(chats_state::is_browsing_input_history)?,
                "Issue 2: manual draft edit must reset history cursor via on_draft_changed"
            );

            // 8. Switching threads while browsing history preserves `stashed_draft` (#13 #8 fix!).
            s.act(|ui| {
                ui.chats.draft.set("Live unsent WIP on conv".into());
            })?;
            s.focus_composer()?;
            s.dispatch_key("up")?;
            let (recalled_before_switch, browsing_before_switch) = s.read(|ui| {
                (
                    ui.chats.draft.get_untracked(),
                    chats_state::is_browsing_input_history(ui),
                )
            })?;
            ensure!(
                recalled_before_switch == "History prompt 3" && browsing_before_switch,
                "Issue 2 (#13 #8): expected browsing recalled entry before thread switch"
            );
            {
                let other_tid = devpc_main_tid.clone();
                s.act(move |ui| chats_state::open_thread(ui, other_tid))?;
            }
            {
                let orig_tid = remote_conv_tid.clone();
                s.act(move |ui| chats_state::open_thread(ui, orig_tid))?;
            }
            let (draft_after_switch, browsing_after_switch) = s.read(|ui| {
                (
                    ui.chats.draft.get_untracked(),
                    chats_state::is_browsing_input_history(ui),
                )
            })?;
            ensure!(
                draft_after_switch == "Live unsent WIP on conv" && !browsing_after_switch,
                "Issue 2 (#13 #8): thread switch while browsing history must preserve stashed_draft, got draft={draft_after_switch:?} browsing={browsing_after_switch}"
            );

            // 9. Empty draft with queued message: mounted Up pulls queued head without breaking history!
            s.act(|ui| {
                ui.chats.draft.set("Queued head text".into());
                chats_state::enqueue_current(ui);
            })?;
            s.focus_composer()?;
            s.dispatch_key("up")?;
            let (queue_empty_after_pop, draft_after_pop) = {
                let tid = remote_conv_tid.clone();
                s.read(move |ui| {
                    (
                        ui.chats
                            .queued_messages
                            .with_untracked(|q| q.get(&tid).is_none_or(Vec::is_empty)),
                        ui.chats.draft.get_untracked(),
                    )
                })?
            };
            ensure!(
                queue_empty_after_pop && draft_after_pop == "Queued head text",
                "Issue 2: mounted Up on empty composer with queue must pop queued head: empty={queue_empty_after_pop} draft={draft_after_pop:?}"
            );
            // History still recalls after clearing draft!
            s.act(|ui| ui.chats.draft.set(String::new()))?;
            s.focus_composer()?;
            s.dispatch_key("up")?;
            let recalled_after_queue = s.read(|ui| ui.chats.draft.get_untracked())?;
            ensure!(
                recalled_after_queue == "Queued head text",
                "Issue 2: InputHistory broken after queued-head pop: got {recalled_after_queue:?}"
            );
            s.act(|ui| {
                chats_state::reset_input_history_cursor(ui);
                ui.chats.draft.set(String::new());
            })?;
        }
        world.hit("multihost_ui.issue2_composer_input_history");

        // =====================================================================
        // ISSUE 3: Offline remote local-intent queuing + reconnect auto-execution
        // =====================================================================
        // Use fast link while starting the live turn, then partition mid-turn.
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.heal_and_quiesce(15_000)?;
        s.sync_world_snapshot(world)?;

        // Enqueue a turn with a permission request so it stays LIVE and STREAMING on `devpc`
        // indefinitely until cancelled (zero race with early turn completion!).
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Live streaming before partition..." }
                })],
                permission_request: Some(SimAcpPermissionSpec::default()),
                ..SimAcpScriptedTurn::default()
            });
        }
        s.act(|ui| {
            ui.chats.draft.set("Start live turn to stop offline".into());
            chats_state::send_message(ui);
        })?;
        // Wait until `devpc` server has an open streaming turn & permission action AND UI sees streaming.
        s.pump_until(world, 15_000, false, |sess, w| {
            let tid = remote_conv_tid.clone();
            let ui_streaming = sess.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid).is_some_and(|st| {
                        st.messages
                            .iter()
                            .any(|msg| msg.status == ChatMessageStatus::Streaming)
                    })
                })
            })?;
            let srv_streaming = w
                .server("devpc")
                .and_then(|srv| srv.snapshot().ok())
                .is_some_and(|snap| {
                    snap.acp_sessions
                        .iter()
                        .any(|sess| sess.thread_id == remote_conv_tid && sess.state.is_active())
                });
            Ok(ui_streaming && srv_streaming)
        })?;

        // Partition `devpc` mid-turn and drop the live client connection cleanly (leaving the
        // server's live streaming turn running on `devpc`!).
        world.partition(PRIMARY_CLIENT, "devpc");
        world.client_reconnect(Some("devpc"))?;
        world.wait_until(10_000, |w| {
            Ok(w.client_host_summaries()
                .into_iter()
                .any(|h| h.id == "devpc" && !h.is_connected()))
        })?;
        s.sync_world_snapshot(world)?;

        // 3a. Press the REAL mounted Stop button while `devpc` is partitioned!
        s.act(|ui| {
            ui.toast.set(String::new());
            ui.operation_error.set(String::new());
        })?;
        ensure!(
            s.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
            "Issue 3a: mounted Stop button must be visible before pressing offline Stop"
        );
        s.press(composer_ui::STOP_TOOLTIP)?;
        s.pump_until(world, 5_000, false, |sess, _| {
            let tid = remote_conv_tid.clone();
            sess.read(move |ui| {
                ui.chats
                    .queued_stop_threads
                    .with_untracked(|q| q.contains(&tid))
            })
        })?;
        let (toast_after_stop, op_err_after_stop) =
            s.read(|ui| (ui.toast.get_untracked(), ui.operation_error.get_untracked()))?;
        ensure!(
            !toast_after_stop.contains("Stop failed"),
            "Issue 3: offline Stop MUST NOT show 'Stop failed' toast, got {toast_after_stop:?}"
        );
        ensure!(
            op_err_after_stop.is_empty(),
            "Issue 3: offline Stop MUST NOT set operation_error, got {op_err_after_stop:?}"
        );
        ensure!(
            s.mounted.text("Stop queued"),
            "Issue 3: mounted composer MUST render 'Stop queued' immediately when offline Stop is queued"
        );
        ensure!(
            world
                .client_sync_items()
                .iter()
                .any(|item| item.host_id == "devpc" && item.kind == "Stop Chat Turn"),
            "Issue 3: MultiHostClient outbox must contain ChatCancel ('Stop Chat Turn') for devpc: {:?}",
            world.client_sync_items()
        );

        // 3b. Offline `chat.send`: user bubble MUST stay visible with "Queued" state (does NOT vanish!).
        s.act(|ui| {
            ui.chats.draft.set("Offline queued user prompt".into());
            chats_state::send_message(ui);
        })?;
        s.pump_until(world, 5_000, false, |sess, w| {
            let has_outbox = w
                .client_sync_items()
                .iter()
                .any(|item| item.host_id == "devpc" && item.kind == "Send Chat Message");
            let tid = remote_conv_tid.clone();
            let marked_queued = sess.read(move |ui| {
                ui.chats
                    .offline_queued_messages
                    .with_untracked(|m| m.get(&tid).is_some_and(|set| !set.is_empty()))
            })?;
            Ok(has_outbox && marked_queued)
        })?;
        ensure!(
            s.mounted.text("Offline queued user prompt") && s.mounted.text("Queued"),
            "Issue 3: offline chat.send bubble MUST remain visible with 'Queued' badge in mounted UI"
        );

        // 3c. Offline `chat.steer`
        {
            let tid = remote_conv_tid.clone();
            s.act(move |ui| {
                chats_state::send_payload(
                    ui,
                    tid,
                    "Offline queued steer prompt".into(),
                    Vec::new(),
                    "chat.steer",
                    false,
                );
            })?;
        }
        s.pump_until(world, 5_000, false, |_, w| {
            Ok(w.client_sync_items()
                .iter()
                .any(|item| item.host_id == "devpc" && item.kind == "Steer Chat Turn"))
        })?;

        // 3d. Offline `chat.mark_read` with `"sequence"` + outbox coalescing (seq 1 -> seq 2 -> seq 1 keeps max=2).
        let mark_read_offline_1 = world.client_call(
            "chat.mark_read",
            json!({
                "host_id": "devpc",
                "thread_id": remote_conv_tid,
                "sequence": 1,
            }),
            Some(&local_proj),
        )?;
        ensure!(
            mark_read_offline_1["offline_queued"] == true
                && mark_read_offline_1["read_cursor"]["last_read_sequence"].as_u64() == Some(1),
            "Issue 3d: offline chat.mark_read(sequence=1) must return offline_queued=true with seq=1: {mark_read_offline_1}"
        );
        let mark_read_offline_2 = world.client_call(
            "chat.mark_read",
            json!({
                "host_id": "devpc",
                "thread_id": remote_conv_tid,
                "sequence": 2,
            }),
            Some(&local_proj),
        )?;
        ensure!(
            mark_read_offline_2["offline_queued"] == true
                && mark_read_offline_2["mutation_id"] == mark_read_offline_1["mutation_id"]
                && mark_read_offline_2["read_cursor"]["last_read_sequence"].as_u64() == Some(2),
            "Issue 3d: second offline chat.mark_read(sequence=2) must coalesce into same op with sequence=2: first={mark_read_offline_1} second={mark_read_offline_2}"
        );
        let mark_read_offline_stale = world.client_call(
            "chat.mark_read",
            json!({
                "host_id": "devpc",
                "thread_id": remote_conv_tid,
                "sequence": 1,
            }),
            Some(&local_proj),
        )?;
        ensure!(
            mark_read_offline_stale["offline_queued"] == true
                && mark_read_offline_stale["mutation_id"] == mark_read_offline_1["mutation_id"]
                && mark_read_offline_stale["read_cursor"]["last_read_sequence"].as_u64() == Some(2),
            "Issue 3d: out-of-order lower chat.mark_read(sequence=1) must preserve coalesced max sequence=2: {mark_read_offline_stale}"
        );
        let mark_read_outbox_count = world
            .client_sync_items()
            .iter()
            .filter(|item| {
                item.host_id == "devpc"
                    && item.kind == "Mark Conversation Read"
                    && item.card_id == remote_conv_tid
            })
            .count();
        ensure!(
            mark_read_outbox_count == 1,
            "Issue 3d: outbox must coalesce offline chat.mark_read calls into exactly 1 op for devpc, got {mark_read_outbox_count}: {:?}",
            world.client_sync_items()
        );

        // 3e. Offline `chat.thread.create` -> immediate offline `chat.send` -> `chat.messages.list` chain!
        {
            let pid = devpc_proj.clone();
            s.act(move |ui| {
                ui.operation_error.set(String::new());
                chats_state::create_conversation(ui, pid);
            })?;
        }
        s.pump_until(world, 5_000, false, |sess, w| {
            let has_outbox = w
                .client_sync_items()
                .iter()
                .any(|item| item.host_id == "devpc" && item.kind == "Create Conversation");
            let pid = devpc_proj.clone();
            let done_creating = sess.read(move |ui| !ui.is_creating_conversation(&pid))?;
            Ok(has_outbox && done_creating)
        })?;
        let (offline_created_tid, op_err_after_create) = s.read(|ui| {
            (
                ui.chats.selected_thread.get_untracked(),
                ui.operation_error.get_untracked(),
            )
        })?;
        ensure!(
            op_err_after_create.is_empty() && offline_created_tid != remote_conv_tid,
            "Issue 3e: offline create_conversation must succeed locally without rejection (tid={offline_created_tid:?}, err={op_err_after_create:?})"
        );
        // Immediately send a message into the offline-created thread while STILL partitioned!
        let chained_send_res = world.client_call(
            "chat.send",
            json!({
                "host_id": "devpc",
                "thread_id": offline_created_tid,
                "text": "Offline chained msg into new thread",
                "client_request_key": format!("offline-chain-send-{seed}"),
                "trigger_turn": false,
            }),
            Some(&devpc_proj),
        )?;
        ensure!(
            chained_send_res["offline_queued"] == true
                && chained_send_res["message"]["id"].is_string(),
            "Issue 3e: offline chat.send into offline-created thread must queue cleanly: {chained_send_res}"
        );
        // `chat.messages.list` on the offline-created thread must surface the synthetic pending message!
        let chained_offline_list = world.client_call(
            "chat.messages.list",
            json!({
                "host_id": "devpc",
                "thread_id": offline_created_tid,
                "limit": 50,
            }),
            Some(&devpc_proj),
        )?;
        let chained_offline_msgs: Vec<ChatMessage> =
            serde_json::from_value(chained_offline_list["messages"].clone())?;
        ensure!(
            chained_offline_msgs
                .iter()
                .any(|m| msg_text(m).contains("Offline chained msg into new thread")),
            "Issue 3e: chat.messages.list on offline-created thread must show synthetic queued message, got {chained_offline_msgs:?}"
        );

        // 3f. Remote `thread:card:<id>` action WITHOUT explicit `host_id` and mismatched active_project_id!
        let card_thread_id = format!("thread:card:{devpc_card_id}");
        let card_offline_res = world.client_call(
            "chat.send",
            json!({
                "thread_id": card_thread_id,
                "text": "Offline card thread routed by card_id",
                "client_request_key": format!("card-offline-send-{seed}"),
                "trigger_turn": false,
            }),
            Some(&local_proj),
        )?;
        ensure!(
            card_offline_res["offline_queued"] == true
                && card_offline_res["host_id"].as_str() == Some("devpc"),
            "Issue 3: thread:card:<id> without explicit host_id must route to devpc outbox: {card_offline_res}"
        );

        // Heal `devpc` partition and verify automatic per-thread FIFO flush!
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Replayed offline prompt reply" }
                })],
                ..SimAcpScriptedTurn::default()
            });
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Replayed offline steer reply" }
                })],
                ..SimAcpScriptedTurn::default()
            });
        }
        world.repair(PRIMARY_CLIENT, "devpc");
        world.heal_and_quiesce(30_000)?;

        ensure!(
            world.client_sync_items().is_empty(),
            "Issue 3: outbox must flush completely after reconnect, remaining: {:?}",
            world.client_sync_items()
        );
        // Verify FIFO persistence on `devpc` server!
        let devpc_msgs_val = world.server_call(
            "devpc",
            "chat.messages.list",
            json!({ "thread_id": remote_conv_tid, "limit": 100 }),
        )?;
        let devpc_msgs: Vec<ChatMessage> =
            serde_json::from_value(devpc_msgs_val["messages"].clone())?;
        let pos_offline_send = devpc_msgs
            .iter()
            .find(|m| msg_text(m).contains("Offline queued user prompt"))
            .map(|m| m.sequence)
            .context(
                "Issue 3: 'Offline queued user prompt' not persisted on devpc after reconnect",
            )?;
        let pos_offline_steer = devpc_msgs
            .iter()
            .find(|m| msg_text(m).contains("Offline queued steer prompt"))
            .map(|m| m.sequence)
            .context(
                "Issue 3: 'Offline queued steer prompt' not persisted on devpc after reconnect",
            )?;
        ensure!(
            pos_offline_send < pos_offline_steer,
            "Issue 3: per-thread FIFO order violated (send seq={pos_offline_send} >= steer seq={pos_offline_steer})"
        );
        let devpc_snap_after_heal = world.server("devpc").unwrap().snapshot()?;
        ensure!(
            devpc_snap_after_heal
                .chat_threads
                .iter()
                .any(|t| t.id == offline_created_tid),
            "Issue 3e: offline-created conversation {offline_created_tid:?} not persisted on devpc"
        );
        let chained_server_msgs: Vec<ChatMessage> = serde_json::from_value(
            world.server_call(
                "devpc",
                "chat.messages.list",
                json!({ "thread_id": offline_created_tid, "limit": 50 }),
            )?["messages"]
                .clone(),
        )?;
        ensure!(
            chained_server_msgs
                .iter()
                .any(|m| msg_text(m).contains("Offline chained msg into new thread")),
            "Issue 3e: FIFO replay must persist chained message into offline-created thread {offline_created_tid:?}, got {chained_server_msgs:?}"
        );
        let card_thread_msgs: Vec<ChatMessage> = serde_json::from_value(
            world.server_call(
                "devpc",
                "chat.messages.list",
                json!({ "thread_id": card_thread_id, "limit": 50 }),
            )?["messages"]
                .clone(),
        )?;
        ensure!(
            card_thread_msgs
                .iter()
                .any(|m| msg_text(m).contains("Offline card thread routed by card_id")),
            "Issue 3: offline thread:card:<id> message not persisted on devpc"
        );

        // Drain events & refresh UI -> verify queued stop & offline queued markers clear cleanly!
        s.sync_world_snapshot(world)?;
        {
            let tid = remote_conv_tid.clone();
            s.act(move |ui| {
                chats_state::open_thread(ui, tid.clone());
                chats_state::load_thread_messages(ui, tid, false);
            })?;
        }
        s.pump_until(world, 15_000, true, |sess, _| {
            let tid = remote_conv_tid.clone();
            sess.read(move |ui| {
                let stop_cleared = ui
                    .chats
                    .queued_stop_threads
                    .with_untracked(|q| !q.contains(&tid));
                let queued_cleared = ui
                    .chats
                    .offline_queued_messages
                    .with_untracked(|m| !m.contains_key(&tid));
                stop_cleared && queued_cleared
            })
        })?;
        // Strictly assert synthetic `offline_queued` ChatMessage dedup after reconnect:
        // 0 remaining `optimistic:*` / `u64::MAX` placeholders AND exact count == 1 for each queued prompt!
        let (stale_placeholder_count, offline_send_count, offline_steer_count) = {
            let tid = remote_conv_tid.clone();
            s.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    let msgs = m
                        .get(&tid)
                        .map(|st| st.messages.as_slice())
                        .unwrap_or_default();
                    let placeholders = msgs
                        .iter()
                        .filter(|msg| msg.id.starts_with("optimistic:") || msg.sequence == u64::MAX)
                        .count();
                    let sends = msgs
                        .iter()
                        .filter(|msg| msg_text(msg) == "Offline queued user prompt")
                        .count();
                    let steers = msgs
                        .iter()
                        .filter(|msg| msg_text(msg) == "Offline queued steer prompt")
                        .count();
                    (placeholders, sends, steers)
                })
            })?
        };
        ensure!(
            stale_placeholder_count == 0 && offline_send_count == 1 && offline_steer_count == 1,
            "Issue 3 dedup failed on {remote_conv_tid:?}: placeholders={stale_placeholder_count}, send_count={offline_send_count}, steer_count={offline_steer_count}"
        );

        // 3g. Idempotent cancel replay: queue `chat.cancel` while partitioned, let the turn
        //     complete naturally on `devpc` BEFORE reconnect, heal -> 0 conflicts / 0 wedges!
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Turn completing before reconnect" }
                })],
                permission_request: Some(SimAcpPermissionSpec::default()),
                ..SimAcpScriptedTurn::default()
            });
        }
        let _ = world.client_call(
            "chat.send",
            json!({
                "host_id": "devpc",
                "thread_id": remote_conv_tid,
                "text": "Idempotent cancel probe",
                "client_request_key": format!("idem-cancel-send-{seed}"),
                "trigger_turn": true,
            }),
            Some(&devpc_proj),
        )?;
        // Wait for the permission action to open on `devpc`.
        let mut open_perm_id = None;
        world.wait_until(10_000, |w| {
            let snap = w.server("devpc").unwrap().snapshot()?;
            if let Some(act) = snap.pending_actions.iter().find(|a| {
                a.kind == "permission" && a.thread_id == remote_conv_tid && a.status.is_open()
            }) {
                open_perm_id = Some(act.id.clone());
                return Ok(true);
            }
            Ok(false)
        })?;
        let perm_id = open_perm_id.context("expected open permission action on devpc")?;

        // Partition `devpc` and queue `chat.cancel` into outbox.
        world.partition(PRIMARY_CLIENT, "devpc");
        world.client_reconnect(Some("devpc"))?;
        world.wait_until(10_000, |w| {
            Ok(w.client_host_summaries()
                .into_iter()
                .any(|h| h.id == "devpc" && !h.is_connected()))
        })?;
        let idem_cancel = world.client_call(
            "chat.cancel",
            json!({ "host_id": "devpc", "thread_id": remote_conv_tid }),
            Some(&devpc_proj),
        )?;
        ensure!(
            idem_cancel["offline_queued"] == true,
            "Issue 3g: expected offline_queued chat.cancel: {idem_cancel}"
        );

        // 3h. Offline `chat.send` & `chat.thread.create` followed by `SyncAction::Discard`
        //     MUST leave ZERO ghost `optimistic:*` bubbles or leaked threads in `ReadCache` or `CommittedWrites`!
        {
            let tid = remote_conv_tid.clone();
            s.act(move |ui| {
                chats_state::open_thread(ui, tid);
                ui.chats
                    .draft
                    .set("Discardable offline ghost prompt".into());
                chats_state::send_message(ui);
            })?;
        }
        s.pump_until(world, 5_000, false, |_, w| {
            Ok(w.client_sync_items()
                .iter()
                .any(|item| item.host_id == "devpc" && item.kind == "Send Chat Message"))
        })?;
        {
            let pid = devpc_proj.clone();
            s.act(move |ui| {
                chats_state::create_conversation(ui, pid);
            })?;
        }
        s.pump_until(world, 5_000, false, |sess, w| {
            let has_create = w
                .client_sync_items()
                .iter()
                .any(|item| item.host_id == "devpc" && item.kind == "Create Conversation");
            let pid = devpc_proj.clone();
            let done_creating = sess.read(move |ui| !ui.is_creating_conversation(&pid))?;
            Ok(has_create && done_creating)
        })?;
        let discard_tid = s.read(|ui| ui.chats.selected_thread.get_untracked())?;
        ensure!(
            discard_tid != remote_conv_tid,
            "Issue 3h: expected fresh offline-created discard_tid"
        );
        // Before Discard, `read_cached_response` overlays the pending outbox send dynamically.
        let cached_before_discard = world
            .client()
            .read_cached_response(
                "chat.messages.list",
                &json!({ "host_id": "devpc", "thread_id": remote_conv_tid, "limit": 50 }),
                Some(&devpc_proj),
            )
            .context("Issue 3h: expected cached read response before Discard")?;
        let msgs_before_discard: Vec<ChatMessage> =
            serde_json::from_value(cached_before_discard["messages"].clone())?;
        ensure!(
            msgs_before_discard
                .iter()
                .any(|m| msg_text(m).contains("Discardable offline ghost prompt")),
            "Issue 3h: pending offline send should appear in augmented read_cached_response before Discard"
        );
        // Discard both offline-queued mutations via `SyncAction::Discard`!
        let to_discard: Vec<String> = world
            .client_sync_items()
            .into_iter()
            .filter(|item| {
                item.host_id == "devpc"
                    && matches!(
                        item.kind.as_str(),
                        "Send Chat Message" | "Create Conversation"
                    )
            })
            .map(|item| item.mutation_id)
            .collect();
        ensure!(
            to_discard.len() == 2,
            "Issue 3h: expected 2 discardable offline chat mutations, got {to_discard:?}"
        );
        for mid in to_discard {
            world.client_sync_action("devpc", &mid, SyncAction::Discard)?;
        }
        // Verify ZERO ghost `optimistic:*` bubbles remain in disk `ReadCache` (`read_cached_response`),
        // `chat.messages.list`, or `CommittedWrites` after `SyncAction::Discard`!
        if let Some(cached_after_discard) = world.client().read_cached_response(
            "chat.messages.list",
            &json!({ "host_id": "devpc", "thread_id": remote_conv_tid, "limit": 50 }),
            Some(&devpc_proj),
        ) {
            let cached_msgs: Vec<ChatMessage> =
                serde_json::from_value(cached_after_discard["messages"].clone())?;
            ensure!(
                !cached_msgs.iter().any(|m| {
                    m.id.starts_with("optimistic:")
                        || msg_text(m).contains("Discardable offline ghost prompt")
                }),
                "Issue 3h: offline-queued chat.send leaked into disk ReadCache after SyncAction::Discard: {cached_msgs:?}"
            );
        }
        let list_after_discard = world.client_call(
            "chat.messages.list",
            json!({ "host_id": "devpc", "thread_id": remote_conv_tid, "limit": 50 }),
            Some(&devpc_proj),
        )?;
        let msgs_after_discard: Vec<ChatMessage> =
            serde_json::from_value(list_after_discard["messages"].clone())?;
        ensure!(
            !msgs_after_discard.iter().any(|m| {
                m.id.starts_with("optimistic:")
                    || msg_text(m).contains("Discardable offline ghost prompt")
            }),
            "Issue 3h: SyncAction::Discard left ghost optimistic bubble in chat.messages.list: {msgs_after_discard:?}"
        );
        ensure!(
            world
                .client()
                .read_cached_response(
                    "chat.messages.list",
                    &json!({ "host_id": "devpc", "thread_id": discard_tid, "limit": 50 }),
                    Some(&devpc_proj),
                )
                .is_none(),
            "Issue 3h: SyncAction::Discard for ChatThreadCreate must clean ReadCache entry for {discard_tid:?}"
        );
        s.sync_world_snapshot(world)?;
        let ghost_in_committed_overlay = {
            let dtid = discard_tid.clone();
            s.read(move |ui| {
                ui.snapshot
                    .with_untracked(|snap| snap.chat_threads.iter().any(|t| t.id == dtid))
            })?
        };
        ensure!(
            !ghost_in_committed_overlay,
            "Issue 3h: offline-queued ChatThreadCreate leaked into CommittedWrites overlay after SyncAction::Discard!"
        );

        // While STILL partitioned, approve permission directly on `devpc` so turn completes naturally!
        let _ = world.server_call(
            "devpc",
            "action.resolve",
            json!({
                "action_id": perm_id,
                "resolution_request_key": format!("idem-perm-approve-{seed}"),
                "decision": "approve",
                "option_id": "allow_once",
            }),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.server("devpc").unwrap().snapshot()?;
            Ok(!snap
                .acp_sessions
                .iter()
                .any(|sess| sess.thread_id == remote_conv_tid && sess.state.is_active()))
        })?;

        // Heal partition -> stale `chat.cancel` MUST drain cleanly with 0 conflicts / 0 wedges!
        world.repair(PRIMARY_CLIENT, "devpc");
        world.heal_and_quiesce(20_000)?;
        ensure!(
            world.client_sync_items().is_empty(),
            "Issue 3g: idempotent cancel replay left wedged/conflicted outbox items: {:?}",
            world.client_sync_items()
        );
        world.hit("multihost_ui.issue3_offline_local_intent_and_fifo_replay");

        // =====================================================================
        // ISSUE 4: Cache-first instant conversation switching (under 3s WAN RTT)
        // =====================================================================
        let thread_a = world.client_call(
            "chat.thread.create",
            json!({
                "host_id": "devpc",
                "project_id": devpc_proj,
                "title": "Cached Switch Thread A",
            }),
            Some(&devpc_proj),
        )?["thread"]["id"]
            .as_str()
            .context("thread_a missing id")?
            .to_owned();
        let thread_b = world.client_call(
            "chat.thread.create",
            json!({
                "host_id": "devpc",
                "project_id": devpc_proj,
                "title": "Cached Switch Thread B",
            }),
            Some(&devpc_proj),
        )?["thread"]["id"]
            .as_str()
            .context("thread_b missing id")?
            .to_owned();

        let _ = world.client_call(
            "chat.send",
            json!({
                "host_id": "devpc",
                "thread_id": thread_a,
                "text": "ThreadA-Cached-Msg-1",
                "client_request_key": format!("cache-a-1-{seed}"),
                "trigger_turn": false,
            }),
            Some(&devpc_proj),
        )?;
        let _ = world.client_call(
            "chat.send",
            json!({
                "host_id": "devpc",
                "thread_id": thread_a,
                "text": "ThreadA-Cached-Msg-2",
                "client_request_key": format!("cache-a-2-{seed}"),
                "trigger_turn": false,
            }),
            Some(&devpc_proj),
        )?;
        let _ = world.client_call(
            "chat.send",
            json!({
                "host_id": "devpc",
                "thread_id": thread_b,
                "text": "ThreadB-Cached-Msg-1",
                "client_request_key": format!("cache-b-1-{seed}"),
                "trigger_turn": false,
            }),
            Some(&devpc_proj),
        )?;
        world.heal_and_quiesce(15_000)?;
        s.sync_world_snapshot(world)?;

        // Inject 3s WAN RTT (`one_way = 1_500ms`)!
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(1_500));

        // Open thread A to populate persistent `ReadCache` in `MultiHostClient`.
        {
            let tid = thread_a.clone();
            s.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        s.pump_until(world, 15_000, false, |sess, _| {
            let tid = thread_a.clone();
            sess.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid).is_some_and(|st| {
                        st.initialized
                            && st
                                .messages
                                .iter()
                                .any(|msg| msg_text(msg) == "ThreadA-Cached-Msg-2")
                    })
                })
            })
        })?;

        // Switch to thread B and wait until loaded.
        {
            let tid = thread_b.clone();
            s.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        s.pump_until(world, 15_000, false, |sess, _| {
            let tid = thread_b.clone();
            sess.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid).is_some_and(|st| {
                        st.initialized
                            && st
                                .messages
                                .iter()
                                .any(|msg| msg_text(msg) == "ThreadB-Cached-Msg-1")
                    })
                })
            })
        })?;

        // Evict in-memory `ui.chats.threads` (simulating LRU eviction / cold restart while ReadCache persists!).
        s.clear_rpc_log();
        let t_switch_0 = world.now_ms();
        {
            let tid = thread_a.clone();
            s.act(move |ui| {
                ui.chats.threads.update(|m| m.clear());
                chats_state::open_thread(ui, tid);
            })?;
        }
        // Assert AT t=0ms (BEFORE 3s WAN RTT!):
        // 1. Thread A renders IMMEDIATELY from ReadCache with NO "Loading…"!
        ensure!(
            world.now_ms() == t_switch_0,
            "Issue 4 t=0ms check must run before advancing SimWorld"
        );
        ensure!(
            s.mounted.text("ThreadA-Cached-Msg-1") && s.mounted.text("ThreadA-Cached-Msg-2"),
            "Issue 4 t=0ms: evicted thread A must render immediately from ReadCache before 3s RTT!"
        );
        ensure!(
            !s.mounted.text("Loading…"),
            "Issue 4 t=0ms: cached thread A MUST NOT flash 'Loading…' placeholder!"
        );
        // 2. Up-to-date thread (`highwater_sequence >= last_sequence`) dispatches 0 `chat.messages.list` RPCs!
        let up_to_date_rpcs =
            s.queued_rpc_count("chat.messages.list") + s.rpc_count("chat.messages.list");
        ensure!(
            up_to_date_rpcs == 0,
            "Issue 4: switching to up-to-date cached thread A must dispatch 0 chat.messages.list RPCs, got {up_to_date_rpcs}"
        );

        // 3. New remote message arrives on `devpc` while client is disconnected (so live
        //    PushFrame::ChatDelta is missed and ReadCache stays at seq 1..=2), then reconnect
        //    refreshes snapshot metadata (`last_sequence == 3`). Switch back to evicted thread A:
        //    - Renders cached messages immediately at t=0ms (no "Loading…"),
        //    - Dispatches EXACTLY 1 `chat.messages.list` RPC (catching duplicate double-RPC bug!),
        //    - Background incremental sync merges the new remote message cleanly!
        {
            let tid = thread_b.clone();
            s.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.partition(PRIMARY_CLIENT, "devpc");
        world.client_reconnect(Some("devpc"))?;
        world.wait_until(10_000, |w| {
            Ok(w.client_host_summaries()
                .into_iter()
                .any(|h| h.id == "devpc" && !h.is_connected()))
        })?;
        let _ = world.server_call(
            "devpc",
            "chat.send",
            json!({
                "thread_id": thread_a,
                "text": "ThreadA-Fresh-Remote-Msg-3",
                "client_request_key": format!("cache-a-3-{seed}"),
                "trigger_turn": false,
            }),
        )?;
        // Reconnect and pull fresh snapshot metadata (`last_sequence == 3`) while `ReadCache`
        // still only holds messages 1..=2.
        world.repair(PRIMARY_CLIENT, "devpc");
        world.heal_and_quiesce(15_000)?;
        s.sync_world_snapshot(world)?;
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(1_500));

        // Drain any pending requests from thread_b switch and clear log.
        s.pump_until(world, 15_000, false, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.queued_rpc_count("chat.messages.list") == 0)
        })?;
        s.clear_rpc_log();
        let t_stale_switch = world.now_ms();
        {
            let tid = thread_a.clone();
            s.act(move |ui| {
                ui.chats.threads.update(|m| m.clear());
                chats_state::open_thread(ui, tid);
            })?;
        }
        ensure!(
            world.now_ms() == t_stale_switch,
            "Issue 4 stale-cache t=0ms check must run before advancing SimWorld"
        );
        ensure!(
            s.mounted.text("ThreadA-Cached-Msg-1") && !s.mounted.text("Loading…"),
            "Issue 4: stale cached thread A must still render cached messages immediately at t=0ms without 'Loading…'"
        );
        let stale_list_rpcs = s.queued_rpc_count("chat.messages.list");
        ensure!(
            stale_list_rpcs == 1,
            "Issue 4: switching to stale cached thread A must dispatch exactly 1 chat.messages.list RPC (catching double-RPC bug!), got {stale_list_rpcs}"
        );
        // Pump 3s RTT and assert incremental background sync merges message 3 cleanly!
        s.pump_until(world, 15_000, false, |sess, _| {
            let tid = thread_a.clone();
            let merged = sess.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid).is_some_and(|st| {
                        st.messages
                            .iter()
                            .any(|msg| msg_text(msg) == "ThreadA-Fresh-Remote-Msg-3")
                    })
                })
            })?;
            Ok(merged && sess.mounted.text("ThreadA-Fresh-Remote-Msg-3"))
        })?;
        ensure!(
            s.rpc_count("chat.messages.list") == 1,
            "Issue 4: total chat.messages.list RPCs across stale switch + sync must be 1, got {}",
            s.rpc_count("chat.messages.list")
        );

        // 3b. Live `PushFrame::ChatDelta` updates `ReadCache` directly so evicting `ui.chats.threads`
        //     and reopening renders the streamed assistant text at `t=0ms` with 0 RPCs!
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        {
            let tid = thread_b.clone();
            s.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        s.pump_until(world, 10_000, false, |sess, _| {
            let tid = thread_b.clone();
            sess.read(move |ui| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
            })
        })?;
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "LiveDeltaCachedReply" }
                })],
                ..SimAcpScriptedTurn::default()
            });
        }
        s.act(|ui| {
            ui.chats
                .draft
                .set("Trigger live delta into ReadCache".into());
            chats_state::send_message(ui);
        })?;
        s.pump_until(world, 15_000, false, |sess, w| {
            let tid = thread_b.clone();
            let ui_done = sess.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid).is_some_and(|st| {
                        st.messages.iter().any(|msg| {
                            msg_text(msg).contains("LiveDeltaCachedReply")
                                && msg.status != ChatMessageStatus::Streaming
                        })
                    })
                })
            })?;
            let srv_idle = w
                .server("devpc")
                .and_then(|srv| srv.snapshot().ok())
                .is_some_and(|snap| {
                    !snap
                        .acp_sessions
                        .iter()
                        .any(|sess| sess.thread_id == thread_b && sess.state.is_active())
                });
            Ok(ui_done && srv_idle)
        })?;
        world.heal_and_quiesce(10_000)?;
        s.sync_world_snapshot(world)?;
        // Switch away to `thread_a`, set 3s WAN RTT, evict `ui.chats.threads`, and reopen `thread_b`:
        // MUST render `"LiveDeltaCachedReply"` at `t=0ms` with 0 `chat.messages.list` RPCs!
        {
            let tid = thread_a.clone();
            s.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(1_500));
        s.clear_rpc_log();
        let t_delta_cache_switch = world.now_ms();
        {
            let tid = thread_b.clone();
            s.act(move |ui| {
                ui.chats.threads.update(|m| m.clear());
                chats_state::open_thread(ui, tid);
            })?;
        }
        ensure!(
            world.now_ms() == t_delta_cache_switch,
            "Issue 4 live-delta cache check must run at t=0ms before advancing SimWorld"
        );
        ensure!(
            s.mounted.text("LiveDeltaCachedReply") && !s.mounted.text("Loading…"),
            "Issue 4: live streamed PushFrame::ChatDelta must update ReadCache for 0ms reopen"
        );
        let delta_reopen_rpcs =
            s.queued_rpc_count("chat.messages.list") + s.rpc_count("chat.messages.list");
        ensure!(
            delta_reopen_rpcs == 0,
            "Issue 4: reopening thread updated via live ChatDelta must dispatch 0 chat.messages.list RPCs, got {delta_reopen_rpcs}"
        );

        // 3c. Incremental `after_sequence` fetch against a cold/evicted `ReadCache` MUST NOT
        //     persist a truncated tail-only page into `ReadCache` (catches #12 Finding 2!).
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        let thread_inc = world.server_call(
            "devpc",
            "chat.thread.create",
            json!({
                "project_id": devpc_proj,
                "title": "Cold Incremental Cache Safety Thread",
            }),
        )?["thread"]["id"]
            .as_str()
            .context("thread_inc missing id")?
            .to_owned();
        let _ = world.server_call(
            "devpc",
            "chat.send",
            json!({
                "thread_id": thread_inc,
                "text": "ColdInc-Msg-1",
                "client_request_key": format!("cold-inc-1-{seed}"),
                "trigger_turn": false,
            }),
        )?;
        let _ = world.server_call(
            "devpc",
            "chat.send",
            json!({
                "thread_id": thread_inc,
                "text": "ColdInc-Msg-2",
                "client_request_key": format!("cold-inc-2-{seed}"),
                "trigger_turn": false,
            }),
        )?;
        world.heal_and_quiesce(10_000)?;
        ensure!(
            world
                .client()
                .read_cached_response(
                    "chat.messages.list",
                    &json!({ "host_id": "devpc", "thread_id": thread_inc, "limit": 50 }),
                    Some(&devpc_proj),
                )
                .is_none(),
            "Issue 4c: thread_inc must start cold in ReadCache"
        );
        let inc_cold_res = world.client_call(
            "chat.messages.list",
            json!({
                "host_id": "devpc",
                "thread_id": thread_inc,
                "after_sequence": 1,
                "limit": 50,
            }),
            Some(&devpc_proj),
        )?;
        let inc_cold_msgs: Vec<ChatMessage> =
            serde_json::from_value(inc_cold_res["messages"].clone())?;
        ensure!(
            inc_cold_msgs.len() == 1 && msg_text(&inc_cold_msgs[0]) == "ColdInc-Msg-2",
            "Issue 4c: incremental after_sequence=1 should return only tail msg 2, got {inc_cold_msgs:?}"
        );
        ensure!(
            world
                .client()
                .read_cached_response(
                    "chat.messages.list",
                    &json!({ "host_id": "devpc", "thread_id": thread_inc, "limit": 50 }),
                    Some(&devpc_proj),
                )
                .is_none(),
            "Issue 4c (#12 Finding 2): incremental after_sequence on cold ReadCache MUST NOT persist truncated tail-only page!"
        );

        // 4. Switching to cached thread A while `devpc` is OFFLINE displays cached messages cleanly
        //    with NO error banner replacing them!
        {
            let tid = thread_b.clone();
            s.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.partition(PRIMARY_CLIENT, "devpc");
        world.client_reconnect(Some("devpc"))?;
        world.wait_until(10_000, |w| {
            Ok(w.client_host_summaries()
                .into_iter()
                .any(|h| h.id == "devpc" && !h.is_connected()))
        })?;
        s.sync_world_snapshot(world)?;
        {
            let tid = thread_a.clone();
            s.act(move |ui| {
                ui.chats.threads.update(|m| m.clear());
                chats_state::open_thread(ui, tid);
            })?;
        }
        // Pump a few steps in case any background fetch runs offline.
        for _ in 0..5 {
            s.step_world(world, false)?;
        }
        let offline_thread_err = {
            let tid = thread_a.clone();
            s.read(move |ui| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).map(|st| st.error.clone()).unwrap_or_default())
            })?
        };
        ensure!(
            s.mounted.text("ThreadA-Cached-Msg-1")
                && s.mounted.text("ThreadA-Fresh-Remote-Msg-3")
                && offline_thread_err.is_empty()
                && !s.mounted.text("Loading…"),
            "Issue 4: offline cached thread A must display cached messages with no error banner (err={offline_thread_err:?})"
        );

        // 5. Persistent `ReadCache` across full `MultiHostClient` restart (`world.bounce_client()`):
        //    While `"devpc"` is STILL partitioned, bounce/recreate `MultiHostClient` against the
        //    same persisted client home dir -> `read_cached_response` and a fresh `DesktopSimSession`
        //    MUST reload cached `thread_a` messages from disk at `t=0ms` with 0 network RPCs!
        drop(s);
        world.bounce_client()?;
        let disk_reloaded = world
            .client()
            .read_cached_response(
                "chat.messages.list",
                &json!({ "host_id": "devpc", "thread_id": thread_a, "limit": 50 }),
                Some(&devpc_proj),
            )
            .context("Issue 4 restart: persisted ReadCache must reload thread_a immediately after bounce_client()")?;
        let disk_reloaded_msgs: Vec<ChatMessage> =
            serde_json::from_value(disk_reloaded["messages"].clone())?;
        ensure!(
            disk_reloaded_msgs
                .iter()
                .any(|m| msg_text(m) == "ThreadA-Cached-Msg-1")
                && disk_reloaded_msgs
                    .iter()
                    .any(|m| msg_text(m) == "ThreadA-Fresh-Remote-Msg-3"),
            "Issue 4 restart: disk-reloaded ReadCache missing thread_a messages: {disk_reloaded_msgs:?}"
        );
        // Mount a fresh Desktop session against the bounced `MultiHostClient` and verify 0ms render!
        let mut s = DesktopSimSession::new(world, seed ^ 0x207_B0A7)?;
        let t_restarted_open = world.now_ms();
        {
            let tid = thread_a.clone();
            s.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        ensure!(
            world.now_ms() == t_restarted_open
                && s.mounted.text("ThreadA-Cached-Msg-1")
                && s.mounted.text("ThreadA-Fresh-Remote-Msg-3")
                && !s.mounted.text("Loading…"),
            "Issue 4 restart: fresh Desktop UI after client bounce must render persisted ReadCache at t=0ms without 'Loading…'"
        );
        world.hit("multihost_ui.issue4_cache_first_instant_switching");

        // =====================================================================
        // ISSUE 5: No Desktop/Mobile reconnect banners + alternative reconnect status
        // =====================================================================
        // Wait until `devpc` transitions from `Connecting` to `Offline` (with `next_retry_at`)
        // so the sidebar Retry control (`can_retry`) is active.
        world.wait_until(45_000, |w| {
            Ok(w.client_host_summaries().into_iter().any(|h| {
                h.id == "devpc" && matches!(h.connection, HostConnectionState::Offline { .. })
            }))
        })?;
        s.sync_world_snapshot(world)?;

        // 5a. Desktop: select remote project on `devpc`, inspect Board (`workspace`) and Review (`review`).
        {
            let pid = devpc_proj.clone();
            s.act(move |ui| {
                ui.select_project(pid);
                ui.navigate("board");
            })?;
        }
        ensure!(
            !s.mounted.text("showing cached data"),
            "Issue 5 Desktop Board: legacy offline_banner ('showing cached data') MUST NOT be rendered!"
        );
        // Left sidebar (`rail`) MUST show `devpc` offline/retry status + `"Retry"` (`"Retry now"`).
        ensure!(
            s.mounted.text("devpc")
                && (s.mounted.text("Offline") || s.mounted.text("Retry in"))
                && s.mounted.text("Retry"),
            "Issue 5 Desktop Rail: sidebar must show devpc offline status + 'Retry' control, visible={:?}",
            s.mounted.all_visible_texts()
        );
        // Check Review surface as well: NO offline_banner!
        s.act(review::open_compare)?;
        ensure!(
            !s.mounted.text("showing cached data"),
            "Issue 5 Desktop Review: legacy offline_banner MUST NOT be rendered!"
        );
        // Press `"Retry now"` in sidebar rail -> assert `SimUiBackend::reconnect_host(Some("devpc"))`!
        let desktop_backend = s
            .driver
            .backend
            .clone()
            .expect("desktop backend initialized");
        let _ = desktop_backend.take_reconnect_calls();
        s.act(|ui| ui.toast.set(String::new()))?;
        s.press("Retry now")?;
        let desktop_retry_calls = wait_reconnect_recorded(&desktop_backend, &mut || {
            s.pump_at_now()?;
            s.read_at_now(|ui| ui.toast.get_untracked())
        })?;
        ensure!(
            desktop_retry_calls
                .iter()
                .any(|c| c.as_deref() == Some("devpc")),
            "Issue 5 Desktop Rail: pressing 'Retry now' must call reconnect_host(Some('devpc')), got {desktop_retry_calls:?}"
        );

        // 5b. Mobile pure projection: `compute_mobile_header_reconnect_status` across ALL states!
        let now_check = world.now_ms();
        let make_host = |conn: HostConnectionState,
                         pending: usize,
                         conflicts: usize,
                         next_retry_at: Option<u64>| HostSummary {
            id: "devpc".into(),
            name: "devpc".into(),
            is_local: false,
            transport_label: "tcp".into(),
            endpoint_label: "devpc:7680".into(),
            ssh_target: None,
            server_id: Some("srv-devpc".into()),
            server_pubkey_fingerprint: Some("fp-devpc".into()),
            connection: conn,
            active_agents: 0,
            max_agents: 4,
            project_count: 1,
            reconnect_count: 1,
            last_synced_at: Some(now_check),
            pending_mutations: pending,
            sync_conflicts: conflicts,
            next_retry_at,
        };
        let connected_host = make_host(
            HostConnectionState::Connected {
                rtt_ms: 42,
                api_version: 1,
                version: "0.1.0".into(),
                platform: "linux".into(),
            },
            0,
            0,
            None,
        );
        // WS Disconnected
        let ws_disc = compute_mobile_header_reconnect_status(
            Some("Disconnected"),
            std::slice::from_ref(&connected_host),
            now_check,
        )
        .context("WS Disconnected must show indicator")?;
        ensure!(
            ws_disc.label == "Disconnected"
                && ws_disc.tone == Tone::Attention
                && ws_disc.action == MobileReconnectAction::RetryWebSocket,
            "Issue 5 Mobile WS Disconnected mismatch: {ws_disc:?}"
        );
        // WS Reconnecting
        let ws_reconn = compute_mobile_header_reconnect_status(
            Some("Reconnecting…"),
            std::slice::from_ref(&connected_host),
            now_check,
        )
        .context("WS Reconnecting must show indicator")?;
        ensure!(
            ws_reconn.label == "Reconnecting…"
                && ws_reconn.tone == Tone::Info
                && ws_reconn.action == MobileReconnectAction::RetryWebSocket,
            "Issue 5 Mobile WS Reconnecting mismatch: {ws_reconn:?}"
        );
        // Host Offline with retry countdown
        let host_retry = compute_mobile_header_reconnect_status(
            None,
            &[make_host(
                HostConnectionState::Offline {
                    error: "timeout".into(),
                    cached_at: Some(now_check),
                },
                0,
                0,
                Some(now_check + 5_000),
            )],
            now_check,
        )
        .context("Host offline must show indicator")?;
        ensure!(
            host_retry.label == "Retry in 5s"
                && host_retry.tone == Tone::Attention
                && host_retry.action == MobileReconnectAction::ReconnectHost(Some("devpc".into())),
            "Issue 5 Mobile host offline mismatch: {host_retry:?}"
        );
        // Host connected with queued mutations
        let host_queued = compute_mobile_header_reconnect_status(
            None,
            &[make_host(connected_host.connection.clone(), 2, 0, None)],
            now_check,
        )
        .context("Queued changes must show indicator")?;
        ensure!(
            host_queued.label == "2 queued"
                && host_queued.tone == Tone::Info
                && host_queued.action == MobileReconnectAction::OpenSyncConflicts,
            "Issue 5 Mobile queued changes mismatch: {host_queued:?}"
        );
        // Host with sync conflicts
        let host_conflict = compute_mobile_header_reconnect_status(
            None,
            &[make_host(connected_host.connection.clone(), 0, 1, None)],
            now_check,
        )
        .context("Sync conflict must show indicator")?;
        ensure!(
            host_conflict.label == "1 sync issue"
                && host_conflict.tone == Tone::Attention
                && host_conflict.action == MobileReconnectAction::OpenSyncConflicts,
            "Issue 5 Mobile sync conflicts mismatch: {host_conflict:?}"
        );
        // Healthy -> None (hidden!)
        ensure!(
            compute_mobile_header_reconnect_status(
                None,
                std::slice::from_ref(&connected_host),
                now_check
            )
            .is_none(),
            "Issue 5 Mobile healthy state must return None (hidden)"
        );

        // 5c. Mounted Mobile `mobile::screen(ui, state)` while `devpc` is Offline/Reconnecting!
        let mut ms = MobileSimSession::new(world, seed ^ 0x207_A0B1)?;
        // Assert NO legacy body banners (`offline_sync_banner` / `ws_reconnect_banner`).
        ensure!(
            !ms.mounted.text("showing cached data") && !ms.mounted.text("pending change"),
            "Issue 5 Mobile: legacy offline_sync_banner / ws_reconnect_banner MUST NOT render in body"
        );
        // Assert compact header reconnect indicator IS rendered with status text and triggers reconnect!
        ensure!(
            ms.mounted
                .node(MOBILE_HEADER_RECONNECT_A11Y_LABEL)
                .is_some(),
            "Issue 5 Mobile: compact header reconnect indicator ({MOBILE_HEADER_RECONNECT_A11Y_LABEL:?}) must be visible while devpc is offline/reconnecting"
        );
        let mobile_backend = ms
            .driver
            .backend
            .clone()
            .expect("mobile backend initialized");
        let _ = mobile_backend.take_reconnect_calls();
        ms.act(|ui, _| ui.toast.set(String::new()))?;
        ms.press(MOBILE_HEADER_RECONNECT_A11Y_LABEL)?;
        let mobile_retry_calls = wait_reconnect_recorded(&mobile_backend, &mut || {
            ms.pump_at_now()?;
            ms.read_at_now(|ui, _| ui.toast.get_untracked())
        })?;
        ensure!(
            mobile_retry_calls
                .iter()
                .any(|c| c.as_deref() == Some("devpc")),
            "Issue 5 Mobile: pressing header reconnect indicator must trigger reconnect_host(Some('devpc')), got {mobile_retry_calls:?}"
        );

        // Pushed Mobile routes (`MobileRoute::Chat`, `MobileRoute::Card`) MUST ALSO display the
        // compact header reconnect indicator while `devpc` is offline (directly tests P1 #4!).
        {
            let tid = thread_a.clone();
            ms.act(move |_, st| st.push_chat(tid))?;
        }
        ensure!(
            ms.mounted
                .node(MOBILE_HEADER_RECONNECT_A11Y_LABEL)
                .is_some(),
            "Issue 5 Mobile (P1 #4): pushed MobileRoute::Chat must display compact reconnect indicator while devpc is offline"
        );
        {
            let cid = devpc_card_id.clone();
            ms.act(move |_, st| st.push_card(cid, CardSegment::Conversation))?;
        }
        ensure!(
            ms.mounted
                .node(MOBILE_HEADER_RECONNECT_A11Y_LABEL)
                .is_some(),
            "Issue 5 Mobile (P1 #4): pushed MobileRoute::Card must display compact reconnect indicator while devpc is offline"
        );
        ms.act(|_, st| {
            st.pop();
            st.pop();
        })?;

        // Inject sync conflict -> header indicator shows "1 sync issue" and pressing it opens SyncConflicts sheet!
        let conflict_host = make_host(connected_host.connection.clone(), 0, 1, None);
        ms.act(move |ui, _| {
            let mut hosts = ui.hosts.get_untracked();
            if let Some(h) = hosts.iter_mut().find(|h| h.id == "devpc") {
                *h = conflict_host.clone();
            } else {
                hosts.push(conflict_host.clone());
            }
            ui.hosts.set(hosts);
            ui.snapshot.update(|snap| {
                snap.host_summaries.insert("devpc".into(), conflict_host);
            });
        })?;
        ensure!(
            ms.mounted.text("1 sync issue"),
            "Issue 5 Mobile: header indicator must display '1 sync issue' on sync conflict"
        );
        ms.press(MOBILE_HEADER_RECONNECT_A11Y_LABEL)?;
        let opened_sheet = ms.read(|_, st| st.sheet.get_untracked())?;
        ensure!(
            opened_sheet == Some(MobileSheet::SyncConflicts),
            "Issue 5 Mobile: pressing conflict indicator must open MobileSheet::SyncConflicts, got {opened_sheet:?}"
        );

        // Heal `devpc` back to Connected -> header reconnect indicator MUST disappear completely!
        world.repair(PRIMARY_CLIENT, "devpc");
        world.heal_and_quiesce(20_000)?;
        ms.act(|_, st| st.close_sheet())?;
        ms.sync_world_snapshot(world)?;
        ensure!(
            ms.mounted
                .node(MOBILE_HEADER_RECONNECT_A11Y_LABEL)
                .is_none(),
            "Issue 5 Mobile: compact header reconnect indicator must disappear when all hosts are healthy"
        );

        // 5d. REAL Mobile remote chat sub-phase (`MobileRoute::Chat` on remote `"devpc"` thread):
        //     exercises real RPC flushing (`flush_queued_rpcs_to_world`) + `BackendEvent::ChatDelta`!
        // (i) Cold remote thread hydrates from `ReadCache` at `t=0ms` without `"Loading…"`,
        //     and pushed routes hide the reconnect indicator when healthy.
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(1_500));
        let t_mob_cold_open = world.now_ms();
        {
            let tid = thread_a.clone();
            ms.act(move |ui, st| {
                ui.chats.threads.update(|m| m.clear());
                st.push_chat(tid);
            })?;
        }
        ensure!(
            world.now_ms() == t_mob_cold_open,
            "Issue 5d Mobile cold open must be checked at t=0ms before advancing SimWorld"
        );
        ensure!(
            ms.mounted.text("ThreadA-Cached-Msg-1") && !ms.mounted.text("Loading…"),
            "Issue 5d Mobile: cold remote thread must hydrate immediately from ReadCache at t=0ms without 'Loading…'"
        );
        ensure!(
            ms.mounted
                .node(MOBILE_HEADER_RECONNECT_A11Y_LABEL)
                .is_none(),
            "Issue 5d Mobile (P1 #4): pushed MobileRoute::Chat must hide reconnect indicator when all hosts are healthy"
        );
        {
            let cid = devpc_card_id.clone();
            ms.act(move |_, st| st.push_card(cid, CardSegment::Conversation))?;
        }
        ensure!(
            ms.mounted
                .node(MOBILE_HEADER_RECONNECT_A11Y_LABEL)
                .is_none(),
            "Issue 5d Mobile (P1 #4): pushed MobileRoute::Card must hide reconnect indicator when all hosts are healthy"
        );
        ms.act(|_, st| st.pop())?;

        // Drain initial `chat.messages.list` RPC from pushing `MobileRoute::Chat` on fast link.
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        ms.pump_until(world, 15_000, false, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.requests.lock().unwrap().is_empty())
        })?;
        // Ensure `ui.chats.threads` is empty (cold) right before sending on Mobile so we directly
        // catch P0 #1 (`apply_chat_delta_event` clearing `pending_turns` even when `!is_initialized`).
        ms.act(|ui, _| {
            ui.chats.threads.update(|m| m.clear());
        })?;

        // (ii) Send a message on Mobile over WAN latency -> assert `t=0ms` Stop button
        //      (`pending_turns` set) -> receive real `PushFrame::ChatDelta` -> assert
        //      `ui.chats.pending_turns` CLEARS strictly BEFORE any follow-up `chat.messages.list`
        //      RPC completes (directly kills Sabotage #3A on `apply_chat_delta_event`), then
        //      verify Stop returns to Send cleanly!
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(1_500));
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "MobileRemoteDeltaReply" }
                })],
                cancel_race_yields: 12,
                ..SimAcpScriptedTurn::default()
            });
        }
        let mob_deltas_before = ms.chat_deltas_delivered;
        let mob_list_completed_before = ms.completed_rpc_count("chat.messages.list");
        let t_mob_send = world.now_ms();
        ms.type_composer("Hello from Mobile remote chat")?;
        ms.press("Send")?;
        ensure!(
            world.now_ms() == t_mob_send,
            "Issue 5d Mobile send t=0ms check must run before advancing SimWorld"
        );
        let mob_pending_t0 = {
            let tid = thread_a.clone();
            ms.read(move |ui, _| {
                ui.chats
                    .pending_turns
                    .with_untracked(|m| m.contains_key(&tid))
            })?
        };
        ensure!(
            mob_pending_t0 && ms.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
            "Issue 5d Mobile t=0ms: expected pending_turns set and Stop button immediately (pending={mob_pending_t0})"
        );
        // Step world delivering real `PushFrame::ChatDelta` (include_host_events = false!) ->
        // `pending_turns` MUST clear cleanly on assistant delta BEFORE any follow-up
        // `chat.messages.list` RPC completes on a cold Mobile thread (P0 #1)!
        ms.pump_until(world, 20_000, false, |sess, w| {
            ensure!(
                sess.completed_rpc_count("chat.messages.list") == mob_list_completed_before,
                "Issue 5d Mobile (P0 #1): chat.messages.list completed before BackendEvent::ChatDelta cleared pending_turns on cold Mobile thread"
            );
            let tid = thread_a.clone();
            let pending_cleared = sess.read(move |ui, _| {
                ui.chats
                    .pending_turns
                    .with_untracked(|m| !m.contains_key(&tid))
            })?;
            let srv_idle = w
                .server("devpc")
                .and_then(|srv| srv.snapshot().ok())
                .is_some_and(|snap| {
                    !snap
                        .acp_sessions
                        .iter()
                        .any(|s| s.thread_id == thread_a && s.state.is_active())
                });
            Ok(sess.chat_deltas_delivered > mob_deltas_before && pending_cleared && srv_idle)
        })?;
        // Restore fast link, refresh snapshot + drain follow-up `chat.messages.list` so Mobile composer returns from Stop to Send!
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.heal_and_quiesce(10_000)?;
        ms.sync_world_snapshot(world)?;
        ms.pump_until(world, 10_000, false, |sess, _| {
            Ok(sess.in_flight.is_empty()
                && sess.driver.requests.lock().unwrap().is_empty()
                && sess.mounted.node(composer_ui::STOP_TOOLTIP).is_none()
                && sess.mounted.node("Send").is_some())
        })?;
        let mob_pending_after = {
            let tid = thread_a.clone();
            ms.read(move |ui, _| {
                ui.chats
                    .pending_turns
                    .with_untracked(|m| m.contains_key(&tid))
            })?
        };
        ensure!(
            !mob_pending_after
                && ms.mounted.node(composer_ui::STOP_TOOLTIP).is_none()
                && ms.mounted.node("Send").is_some(),
            "Issue 5d Mobile (P0 #1): pending_turns must stay cleared and Stop must return to Send after turn completes"
        );

        // (iii) Partition `"devpc"` mid-turn -> click Stop on Mobile -> assert `"Stop queued"`
        //       renders on Mobile composer with NO `"Stop failed"` error!
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Mobile live turn before partition..." }
                })],
                permission_request: Some(SimAcpPermissionSpec::default()),
                ..SimAcpScriptedTurn::default()
            });
        }
        ms.type_composer("Mobile turn to stop offline")?;
        ms.press("Send")?;
        ms.pump_until(world, 15_000, false, |sess, w| {
            let srv_streaming = w
                .server("devpc")
                .and_then(|srv| srv.snapshot().ok())
                .is_some_and(|snap| {
                    snap.acp_sessions
                        .iter()
                        .any(|s| s.thread_id == thread_a && s.state.is_active())
                });
            Ok(srv_streaming && sess.mounted.node(composer_ui::STOP_TOOLTIP).is_some())
        })?;
        world.partition(PRIMARY_CLIENT, "devpc");
        world.client_reconnect(Some("devpc"))?;
        world.wait_until(10_000, |w| {
            Ok(w.client_host_summaries()
                .into_iter()
                .any(|h| h.id == "devpc" && !h.is_connected()))
        })?;
        ms.sync_world_snapshot(world)?;
        ms.act(|ui, _| {
            ui.toast.set(String::new());
            ui.operation_error.set(String::new());
        })?;
        ms.press(composer_ui::STOP_TOOLTIP)?;
        ms.pump_until(world, 5_000, false, |sess, _| {
            let tid = thread_a.clone();
            sess.read(move |ui, _| {
                ui.chats
                    .queued_stop_threads
                    .with_untracked(|q| q.contains(&tid))
            })
        })?;
        let (mob_toast_stop, mob_op_err_stop) =
            ms.read(|ui, _| (ui.toast.get_untracked(), ui.operation_error.get_untracked()))?;
        ensure!(
            ms.mounted.text("Stop queued")
                && !mob_toast_stop.contains("Stop failed")
                && mob_op_err_stop.is_empty(),
            "Issue 5d Mobile offline Stop must show 'Stop queued' with no error (toast={mob_toast_stop:?}, err={mob_op_err_stop:?})"
        );

        // (iv) Send a message on Mobile while `"devpc"` is offline -> open/refresh thread ->
        //      assert NO `chat.mark_read` RPC ever sends `sequence == u64::MAX` (directly catches P0 #2!).
        ms.clear_rpc_log();
        ms.type_composer("Mobile offline send no max seq")?;
        ms.press("Send")?;
        ms.pump_until(world, 5_000, false, |sess, w| {
            let queued = w
                .client_sync_items()
                .iter()
                .any(|item| item.host_id == "devpc" && item.kind == "Send Chat Message");
            Ok(queued
                && sess.in_flight.is_empty()
                && sess.driver.requests.lock().unwrap().is_empty())
        })?;
        // Re-push `MobileRoute::Chat` while offline so Mobile executes `chat.messages.list`
        // (which includes the synthetic `sequence: u64::MAX` optimistic message) & `chat.mark_read`!
        let list_before_reopen = ms.rpc_count("chat.messages.list");
        {
            let tid = thread_a.clone();
            ms.act(move |_, st| {
                st.pop();
                st.push_chat(tid);
            })?;
        }
        ms.pump_until(world, 5_000, false, |sess, _| {
            Ok(sess.rpc_count("chat.messages.list") > list_before_reopen
                && sess.in_flight.is_empty()
                && sess.driver.requests.lock().unwrap().is_empty())
        })?;
        ensure!(
            ms.rpc_count("chat.mark_read") > 0,
            "Issue 5d Mobile (P0 #2): expected at least one chat.mark_read RPC during offline reopen so sequence != u64::MAX check is non-vacuous"
        );
        for rec in ms.rpc_log.iter().filter(|r| r.method == "chat.mark_read") {
            let bad_seq = rec
                .params
                .get("sequence")
                .and_then(Value::as_u64)
                .is_some_and(|seq| seq == u64::MAX || seq > i64::MAX as u64);
            ensure!(
                !bad_seq,
                "Issue 5d Mobile (P0 #2): chat.mark_read RPC MUST NEVER send sequence == u64::MAX (or > i64::MAX), got {:?}",
                rec.params
            );
        }

        // Heal `"devpc"` and flush Mobile's queued Stop + offline send cleanly before final oracle!
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "MobileReplayedOfflineReply" }
                })],
                ..SimAcpScriptedTurn::default()
            });
        }
        world.repair(PRIMARY_CLIENT, "devpc");
        world.heal_and_quiesce(30_000)?;
        ensure!(
            world.client_sync_items().is_empty(),
            "Issue 5d Mobile: outbox must drain cleanly after reconnect, remaining: {:?}",
            world.client_sync_items()
        );
        world.hit("multihost_ui.issue5_no_banners_and_compact_reconnect_status");

        // Final full quiescence & universal invariants check!
        oracle.check_quiescent_invariants(world)?;
        check_bots_invariants(world)?;

        Ok(finalize_digest(world))
    })
}
