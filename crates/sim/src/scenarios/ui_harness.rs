//! Reusable mounted headless Desktop (`frame::screen`), Mobile (`mobile::screen`), and
//! standalone probe UI simulation harness shared across `multihost_ui_interaction`,
//! `ui_stuck_writing_recovery`, `ui_wire_to_dom_parity`, `ui_wan_swarm_chaos`,
//! `ui_hover_stability`, `ui_desktop_chrome_rail`, `ui_desktop_chat_geometry`,
//! `ui_perf_async`, `ui_conversation_create_async`, and `ui_reconcile_outbox_async`.
//!
//! Owns per-`Ui` injectable [`SimUiBackend`], headless `nsh_core::Core` drivers
//! ([`DesktopSimSession`], [`MobileSimSession`], [`PerfDesktopSession`],
//! [`PerfMobileSession`], [`MountedProbeSession`]), `devpc` mounted-UI bootstrap
//! ([`bootstrap_devpc_mounted_ui`]), and shared cross-scenario transcript / sleep-resume
//! parity verifiers.

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use canban_types::{ChatMessage, HostSummary, Snapshot, SyncItemView, unqualified_entity_id};
use canban_ui::{
    backend::{BackendEvent, ClientBackend, UiBackend},
    chats::state::{self as chats_state, AcpRuntimesState},
    frame,
    mobile::{self, MobileState, MobileTab},
    navigation,
    presenter::Ui,
    review, terminals,
};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, NodeId, element::Root, prelude::*, time::Clock,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::{
    ui_probe::{OpCounts, SimMountedTree, SimPropHandle, new_headless_core},
    webui_sim::WebUiSimSession,
    world::{ClientCallHandle, PRIMARY_CLIENT, SimClientLocalDispatcher, SimWorld},
};

const ACT_CONTROL: &str = "__multihost_ui_control";
const PERF_ACT_CONTROL: &str = "__perf_control";

/// Thin `UiBackend` wrapper around real `ClientBackend(world.client())` that keeps
/// `poll_remotes_once()` non-blocking (avoiding `block_on` inside single-threaded `turmoil`)
/// while recording `reconnect_host` invocations for strict UI assertion.
pub(super) struct SimUiBackend {
    inner: ClientBackend,
    local_dispatcher: Option<SimClientLocalDispatcher>,
    reconnect_calls: Arc<Mutex<Vec<Option<String>>>>,
    blocking_done: Arc<(Mutex<u64>, Condvar)>,
    blocking_gate: Arc<(Mutex<bool>, Condvar)>,
}

struct BlockingGateGuard {
    backend: Arc<SimUiBackend>,
}

impl BlockingGateGuard {
    fn close(backend: Arc<SimUiBackend>) -> Self {
        backend.set_blocking_gate(false);
        Self { backend }
    }
}

impl Drop for BlockingGateGuard {
    fn drop(&mut self) {
        self.backend.set_blocking_gate(true);
    }
}

impl SimUiBackend {
    fn new(
        client: Arc<canban_client::MultiHostClient>,
        local_dispatcher: Option<SimClientLocalDispatcher>,
    ) -> Self {
        Self {
            inner: ClientBackend::new(client),
            local_dispatcher,
            reconnect_calls: Arc::new(Mutex::new(Vec::new())),
            blocking_done: Arc::new((Mutex::new(0), Condvar::new())),
            blocking_gate: Arc::new((Mutex::new(true), Condvar::new())),
        }
    }

    fn set_blocking_gate(&self, open: bool) {
        let mut guard = self.blocking_gate.0.lock().unwrap();
        *guard = open;
        if open {
            self.blocking_gate.1.notify_all();
        }
    }

    fn wait_blocking_gate(&self) {
        let mut guard = self.blocking_gate.0.lock().unwrap();
        while !*guard {
            guard = self.blocking_gate.1.wait(guard).unwrap();
        }
    }

    pub(super) fn take_reconnect_calls(&self) -> Vec<Option<String>> {
        self.reconnect_calls.lock().unwrap().drain(..).collect()
    }

    pub(super) fn blocking_epoch(&self) -> u64 {
        *self.blocking_done.0.lock().unwrap()
    }

    fn notify_blocking_done(&self) {
        let mut epoch = self.blocking_done.0.lock().unwrap();
        *epoch = epoch.wrapping_add(1);
        self.blocking_done.1.notify_all();
    }

    pub(super) fn wait_blocking_tick(&self, seen: &mut u64, wait: Duration) {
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
    fn inline_blocking(&self) -> bool {
        true
    }

    fn call_routed(
        &self,
        method: &str,
        params: Value,
        active_project_id: Option<&str>,
    ) -> Result<Value> {
        if let Some(dispatcher) = self.local_dispatcher.as_ref().filter(|d| d.is_framed())
            && self
                .inner
                .resolve_target_host(method, &params, active_project_id)
                == "local"
        {
            return dispatcher.call_local_blocking(method, params);
        }
        self.inner.call_routed(method, params, active_project_id)
    }

    fn call_local(&self, method: &str, params: Value) -> Result<Value> {
        if let Some(dispatcher) = self.local_dispatcher.as_ref().filter(|d| d.is_framed()) {
            return dispatcher.call_local_blocking(method, params);
        }
        self.inner.call_local(method, params)
    }

    fn call_all_hosts(&self, method: &str, params: Value) -> Vec<(String, Result<Value>)> {
        if let Some(dispatcher) = self.local_dispatcher.as_ref().filter(|d| d.is_framed()) {
            return dispatcher.call_all_hosts_blocking(method, params);
        }
        self.inner.call_all_hosts(method, params)
    }

    fn merged_snapshot(&self) -> Result<Snapshot> {
        if !self.inline_blocking() {
            self.wait_blocking_gate();
        }
        let res = self.inner.merged_snapshot();
        self.notify_blocking_done();
        res
    }

    fn merged_runtime_state(&self) -> Result<Option<canban_types::RuntimeState>> {
        if !self.inline_blocking() {
            self.wait_blocking_gate();
        }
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

pub(super) type MountedTree = SimMountedTree;

/// Queued UI-dispatched JSON-RPC request awaiting [`DesktopSimSession::flush_queued_rpcs_to_world`]
/// or [`MobileSimSession::flush_queued_rpcs_to_world`].
pub(super) struct RpcRequest {
    pub(super) method: &'static str,
    pub(super) params: Value,
    pub(super) project: String,
    response: oneshot::Sender<Result<Value>>,
}

/// Dispatched async RPC currently executing inside `SimWorld`, paired with its virtual start timestamp
/// and completion channel back into the mounted UI runtime.
pub(super) struct InFlightRpc {
    pub(super) method: &'static str,
    started_at_ms: u64,
    handle: ClientCallHandle,
    response: oneshot::Sender<Result<Value>>,
}

#[derive(Clone, Debug)]
pub(super) struct RecordedRpc {
    pub(super) method: &'static str,
    pub(super) params: Value,
}

#[derive(Clone, Debug)]
pub(super) struct CompletedRpc {
    pub(super) method: &'static str,
    pub(super) elapsed_ms: u64,
}

type DesktopAction = Box<dyn FnOnce(Ui) + Send>;

#[derive(Default)]
pub(super) struct DesktopDriverState {
    pub(super) backend: Option<Arc<SimUiBackend>>,
    next: Option<DesktopAction>,
    pub(super) requests: VecDeque<RpcRequest>,
    backend_rx: Option<mpsc::UnboundedReceiver<BackendEvent>>,
    world_now_ms: Arc<AtomicU64>,
}

pub(super) type DesktopDriver = SimPropHandle<DesktopDriverState>;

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
    let (world_now_ms, backend) = {
        let state = driver.lock();
        (
            state.world_now_ms.clone(),
            state
                .backend
                .clone()
                .expect("DesktopDriver backend initialized"),
        )
    };
    let ui = Ui::with_clock(move || world_now_ms.load(Ordering::SeqCst));
    let backend_arc: Arc<dyn UiBackend> = backend.clone();
    ui.set_backend(backend_arc);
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
    if let Some(rx) = ui.subscribe_backend() {
        driver.lock().backend_rx = Some(rx);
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
                    let action = driver.lock().next.take().expect("queued Desktop UI action");
                    action(ui);
                }),
        )
        .child(frame::screen(ui))
}

/// Mounted headless Desktop UI (`canban_ui::frame::screen`) simulation session.
///
/// Invariants:
/// - Uses an isolated per-`Ui` [`SimUiBackend`] (never populates the global `OnceLock` backend).
/// - Virtual UI clock (`clock` + `driver.world_now_ms`) stays synchronized with `SimWorld::now_ms()`
///   via [`Self::step_world`] / [`Self::sync_clock_to`].
/// - Queued RPCs and backend events are pumped deterministically without wall-clock sleeps.
pub(super) struct DesktopSimSession {
    core: Core<ApproxTextEngine>,
    pub(super) mounted: MountedTree,
    clock: Clock,
    runtime: tokio::runtime::Runtime,
    pub(super) driver: DesktopDriver,
    pub(super) in_flight: Vec<InFlightRpc>,
    pub(super) rpc_log: Vec<RecordedRpc>,
    pub(super) completed_rpcs: Vec<CompletedRpc>,
    pub(super) chat_deltas_delivered: usize,
    pub(super) stale_chat_list_override: Option<Value>,
    pub(super) drop_next_chat_send_ack: bool,
    pub(super) text_input_seq: u32,
}

impl DesktopSimSession {
    /// Mounts a fresh headless Desktop UI rooted at `world.client_merged_snapshot()` at `world.now_ms()`.
    pub(super) fn new(world: &SimWorld, seed: u64) -> Result<Self> {
        let now_ms = world.now_ms();
        let initial = world.client_merged_snapshot()?;
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (mut core, clock) = new_headless_core(1440., 1800., now_ms);
        let _time = clock.enter();
        let _rt = runtime.enter();
        core.set_tree_order_tracking(true);
        let backend = Arc::new(SimUiBackend::new(
            world.client(),
            world.client_local_dispatcher(PRIMARY_CLIENT),
        ));
        let driver = DesktopDriver::new(DesktopDriverState {
            backend: Some(backend),
            next: None,
            requests: VecDeque::new(),
            backend_rx: None,
            world_now_ms: Arc::new(AtomicU64::new(now_ms)),
        });
        let capture = driver.clone();
        let initial_val = serde_json::to_value(initial)?;
        core.mount_root(&Root::new::<DesktopSimApp>(move || DesktopAppProps {
            initial_snapshot: initial_val.clone().into(),
            now_ms: now_ms.into(),
            seed: seed.into(),
            driver: capture.clone().into(),
        }));
        let mut mounted = MountedTree::default();
        mounted.pump_settled(&mut core, &clock)?;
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
            stale_chat_list_override: None,
            drop_next_chat_send_ack: false,
            text_input_seq: 0,
        })
    }

    pub(super) fn pump(&mut self) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted.pump_settled(&mut self.core, &self.clock)
    }

    pub(super) fn pump_at_now(&mut self) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted
            .pump_settled_at_now(&mut self.core, &self.clock)
    }

    pub(super) fn event(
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
        self.mounted.pump_settled(&mut self.core, &self.clock)
    }

    pub(super) fn event_at_now(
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
        self.mounted
            .pump_settled_at_now(&mut self.core, &self.clock)
    }

    pub(super) fn press(&mut self, label: &str) -> Result<()> {
        let node = self
            .mounted
            .node(label)
            .with_context(|| format!("missing desktop control {label:?}"))?;
        self.event(node, EventKind::Press, &EventPayload::None)
    }

    pub(super) fn press_prefix(&mut self, prefix: &str) -> Result<()> {
        let node = self
            .mounted
            .node_prefix(prefix)
            .with_context(|| format!("missing desktop control prefix {prefix:?}"))?;
        self.event(node, EventKind::Press, &EventPayload::None)
    }

    pub(super) fn press_enabled_button(&mut self, label: &str) -> Result<()> {
        let node = self
            .mounted
            .find_button(label)
            .with_context(|| format!("missing mounted desktop button {label:?}"))?;
        ensure!(
            !self.mounted.is_disabled(node),
            "mounted desktop button {label:?} is disabled (expected enabled)"
        );
        self.event(node, EventKind::Press, &EventPayload::None)
    }

    pub(super) fn act(&mut self, action: impl FnOnce(Ui) + Send + 'static) -> Result<()> {
        self.driver.lock().next.replace(Box::new(action));
        self.press(ACT_CONTROL)
    }

    pub(super) fn act_at_now(&mut self, action: impl FnOnce(Ui) + Send + 'static) -> Result<()> {
        self.driver.lock().next.replace(Box::new(action));
        let node = self
            .mounted
            .node(ACT_CONTROL)
            .context("missing desktop ACT_CONTROL")?;
        self.event_at_now(node, EventKind::Press, &EventPayload::None)
    }

    pub(super) fn read<T: Send + 'static>(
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

    pub(super) fn read_at_now<T: Send + 'static>(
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

    pub(super) fn focus_composer(&mut self) -> Result<()> {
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

    /// Appends `text` into the mounted Desktop chat composer's native `Editor` input sink,
    /// triggering NSH's real typing + caret completion pipeline (`on_completion_request` ->
    /// `present_completions` -> `follow_completion`).
    pub(super) fn type_in_composer(&mut self, text: &str) -> Result<()> {
        let sink = self
            .mounted
            .visible_node("Message")
            .or_else(|| self.mounted.node("Message"))
            .context("missing mounted Desktop chat composer input sink")?;
        let next = format!(
            "{}{}",
            self.mounted.input_value(sink).unwrap_or_default(),
            text
        );
        self.text_input_seq = self.text_input_seq.wrapping_add(1);
        self.mounted.set_input_value(sink, next.clone());
        self.event(
            sink,
            EventKind::ChangeText,
            &EventPayload::Text {
                text: next,
                count: self.text_input_seq,
            },
        )
    }

    pub(super) fn dispatch_key(&mut self, chord: &str) -> Result<()> {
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

    pub(super) fn clear_rpc_log(&mut self) {
        self.rpc_log.clear();
        self.completed_rpcs.clear();
    }

    pub(super) fn rpc_count(&self, method: &str) -> usize {
        self.rpc_log.iter().filter(|r| r.method == method).count()
    }

    pub(super) fn completed_rpc_count(&self, method: &str) -> usize {
        self.completed_rpcs
            .iter()
            .filter(|r| r.method == method)
            .count()
    }

    pub(super) fn last_completed_rpc_elapsed(&self, method: &str) -> Option<u64> {
        self.completed_rpcs
            .iter()
            .rev()
            .find(|r| r.method == method)
            .map(|r| r.elapsed_ms)
    }

    pub(super) fn queued_rpc_count(&self, method: &str) -> usize {
        self.driver
            .lock()
            .requests
            .iter()
            .filter(|r| r.method == method)
            .count()
    }

    /// Drains UI-queued RPCs, applies `canban_ui::with_ui_projection`, and spawns them on `world`
    /// (tracking each as in-flight unless satisfied by `stale_chat_list_override`).
    pub(super) fn flush_queued_rpcs_to_world(&mut self, world: &mut SimWorld) -> Result<usize> {
        let queued: Vec<RpcRequest> = self.driver.lock().requests.drain(..).collect();
        let count = queued.len();
        let now_ms = world.now_ms();
        let mut delivered_override = false;
        for req in queued {
            self.rpc_log.push(RecordedRpc {
                method: req.method,
                params: req.params.clone(),
            });
            let active = (!req.project.is_empty()).then_some(req.project.as_str());
            if req.method == "chat.messages.list"
                && let Some(stale) = self.stale_chat_list_override.take()
            {
                let _ = req.response.send(Ok(stale));
                delivered_override = true;
                continue;
            }
            let projected = canban_ui::with_ui_projection(req.method, req.params);
            let handle = world.client_spawn(req.method, projected, active)?;
            self.in_flight.push(InFlightRpc {
                method: req.method,
                started_at_ms: now_ms,
                handle,
                response: req.response,
            });
        }
        if delivered_override {
            self.pump()?;
        }
        Ok(count)
    }

    pub(super) fn drop_backend_events(&mut self) -> usize {
        let mut dropped = 0;
        let mut guard = self.driver.lock();
        if let Some(rx) = guard.backend_rx.as_mut() {
            while rx.try_recv().is_ok() {
                dropped += 1;
            }
        }
        dropped
    }

    /// Delivers queued `BackendEvent`s into `canban_ui::handle_backend_events`, deterministically
    /// awaiting any triggered background refresh when `include_host_events` is true.
    pub(super) fn drain_backend_events(&mut self, include_host_events: bool) -> Result<usize> {
        let mut drained = Vec::new();
        {
            let mut guard = self.driver.lock();
            if let Some(rx) = guard.backend_rx.as_mut() {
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
            if include_host_events {
                let backend = self
                    .driver
                    .lock()
                    .backend
                    .clone()
                    .context("Desktop backend missing")?;
                let mut seen = backend.blocking_epoch();
                let refreshing_after = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let refreshing_flag = refreshing_after.clone();
                {
                    let _gate = BlockingGateGuard::close(backend.clone());
                    self.act(move |ui| {
                        canban_ui::handle_backend_events(ui, drained);
                        refreshing_flag.store(ui.refreshing.get_untracked(), Ordering::SeqCst);
                    })?;
                }
                if refreshing_after.load(Ordering::SeqCst) {
                    backend.wait_blocking_tick(&mut seen, Duration::from_secs(5));
                    self.wait_refresh_settled()?;
                }
            } else {
                self.act(move |ui| {
                    canban_ui::handle_backend_events(ui, drained);
                })?;
            }
        }
        Ok(count)
    }

    pub(super) fn wait_refresh_settled(&mut self) -> Result<()> {
        let backend = self
            .driver
            .lock()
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

    pub(super) fn sync_clock_to(&self, target_ms: u64) {
        self.driver
            .lock()
            .world_now_ms
            .store(target_ms, Ordering::SeqCst);
        let cur = self.clock.unix_ms() as u64;
        if target_ms > cur {
            self.clock
                .advance_to(self.clock.now() + Duration::from_millis(target_ms - cur));
        }
    }

    /// Advances one deterministic UI+network tick: flushes queued RPCs, steps `world`, syncs the
    /// virtual clock, delivers completed RPC replies, pumps layout/effects, and drains backend events.
    pub(super) fn step_world(
        &mut self,
        world: &mut SimWorld,
        include_host_events: bool,
    ) -> Result<()> {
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
                let delivered = if item.method == "chat.send" && self.drop_next_chat_send_ack {
                    self.drop_next_chat_send_ack = false;
                    Err(anyhow!(
                        "simulated dropped chat.send ACK after server commit"
                    ))
                } else {
                    res
                };
                completed.push((item.response, delivered));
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

    /// Repeatedly steps `world` and pumps the Desktop UI until `pred` returns `true` or `timeout_ms`
    /// of virtual time elapses.
    #[track_caller]
    pub(super) fn pump_until<F>(
        &mut self,
        world: &mut SimWorld,
        timeout_ms: u64,
        include_host_events: bool,
        mut pred: F,
    ) -> Result<()>
    where
        F: FnMut(&mut Self, &SimWorld) -> Result<bool>,
    {
        let caller = std::panic::Location::caller();
        let start = world.now_ms();
        loop {
            if pred(self, world)? {
                return Ok(());
            }
            if world.now_ms().saturating_sub(start) >= timeout_ms {
                bail!(
                    "DesktopSimSession::pump_until timed out after {timeout_ms}ms virtual time at {}:{}",
                    caller.file(),
                    caller.line()
                );
            }
            self.step_world(world, include_host_events)?;
        }
    }

    pub(super) fn sync_world_snapshot(&mut self, world: &SimWorld) -> Result<()> {
        let snap = world.client_merged_snapshot()?;
        let hosts = world.client_host_summaries();
        let now_ms = world.now_ms();
        self.sync_clock_to(now_ms);
        self.act(move |ui| {
            ui.snapshot_epoch.update(|v| *v += 1);
            ui.hosts.set(hosts);
            ui.runtime_clock.set(now_ms);
            ui.utility_clock.set(now_ms / 1000);
            ui.accept_snapshot(snap);
        })
    }
}

type MobileAction = Box<dyn FnOnce(Ui, MobileState) + Send>;

#[derive(Default)]
pub(super) struct MobileDriverState {
    pub(super) backend: Option<Arc<SimUiBackend>>,
    next: Option<MobileAction>,
    pub(super) requests: VecDeque<RpcRequest>,
    backend_rx: Option<mpsc::UnboundedReceiver<BackendEvent>>,
    world_now_ms: Arc<AtomicU64>,
}

pub(super) type MobileDriver = SimPropHandle<MobileDriverState>;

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
    let (world_now_ms, backend) = {
        let state = driver.lock();
        (
            state.world_now_ms.clone(),
            state
                .backend
                .clone()
                .expect("MobileDriver backend initialized"),
        )
    };
    let ui = Ui::with_clock(move || world_now_ms.load(Ordering::SeqCst));
    let state = MobileState::new();
    let backend_arc: Arc<dyn UiBackend> = backend.clone();
    ui.set_backend(backend_arc);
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
    if let Some(rx) = ui.subscribe_backend() {
        driver.lock().backend_rx = Some(rx);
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
                    let action = driver.lock().next.take().expect("queued Mobile UI action");
                    action(ui, state);
                }),
        )
        .child(mobile::screen(ui, state))
}

/// Mounted headless Native Mobile UI (`canban_ui::mobile::screen`) simulation session.
///
/// Mirrors [`DesktopSimSession`]'s isolation and deterministic clock/RPC pumping invariants
/// at mobile viewport dimensions (`393x852`, `narrow = true`).
pub(super) struct MobileSimSession {
    core: Core<ApproxTextEngine>,
    pub(super) mounted: MountedTree,
    clock: Clock,
    runtime: tokio::runtime::Runtime,
    pub(super) driver: MobileDriver,
    pub(super) in_flight: Vec<InFlightRpc>,
    pub(super) rpc_log: Vec<RecordedRpc>,
    pub(super) completed_rpcs: Vec<&'static str>,
    pub(super) chat_deltas_delivered: usize,
    text_input_seq: u32,
    pub(super) stale_chat_list_override: Option<Value>,
}

impl MobileSimSession {
    /// Mounts a fresh headless Mobile UI rooted at `world.client_merged_snapshot()` at `world.now_ms()`.
    pub(super) fn new(world: &SimWorld, seed: u64) -> Result<Self> {
        let now_ms = world.now_ms();
        let initial = world.client_merged_snapshot()?;
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (mut core, clock) = new_headless_core(393., 852., now_ms);
        let _time = clock.enter();
        let _rt = runtime.enter();
        core.set_tree_order_tracking(true);
        let backend = Arc::new(SimUiBackend::new(
            world.client(),
            world.client_local_dispatcher(PRIMARY_CLIENT),
        ));
        let driver = MobileDriver::new(MobileDriverState {
            backend: Some(backend),
            next: None,
            requests: VecDeque::new(),
            backend_rx: None,
            world_now_ms: Arc::new(AtomicU64::new(now_ms)),
        });
        let capture = driver.clone();
        let initial_val = serde_json::to_value(initial)?;
        core.mount_root(&Root::new::<MobileSimApp>(move || MobileAppProps {
            initial_snapshot: initial_val.clone().into(),
            now_ms: now_ms.into(),
            seed: seed.into(),
            driver: capture.clone().into(),
        }));
        let mut mounted = MountedTree::default();
        mounted.pump_settled(&mut core, &clock)?;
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
            stale_chat_list_override: None,
        })
    }

    pub(super) fn pump(&mut self) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted.pump_settled(&mut self.core, &self.clock)
    }

    pub(super) fn pump_at_now(&mut self) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted
            .pump_settled_at_now(&mut self.core, &self.clock)
    }

    pub(super) fn event(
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
        self.mounted.pump_settled(&mut self.core, &self.clock)
    }

    pub(super) fn event_at_now(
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
        self.mounted
            .pump_settled_at_now(&mut self.core, &self.clock)
    }

    pub(super) fn press(&mut self, label: &str) -> Result<()> {
        let node = self
            .mounted
            .node(label)
            .with_context(|| format!("missing mobile control {label:?}"))?;
        self.event(node, EventKind::Press, &EventPayload::None)
    }

    pub(super) fn press_enabled_button(&mut self, label: &str) -> Result<()> {
        let node = self
            .mounted
            .find_button(label)
            .with_context(|| format!("missing mounted mobile button {label:?}"))?;
        ensure!(
            !self.mounted.is_disabled(node),
            "mounted mobile button {label:?} is disabled (expected enabled)"
        );
        self.event(node, EventKind::Press, &EventPayload::None)
    }

    pub(super) fn type_composer(&mut self, text: &str) -> Result<()> {
        let input = self
            .mounted
            .input_by_placeholder("Message, #Task, @agent, /command…")
            .or_else(|| self.mounted.input_by_placeholder("Queue follow-up…"))
            .or_else(|| {
                self.mounted
                    .input_by_placeholder("Message (queues offline)…")
            })
            .or_else(|| self.mounted.input_by_placeholder("Reply as @"))
            .context("missing mounted Mobile chat composer input")?;
        self.text_input_seq = self.text_input_seq.wrapping_add(1);
        self.mounted.set_input_value(input, text);
        self.event(
            input,
            EventKind::ChangeText,
            &EventPayload::Text {
                text: text.to_owned(),
                count: self.text_input_seq,
            },
        )
    }

    pub(super) fn act(
        &mut self,
        action: impl FnOnce(Ui, MobileState) + Send + 'static,
    ) -> Result<()> {
        self.driver.lock().next.replace(Box::new(action));
        self.press(ACT_CONTROL)
    }

    pub(super) fn act_at_now(
        &mut self,
        action: impl FnOnce(Ui, MobileState) + Send + 'static,
    ) -> Result<()> {
        self.driver.lock().next.replace(Box::new(action));
        let node = self
            .mounted
            .node(ACT_CONTROL)
            .context("missing mobile ACT_CONTROL")?;
        self.event_at_now(node, EventKind::Press, &EventPayload::None)
    }

    pub(super) fn read<T: Send + 'static>(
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

    pub(super) fn read_at_now<T: Send + 'static>(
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

    pub(super) fn clear_rpc_log(&mut self) {
        self.rpc_log.clear();
    }

    pub(super) fn rpc_count(&self, method: &str) -> usize {
        self.rpc_log.iter().filter(|r| r.method == method).count()
    }

    pub(super) fn completed_rpc_count(&self, method: &str) -> usize {
        self.completed_rpcs.iter().filter(|m| **m == method).count()
    }

    /// Drains UI-queued RPCs, applies `canban_ui::with_ui_projection`, and spawns them on `world`
    /// (tracking each as in-flight unless satisfied by `stale_chat_list_override`).
    pub(super) fn flush_queued_rpcs_to_world(&mut self, world: &mut SimWorld) -> Result<usize> {
        let queued: Vec<RpcRequest> = self.driver.lock().requests.drain(..).collect();
        let count = queued.len();
        let now_ms = world.now_ms();
        let mut delivered_override = false;
        for req in queued {
            self.rpc_log.push(RecordedRpc {
                method: req.method,
                params: req.params.clone(),
            });
            let active = (!req.project.is_empty()).then_some(req.project.as_str());
            if req.method == "chat.messages.list"
                && let Some(stale) = self.stale_chat_list_override.take()
            {
                let _ = req.response.send(Ok(stale));
                delivered_override = true;
                continue;
            }
            let projected = canban_ui::with_ui_projection(req.method, req.params);
            let handle = world.client_spawn(req.method, projected, active)?;
            self.in_flight.push(InFlightRpc {
                method: req.method,
                started_at_ms: now_ms,
                handle,
                response: req.response,
            });
        }
        if delivered_override {
            self.pump()?;
        }
        Ok(count)
    }

    pub(super) fn drop_backend_events(&mut self) -> usize {
        let mut dropped = 0;
        let mut guard = self.driver.lock();
        if let Some(rx) = guard.backend_rx.as_mut() {
            while rx.try_recv().is_ok() {
                dropped += 1;
            }
        }
        dropped
    }

    /// Delivers queued `BackendEvent`s into `canban_ui::handle_backend_events`, deterministically
    /// awaiting any triggered background refresh when `include_host_events` is true.
    pub(super) fn drain_backend_events(&mut self, include_host_events: bool) -> Result<usize> {
        let mut drained = Vec::new();
        {
            let mut guard = self.driver.lock();
            if let Some(rx) = guard.backend_rx.as_mut() {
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
            if include_host_events {
                let backend = self
                    .driver
                    .lock()
                    .backend
                    .clone()
                    .context("Mobile backend missing")?;
                let mut seen = backend.blocking_epoch();
                let refreshing_after = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let refreshing_flag = refreshing_after.clone();
                {
                    let _gate = BlockingGateGuard::close(backend.clone());
                    self.act(move |ui, _| {
                        canban_ui::handle_backend_events(ui, drained);
                        refreshing_flag.store(ui.refreshing.get_untracked(), Ordering::SeqCst);
                    })?;
                }
                if refreshing_after.load(Ordering::SeqCst) {
                    backend.wait_blocking_tick(&mut seen, Duration::from_secs(5));
                    self.wait_refresh_settled()?;
                }
            } else {
                self.act(move |ui, _| {
                    canban_ui::handle_backend_events(ui, drained);
                })?;
            }
        }
        Ok(count)
    }

    pub(super) fn wait_refresh_settled(&mut self) -> Result<()> {
        let backend = self
            .driver
            .lock()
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

    pub(super) fn sync_clock_to(&self, target_ms: u64) {
        self.driver
            .lock()
            .world_now_ms
            .store(target_ms, Ordering::SeqCst);
        let cur = self.clock.unix_ms() as u64;
        if target_ms > cur {
            self.clock
                .advance_to(self.clock.now() + Duration::from_millis(target_ms - cur));
        }
    }

    /// Advances one deterministic UI+network tick: flushes queued RPCs, steps `world`, syncs the
    /// virtual clock, delivers completed RPC replies, pumps layout/effects, and drains backend events.
    pub(super) fn step_world(
        &mut self,
        world: &mut SimWorld,
        include_host_events: bool,
    ) -> Result<()> {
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

    pub(super) fn pump_until<F>(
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

    pub(super) fn sync_world_snapshot(&mut self, world: &SimWorld) -> Result<()> {
        let snap = world.client_merged_snapshot()?;
        let hosts = world.client_host_summaries();
        let now_ms = world.now_ms();
        self.sync_clock_to(now_ms);
        self.act(move |ui, _| {
            ui.snapshot_epoch.update(|v| *v += 1);
            ui.hosts.set(hosts);
            ui.runtime_clock.set(now_ms);
            ui.utility_clock.set(now_ms / 1000);
            ui.accept_snapshot(snap);
        })
    }
}

pub(super) fn msg_text(msg: &ChatMessage) -> String {
    msg.parts
        .iter()
        .filter_map(|p| match p {
            canban_types::ChatContentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

pub(super) fn wait_reconnect_recorded(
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

/// Pre-bootstrapped pair of mounted Desktop + Mobile sessions targeting a `devpc` remote project.
pub(super) struct DevpcMountedUiHarness {
    pub(super) desktop: DesktopSimSession,
    pub(super) mobile: MobileSimSession,
    pub(super) devpc_proj: String,
}

/// Minimal `SimWorld` + mounted Desktop/Mobile UI bootstrap for `devpc`-focused
/// UI regression scenarios (`ui_stuck_writing_recovery`, `ui_wire_to_dom_parity`).
pub(super) fn bootstrap_devpc_mounted_ui(
    world: &mut SimWorld,
    seed: u64,
) -> Result<DevpcMountedUiHarness> {
    // Register simulated ACP binaries on both hosts so host-scoped `acp.runtimes.list`
    // (triggered when selecting remote `devpc` threads) reports installed runtimes matching
    // the attached `SimAcpTransport`.
    for host_name in ["local-server", "devpc"] {
        if let Some(exec) = world.exec_runner(host_name) {
            for bin in ["agy", "codex", "claude", "pi", "pi-acp"] {
                exec.register_executable(bin, format!("/sim/bin/{bin}"));
            }
        }
    }

    world.heal_and_quiesce(15_000)?;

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

    world.heal_and_quiesce(15_000)?;

    let desktop = DesktopSimSession::new(world, seed ^ 0x207_D357)?;
    ensure!(
        canban_ui::backend::get().is_none(),
        "DST must NEVER populate global OnceLock backend::BACKEND"
    );
    let mobile = MobileSimSession::new(world, seed ^ 0x207_A0B1)?;

    Ok(DevpcMountedUiHarness {
        desktop,
        mobile,
        devpc_proj,
    })
}

/// Assert rendered DOM transcript completeness, zero cancelled-tail leakage, zero duplicate
/// transcript entries, and strict top-to-bottom causal order starting at `ordered_markers[0]`
/// (the first user prompt of a fresh thread, which never appears in the thread-list preview).
pub(super) fn assert_rendered_dom_causal_order(
    dom: &[String],
    ordered_markers: &[(&str, &str)],
    forbidden_markers: &[&str],
    ctx: &str,
) -> Result<()> {
    for forbid in forbidden_markers {
        ensure!(
            !dom.iter().any(|t| t.contains(forbid)),
            "{ctx}: forbidden/cancelled text {forbid:?} leaked into rendered DOM: {dom:?}"
        );
    }
    ensure!(
        !ordered_markers.is_empty(),
        "{ctx}: ordered_markers must be non-empty"
    );
    let (first_label, first_needle) = ordered_markers[0];
    let transcript_start = dom
        .iter()
        .position(|t| t.contains(first_needle))
        .with_context(|| {
            format!(
                "{ctx}: anchor marker {first_label} ({first_needle:?}) missing from rendered DOM: {dom:?}"
            )
        })?;
    let transcript = &dom[transcript_start..];
    let mut prev: Option<(&str, usize)> = None;
    for &(label, needle) in ordered_markers {
        let matches_marker = |t: &&String| {
            t.contains(needle)
                && !ordered_markers.iter().any(|&(_, other)| {
                    other != needle && other.contains(needle) && t.contains(other)
                })
        };
        let occurrences: usize = transcript
            .iter()
            .filter(matches_marker)
            .map(|t| t.matches(needle).count())
            .sum();
        ensure!(
            occurrences == 1,
            "{ctx}: expected exact 1 transcript DOM substring occurrence of {label} ({needle:?}), got {occurrences} | transcript={transcript:?}"
        );
        let pos = transcript
            .iter()
            .position(|t| matches_marker(&t))
            .with_context(|| format!("{ctx}: {label} ({needle:?}) missing"))?;
        if let Some((prev_label, prev_pos)) = prev {
            ensure!(
                prev_pos < pos,
                "{ctx}: RENDERED DOM CAUSAL ORDER VIOLATION: {prev_label} (idx={prev_pos}) must precede {label} (idx={pos}) | transcript={transcript:?}"
            );
        }
        prev = Some((label, pos));
    }
    Ok(())
}

/// Deterministic verifier for Issue #2 (Desktop sleep/suspend -> WebUI writes during sleep ->
/// Desktop wake/reconnect auto-catches up ALL intermediate messages BEFORE any post-wake op,
/// plus post-wake op arrives with zero gaps or duplicates).
///
/// Called both from `multihost_ui_interaction` (Phase 12) and from `run_ui_wan_swarm_chaos_slice`
/// (random `chaos` swarm seeds) with randomized sleep duration and intermediate message count.
pub(super) fn assert_desktop_sleep_resume_webui_sync(
    world: &mut SimWorld,
    desk: &mut DesktopSimSession,
    server_key: &str,
    client_host: &str,
    seed: u64,
    label: &str,
) -> Result<()> {
    use rand::{Rng, SeedableRng, rngs::StdRng};

    let mut rng = StdRng::seed_from_u64(seed ^ 0x51EE_CAFE_1234_5678);
    let sleep_ms: u64 = rng.random_range(45_000..=180_000);
    let missed_count: usize = rng.random_range(2..=4);

    // Pair a real authenticated WebUI session against `server_key`.
    let web_sess = WebUiSimSession::new(world, server_key, seed ^ 0x77EB, 15, 15)
        .with_context(|| format!("{label}: WebUiSimSession::new({server_key}) failed"))?;
    let web_token = web_sess.session_token().to_owned();

    // Create a dedicated thread via WebUI so both Desktop and WebUI share the exact same thread.
    let created = world.web_rpc(
        server_key,
        &web_token,
        "chat.thread.create",
        json!({
            "scope_id": canban_types::GLOBAL_PROJECT_ID,
            "title": format!("Sleep Sync Thread {seed}"),
        }),
    )?;
    let raw_tid = created["thread"]["id"]
        .as_str()
        .context("chat.thread.create missing thread.id")?
        .to_owned();

    // Seed an initial pre-sleep message M0 via WebUI and settle Desktop on `ui_tid`.
    let m0_marker = format!("PRE-SLEEP-M0-{seed}");
    let _ = world.web_rpc(
        server_key,
        &web_token,
        "chat.send",
        json!({
            "thread_id": raw_tid,
            "text": m0_marker,
            "client_request_key": format!("sleep-m0-{seed}"),
        }),
    )?;
    world.heal_and_quiesce(15_000)?;
    let ui_tid = world
        .client_merged_snapshot()?
        .chat_threads
        .iter()
        .find(|t| unqualified_entity_id(&t.id) == raw_tid)
        .map(|t| t.id.clone())
        .unwrap_or_else(|| {
            if client_host == "local" {
                raw_tid.clone()
            } else {
                canban_types::qualify_host_id(client_host, &raw_tid)
            }
        });
    // Refresh Desktop snapshot first so the newly created thread exists in `ui.snapshot`,
    // then open it and settle pre-sleep baseline M0.
    let init_host = client_host.to_owned();
    desk.act(move |ui| {
        canban_ui::handle_backend_events(
            ui,
            vec![canban_ui::backend::BackendEvent::Host {
                host_id: init_host,
                event: canban_types::AppEvent::Changed {
                    topic: "resync",
                    card_id: None,
                },
            }],
        );
    })?;
    desk.wait_refresh_settled()?;
    {
        let tid = ui_tid.clone();
        desk.act(move |ui| chats_state::open_thread(ui, tid))?;
    }
    desk.pump_until(world, 25_000, true, |sess, _| {
        let tid = ui_tid.clone();
        let needle = m0_marker.clone();
        let in_state = sess.read(move |ui| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid).is_some_and(|st| {
                    st.initialized
                        && st.messages.iter().any(|msg| {
                            msg.parts.iter().any(|p| match p {
                                canban_types::ChatContentPart::Text { text } => {
                                    text.contains(&needle)
                                }
                                _ => false,
                            })
                        })
                })
            })
        })?;
        Ok(in_state && sess.mounted.text(&m0_marker))
    })
    .with_context(|| format!("{label}: Desktop failed to sync pre-sleep baseline M0"))?;

    // =========================================================================
    // DESKTOP ENTERS OS SLEEP:
    //   - Desktop event loop is suspended (no pumping, no live ChatDelta delivery).
    //   - Clock jumps forward by `sleep_ms`.
    //   - User operates via WebUI, sending `missed_count` distinct messages M1..MK.
    // =========================================================================
    let mut missed_markers = Vec::with_capacity(missed_count);
    for idx in 1..=missed_count {
        world.advance(Duration::from_millis(sleep_ms / (missed_count as u64 + 1)))?;
        let marker = format!("DURING-SLEEP-M{idx}-{seed}");
        let _ = world.web_rpc(
            server_key,
            &web_token,
            "chat.send",
            json!({
                "thread_id": raw_tid,
                "text": marker,
                "client_request_key": format!("sleep-m{idx}-{seed}"),
            }),
        )?;
        missed_markers.push(marker);
    }
    world.advance(Duration::from_millis(sleep_ms / (missed_count as u64 + 1)))?;
    world.heal_and_quiesce(15_000)?;

    // Drop any queued live push events that occurred while the computer was asleep.
    let _dropped = desk.drop_backend_events();

    // =========================================================================
    // DESKTOP WAKES UP FROM OS SLEEP:
    //   - Clock syncs to post-sleep `world.now_ms()`.
    //   - Push stream reconnects and delivers a reconnect `resync` event (the exact race
    //     where `handle_backend_events` bumps `chats.epoch` BEFORE async `refresh(ui)` updates
    //     `ui.snapshot`!).
    //   - NO post-wake WebUI message has been sent yet!
    // =========================================================================
    desk.sync_clock_to(world.now_ms());
    let wakeup_host = client_host.to_owned();
    desk.act(move |ui| {
        ui.on_foreground();
        canban_ui::handle_backend_events(
            ui,
            vec![canban_ui::backend::BackendEvent::Host {
                host_id: wakeup_host,
                event: canban_types::AppEvent::Changed {
                    topic: "resync",
                    card_id: None,
                },
            }],
        );
    })?;
    desk.wait_refresh_settled()?;
    desk.pump_until(world, 25_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;

    // STRICT ASSERTION #1: ALL intermediate WebUI messages M1..MK MUST ALREADY BE SYNCED
    // to Desktop state AND rendered Desktop DOM upon wakeup — BEFORE any new post-wake op!
    // [B-ORACLE] Read authoritative server DB messages after wakeup for parity assertion.
    let db_after_wake = world.server_call(
        server_key,
        "chat.messages.list",
        json!({ "thread_id": raw_tid, "limit": 200 }),
    )?;
    let db_wake_texts: Vec<String> = db_after_wake["messages"]
        .as_array()
        .context("chat.messages.list missing messages")?
        .iter()
        .filter_map(|m| {
            m["parts"].as_array().and_then(|parts| {
                parts
                    .iter()
                    .find_map(|p| p["text"].as_str().map(str::to_owned))
            })
        })
        .collect();
    let desk_wake_texts: Vec<String> = {
        let tid = ui_tid.clone();
        desk.read(move |ui| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid)
                    .map(|st| {
                        st.messages
                            .iter()
                            .filter_map(|msg| {
                                msg.parts.iter().find_map(|p| match p {
                                    canban_types::ChatContentPart::Text { text } => {
                                        Some(text.clone())
                                    }
                                    _ => None,
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
        })?
    };
    for marker in &missed_markers {
        ensure!(
            db_wake_texts.iter().any(|t| t.contains(marker)),
            "{label}: server DB missing expected WebUI sleep message {marker:?}"
        );
        ensure!(
            desk_wake_texts.iter().any(|t| t.contains(marker)),
            "{label}: DESKTOP SLEEP-RESUME SYNC GAP! After wakeup (before any new op), Desktop \
             ui.chats.threads is MISSING intermediate WebUI message {marker:?}!\n  \
             desktop_msgs={desk_wake_texts:?}\n  server_db_msgs={db_wake_texts:?}"
        );
        ensure!(
            desk.mounted.text(marker),
            "{label}: DESKTOP SLEEP-RESUME DOM GAP! After wakeup, Desktop rendered DOM is \
             MISSING intermediate WebUI message {marker:?}!"
        );
    }

    // =========================================================================
    // POST-WAKE NEW WEBUI OPERATION:
    //   - Let the woken client's push stream finish re-subscribing, then send a
    //     brand-new message M_after via WebUI after Desktop resumed.
    //   - Assert M0, ALL M1..MK, and M_after are ALL present in exact causal order with
    //     zero missing intermediate entries and zero duplicates.
    // =========================================================================
    world.heal_and_quiesce(5_000)?;
    desk.step_world(world, true)?;
    let after_marker = format!("POST-WAKE-M-AFTER-{seed}");
    let after_resp = world.web_rpc(
        server_key,
        &web_token,
        "chat.send",
        json!({
            "thread_id": raw_tid,
            "text": after_marker,
            "client_request_key": format!("sleep-after-{seed}"),
        }),
    )?;
    if let Err(err) = desk.pump_until(world, 25_000, true, |sess, _| {
        Ok(sess.mounted.text(&after_marker))
    }) {
        // [B-ORACLE] Read authoritative server DB messages for failure diagnostics.
        let db_now = world.server_call(
            server_key,
            "chat.messages.list",
            json!({ "thread_id": raw_tid, "limit": 200 }),
        )?;
        let db_len = db_now["messages"].as_array().map_or(0, Vec::len);
        let diag = {
            let tid = ui_tid.clone();
            desk.read(move |ui| {
                let snap_seq = ui.snapshot.with_untracked(|s| {
                    s.chat_threads
                        .iter()
                        .find(|t| t.id == tid)
                        .map(|t| (t.last_sequence, t.unread_count))
                });
                let st = ui.chats.threads.with_untracked(|m| {
                    m.get(&tid)
                        .map(|e| (e.initialized, e.highwater_sequence, e.messages.len()))
                });
                (snap_seq, st)
            })
            .ok()
        };
        bail!(
            "{label}: Desktop did not receive post-wake WebUI message ({err}); \
             after_resp={after_resp}, db_len={db_len}, diag={diag:?}"
        );
    }

    let final_desk_seqs_and_texts: Vec<(u64, String)> = {
        let tid = ui_tid.clone();
        desk.read(move |ui| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid)
                    .map(|st| {
                        st.messages
                            .iter()
                            .map(|msg| {
                                let txt = msg
                                    .parts
                                    .iter()
                                    .find_map(|p| match p {
                                        canban_types::ChatContentPart::Text { text } => {
                                            Some(text.clone())
                                        }
                                        _ => None,
                                    })
                                    .unwrap_or_default();
                                (msg.sequence, txt)
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
        })?
    };
    let mut expected_order = Vec::with_capacity(missed_markers.len() + 2);
    expected_order.push(m0_marker);
    expected_order.extend(missed_markers);
    expected_order.push(after_marker);

    let mut prev_pos: Option<usize> = None;
    for needle in &expected_order {
        let matches: Vec<usize> = final_desk_seqs_and_texts
            .iter()
            .enumerate()
            .filter_map(|(i, (_, t))| t.contains(needle).then_some(i))
            .collect();
        ensure!(
            matches.len() == 1,
            "{label}: expected exactly 1 occurrence of {needle:?} in Desktop thread after post-wake op, got {}: {final_desk_seqs_and_texts:?}",
            matches.len()
        );
        let pos = matches[0];
        if let Some(p) = prev_pos {
            ensure!(
                pos > p,
                "{label}: causal order violated for {needle:?} (pos={pos} <= prev={p}): {final_desk_seqs_and_texts:?}"
            );
        }
        prev_pos = Some(pos);
        ensure!(
            desk.mounted.text(needle),
            "{label}: Desktop rendered DOM missing {needle:?} after post-wake op"
        );
    }
    Ok(())
}

/// Initial settle pump executed by [`MountedProbeSession::mount_with_options`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ProbeInitialPump {
    /// Strict 32-frame `pump_changes` (or `pump_with_layout` when `with_layout` is true).
    #[default]
    Changes,
    /// Iterative layout-event dispatch (`pump_with_layout`).
    WithLayout,
    /// Best-effort 16-frame settle (`pump`).
    Standard,
    /// Short 8-frame settle (`pump_short`).
    Short,
    /// 64-frame paced-mount settle (`pump_paced`).
    Paced,
}

/// Mount options for [`MountedProbeSession::mount_with_options`].
#[derive(Default)]
pub(super) struct ProbeMountOptions {
    pub(super) with_layout: bool,
    pub(super) projected_state_mounting: bool,
    pub(super) env: Option<nsh_core::element::Environment>,
    /// Override `Core::set_content_culling` when `Some(...)`.
    pub(super) content_culling: Option<bool>,
    /// Override `Core::set_header_heights(normal, large)` when `Some(...)`.
    pub(super) header_heights: Option<(nsh_core::Points, nsh_core::Points)>,
    /// Initial settle pump executed after `mount_root`.
    pub(super) initial_pump: ProbeInitialPump,
}

/// Standalone headless `nsh_core::Core` mount harness for isolated UI probe components.
///
/// Invariants:
/// - Constructs `Core<ApproxTextEngine>` via [`new_headless_core`] with a manual virtual [`Clock`]
///   and `tree_order_tracking = true`.
/// - Every mount, pump, and event dispatch enters `self.clock` cleanly so no wall-clock calls leak
///   and every probe runs deterministically without duplicating `Core::new` boilerplate.
pub(super) struct MountedProbeSession {
    pub(super) core: Core<ApproxTextEngine>,
    pub(super) mounted: MountedTree,
    pub(super) clock: Clock,
}

impl MountedProbeSession {
    /// Mounts `root` at `(width, height)` and `now_ms`, then runs a best-effort `pump`.
    pub(super) fn mount_standard(width: f32, height: f32, now_ms: u64, root: &Root) -> Self {
        Self::mount_with_options(
            width,
            height,
            now_ms,
            ProbeMountOptions {
                initial_pump: ProbeInitialPump::Standard,
                ..Default::default()
            },
            root,
            "initial standard probe mount",
        )
        .expect("standard probe mount pump is infallible")
    }

    /// Mounts `root` at `(width, height)` and `now_ms`, then runs an initial `pump_changes`.
    pub(super) fn mount(
        width: f32,
        height: f32,
        now_ms: u64,
        root: &Root,
        context: &str,
    ) -> Result<Self> {
        Self::mount_with_options(
            width,
            height,
            now_ms,
            ProbeMountOptions::default(),
            root,
            context,
        )
    }

    /// Mounts `root` at `(width, height)` and `now_ms`, then runs an initial `pump_with_layout`.
    pub(super) fn mount_with_layout(
        width: f32,
        height: f32,
        now_ms: u64,
        root: &Root,
        context: &str,
    ) -> Result<Self> {
        Self::mount_with_options(
            width,
            height,
            now_ms,
            ProbeMountOptions {
                with_layout: true,
                ..Default::default()
            },
            root,
            context,
        )
    }

    /// Mounts `root` with an explicit `nsh_core::element::Environment` (e.g. macOS Desktop for
    /// platform shortcut tests) and runs an initial `pump_with_layout`.
    pub(super) fn mount_with_env_and_layout(
        width: f32,
        height: f32,
        now_ms: u64,
        env: nsh_core::element::Environment,
        root: &Root,
        context: &str,
    ) -> Result<Self> {
        Self::mount_with_options(
            width,
            height,
            now_ms,
            ProbeMountOptions {
                with_layout: true,
                env: Some(env),
                ..Default::default()
            },
            root,
            context,
        )
    }

    /// Mounts `root` with explicit [`ProbeMountOptions`].
    pub(super) fn mount_with_options(
        width: f32,
        height: f32,
        now_ms: u64,
        opts: ProbeMountOptions,
        root: &Root,
        context: &str,
    ) -> Result<Self> {
        let (mut core, clock) = new_headless_core(width, height, now_ms);
        let _guard = clock.enter();
        if let Some(culling) = opts.content_culling {
            core.set_content_culling(culling);
        }
        if let Some((top, bottom)) = opts.header_heights {
            core.set_header_heights(top, bottom);
        }
        if let Some(env) = opts.env {
            core.set_environment(env);
        }
        core.set_tree_order_tracking(true);
        if opts.projected_state_mounting {
            core.set_projected_state_mounting(true);
        }
        core.mount_root(root);
        let mut mounted = MountedTree::default();
        let pump = if opts.with_layout {
            ProbeInitialPump::WithLayout
        } else {
            opts.initial_pump
        };
        match pump {
            ProbeInitialPump::Changes => {
                mounted
                    .pump_changes(&mut core, &clock)
                    .with_context(|| context.to_owned())?;
            }
            ProbeInitialPump::WithLayout => {
                mounted
                    .pump_with_layout(&mut core, &clock)
                    .with_context(|| context.to_owned())?;
            }
            ProbeInitialPump::Standard => mounted.pump(&mut core, &clock),
            ProbeInitialPump::Short => mounted.pump_short(&mut core, &clock),
            ProbeInitialPump::Paced => mounted.pump_paced(&mut core, &clock),
        }
        drop(_guard);
        Ok(Self {
            core,
            mounted,
            clock,
        })
    }

    pub(super) fn into_parts(self) -> (Core<ApproxTextEngine>, MountedTree, Clock) {
        (self.core, self.mounted, self.clock)
    }
}

/// Queued RPC request captured by [`PerfDesktopSession`] or [`PerfMobileSession`].
pub(super) struct StandaloneRpcRequest {
    pub(super) method: &'static str,
    pub(super) params: Value,
    pub(super) project: String,
    pub(super) response: oneshot::Sender<Result<Value>>,
}

type PerfUiAction = Box<dyn FnOnce(Ui) + Send>;

#[derive(Default)]
pub(super) struct PerfDriverState {
    next: Option<PerfUiAction>,
    pub(super) requests: VecDeque<StandaloneRpcRequest>,
    pub(super) clock: Clock,
}

pub(super) type PerfDriver = SimPropHandle<PerfDriverState>;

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
    driver: Prop<PerfDriver>,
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
            req_driver.lock().requests.push_back(StandaloneRpcRequest {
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
                .label(PERF_ACT_CONTROL)
                .on_press(move |_: &()| {
                    let action = driver.lock().next.take().expect("queued UI action");
                    action(ui);
                }),
        )
        .child(frame::screen(ui))
}

/// Standalone snapshot-driven mounted Desktop UI driver with deterministic manual RPC queues and
/// [`OpCounts`] performance telemetry.
///
/// Invariants:
/// - Mounts real `canban_ui::frame::screen(ui)` via [`new_headless_core`] with a manual [`Clock`]
///   and a per-session current-thread Tokio runtime.
/// - All outbound RPCs are captured deterministically in `driver.requests` without touching
///   process-global state or wall-clock time.
pub(super) struct PerfDesktopSession {
    pub(super) core: Core<ApproxTextEngine>,
    pub(super) mounted: MountedTree,
    pub(super) clock: Clock,
    pub(super) runtime: tokio::runtime::Runtime,
    pub(super) driver: PerfDriver,
}

impl PerfDesktopSession {
    pub(super) fn new(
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

    pub(super) fn new_with_size(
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
        let driver = PerfDriver::new(PerfDriverState {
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
        let mut mounted = MountedTree::default();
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

    pub(super) fn event(
        &mut self,
        node: NodeId,
        kind: EventKind,
        payload: &EventPayload,
    ) -> Result<OpCounts> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        ensure!(
            self.core.component_event(node, kind, payload),
            "{kind:?} handler missing on {node:?}"
        );
        self.mounted.pump_perf(&mut self.core, &self.clock)
    }

    pub(super) fn press(&mut self, label: &str) -> Result<OpCounts> {
        let node = self
            .action_node(label)
            .with_context(|| format!("missing control {label:?}"))?;
        self.event(node, EventKind::Press, &EventPayload::None)
    }

    pub(super) fn action_node(&self, label: &str) -> Option<NodeId> {
        self.mounted
            .node(label)
            .or_else(|| self.text_action(label, None))
    }

    pub(super) fn text_action(&self, label: &str, within: Option<NodeId>) -> Option<NodeId> {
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

    pub(super) fn pump(&mut self) -> Result<OpCounts> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted.pump_perf(&mut self.core, &self.clock)
    }

    pub(super) fn act(&mut self, action: impl FnOnce(Ui) + Send + 'static) -> Result<OpCounts> {
        self.driver.lock().next.replace(Box::new(action));
        self.press(PERF_ACT_CONTROL)
    }

    pub(super) fn read<T: Send + 'static>(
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

    pub(super) fn apply_snapshot(&mut self, snapshot: Snapshot) -> Result<OpCounts> {
        self.act(move |ui| ui.accept_snapshot(snapshot))
    }

    pub(super) fn tick_clock(&mut self, delta_ms: u64) -> Result<OpCounts> {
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

    pub(super) fn navigate(&mut self, page: &'static str) -> Result<OpCounts> {
        self.act(move |ui| {
            if page == "review" {
                review::open_compare(ui)
            } else {
                ui.navigate(page)
            }
        })
    }

    pub(super) fn requests(&self) -> Vec<StandaloneRpcRequest> {
        self.driver.lock().requests.drain(..).collect()
    }

    pub(super) fn request(&self, method: &str) -> Result<StandaloneRpcRequest> {
        let mut requests = self.requests();
        ensure!(
            requests.len() == 1 && requests[0].method == method,
            "expected exactly {method}, got {:?}",
            requests.iter().map(|r| r.method).collect::<Vec<_>>()
        );
        Ok(requests.pop().unwrap())
    }

    pub(super) fn respond(
        &mut self,
        request: StandaloneRpcRequest,
        reply: Result<Value>,
    ) -> Result<OpCounts> {
        ensure!(
            request.response.send(reply).is_ok(),
            "{} response receiver dropped",
            request.method
        );
        self.pump()
    }

    pub(super) fn idle(&self) -> Result<()> {
        let driver = self.driver.lock();
        ensure!(
            driver.requests.is_empty(),
            "unexpected queued RPCs: {:?}",
            driver.requests.iter().map(|r| r.method).collect::<Vec<_>>()
        );
        Ok(())
    }
}

type PerfMobileUiAction = Box<dyn FnOnce(Ui, MobileState) + Send>;

#[derive(Default)]
struct PerfMobileDriverState {
    next: Option<PerfMobileUiAction>,
    requests: VecDeque<StandaloneRpcRequest>,
    clock: Clock,
}

type PerfMobileDriver = SimPropHandle<PerfMobileDriverState>;

#[derive(Clone, PartialEq, Props)]
struct MobilePerfAppProps {
    #[prop(default)]
    initial_snapshot: Prop<Value>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    seed: Prop<u64>,
    #[prop(default)]
    driver: Prop<PerfMobileDriver>,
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
            req_driver.lock().requests.push_back(StandaloneRpcRequest {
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
    let hosts: Vec<HostSummary> = initial.client.host_summaries.values().cloned().collect();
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
                .label(PERF_ACT_CONTROL)
                .on_press(move |_: &()| {
                    let action = driver.lock().next.take().expect("queued mobile UI action");
                    action(ui, state);
                }),
        )
        .child(mobile::screen(ui, state))
}

/// Standalone snapshot-driven mounted Mobile UI (`canban_ui::mobile::screen`) driver with
/// deterministic manual RPC queues and [`OpCounts`] telemetry.
pub(super) struct PerfMobileSession {
    core: Core<ApproxTextEngine>,
    pub(super) mounted: MountedTree,
    clock: Clock,
    runtime: tokio::runtime::Runtime,
    driver: PerfMobileDriver,
}

impl PerfMobileSession {
    pub(super) fn new(now_ms: u64, seed: u64, initial: Snapshot) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (mut core, clock) = new_headless_core(412.0, 1800.0, now_ms);
        let _time = clock.enter();
        let _rt = runtime.enter();
        core.set_tree_order_tracking(true);
        let driver = PerfMobileDriver::new(PerfMobileDriverState {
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
        let mut mounted = MountedTree::default();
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

    pub(super) fn press(&mut self, label: &str) -> Result<OpCounts> {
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

    pub(super) fn pump(&mut self) -> Result<OpCounts> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted.pump_perf(&mut self.core, &self.clock)
    }

    pub(super) fn act(
        &mut self,
        action: impl FnOnce(Ui, MobileState) + Send + 'static,
    ) -> Result<OpCounts> {
        self.driver.lock().next.replace(Box::new(action));
        self.press(PERF_ACT_CONTROL)
    }

    pub(super) fn read<T: Send + 'static>(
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

    pub(super) fn requests(&self) -> Vec<StandaloneRpcRequest> {
        self.driver.lock().requests.drain(..).collect()
    }
}
