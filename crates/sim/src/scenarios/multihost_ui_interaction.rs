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
    collections::{BTreeSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use canban_client::ClientEvent;
use canban_types::{
    ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, HostConnectionState,
    HostSummary, MAIN_BOT_ID, Snapshot, SyncAction, SyncItemView, unqualified_entity_id,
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
    ApproxTextEngine, Core, EventKind, EventPayload, NodeId, element::Root, prelude::*, time::Clock,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::{
    acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn},
    net::StreamFaultConfig,
    oracle::{
        InvariantOracle, assert_host_converged, assert_task_timeline_events_parity,
        assert_webui_snapshot_converged,
    },
    oracle_bots::{
        assert_bot_memory_rpc_parity, assert_bots_snapshot_parity,
        assert_chat_messages_content_complete, check_bots_invariants,
    },
    scenarios::finalize_digest,
    ui_probe::{SimMountedTree, SimPropHandle, new_headless_core},
    webui_sim::{WebUiSimSession, web_msg_text},
    wire_telemetry::WireChannel,
    world::{
        ClientCallHandle, PRIMARY_CLIENT, SimClientLocalDispatcher, SimWorld, SimWorldConfig,
        WEB_CLIENT_HOST, run_with_world,
    },
};

const ACT_CONTROL: &str = "__multihost_ui_control";

/// Thin `UiBackend` wrapper around real `ClientBackend(world.client())` that keeps
/// `poll_remotes_once()` non-blocking (avoiding `block_on` inside single-threaded `turmoil`)
/// while recording `reconnect_host` invocations for strict UI assertion.
struct SimUiBackend {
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
        self.wait_blocking_gate();
        let res = self.inner.merged_snapshot();
        self.notify_blocking_done();
        res
    }

    fn merged_runtime_state(&self) -> Result<Option<canban_types::RuntimeState>> {
        self.wait_blocking_gate();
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

type MountedTree = SimMountedTree;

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

#[derive(Default)]
struct DesktopDriverState {
    backend: Option<Arc<SimUiBackend>>,
    next: Option<DesktopAction>,
    requests: VecDeque<RpcRequest>,
    backend_rx: Option<mpsc::UnboundedReceiver<BackendEvent>>,
    world_now_ms: Arc<AtomicU64>,
}

type DesktopDriver = SimPropHandle<DesktopDriverState>;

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
    stale_chat_list_override: Option<Value>,
    drop_next_chat_send_ack: bool,
}

impl DesktopSimSession {
    fn new(world: &SimWorld, seed: u64) -> Result<Self> {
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
        })
    }

    fn pump(&mut self) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted.pump_settled(&mut self.core, &self.clock)
    }

    fn pump_at_now(&mut self) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted
            .pump_settled_at_now(&mut self.core, &self.clock)
    }

    fn event(&mut self, node: NodeId, kind: EventKind, payload: &EventPayload) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        ensure!(
            self.core.component_event(node, kind, payload),
            "{kind:?} handler missing on {node:?}"
        );
        self.mounted.pump_settled(&mut self.core, &self.clock)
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
        self.mounted
            .pump_settled_at_now(&mut self.core, &self.clock)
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

    fn press_enabled_button(&mut self, label: &str) -> Result<()> {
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

    fn act(&mut self, action: impl FnOnce(Ui) + Send + 'static) -> Result<()> {
        self.driver.lock().next.replace(Box::new(action));
        self.press(ACT_CONTROL)
    }

    fn act_at_now(&mut self, action: impl FnOnce(Ui) + Send + 'static) -> Result<()> {
        self.driver.lock().next.replace(Box::new(action));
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

    fn completed_rpc_count(&self, method: &str) -> usize {
        self.completed_rpcs
            .iter()
            .filter(|r| r.method == method)
            .count()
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
            .lock()
            .requests
            .iter()
            .filter(|r| r.method == method)
            .count()
    }

    fn flush_queued_rpcs_to_world(&mut self, world: &mut SimWorld) -> Result<usize> {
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

    fn drop_backend_events(&mut self) -> usize {
        let mut dropped = 0;
        let mut guard = self.driver.lock();
        if let Some(rx) = guard.backend_rx.as_mut() {
            while rx.try_recv().is_ok() {
                dropped += 1;
            }
        }
        dropped
    }

    fn drain_backend_events(&mut self, include_host_events: bool) -> Result<usize> {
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

    fn wait_refresh_settled(&mut self) -> Result<()> {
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

    fn sync_clock_to(&self, target_ms: u64) {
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

    #[track_caller]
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

    fn sync_world_snapshot(&mut self, world: &SimWorld) -> Result<()> {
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
struct MobileDriverState {
    backend: Option<Arc<SimUiBackend>>,
    next: Option<MobileAction>,
    requests: VecDeque<RpcRequest>,
    backend_rx: Option<mpsc::UnboundedReceiver<BackendEvent>>,
    world_now_ms: Arc<AtomicU64>,
}

type MobileDriver = SimPropHandle<MobileDriverState>;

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
    stale_chat_list_override: Option<Value>,
}

impl MobileSimSession {
    fn new(world: &SimWorld, seed: u64) -> Result<Self> {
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

    fn pump(&mut self) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted.pump_settled(&mut self.core, &self.clock)
    }

    fn pump_at_now(&mut self) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted
            .pump_settled_at_now(&mut self.core, &self.clock)
    }

    fn event(&mut self, node: NodeId, kind: EventKind, payload: &EventPayload) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        ensure!(
            self.core.component_event(node, kind, payload),
            "{kind:?} handler missing on {node:?}"
        );
        self.mounted.pump_settled(&mut self.core, &self.clock)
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
        self.mounted
            .pump_settled_at_now(&mut self.core, &self.clock)
    }

    fn press(&mut self, label: &str) -> Result<()> {
        let node = self
            .mounted
            .node(label)
            .with_context(|| format!("missing mobile control {label:?}"))?;
        self.event(node, EventKind::Press, &EventPayload::None)
    }

    fn press_enabled_button(&mut self, label: &str) -> Result<()> {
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

    fn type_composer(&mut self, text: &str) -> Result<()> {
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

    fn act(&mut self, action: impl FnOnce(Ui, MobileState) + Send + 'static) -> Result<()> {
        self.driver.lock().next.replace(Box::new(action));
        self.press(ACT_CONTROL)
    }

    fn act_at_now(&mut self, action: impl FnOnce(Ui, MobileState) + Send + 'static) -> Result<()> {
        self.driver.lock().next.replace(Box::new(action));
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

    fn drop_backend_events(&mut self) -> usize {
        let mut dropped = 0;
        let mut guard = self.driver.lock();
        if let Some(rx) = guard.backend_rx.as_mut() {
            while rx.try_recv().is_ok() {
                dropped += 1;
            }
        }
        dropped
    }

    fn drain_backend_events(&mut self, include_host_events: bool) -> Result<usize> {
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

    fn wait_refresh_settled(&mut self) -> Result<()> {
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

    fn sync_clock_to(&self, target_ms: u64) {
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
            ui.snapshot_epoch.update(|v| *v += 1);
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

struct DevpcMountedUiHarness {
    desktop: DesktopSimSession,
    mobile: MobileSimSession,
    devpc_proj: String,
}

/// Minimal `SimWorld` + mounted Desktop/Mobile UI bootstrap for `devpc`-focused
/// UI regression scenarios (`ui_stuck_writing_recovery`, `ui_wire_to_dom_parity`).
fn bootstrap_devpc_mounted_ui(world: &mut SimWorld, seed: u64) -> Result<DevpcMountedUiHarness> {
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

/// Dedicated DST scenario for Phase 10: Stuck `"Writing…"` Recovery Regression Suite
/// (RC1–RC5, RC6a/6c/6d/6e, steer/switch causal order, background unread count).
pub fn run_stuck_writing_recovery(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "ui_stuck_writing_recovery");
    cfg.remote_hosts = vec!["devpc".into()];
    cfg.min_latency_ms = 2;
    cfg.max_latency_ms = 10;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        // Test 10c exercises `MultiHostClient::subscribe_mapped` lag recovery on a secondary
        // `"mobile-client"` connected to `"devpc"`.
        world.add_client("mobile-client", false)?;
        let mut ui = bootstrap_devpc_mounted_ui(world, seed)?;
        let mut web_devpc = WebUiSimSession::new(world, "devpc", seed ^ 0x9E7D, 120, 180)?;

        run_phase_10_stuck_writing_regressions(
            world,
            &mut ui.desktop,
            &mut ui.mobile,
            &mut web_devpc,
            &ui.devpc_proj,
            seed,
        )?;

        oracle.check_final_invariants(world)?;
        check_bots_invariants(world)?;
        Ok(finalize_digest(world))
    })
}

/// Dedicated DST scenario for Phase 11: Bug #3 Pending Placeholder Chronological Merge Order +
/// All-4-ACP-Backend (`Agy`, `Codex`, `Claude`, `Pi`) Wire->DB->Desktop/Mobile Rendered DOM
/// Exact Content & Order Parity + BUG-P5 Failed-Tool Error+Output Rendering Parity.
pub fn run_wire_to_dom_parity(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "ui_wire_to_dom_parity");
    cfg.remote_hosts = vec!["devpc".into()];
    cfg.min_latency_ms = 2;
    cfg.max_latency_ms = 10;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        let mut ui = bootstrap_devpc_mounted_ui(world, seed)?;

        run_phase_11_wire_to_dom_parity_and_placeholder_order(
            world,
            &mut ui.desktop,
            &mut ui.mobile,
            &ui.devpc_proj,
            seed,
        )?;

        oracle.check_final_invariants(world)?;
        check_bots_invariants(world)?;
        Ok(finalize_digest(world))
    })
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "multihost_ui_interaction");
    cfg.remote_hosts = vec!["devpc".into(), "remote-b".into()];
    cfg.min_latency_ms = 2;
    cfg.max_latency_ms = 10;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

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
        // [B-ORACLE] Verify FIFO persistence directly on authoritative `devpc` server DB!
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
        // [B-ORACLE] Verify chained offline-created thread & card thread persistence in authoritative server DB.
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
        // [B-ORACLE] Verify card thread persistence directly in authoritative server DB.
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
            let done_creating = sess.read(move |ui| {
                !ui.is_creating_conversation(&pid) && !ui.pending.get_untracked()
            })?;
            Ok(has_create && done_creating && sess.in_flight.is_empty())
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
            "Issue 3h: offline-queued ChatThreadCreate ({discard_tid:?}) leaked into CommittedWrites overlay after SyncAction::Discard!"
        );

        // [B-PEER-FAULT] While STILL partitioned, approve permission directly on `devpc` so turn completes naturally!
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
        // [B-PEER-FAULT] Peer writes a message on `devpc` while primary client is partitioned.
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
        // [B-SETUP] Seed an incremental-sync fixture thread on `devpc` before client caches it.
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
        // [B-SETUP] Seed message 1 before client opens `thread_inc`.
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
        // [B-SETUP] Seed message 2 before client opens `thread_inc`.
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
            .lock()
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

        // 5c. Mounted Mobile `mobile::screen(ui, state)` while ONLY `devpc` is Offline/Reconnecting
        //     (wait for unpartitioned `remote-b` to finish connecting after `bounce_client()`).
        world.wait_until(10_000, |w| {
            Ok(w.client_host_summaries()
                .into_iter()
                .any(|h| h.id == "remote-b" && h.is_connected()))
        })?;
        let mut ms = MobileSimSession::new(world, seed ^ 0x207_A0B1)?;
        // Assert NO legacy body banners (`offline_sync_banner` / `ws_reconnect_banner`).
        ensure!(
            !ms.mounted.text("showing cached data") && !ms.mounted.text("pending change"),
            "Issue 5 Mobile: legacy offline_sync_banner / ws_reconnect_banner MUST NOT render in body"
        );
        // Assert always-visible fixed 44x44 ambient status button IS rendered while devpc is
        // offline/reconnecting, and tapping it opens `MobileSheet::NetworkSync` where pressing
        // `"Reconnect"` triggers reconnect without blocking UI!
        let assert_ambient_44x44 = |mounted: &MountedTree,
                                    ctx: &str,
                                    min_count: usize|
         -> Result<(f32, f32, f32, f32)> {
            let btns: Vec<NodeId> = mounted
                .order
                .iter()
                .copied()
                .filter(|id| {
                    mounted.visible(*id)
                        && mounted.label_of(*id) == Some(MOBILE_HEADER_RECONNECT_A11Y_LABEL)
                })
                .collect();
            ensure!(
                btns.len() >= min_count,
                "Issue 5 Mobile ({ctx}): expected >= {min_count} mounted ambient status button(s), found {}",
                btns.len()
            );
            let mut last_rect = None;
            for btn_id in btns {
                let rect = mounted.abs_rect(btn_id).with_context(|| {
                    format!("Issue 5 Mobile ({ctx}): ambient status button rect missing")
                })?;
                ensure!(
                    (rect.2 - 44.0).abs() <= 0.5 && (rect.3 - 44.0).abs() <= 0.5,
                    "Issue 5 Mobile ({ctx}): ambient status button must be fixed 44x44, got {rect:?}"
                );
                last_rect = Some(rect);
            }
            last_rect.context("ambient status button rect missing")
        };
        let offline_ambient_rect = assert_ambient_44x44(&ms.mounted, "root-offline", 1)?;
        let mobile_backend = ms
            .driver
            .lock()
            .backend
            .clone()
            .expect("mobile backend initialized");
        let _ = mobile_backend.take_reconnect_calls();
        ms.act(|ui, _| ui.toast.set(String::new()))?;
        ms.press(MOBILE_HEADER_RECONNECT_A11Y_LABEL)?;
        let opened_offline_sheet = ms.read(|_, st| st.sheet.get_untracked())?;
        ensure!(
            opened_offline_sheet == Some(MobileSheet::NetworkSync),
            "Issue 5 Mobile: pressing ambient status button while offline must open MobileSheet::NetworkSync, got {opened_offline_sheet:?}"
        );
        ms.press_enabled_button("Reconnect")?;
        let mobile_retry_calls = wait_reconnect_recorded(&mobile_backend, &mut || {
            ms.pump_at_now()?;
            ms.read_at_now(|ui, _| ui.toast.get_untracked())
        })?;
        ensure!(
            !mobile_retry_calls.is_empty(),
            "Issue 5 Mobile: pressing 'Reconnect' inside MobileSheet::NetworkSync must trigger reconnect_host without blocking UI, got {mobile_retry_calls:?}"
        );
        ms.act(|_, st| st.close_sheet())?;

        // Pushed Mobile routes (`MobileRoute::Chat`, `MobileRoute::Card`) MUST ALSO display the
        // fixed 44x44 ambient status button while `devpc` is offline.
        {
            let tid = thread_a.clone();
            ms.act(move |_, st| st.push_chat(tid))?;
        }
        let _ = assert_ambient_44x44(&ms.mounted, "chat-offline", 2)?;
        {
            let cid = devpc_card_id.clone();
            ms.act(move |_, st| st.push_card(cid, CardSegment::Conversation))?;
        }
        let _ = assert_ambient_44x44(&ms.mounted, "card-offline", 3)?;
        ms.act(|_, st| {
            st.pop();
            st.pop();
        })?;

        // Inject sync conflict -> ambient button stays fixed 44x44 with <= 1px layout shift,
        // and pressing it opens `MobileSheet::NetworkSync` surfacing `"1 sync issue"`.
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
        let conflict_ambient_rect = assert_ambient_44x44(&ms.mounted, "root-conflict", 1)?;
        ensure!(
            (conflict_ambient_rect.0 - offline_ambient_rect.0).abs() <= 1.0
                && (conflict_ambient_rect.1 - offline_ambient_rect.1).abs() <= 1.0,
            "Issue 5 Mobile: ambient status button shifted > 1px on Offline->Conflict: offline={offline_ambient_rect:?} conflict={conflict_ambient_rect:?}"
        );
        ms.press(MOBILE_HEADER_RECONNECT_A11Y_LABEL)?;
        let opened_sheet = ms.read(|_, st| st.sheet.get_untracked())?;
        ensure!(
            opened_sheet == Some(MobileSheet::NetworkSync),
            "Issue 5 Mobile: pressing conflict ambient status button must open MobileSheet::NetworkSync, got {opened_sheet:?}"
        );
        ensure!(
            ms.mounted.text("1 sync issue"),
            "Issue 5 Mobile: MobileSheet::NetworkSync must display '1 sync issue' on sync conflict"
        );

        // Heal `devpc` back to Connected -> always-visible fixed 44x44 ambient status button
        // remains mounted with <= 1px layout shift, and tapping it opens `MobileSheet::NetworkSync`
        // with `"Sync Now"`!
        world.repair(PRIMARY_CLIENT, "devpc");
        world.heal_and_quiesce(20_000)?;
        ms.act(|_, st| st.close_sheet())?;
        ms.sync_world_snapshot(world)?;
        let healthy_ambient_rect = assert_ambient_44x44(&ms.mounted, "root-healthy", 1)?;
        ensure!(
            (healthy_ambient_rect.0 - offline_ambient_rect.0).abs() <= 1.0
                && (healthy_ambient_rect.1 - offline_ambient_rect.1).abs() <= 1.0,
            "Issue 5 Mobile: ambient status button shifted > 1px on Offline->Connected: offline={offline_ambient_rect:?} healthy={healthy_ambient_rect:?}"
        );
        ms.press(MOBILE_HEADER_RECONNECT_A11Y_LABEL)?;
        let opened_healthy_sheet = ms.read(|_, st| st.sheet.get_untracked())?;
        ensure!(
            opened_healthy_sheet == Some(MobileSheet::NetworkSync),
            "Issue 5 Mobile: pressing healthy ambient status button must open MobileSheet::NetworkSync, got {opened_healthy_sheet:?}"
        );
        ensure!(
            ms.mounted.text("Connected") && ms.mounted.find_button("Sync Now").is_some(),
            "Issue 5 Mobile: healthy MobileSheet::NetworkSync must show 'Connected' and 'Sync Now'"
        );
        ms.press_enabled_button("Sync Now")?;
        ms.act(|_, st| st.close_sheet())?;

        // 5d. REAL Mobile remote chat sub-phase (`MobileRoute::Chat` on remote `"devpc"` thread):
        //     exercises real RPC flushing (`flush_queued_rpcs_to_world`) + `BackendEvent::ChatDelta`!
        // (i) Cold remote thread hydrates from `ReadCache` at `t=0ms` without `"Loading…"`,
        //     and pushed routes keep the always-visible fixed 44x44 ambient status button when healthy.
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
        let _ = assert_ambient_44x44(&ms.mounted, "chat-healthy", 2)?;
        {
            let cid = devpc_card_id.clone();
            ms.act(move |_, st| st.push_card(cid, CardSegment::Conversation))?;
        }
        let _ = assert_ambient_44x44(&ms.mounted, "card-healthy", 3)?;
        ms.act(|_, st| st.pop())?;

        // Drain initial `chat.messages.list` RPC from pushing `MobileRoute::Chat` on fast link.
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        ms.pump_until(world, 15_000, false, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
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
                && sess.driver.lock().requests.is_empty()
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
        let stopping_btn = ms.mounted.node("Stopping").with_context(|| {
            let labels: Vec<&str> = ms
                .mounted
                .order
                .iter()
                .filter(|id| ms.mounted.visible(**id))
                .filter_map(|id| ms.mounted.label_of(*id))
                .collect();
            format!(
                "Issue 5d Mobile offline Stop must render disabled 'Stopping' button (visible labels={labels:?})"
            )
        })?;
        ensure!(
            ms.mounted.is_disabled(stopping_btn)
                && !mob_toast_stop.contains("Stop failed")
                && mob_op_err_stop.is_empty(),
            "Issue 5d Mobile offline Stop must show disabled 'Stopping' with no error (disabled={}, toast={mob_toast_stop:?}, err={mob_op_err_stop:?})",
            ms.mounted.is_disabled(stopping_btn)
        );

        // (iv) Send a message on Mobile while `"devpc"` is offline -> open/refresh thread ->
        //      assert NO `chat.mark_read` RPC ever sends `sequence == u64::MAX` (directly catches P0 #2!).
        ms.clear_rpc_log();
        ms.type_composer("Mobile offline send no max seq")?;
        ms.press("Queue")?;
        ms.pump_until(world, 5_000, false, |sess, w| {
            let queued = w
                .client_sync_items()
                .iter()
                .any(|item| item.host_id == "devpc" && item.kind == "Send Chat Message");
            Ok(queued && sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        // Re-push `MobileRoute::Chat` while offline so Mobile executes `chat.messages.list`
        // (which includes the synthetic `sequence: u64::MAX` optimistic message) & `chat.mark_read`!
        let list_before_reopen = ms.rpc_count("chat.messages.list");
        {
            let tid = thread_a.clone();
            ms.act(move |_, st| {
                st.pop();
            })?;
            ms.act(move |_, st| {
                st.push_chat(tid);
            })?;
        }
        ms.pump_until(world, 5_000, false, |sess, _| {
            Ok(sess.rpc_count("chat.messages.list") > list_before_reopen
                && sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty())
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

        // =====================================================================
        // PHASE 6 (Items #2, #3, #8): Mounted Mobile WebUI (`WebUiSimSession`:
        //   REAL `mobile::screen` + `WebSyncEngine` + REAL `canban-web` gateway
        //   HTTP `/api/rpc` + WS `/api/events`) under WAN Latency & Offline Reload
        // =====================================================================
        let web_one_way_ms = 750 + (seed % 3) * 350;
        let web_tid = world.client_call(
            "chat.thread.create",
            json!({
                "host_id": "local",
                "scope_id": canban_types::GLOBAL_PROJECT_ID,
                "title": "Mounted WebUI WAN Thread",
            }),
            None,
        )?["thread"]["id"]
            .as_str()
            .context("web_tid missing id")?
            .to_owned();
        let web_card = world.client_call(
            "card.create",
            json!({
                "host_id": "local",
                "project_id": canban_types::GLOBAL_PROJECT_ID,
                "title": format!("WebUI Offline Card {seed}"),
                "body": "WebUI card body",
            }),
            None,
        )?;
        let web_card_id = web_card["id"]
            .as_str()
            .context("web_card missing id")?
            .to_owned();
        let web_card_rev = web_card["revision"].as_u64().unwrap_or(1);

        let mut web = WebUiSimSession::new(world, "local-server", seed, 20, 20)?;
        {
            let tid = web_tid.clone();
            web.act(move |_, st| st.push_chat(tid))?;
        }
        web.pump_until(world, 5_000, true, |sess, _| {
            Ok(!sess.has_in_flight_or_pending())
        })?;

        // Set WAN latency (`web_one_way_ms` in 750..=2250ms) and enqueue a 3-chunk turn!
        web.set_wan_latency(world, web_one_way_ms, web_one_way_ms);
        if let Some(acp) = world.acp("local-server") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "WebChunkOne-" }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "WebChunkTwo-" }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "WebChunkFinal" }
                    }),
                ],
                inter_chunk_delay_ms: 140,
                ..SimAcpScriptedTurn::default()
            });
        }
        let t_web_send = world.now_ms();
        web.type_composer("Hello mounted WebUI under WAN latency")?;
        web.press("Send")?;
        // Item #8 Bound 1: `t_user_ui_feedback - t_user_send == 0ms`!
        ensure!(
            world.now_ms() == t_web_send,
            "Phase 6 WebUI Bound 1: virtual clock advanced during Send"
        );
        let web_pending_t0 = {
            let tid = web_tid.clone();
            web.read(move |ui, _| {
                ui.chats
                    .pending_turns
                    .with_untracked(|m| m.contains_key(&tid))
            })?
        };
        ensure!(
            web_pending_t0 && web.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
            "Phase 6 WebUI Bound 1: expected Stop button & pending_turns at t=0ms"
        );

        let mut t_web_c1: Option<u64> = None;
        let mut t_web_c2: Option<u64> = None;
        let mut t_web_c3: Option<u64> = None;
        let mut t_web_stop_to_send: Option<u64> = None;
        let mut ws_sc_at_c1: Option<usize> = None;
        let mut ws_sc_at_c2: Option<usize> = None;
        let mut ws_sc_at_c3: Option<usize> = None;
        web.pump_until(world, 25_000, true, |sess, w| {
            let now = w.now_ms();
            if t_web_c1.is_none() && sess.mounted.text("WebChunkOne-") {
                t_web_c1 = Some(now);
                ws_sc_at_c1 = Some(sess.ws_state_changed_delivered);
            }
            if t_web_c2.is_none() && sess.mounted.text("WebChunkTwo-") {
                t_web_c2 = Some(now);
                ws_sc_at_c2 = Some(sess.ws_state_changed_delivered);
            }
            if t_web_c3.is_none() && sess.mounted.text("WebChunkFinal") {
                t_web_c3 = Some(now);
                ws_sc_at_c3 = Some(sess.ws_state_changed_delivered);
            }
            let tid = web_tid.clone();
            let pending_cleared = sess.read(move |ui, _| {
                ui.chats
                    .pending_turns
                    .with_untracked(|m| !m.contains_key(&tid))
            })?;
            if t_web_c3.is_some()
                && t_web_stop_to_send.is_none()
                && pending_cleared
                && sess.mounted.node(composer_ui::STOP_TOOLTIP).is_none()
            {
                t_web_stop_to_send = Some(now);
            }
            Ok(t_web_stop_to_send.is_some())
        })?;
        // Strictly mid-stream (between chunk 1 and chunk 2) ZERO StateChanged frames may arrive;
        // at chunk 3, turn completion happens at the same virtual timestamp (<= 1 completion frame).
        let ws_sc_mid_stream = ws_sc_at_c2
            .unwrap_or(0)
            .saturating_sub(ws_sc_at_c1.unwrap_or(0));
        let ws_sc_through_c3 = ws_sc_at_c3
            .unwrap_or(0)
            .saturating_sub(ws_sc_at_c1.unwrap_or(0));
        ensure!(
            ws_sc_mid_stream == 0 && ws_sc_through_c3 <= 1,
            "Phase 6 WebUI P7A VIOLATION: WS StateChanged frames during streaming (mid={ws_sc_mid_stream}, through_c3={ws_sc_through_c3}, expected 0 mid-stream and <=1 through completion)"
        );

        let web_tel = world
            .acp("local-server")
            .context("local-server acp missing")?
            .prompt_telemetry()
            .into_iter()
            .rev()
            .find(|t| t.thread_id.as_deref() == Some(web_tid.as_str()))
            .context("Phase 6 WebUI: missing SimAcpPromptTelemetry for web_tid")?;
        ensure!(
            web_tel.chunk_emitted_at_ms.len() == 3 && web_tel.completed_at_ms.is_some(),
            "Phase 6 WebUI: expected 3 emitted chunk timestamps and completed_at_ms: {web_tel:?}"
        );
        // Item #8 Bounds 2, 3, 4 for Mounted WebUI (`include_host_events = true`):
        let web_c1_ts = t_web_c1.unwrap();
        let web_c2_ts = t_web_c2.unwrap();
        let web_c3_ts = t_web_c3.unwrap();
        let web_stop_ts = t_web_stop_to_send.unwrap();
        let web_completed_ts = web_tel.completed_at_ms.unwrap();
        let web_agent_delay = web_tel.prompt_received_at_ms.saturating_sub(t_web_send);
        let web_c1_delay = web_c1_ts.saturating_sub(web_tel.chunk_emitted_at_ms[0]);
        let web_c2_delay = web_c2_ts.saturating_sub(web_tel.chunk_emitted_at_ms[1]);
        let web_c3_delay = web_c3_ts.saturating_sub(web_tel.chunk_emitted_at_ms[2]);
        let web_settle_delay = web_stop_ts.saturating_sub(web_completed_ts);
        ensure!(
            web_tel.prompt_received_at_ms >= t_web_send
                && web_agent_delay >= web_one_way_ms
                && web_agent_delay <= web_one_way_ms + 50,
            "Phase 6 WebUI Bound 2 VIOLATION: t_agent_received - t_user_send = {web_agent_delay}ms (expected {}..={})",
            web_one_way_ms,
            web_one_way_ms + 50
        );
        ensure!(
            web_c1_ts >= web_tel.chunk_emitted_at_ms[0]
                && web_c2_ts >= web_tel.chunk_emitted_at_ms[1]
                && web_c3_ts >= web_tel.chunk_emitted_at_ms[2]
                && web_c1_delay >= web_one_way_ms
                && web_c2_delay >= web_one_way_ms
                && web_c3_delay >= web_one_way_ms
                && web_c1_delay <= web_one_way_ms + 50
                && web_c2_delay <= web_one_way_ms + 50
                && web_c3_delay <= web_one_way_ms + 50,
            "Phase 6 WebUI Bound 3 VIOLATION: chunk delays ({web_c1_delay}ms, {web_c2_delay}ms, {web_c3_delay}ms) outside {}..={}",
            web_one_way_ms,
            web_one_way_ms + 50
        );
        ensure!(
            web_stop_ts >= web_completed_ts
                && web_settle_delay >= web_one_way_ms
                && web_settle_delay <= web_one_way_ms + 50,
            "Phase 6 WebUI Bound 4 VIOLATION: t_stop_becomes_send - t_agent_done = {web_settle_delay}ms (expected {}..={})",
            web_one_way_ms,
            web_one_way_ms + 50
        );

        // Phase 6a-2: Verify `if_none_match` (`unchanged: true`, `<= 160B`) on WebUI reconnect
        // through real `POST /api/rpc app.state` (kills Sabotage P7B in `multihost_ui_interaction`!).
        web.set_wan_latency(world, 20, 20);
        web.pump_until(world, 5_000, true, |sess, _| {
            Ok(!sess.has_in_flight_or_pending())
        })?;
        web.refresh_server_snapshot_world(world)?;
        let (web_inm_unchanged, web_inm_bytes) =
            web.refresh_server_snapshot_if_changed_world(world)?;
        ensure!(
            web_inm_unchanged && web_inm_bytes <= 160,
            "Phase 6a-2 WebUI P7B VIOLATION: if_none_match expected unchanged=true & <=160B, got unchanged={web_inm_unchanged}, bytes={web_inm_bytes}"
        );

        // Phase 6a-3: Mounted WebUI concurrent entity edits (`dispatch_complete_concurrent`) over
        // 1.5s WAN RTT -> Card B mutation starts while Card A mutation is STILL in flight with
        // ZERO `"already in progress"` rejection!
        {
            let web_conc_a = world.web_rpc(
                "local-server",
                web.session_token(),
                "card.create",
                json!({
                    "project_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": format!("WebUI Concurrent Card A {seed}"),
                }),
            )?["id"]
                .as_str()
                .context("web_conc_a id missing")?
                .to_owned();
            let web_conc_b = world.web_rpc(
                "local-server",
                web.session_token(),
                "card.create",
                json!({
                    "project_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": format!("WebUI Concurrent Card B {seed}"),
                }),
            )?["id"]
                .as_str()
                .context("web_conc_b id missing")?
                .to_owned();
            web.refresh_server_snapshot_world(world)?;
            web.set_wan_latency(world, 1_500, 1_500);
            {
                let cid_a = web_conc_a.clone();
                web.act(move |ui, _| canban_ui::presenter::move_card(ui, &cid_a, "review"))?;
            }
            web.step_world(world, false)?;
            ensure!(
                web.in_flight_count() >= 1,
                "Phase 6a-3 WebUI: expected Card A card.move in flight over 1.5s WAN"
            );
            {
                let cid_b = web_conc_b.clone();
                web.act(move |ui, _| {
                    canban_ui::presenter::move_card(ui, &cid_b, "review");
                })?;
            }
            web.step_world(world, false)?;
            let web_conc_err = web.read(|ui, _| ui.operation_error.get_untracked())?;
            ensure!(
                web_conc_err.is_empty() && web.in_flight_count() >= 2,
                "Phase 6a-3 WebUI concurrent edit VIOLATION: err={web_conc_err:?}, in_flight={}",
                web.in_flight_count()
            );
            web.pump_until(world, 10_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending())
            })?;
            let snap_conc = world.server("local-server").unwrap().snapshot()?;
            ensure!(
                snap_conc
                    .cards
                    .iter()
                    .any(|c| c.id == web_conc_a && c.stage == "review")
                    && snap_conc
                        .cards
                        .iter()
                        .any(|c| c.id == web_conc_b && c.stage == "review"),
                "Phase 6a-3 WebUI concurrent card moves did not both commit on local-server"
            );
        }

        // Phase 6b: WebUI Offline Queuing (`chat.cancel`, `chat.send`, `chat.steer`,
        // `chat.thread.create`, `card.move`, and REAL mounted-button `action.resolve`) +
        // JSON `localStorage` Reload + FIFO Reconnect Flush with 0 Duplicates & 0 Spurious Turns!
        web.set_wan_latency(world, 20, 20);
        let web_perm_tid = world.web_rpc(
            "local-server",
            web.session_token(),
            "chat.thread.create",
            json!({
                "scope_id": canban_types::GLOBAL_PROJECT_ID,
                "title": "WebUI Offline Action Resolve Thread",
            }),
        )?["thread"]["id"]
            .as_str()
            .context("web_perm_tid missing")?
            .to_owned();
        if let Some(acp) = world.acp("local-server") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Permission approved via WebUI offline outbox!" }
                })],
                permission_request: Some(SimAcpPermissionSpec::default()),
                ..SimAcpScriptedTurn::default()
            });
        }
        let _ = world.web_rpc(
            "local-server",
            web.session_token(),
            "chat.send",
            json!({
                "thread_id": web_perm_tid,
                "client_request_key": format!("web-perm-trigger-{seed}"),
                "text": "Request permission for offline resolve",
                "trigger_turn": true,
            }),
        )?;
        let web_action_id = {
            let mut found = None;
            world.wait_until(5_000, |w| {
                let snap = w.server("local-server").unwrap().snapshot()?;
                if let Some(pa) = snap
                    .pending_actions
                    .iter()
                    .find(|a| a.thread_id == web_perm_tid && a.status.is_open())
                {
                    found = Some(pa.id.clone());
                    return Ok(true);
                }
                Ok(false)
            })?;
            found.context("web_action_id missing")?
        };
        web.refresh_server_snapshot_world(world)?;
        // Navigate mounted WebUI to `web_perm_tid` so the REAL `"Allow once"` button is mounted,
        // then go offline and click the REAL mounted `"Allow once"` button (verifying #84-2!).
        {
            let tid = web_perm_tid.clone();
            web.act(move |_, st| {
                st.pop();
                st.push_chat(tid);
            })?;
        }
        web.pump_until(world, 5_000, true, |sess, _| {
            Ok(
                !sess.has_in_flight_or_pending()
                    && sess.mounted.find_button("Allow once").is_some(),
            )
        })?;
        web.set_offline(world, true)?;
        let t_web_off = world.now_ms();
        // Click REAL mounted `"Allow once"` button while offline (asserts NOT disabled!).
        web.press_enabled_button("Allow once")?;
        web.step_world(world, false)?;
        let web_off_tid = format!("thread:conv-webui-offline-{seed}");
        {
            let mut eng = web.engine().lock().unwrap();
            let _ = eng
                .try_enqueue_offline(
                    "chat.thread.create",
                    &json!({
                        "thread_id": web_off_tid,
                        "scope_id": canban_types::GLOBAL_PROJECT_ID,
                        "title": "WebUI Offline Created Thread",
                    }),
                    t_web_off + 1,
                )
                .context("chat.thread.create must queue offline")??;
            let _ = eng
                .try_enqueue_offline(
                    "chat.send",
                    &json!({
                        "thread_id": web_off_tid,
                        "client_request_key": format!("webui-off-send-{seed}"),
                        "text": "WebUI offline send msg",
                        "trigger_turn": false,
                    }),
                    t_web_off + 2,
                )
                .context("chat.send must queue offline")??;
            let _ = eng
                .try_enqueue_offline(
                    "chat.steer",
                    &json!({
                        "thread_id": web_off_tid,
                        "client_request_key": format!("webui-off-steer-{seed}"),
                        "text": "WebUI offline steer msg",
                    }),
                    t_web_off + 3,
                )
                .context("chat.steer must queue offline")??;
            let _ = eng
                .try_enqueue_offline(
                    "chat.cancel",
                    &json!({ "thread_id": web_off_tid }),
                    t_web_off + 4,
                )
                .context("chat.cancel must queue offline")??;
            let _ = eng
                .try_enqueue_offline(
                    "card.move",
                    &json!({
                        "card_id": web_card_id,
                        "stage": "review",
                        "revision": web_card_rev,
                    }),
                    t_web_off + 5,
                )
                .context("card.move must queue offline")??;
            // Verify `ChatCancel` suppressed `trigger_turn` on the queued `ChatSteer` op (P4A)!
            let outbox_raw = eng
                .export_outbox_json()
                .context("Phase 6b export_outbox_json missing")?;
            let outbox_val: Value = serde_json::from_str(&outbox_raw)?;
            let steer_suppressed = outbox_val["outbox"]["ops"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|op| {
                    op["kind"].as_str() == Some("chat_steer")
                        && op["params"]["thread_id"].as_str() == Some(web_off_tid.as_str())
                        && op["params"]["trigger_turn"].as_bool() == Some(false)
                });
            ensure!(
                steer_suppressed,
                "Phase 6b P4A VIOLATION: queued chat.steer for {web_off_tid} must have trigger_turn=false after chat.cancel! outbox={outbox_val}"
            );
        }
        web.push_projected_snapshot_to_ui(world.now_ms())?;
        // Assert t=0ms optimistic projection in `ui.snapshot` AND server STILL holds action Open while offline!
        let (off_thread_projected, off_card_moved, off_err) = {
            let tid = web_off_tid.clone();
            let cid = web_card_id.clone();
            web.read(move |ui, _| {
                let snap = ui.snapshot.get_untracked();
                (
                    snap.chat_threads.iter().any(|t| t.id == tid),
                    snap.cards
                        .iter()
                        .any(|c| c.id == cid && c.stage == "review"),
                    ui.operation_error.get_untracked(),
                )
            })?
        };
        ensure!(
            off_thread_projected && off_card_moved && off_err.is_empty(),
            "Phase 6b WebUI offline optimistic projection failed: thread={off_thread_projected}, card={off_card_moved}, err={off_err:?}"
        );
        ensure!(
            world
                .server("local-server")
                .unwrap()
                .snapshot()?
                .pending_actions
                .iter()
                .any(|a| a.id == web_action_id && a.status.is_open()),
            "Phase 6b WebUI: offline action.resolve MUST NOT fake-resolve on server before reconnect"
        );
        // Simulate browser reload (`localStorage` JSON export/import)!
        let (restored_outbox, restored_cache) = web.simulate_browser_reload(world.now_ms())?;
        ensure!(
            restored_outbox && restored_cache && web.engine().lock().unwrap().pending_count() == 6,
            "Phase 6b WebUI reload lost outbox/cache: outbox={restored_outbox}, cache={restored_cache}, pending={}",
            web.engine().lock().unwrap().pending_count()
        );
        // Record ACP telemetry count BEFORE healing partition so we assert 0 new ACP turns
        // spawned on `web_off_tid` (kills Sabotage P4A!).
        let prompts_before_web_off_flush =
            world.acp("local-server").unwrap().prompt_telemetry().len();
        // Reconnect and flush all 6 offline mutations FIFO through real `canban-web` `/api/rpc`!
        web.set_offline(world, false)?;
        web.pump_until(world, 10_000, true, |sess, _| {
            Ok(!sess.has_in_flight_or_pending())
        })?;
        world.heal_and_quiesce(10_000)?;
        let prompts_after_web_off_flush = world.acp("local-server").unwrap().prompt_telemetry();
        let web_off_turns_spawned = prompts_after_web_off_flush
            .iter()
            .filter(|t| t.thread_id.as_deref() == Some(web_off_tid.as_str()))
            .count();
        ensure!(
            web_off_turns_spawned == 0
                && prompts_after_web_off_flush.len() == prompts_before_web_off_flush,
            "Phase 6b P4A VIOLATION: offline chat.steer + chat.cancel spawned {web_off_turns_spawned} ACP turns for {web_off_tid} (before={prompts_before_web_off_flush}, after={})",
            prompts_after_web_off_flush.len()
        );
        // Return mounted WebUI back to `web_tid` for Phase 8b monotonic merge testing.
        {
            let tid = web_tid.clone();
            web.act(move |_, st| {
                st.pop();
                st.push_chat(tid);
            })?;
        }
        web.pump_until(world, 5_000, true, |sess, _| {
            Ok(!sess.has_in_flight_or_pending())
        })?;
        let srv_snap_after_web = world.server("local-server").unwrap().snapshot()?;
        ensure!(
            srv_snap_after_web
                .cards
                .iter()
                .any(|c| c.id == web_card_id && c.stage == "review")
                && srv_snap_after_web
                    .chat_threads
                    .iter()
                    .any(|t| t.id == web_off_tid)
                && !srv_snap_after_web
                    .pending_actions
                    .iter()
                    .any(|a| a.id == web_action_id && a.status.is_open()),
            "Phase 6b WebUI: offline mutations (card.move, thread.create, action.resolve) did not land cleanly after reconnect"
        );
        world.hit("multihost_ui.webui_mounted_sync_engine_and_wan_bounds");

        // Phase 6c (R1 Hotfix P0 DST Oracle): E2E Mobile WebUI over slow 4s–10s WAN RTT.
        // Verifies:
        //   1. Online `optimistic_online` `chat.send` keeps `pending_turns` ("Thinking…") & Stop
        //      active across slow WAN RTT and NEVER flashes the offline `"Queued"` pill.
        //   2. `presenter::refresh()` AND `optimistic_online` `card.create` preserve live
        //      `WebNetworkHealth` (`rtt_ms >= 2_500`, `"Slow · …"`, non-`"Never"` `Last synced`,
        //      `pending_mutations`, and `Offline` state) in `ui.hosts` & `MobileSheet::NetworkSync`.
        {
            let slow_one_way_ms = 2_500 + (seed % 3) * 1_000; // 5.0s..=9.0s RTT
            web.set_wan_latency(world, slow_one_way_ms, slow_one_way_ms);
            if let Some(acp) = world.acp("local-server") {
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "SlowWanChunk-" }
                        }),
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "SlowWanDone" }
                        }),
                    ],
                    inter_chunk_delay_ms: 120,
                    ..SimAcpScriptedTurn::default()
                });
            }

            web.type_composer("Slow WAN optimistic online message")?;
            web.press("Send")?;
            // Step once so `optimistic_online: true` receipt settles in `mobile/chats.rs` while
            // the real outbox HTTP `chat.send` RPC is still flying over slow 7s–10s WAN!
            web.step_world(world, true)?;
            let (slow_pending_live, slow_marked_offline, slow_has_stop, slow_has_queued_pill) = {
                let tid = web_tid.clone();
                let (pending, off_queued) = web.read(move |ui, _| {
                    (
                        ui.chats
                            .pending_turns
                            .with_untracked(|m| m.contains_key(&tid)),
                        ui.chats
                            .offline_queued_messages
                            .with_untracked(|m| m.get(&tid).is_some_and(|s| !s.is_empty())),
                    )
                })?;
                (
                    pending,
                    off_queued,
                    web.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
                    web.mounted.text("Queued"),
                )
            };
            ensure!(
                slow_pending_live && !slow_marked_offline && slow_has_stop && !slow_has_queued_pill,
                "Phase 6c WebUI slow-WAN optimistic_online chat.send VIOLATION: \
                 pending_turns={slow_pending_live}, offline_queued_messages={slow_marked_offline}, \
                 stop_btn={slow_has_stop}, queued_pill={slow_has_queued_pill}"
            );

            // Wait for slow WAN turn completion so `WebNetworkHealth` records real slow RTT.
            web.pump_until(world, 60_000, true, |sess, _| {
                let tid = web_tid.clone();
                let pending_cleared = sess.read(move |ui, _| {
                    ui.chats
                        .pending_turns
                        .with_untracked(|m| !m.contains_key(&tid))
                })?;
                Ok(sess.mounted.text("SlowWanDone")
                    && pending_cleared
                    && !sess.has_in_flight_or_pending())
            })?;

            // Trigger a full WAN `app.state` refresh so EWMA RTT crosses `>= 2_500ms` (Degraded).
            web.trigger_presenter_refresh()?;
            web.pump_until(world, 30_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending())
            })?;

            // Dispatch an `optimistic_online` `card.create` AND invoke real `presenter::refresh()`
            // while the slow WAN mutation is in flight!
            let slow_card_title = format!("Slow WAN Optimistic Card {seed}");
            {
                let title = slow_card_title.clone();
                web.act(move |ui, _| {
                    canban_ui::presenter::dispatch(
                        ui,
                        "card.create",
                        json!({
                            "project_id": canban_types::GLOBAL_PROJECT_ID,
                            "title": title,
                            "body": "Created over slow WAN",
                        }),
                    );
                })?;
            }
            web.step_world(world, true)?;
            web.trigger_presenter_refresh()?;

            // Open `MobileSheet::NetworkSync` and inspect BOTH `ui.hosts` and rendered sheet text.
            web.act(|_, st| {
                st.open_sheet(canban_ui::mobile::MobileSheet::NetworkSync);
            })?;
            web.pump()?;

            let (host_rtt, host_synced, host_pending) = web.read(|ui, _| {
                let hosts = ui.hosts.get_untracked();
                let h = hosts.first().cloned();
                let rtt = h.as_ref().and_then(|s| match s.connection {
                    HostConnectionState::Connected { rtt_ms, .. } => Some(rtt_ms),
                    _ => None,
                });
                let synced = h.as_ref().and_then(|s| s.last_synced_at);
                let pending = h.as_ref().map_or(0, |s| s.pending_mutations);
                (rtt, synced, pending)
            })?;
            let sheet_shows_slow = web.mounted.text("Slow ·");
            let sheet_shows_never = web.mounted.text("Never");
            let sheet_shows_zero_ms = web.mounted.text("0ms");
            let sheet_shows_latency = host_rtt.is_some_and(|r| web.mounted.text(&format!("{r}ms")));
            ensure!(
                host_rtt.is_some_and(|r| r >= 2_500)
                    && host_synced.is_some()
                    && host_pending >= 1
                    && sheet_shows_slow
                    && !sheet_shows_never
                    && !sheet_shows_zero_ms
                    && sheet_shows_latency,
                "Phase 6c WebUI slow-WAN NetworkSync health clobber VIOLATION after \
                 optimistic_online card.create + presenter::refresh(): \
                 rtt={host_rtt:?}, last_synced_at={host_synced:?}, pending={host_pending}, \
                 sheet_slow={sheet_shows_slow}, sheet_never={sheet_shows_never}, \
                 sheet_0ms={sheet_shows_zero_ms}, sheet_latency={sheet_shows_latency}"
            );

            // Let the slow WAN `card.create` + refresh settle, then verify `presenter::refresh()`
            // STILL preserves real `rtt_ms >= 2_500` & `last_synced_at` and card landed on server.
            web.pump_until(world, 60_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending())
            })?;
            web.trigger_presenter_refresh()?;
            let (settled_rtt, settled_synced) = web.read(|ui, _| {
                let hosts = ui.hosts.get_untracked();
                let h = hosts.first().cloned();
                let rtt = h.as_ref().and_then(|s| match s.connection {
                    HostConnectionState::Connected { rtt_ms, .. } => Some(rtt_ms),
                    _ => None,
                });
                (rtt, h.as_ref().and_then(|s| s.last_synced_at))
            })?;
            ensure!(
                settled_rtt.is_some_and(|r| r >= 2_500) && settled_synced.is_some(),
                "Phase 6c WebUI settled presenter::refresh() clobbered health: \
                 rtt={settled_rtt:?}, last_synced_at={settled_synced:?}"
            );
            let srv_after_slow = world.server("local-server").unwrap().snapshot()?;
            ensure!(
                srv_after_slow
                    .cards
                    .iter()
                    .any(|c| c.title == slow_card_title),
                "Phase 6c WebUI optimistic_online card.create did not land on local-server"
            );

            // Verify `Offline` state also survives `presenter::refresh()` without clobbering to Connected.
            web.set_offline(world, true)?;
            web.trigger_presenter_refresh()?;
            let offline_preserved = web.read(|ui, _| {
                ui.hosts
                    .get_untracked()
                    .iter()
                    .any(|h| matches!(h.connection, HostConnectionState::Offline { .. }))
            })?;
            ensure!(
                offline_preserved,
                "Phase 6c WebUI Offline connection state was clobbered by presenter::refresh()"
            );

            web.act(|_, st| st.close_sheet())?;
            web.set_wan_latency(world, 20, 20);
            web.set_offline(world, false)?;
            web.pump_until(world, 5_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending())
            })?;
            world.hit("multihost_ui.webui_slow_wan_health_and_optimistic_online_chat");
        }

        // =====================================================================
        // PHASE 7 (Items #4 & #8): Strict Zero-Extra-Delay Virtual-Clock Bounds
        //   on Desktop & Native Mobile (`include_host_events = true`) +
        //   Queue Auto-Drain, Stop-Suppresses-Drain, Dropped-ACK Dedup,
        //   Mobile Re-Entry Unique Key, & Offline `action.resolve`
        // =====================================================================
        let phase7_one_way = 750 + (seed % 3) * 250;
        let phase7_tid = world.client_call(
            "chat.thread.create",
            json!({
                "host_id": "devpc",
                "scope_id": devpc_proj,
                "title": "Phase 7 Strict Timing Thread",
            }),
            Some(&local_proj),
        )?["thread"]["id"]
            .as_str()
            .context("phase7_tid missing")?
            .to_owned();
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.heal_and_quiesce(10_000)?;
        s.sync_world_snapshot(world)?;
        ms.sync_world_snapshot(world)?;

        // Open `phase7_tid` on Desktop and drain initial load.
        {
            let tid = phase7_tid.clone();
            s.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        s.pump_until(world, 10_000, true, |sess, _| {
            let tid = phase7_tid.clone();
            sess.read(move |ui| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
            })
        })?;
        s.clear_rpc_log();

        // Set WAN latency (`phase7_one_way` in 750..=1750ms) and enqueue Turn 1 (3 chunks) + Turn 2 (queued follow-up)!
        world.set_link_latency(
            PRIMARY_CLIENT,
            "devpc",
            Duration::from_millis(phase7_one_way),
        );
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "DeskBoundChunk1-" }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "DeskBoundChunk2-" }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "DeskBoundChunk3" }
                    }),
                ],
                inter_chunk_delay_ms: 140,
                ..SimAcpScriptedTurn::default()
            });
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "DeskQueuedAutoDrainedOK" }
                })],
                ..SimAcpScriptedTurn::default()
            });
        }
        let t_desk_send = world.now_ms();
        s.act(|ui| {
            ui.chats
                .draft
                .set("Desktop Turn 1 for strict bounds".into());
            chats_state::send_message(ui);
        })?;
        ensure!(
            world.now_ms() == t_desk_send && s.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
            "Phase 7 Desktop Bound 1: Stop button must appear at t=0ms"
        );
        // Queue a follow-up message immediately at t=0ms!
        s.act(|ui| {
            ui.chats
                .draft
                .set("Desktop queued auto-drain followup".into());
        })?;
        s.press_prefix("Queue (")?;
        ensure!(
            world.now_ms() == t_desk_send,
            "Phase 7 Desktop Bound 1: Queue must complete at t=0ms"
        );

        let mut t_dc1: Option<u64> = None;
        let mut t_dc2: Option<u64> = None;
        let mut t_dc3: Option<u64> = None;
        let mut t_followup_dispatched: Option<u64> = None;
        let sends_before_drain = s.rpc_count("chat.send") + s.queued_rpc_count("chat.send");
        s.pump_until(world, 30_000, true, |sess, w| {
            let now = w.now_ms();
            if t_dc1.is_none() && sess.mounted.text("DeskBoundChunk1-") {
                t_dc1 = Some(now);
            }
            if t_dc2.is_none() && sess.mounted.text("DeskBoundChunk2-") {
                t_dc2 = Some(now);
            }
            if t_dc3.is_none() && sess.mounted.text("DeskBoundChunk3") {
                t_dc3 = Some(now);
            }
            let total_sends = sess.rpc_count("chat.send") + sess.queued_rpc_count("chat.send");
            if t_followup_dispatched.is_none() && total_sends > sends_before_drain {
                t_followup_dispatched = Some(now);
            }
            Ok(sess.mounted.text("DeskQueuedAutoDrainedOK"))
        })?;
        let devpc_tels: Vec<_> = world
            .acp("devpc")
            .context("devpc acp missing")?
            .prompt_telemetry()
            .into_iter()
            .filter(|t| t.thread_id.as_deref() == Some(phase7_tid.as_str()))
            .collect();
        ensure!(
            devpc_tels.len() >= 2,
            "Phase 7 Desktop: expected >= 2 ACP prompt telemetry records (Turn 1 + auto-drained Turn 2), got {}",
            devpc_tels.len()
        );
        let dtel1 = &devpc_tels[0];
        let desk_agent_delay = dtel1.prompt_received_at_ms.saturating_sub(t_desk_send);
        let dc1_delay = t_dc1.unwrap().saturating_sub(dtel1.chunk_emitted_at_ms[0]);
        let dc2_delay = t_dc2.unwrap().saturating_sub(dtel1.chunk_emitted_at_ms[1]);
        let dc3_delay = t_dc3.unwrap().saturating_sub(dtel1.chunk_emitted_at_ms[2]);
        let drain_delay = t_followup_dispatched
            .context("Desktop queued follow-up did not auto-dispatch on turn settle")?
            .saturating_sub(dtel1.completed_at_ms.unwrap());
        ensure!(
            desk_agent_delay <= phase7_one_way + 50,
            "Phase 7 Desktop Bound 2 VIOLATION: t_agent_received - t_user_send = {desk_agent_delay}ms > {}",
            phase7_one_way + 50
        );
        ensure!(
            dc1_delay <= phase7_one_way + 50
                && dc2_delay <= phase7_one_way + 50
                && dc3_delay <= phase7_one_way + 50,
            "Phase 7 Desktop Bound 3 VIOLATION: chunk delays ({dc1_delay}ms, {dc2_delay}ms, {dc3_delay}ms) > {}",
            phase7_one_way + 50
        );
        ensure!(
            drain_delay <= phase7_one_way + 50,
            "Phase 7 Desktop Bound 4 VIOLATION: t_queued_followup_dispatched - t_agent_done = {drain_delay}ms > {}",
            phase7_one_way + 50
        );

        // Phase 7b: 1-RTT Stop window MUST NOT fire queued auto-drain!
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(200));
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "StopWindowTurnRunning..." }
                })],
                permission_request: Some(SimAcpPermissionSpec::default()),
                ..SimAcpScriptedTurn::default()
            });
        }
        s.act(|ui| {
            ui.chats
                .draft
                .set("Turn to cancel while followup queued".into());
            chats_state::send_message(ui);
        })?;
        s.pump_until(world, 5_000, true, |sess, _| {
            Ok(sess.mounted.text("StopWindowTurnRunning..."))
        })?;
        s.act(|ui| {
            ui.chats.draft.set("Must NOT auto-drain after Stop".into());
        })?;
        s.press_prefix("Queue (")?;
        let prompts_at_stop = world.acp("devpc").unwrap().prompt_telemetry().len();
        s.press(composer_ui::STOP_TOOLTIP)?;
        s.pump_until(world, 10_000, true, |_, w| {
            let snap = w.server("devpc").unwrap().snapshot()?;
            Ok(!snap
                .acp_sessions
                .iter()
                .any(|sess| sess.thread_id == phase7_tid && sess.state.is_active()))
        })?;
        for _ in 0..20 {
            s.step_world(world, true)?;
        }
        let (remaining_q_len, prompts_after_stop) = {
            let tid = phase7_tid.clone();
            let q = s.read(move |ui| {
                ui.chats
                    .queued_messages
                    .with_untracked(|m| m.get(&tid).map_or(0, Vec::len))
            })?;
            (q, world.acp("devpc").unwrap().prompt_telemetry().len())
        };
        ensure!(
            remaining_q_len == 1 && prompts_after_stop == prompts_at_stop,
            "Phase 7b VIOLATION: Stop window auto-drained queued follow-up! queued={remaining_q_len}, prompts_before={prompts_at_stop}, prompts_after={prompts_after_stop}"
        );
        {
            let tid = phase7_tid.clone();
            s.act(move |ui| chats_state::remove_queued_head(ui, tid))?;
        }

        // Phase 7c: Mounted Desktop `queued_messages` dropped-ACK retry (`queue_items_request_key`
        // reuse + 0 duplicate ACP prompts — kills Sabotage P5B!) AND `#85-8` content-fingerprint reset!
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(20));
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "QueueDropAckBaseTurnDone" }
                })],
                inter_chunk_delay_ms: 80,
                ..SimAcpScriptedTurn::default()
            });
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "QueueDropAckFollowupCommittedOnce" }
                })],
                ..SimAcpScriptedTurn::default()
            });
        }
        let prompts_before_7c = world.acp("devpc").unwrap().prompt_telemetry().len();
        s.clear_rpc_log();
        s.act(|ui| {
            ui.chats
                .draft
                .set("Base turn before queued drop-ACK".into());
            chats_state::send_message(ui);
        })?;
        s.act(|ui| {
            ui.chats
                .draft
                .set("Queued follow-up with dropped ACK".into());
        })?;
        s.press_prefix("Queue (")?;
        // Wait until the first `chat.send` (base turn) completes so `drop_next_chat_send_ack`
        // specifically drops the ACK of the auto-drained queued follow-up!
        s.pump_until(world, 5_000, true, |sess, _| {
            Ok(sess.completed_rpcs.iter().any(|r| r.method == "chat.send"))
        })?;
        s.drop_next_chat_send_ack = true;
        // Wait until the auto-drained queued `chat.send` suffers the dropped ACK, Desktop restores
        // the queued item, and either Desktop auto-drain retries it or we trigger `steer_queue`!
        let mut saw_restored_or_retried = false;
        s.pump_until(world, 10_000, true, |sess, _| {
            let queued_sends = sess
                .rpc_log
                .iter()
                .filter(|r| {
                    matches!(r.method, "chat.send" | "chat.steer")
                        && r.params["text"].as_str() == Some("Queued follow-up with dropped ACK")
                })
                .count();
            let tid = phase7_tid.clone();
            let q_len = sess.read(move |ui| {
                ui.chats
                    .queued_messages
                    .with_untracked(|m| m.get(&tid).map_or(0, Vec::len))
            })?;
            if queued_sends >= 2 && q_len == 0 && sess.in_flight.is_empty() {
                saw_restored_or_retried = true;
                return Ok(true);
            }
            Ok(!sess.drop_next_chat_send_ack
                && queued_sends == 1
                && q_len == 1
                && sess.mounted.text("QueueDropAckFollowupCommittedOnce")
                && sess.in_flight.is_empty())
        })?;
        if !saw_restored_or_retried {
            let tid = phase7_tid.clone();
            s.act(move |ui| chats_state::steer_queue(ui, tid))?;
            s.pump_until(world, 10_000, true, |sess, _| {
                let tid = phase7_tid.clone();
                let q_len = sess.read(move |ui| {
                    ui.chats
                        .queued_messages
                        .with_untracked(|m| m.get(&tid).map_or(0, Vec::len))
                })?;
                Ok(q_len == 0
                    && sess.in_flight.is_empty()
                    && sess.driver.lock().requests.is_empty())
            })?;
        }
        let queued_keys: Vec<String> = s
            .rpc_log
            .iter()
            .filter(|r| {
                matches!(r.method, "chat.send" | "chat.steer")
                    && r.params["text"].as_str() == Some("Queued follow-up with dropped ACK")
            })
            .filter_map(|r| r.params["client_request_key"].as_str().map(str::to_owned))
            .collect();
        let prompts_after_7c = world.acp("devpc").unwrap().prompt_telemetry().len();
        ensure!(
            queued_keys.len() >= 2
                && queued_keys[0] == queued_keys[1]
                && prompts_after_7c == prompts_before_7c + 2,
            "Phase 7c P5B VIOLATION: mounted Desktop queued retry minted new key or spawned duplicate ACP prompt! keys={queued_keys:?}, prompts={prompts_before_7c}->{prompts_after_7c} (expected +2)"
        );

        // Phase 7c-2 (#85-8): Content-fingerprint reset after dropped ACK!
        // Drop ACK on `"Hello fingerprint draft"` -> Desktop restores draft -> user edits draft to
        // `"Different prompt after dropped ACK"` -> MUST mint a NEW `client_request_key` and NOT
        // silently drop the new prompt as idempotent!
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "HelloFingerprintCommitted" }
                })],
                ..SimAcpScriptedTurn::default()
            });
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "DifferentPromptDeliveredOK" }
                })],
                ..SimAcpScriptedTurn::default()
            });
        }
        s.drop_next_chat_send_ack = true;
        s.act(|ui| {
            ui.chats.draft.set("Hello fingerprint draft".into());
            chats_state::send_message(ui);
        })?;
        s.pump_until(world, 10_000, true, |sess, _| {
            let draft_now = sess.read(|ui| ui.chats.draft.get_untracked())?;
            Ok(!sess.drop_next_chat_send_ack
                && draft_now == "Hello fingerprint draft"
                && sess.mounted.text("HelloFingerprintCommitted"))
        })?;
        let key_hello = s
            .rpc_log
            .iter()
            .rev()
            .find(|r| {
                r.method == "chat.send"
                    && r.params["text"].as_str() == Some("Hello fingerprint draft")
            })
            .and_then(|r| r.params["client_request_key"].as_str())
            .context("Phase 7c-2: Hello send missing client_request_key")?
            .to_owned();
        // Edit draft to a different prompt and send -> MUST mint a fresh key and execute!
        s.act(|ui| {
            ui.chats
                .draft
                .set("Different prompt after dropped ACK".into());
            chats_state::send_message(ui);
        })?;
        s.pump_until(world, 10_000, true, |sess, _| {
            Ok(sess.mounted.text("DifferentPromptDeliveredOK"))
        })?;
        let key_different = s
            .rpc_log
            .iter()
            .rev()
            .find(|r| {
                r.method == "chat.send"
                    && r.params["text"].as_str() == Some("Different prompt after dropped ACK")
            })
            .and_then(|r| r.params["client_request_key"].as_str())
            .context("Phase 7c-2: Different prompt send missing client_request_key")?
            .to_owned();
        ensure!(
            key_different != key_hello,
            "Phase 7c-2 (#85-8) VIOLATION: editing draft after dropped ACK reused stale client_request_key '{key_hello}'"
        );

        // Phase 7d: Desktop AND Native Mobile REAL mounted-control offline `action.resolve`
        // (proving #84-2 buttons remain enabled while `host_offline` and enqueue into Outbox!).
        let desk_perm_tid = world.client_call(
            "chat.thread.create",
            json!({
                "host_id": "devpc",
                "scope_id": devpc_proj,
                "title": "Desktop Offline Action Resolve Thread",
            }),
            Some(&local_proj),
        )?["thread"]["id"]
            .as_str()
            .context("desk_perm_tid missing")?
            .to_owned();
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Desktop offline action resolved cleanly!" }
                })],
                permission_request: Some(SimAcpPermissionSpec::default()),
                ..SimAcpScriptedTurn::default()
            });
        }
        let _ = world.client_call(
            "chat.send",
            json!({
                "thread_id": desk_perm_tid,
                "client_request_key": format!("desk-perm-trigger-{seed}"),
                "text": "Trigger permission on devpc",
                "trigger_turn": true,
            }),
            Some(&local_proj),
        )?;
        let devpc_action_id = {
            let mut found = None;
            world.wait_until(10_000, |w| {
                let snap = w.server("devpc").unwrap().snapshot()?;
                if let Some(pa) = snap
                    .pending_actions
                    .iter()
                    .find(|a| a.thread_id == desk_perm_tid && a.status.is_open())
                {
                    found = Some(pa.id.clone());
                    return Ok(true);
                }
                Ok(false)
            })?;
            found.context("devpc_action_id missing")?
        };
        world.heal_and_quiesce(10_000)?;
        s.sync_world_snapshot(world)?;
        {
            let tid = desk_perm_tid.clone();
            s.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        s.pump_until(world, 5_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.find_button("Allow once").is_some())
        })?;
        world.partition(PRIMARY_CLIENT, "devpc");
        world.client_reconnect(Some("devpc"))?;
        world.wait_until(10_000, |w| {
            Ok(w.client_host_summaries()
                .into_iter()
                .any(|h| h.id == "devpc" && !h.is_connected()))
        })?;
        s.sync_world_snapshot(world)?;
        // Click REAL mounted Desktop `"Allow once"` button while `devpc` is `host_offline`!
        s.press_enabled_button("Allow once")?;
        s.pump_until(world, 5_000, false, |sess, w| {
            Ok(sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && w.client_sync_items()
                    .iter()
                    .any(|it| it.host_id == "devpc" && it.card_id == devpc_action_id))
        })?;
        ensure!(
            world
                .server("devpc")
                .unwrap()
                .snapshot()?
                .pending_actions
                .iter()
                .any(|a| a.id == devpc_action_id && a.status.is_open()),
            "Phase 7d: offline Desktop action.resolve MUST remain Open on devpc until reconnect"
        );
        world.repair(PRIMARY_CLIENT, "devpc");
        world.heal_and_quiesce(20_000)?;
        ensure!(
            !world
                .server("devpc")
                .unwrap()
                .snapshot()?
                .pending_actions
                .iter()
                .any(|a| a.id == devpc_action_id && a.status.is_open()),
            "Phase 7d: Desktop offline action.resolve did not resolve on devpc after reconnect"
        );
        // Restore Desktop back to `phase7_tid` for subsequent phases.
        {
            let tid = phase7_tid.clone();
            s.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        s.pump_until(world, 5_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;

        // Phase 7d-2: Native Mobile REAL mounted-control offline `action.resolve`!
        {
            let mob_perm_tid = world.client_call(
                "chat.thread.create",
                json!({
                    "host_id": "devpc",
                    "scope_id": devpc_proj,
                    "title": "Mobile Offline Action Resolve Thread",
                }),
                Some(&local_proj),
            )?["thread"]["id"]
                .as_str()
                .context("mob_perm_tid missing")?
                .to_owned();
            if let Some(acp) = world.acp("devpc") {
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Mobile offline action resolved cleanly!" }
                    })],
                    permission_request: Some(SimAcpPermissionSpec::default()),
                    ..SimAcpScriptedTurn::default()
                });
            }
            let _ = world.client_call(
                "chat.send",
                json!({
                    "thread_id": mob_perm_tid,
                    "client_request_key": format!("mob-perm-trigger-{seed}"),
                    "text": "Trigger permission on devpc for Mobile",
                    "trigger_turn": true,
                }),
                Some(&local_proj),
            )?;
            let mob_action_id = {
                let mut found = None;
                world.wait_until(10_000, |w| {
                    let snap = w.server("devpc").unwrap().snapshot()?;
                    if let Some(pa) = snap
                        .pending_actions
                        .iter()
                        .find(|a| a.thread_id == mob_perm_tid && a.status.is_open())
                    {
                        found = Some(pa.id.clone());
                        return Ok(true);
                    }
                    Ok(false)
                })?;
                found.context("mob_action_id missing")?
            };
            world.heal_and_quiesce(10_000)?;
            ms.sync_world_snapshot(world)?;
            {
                let tid = mob_perm_tid.clone();
                ms.act(move |_, st| {
                    st.pop();
                    st.push_chat(tid);
                })?;
            }
            ms.pump_until(world, 5_000, true, |sess, _| {
                Ok(sess.in_flight.is_empty()
                    && sess.driver.lock().requests.is_empty()
                    && sess.mounted.find_button("Allow once").is_some())
            })?;
            world.partition(PRIMARY_CLIENT, "devpc");
            world.client_reconnect(Some("devpc"))?;
            world.wait_until(10_000, |w| {
                Ok(w.client_host_summaries()
                    .into_iter()
                    .any(|h| h.id == "devpc" && !h.is_connected()))
            })?;
            ms.sync_world_snapshot(world)?;
            // Click REAL mounted Native Mobile `"Allow once"` button while `host_offline`!
            ms.press_enabled_button("Allow once")?;
            ms.pump_until(world, 5_000, false, |sess, w| {
                Ok(sess.in_flight.is_empty()
                    && sess.driver.lock().requests.is_empty()
                    && w.client_sync_items()
                        .iter()
                        .any(|it| it.host_id == "devpc" && it.card_id == mob_action_id))
            })?;
            ensure!(
                world
                    .server("devpc")
                    .unwrap()
                    .snapshot()?
                    .pending_actions
                    .iter()
                    .any(|a| a.id == mob_action_id && a.status.is_open()),
                "Phase 7d-2: offline Mobile action.resolve MUST remain Open on devpc until reconnect"
            );
            world.repair(PRIMARY_CLIENT, "devpc");
            world.heal_and_quiesce(20_000)?;
            ensure!(
                !world
                    .server("devpc")
                    .unwrap()
                    .snapshot()?
                    .pending_actions
                    .iter()
                    .any(|a| a.id == mob_action_id && a.status.is_open()),
                "Phase 7d-2: Mobile offline action.resolve did not resolve on devpc after reconnect"
            );
        }

        // Phase 7d-3: Mounted concurrent entity edits (`dispatch_complete_concurrent`) on Desktop
        // AND Native Mobile over 1.5s WAN!
        {
            let conc_card_a = world.client_call(
                "card.create",
                json!({
                    "host_id": "devpc",
                    "project_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": format!("Concurrent Desk/Mob Card A {seed}"),
                }),
                None,
            )?["id"]
                .as_str()
                .context("conc_card_a id missing")?
                .to_owned();
            let conc_card_b = world.client_call(
                "card.create",
                json!({
                    "host_id": "devpc",
                    "project_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": format!("Concurrent Desk/Mob Card B {seed}"),
                }),
                None,
            )?["id"]
                .as_str()
                .context("conc_card_b id missing")?
                .to_owned();
            world.heal_and_quiesce(10_000)?;
            s.sync_world_snapshot(world)?;
            ms.sync_world_snapshot(world)?;
            world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(1_500));

            // Desktop concurrent `card.move` (Card A) + `card.update` (Card B) simultaneously in flight!
            {
                let cid_a = conc_card_a.clone();
                s.act(move |ui| canban_ui::presenter::move_card(ui, &cid_a, "review"))?;
            }
            s.step_world(world, false)?;
            ensure!(
                !s.in_flight.is_empty(),
                "Phase 7d-3 Desktop: expected Card A card.move in flight over 1.5s WAN"
            );
            {
                let cid_b = conc_card_b.clone();
                s.act(move |ui| canban_ui::presenter::hold_auto_merge(ui, &cid_b, 1, true))?;
            }
            s.step_world(world, false)?;
            let desk_conc_err = s.read(|ui| ui.operation_error.get_untracked())?;
            ensure!(
                desk_conc_err.is_empty() && s.in_flight.len() >= 2,
                "Phase 7d-3 Desktop concurrent edit VIOLATION: err={desk_conc_err:?}, in_flight={}",
                s.in_flight.len()
            );
            s.pump_until(world, 15_000, true, |sess, _| {
                Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
            })?;
            // Let `ui-client`'s merged snapshot catch up to Desktop's updated revisions (`rev=2`)
            // before testing Mobile concurrent edits on the same cards!
            world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
            world.heal_and_quiesce(10_000)?;
            world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(1_500));

            // Native Mobile concurrent `card.move` (Card B) + `card.update` (Card A) simultaneously in flight!
            ms.sync_world_snapshot(world)?;
            {
                let cid_b = conc_card_b.clone();
                ms.act(move |ui, _| canban_ui::presenter::move_card(ui, &cid_b, "review"))?;
            }
            ms.step_world(world, false)?;
            ensure!(
                !ms.in_flight.is_empty(),
                "Phase 7d-3 Mobile: expected Card B card.move in flight over 1.5s WAN"
            );
            {
                let cid_a = conc_card_a.clone();
                ms.act(move |ui, _| canban_ui::presenter::hold_auto_merge(ui, &cid_a, 1, true))?;
            }
            ms.step_world(world, false)?;
            let mob_conc_err = ms.read(|ui, _| ui.operation_error.get_untracked())?;
            ensure!(
                mob_conc_err.is_empty() && ms.in_flight.len() >= 2,
                "Phase 7d-3 Mobile concurrent edit VIOLATION: err={mob_conc_err:?}, in_flight={}",
                ms.in_flight.len()
            );
            ms.pump_until(world, 15_000, true, |sess, _| {
                Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
            })?;
            world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
            world.heal_and_quiesce(10_000)?;
            let raw_a = canban_types::unqualified_entity_id(&conc_card_a);
            let raw_b = canban_types::unqualified_entity_id(&conc_card_b);
            let devpc_conc_snap = world.server("devpc").unwrap().snapshot()?;
            ensure!(
                devpc_conc_snap
                    .cards
                    .iter()
                    .any(|c| c.id == raw_a && c.stage == "review" && c.hold_auto_merge)
                    && devpc_conc_snap
                        .cards
                        .iter()
                        .any(|c| c.id == raw_b && c.stage == "review" && c.hold_auto_merge),
                "Phase 7d-3 Desktop/Mobile concurrent edits did not all commit on devpc: {:?}",
                devpc_conc_snap
                    .cards
                    .iter()
                    .filter(|c| c.id == raw_a || c.id == raw_b)
                    .map(|c| (&c.id, &c.stage, c.hold_auto_merge, c.revision))
                    .collect::<Vec<_>>()
            );
        }

        // Phase 7e: Native Mobile (`MobileSimSession`) strict virtual-clock bounds (Item #8)
        // + Mobile thread leave + re-entry + send unique `client_request_key` (Item #4)!
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.heal_and_quiesce(10_000)?;
        ms.sync_world_snapshot(world)?;
        {
            let tid = phase7_tid.clone();
            ms.act(move |_, st| {
                st.pop();
                st.push_chat(tid);
            })?;
        }
        ms.pump_until(world, 10_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        ms.clear_rpc_log();

        world.set_link_latency(
            PRIMARY_CLIENT,
            "devpc",
            Duration::from_millis(phase7_one_way),
        );
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "MobBoundChunk1-" }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "MobBoundChunk2-" }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "MobBoundChunk3" }
                    }),
                ],
                inter_chunk_delay_ms: 140,
                ..SimAcpScriptedTurn::default()
            });
        }
        let t_mob7_send = world.now_ms();
        ms.type_composer("Native Mobile strict virtual-clock send")?;
        ms.press("Send")?;
        ensure!(
            world.now_ms() == t_mob7_send && ms.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
            "Phase 7e Mobile Bound 1: expected Stop button at t=0ms"
        );
        let mut t_mc1: Option<u64> = None;
        let mut t_mc2: Option<u64> = None;
        let mut t_mc3: Option<u64> = None;
        let mut t_mob_stop_to_send: Option<u64> = None;
        ms.pump_until(world, 25_000, true, |sess, w| {
            let now = w.now_ms();
            if t_mc1.is_none() && sess.mounted.text("MobBoundChunk1-") {
                t_mc1 = Some(now);
            }
            if t_mc2.is_none() && sess.mounted.text("MobBoundChunk2-") {
                t_mc2 = Some(now);
            }
            if t_mc3.is_none() && sess.mounted.text("MobBoundChunk3") {
                t_mc3 = Some(now);
            }
            if t_mc3.is_some()
                && t_mob_stop_to_send.is_none()
                && sess.mounted.node(composer_ui::STOP_TOOLTIP).is_none()
            {
                t_mob_stop_to_send = Some(now);
            }
            Ok(t_mob_stop_to_send.is_some())
        })?;
        let mob_tel = world
            .acp("devpc")
            .unwrap()
            .prompt_telemetry()
            .into_iter()
            .rev()
            .find(|t| t.thread_id.as_deref() == Some(phase7_tid.as_str()))
            .context("Phase 7e Mobile: missing SimAcpPromptTelemetry")?;
        let mob_agent_delay = mob_tel.prompt_received_at_ms.saturating_sub(t_mob7_send);
        let mc1_delay = t_mc1
            .unwrap()
            .saturating_sub(mob_tel.chunk_emitted_at_ms[0]);
        let mc2_delay = t_mc2
            .unwrap()
            .saturating_sub(mob_tel.chunk_emitted_at_ms[1]);
        let mc3_delay = t_mc3
            .unwrap()
            .saturating_sub(mob_tel.chunk_emitted_at_ms[2]);
        let mob_settle_delay = t_mob_stop_to_send
            .unwrap()
            .saturating_sub(mob_tel.completed_at_ms.unwrap());
        ensure!(
            mob_agent_delay <= phase7_one_way + 50,
            "Phase 7e Mobile Bound 2 VIOLATION: t_agent_received - t_user_send = {mob_agent_delay}ms > {}",
            phase7_one_way + 50
        );
        ensure!(
            mc1_delay <= phase7_one_way + 50
                && mc2_delay <= phase7_one_way + 50
                && mc3_delay <= phase7_one_way + 50,
            "Phase 7e Mobile Bound 3 VIOLATION: chunk delays ({mc1_delay}ms, {mc2_delay}ms, {mc3_delay}ms) > {}",
            phase7_one_way + 50
        );
        ensure!(
            mob_settle_delay <= phase7_one_way + 50,
            "Phase 7e Mobile Bound 4 VIOLATION: t_stop_becomes_send - t_agent_done = {mob_settle_delay}ms > {}",
            phase7_one_way + 50
        );

        // Mobile thread leave + re-entry + send -> MUST produce a strictly unique `client_request_key` (zero silent drop!)
        let first_mob_key = ms
            .rpc_log
            .iter()
            .rev()
            .find(|r| r.method == "chat.send")
            .and_then(|r| r.params.get("client_request_key"))
            .and_then(Value::as_str)
            .context("Phase 7e: first Mobile send missing client_request_key")?
            .to_owned();
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "MobileReentryDeliveredOK" }
                })],
                ..SimAcpScriptedTurn::default()
            });
        }
        {
            let tid = phase7_tid.clone();
            ms.act(move |_, st| {
                st.pop();
                st.push_chat(tid);
            })?;
        }
        ms.pump_until(world, 10_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        ms.type_composer("Mobile re-entry unique key send")?;
        ms.press("Send")?;
        ms.pump_until(world, 10_000, true, |sess, _| {
            Ok(sess.mounted.text("MobileReentryDeliveredOK"))
        })?;
        let second_mob_key = ms
            .rpc_log
            .iter()
            .rev()
            .find(|r| r.method == "chat.send")
            .and_then(|r| r.params.get("client_request_key"))
            .and_then(Value::as_str)
            .context("Phase 7e: second Mobile send missing client_request_key")?
            .to_owned();
        ensure!(
            second_mob_key != first_mob_key,
            "Phase 7e VIOLATION: Mobile leave + re-entry reused client_request_key '{first_mob_key}'!"
        );
        world.hit("multihost_ui.item4_lifecycle_queue_drain_and_dedup");
        world.hit("multihost_ui.item8_strict_virtual_clock_bounds");

        // =====================================================================
        // PHASE 8 (Items #6 & #7): Randomized Asymmetric WAN Jitter, Delayed
        //   Stale `chat.messages.list` Monotonic Sync (Desktop + Mobile + WebUI),
        //   50-Chunk Streaming Efficiency, & 60s Virtual Idle Zero-RPC Oracle
        // =====================================================================
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(120));
        world.set_link_max_message_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(360));
        world.stream_fault_policy().set_for_host(
            "devpc",
            StreamFaultConfig {
                extra_read_latency_ms: 80,
                extra_write_latency_ms: 25,
                ..StreamFaultConfig::default()
            },
        );
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "AsymmetricWanPart1-" }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "AsymmetricWanPart2" }
                    }),
                ],
                inter_chunk_delay_ms: 100,
                ..SimAcpScriptedTurn::default()
            });
        }
        s.act(|ui| {
            ui.chats
                .draft
                .set("Test asymmetric WAN jitter & spike".into());
            chats_state::send_message(ui);
        })?;
        let mut spiked = false;
        s.pump_until(world, 25_000, true, |sess, w| {
            if !spiked && sess.mounted.text("AsymmetricWanPart1-") {
                spiked = true;
                w.stream_fault_policy().set_for_host(
                    "devpc",
                    StreamFaultConfig {
                        extra_read_latency_ms: 180,
                        extra_write_latency_ms: 40,
                        ..StreamFaultConfig::default()
                    },
                );
            }
            Ok(sess.mounted.text("AsymmetricWanPart2"))
        })?;
        ensure!(spiked, "Phase 8a: mid-stream latency spike did not fire");
        world.stream_fault_policy().clear_for_host("devpc");
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.set_link_max_message_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(10));
        world.heal_and_quiesce(10_000)?;

        // 8b. Delayed out-of-order stale `chat.messages.list` arriving AFTER newer `Completed`
        //     `ChatDelta` MUST NEVER truncate text or rewind status back to `Streaming` across
        //     Desktop, Native Mobile, AND WebUI (`WebSyncEngine` + `ReadCache`)!
        let raw_phase7_tid = canban_types::unqualified_entity_id(&phase7_tid).to_owned();
        // [B-ORACLE] Wait until `devpc` authoritative DB has the completed message before building stale fixture.
        world.wait_until(10_000, |w| {
            let list = w.server("devpc").unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": raw_phase7_tid, "limit": 100 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs.iter().any(|m| {
                m.sender_kind != canban_bots::ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains("AsymmetricWanPart2")
            }))
        })?;
        // [B-ORACLE] Read authoritative server messages to build stale-response regression fixture.
        let devpc_auth_list = world.server_call(
            "devpc",
            "chat.messages.list",
            json!({ "thread_id": raw_phase7_tid, "limit": 100 }),
        )?;
        let latest_devpc_bot =
            serde_json::from_value::<Vec<ChatMessage>>(devpc_auth_list["messages"].clone())?
                .into_iter()
                .rev()
                .find(|m| {
                    m.sender_kind != canban_bots::ChatSenderKind::User
                        && m.status == ChatMessageStatus::Completed
                        && msg_text(m).contains("AsymmetricWanPart2")
                })
                .context("Phase 8b: expected completed AsymmetricWanPart2 message on devpc")?;
        let mut stale_devpc_list = devpc_auth_list.clone();
        if let Some(arr) = stale_devpc_list["messages"].as_array_mut()
            && let Some(entry) = arr
                .iter_mut()
                .find(|v| v["id"].as_str() == Some(latest_devpc_bot.id.as_str()))
        {
            entry["status"] = json!("streaming");
            entry["parts"] = json!([{ "type": "text", "text": "AsymmetricWan" }]);
        }
        // Ensure Desktop holds the Completed `AsymmetricWanPart2` message and has no in-flight
        // fetches BEFORE injecting `stale_chat_list_override`.
        s.pump_until(world, 5_000, true, |sess, _| {
            let tid = phase7_tid.clone();
            let mid = latest_devpc_bot.id.clone();
            let ready = sess.read(move |ui| {
                let syncing = ui
                    .chats
                    .syncing_threads
                    .with_untracked(|set| set.contains(&tid));
                let loaded = ui.chats.threads.with_untracked(|m| {
                    m.get(&tid).is_some_and(|st| {
                        !st.loading
                            && st.messages.iter().any(|msg| {
                                msg.id == mid
                                    && msg.status == ChatMessageStatus::Completed
                                    && msg_text(msg).contains("AsymmetricWanPart2")
                            })
                    })
                });
                loaded && !syncing
            })?;
            Ok(ready && sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        let desk_list_before_8b = s.rpc_count("chat.messages.list");
        s.stale_chat_list_override = Some(stale_devpc_list.clone());
        {
            let tid = phase7_tid.clone();
            s.act(move |ui| {
                ui.chats.threads.update(|m| {
                    if let Some(entry) = m.get_mut(&tid) {
                        entry.highwater_sequence = 0;
                    }
                });
                chats_state::load_thread_messages(ui, tid, false);
            })?;
        }
        s.pump_until(world, 5_000, false, |sess, _| {
            let tid = phase7_tid.clone();
            let (loading, syncing) = sess.read(move |ui| {
                let loading = ui
                    .chats
                    .threads
                    .with_untracked(|m| m.get(&tid).is_some_and(|st| st.loading));
                let syncing = ui
                    .chats
                    .syncing_threads
                    .with_untracked(|set| set.contains(&tid));
                (loading, syncing)
            })?;
            Ok(sess.stale_chat_list_override.is_none()
                && !loading
                && !syncing
                && sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty())
        })?;
        let desk_list_delta_8b = s
            .rpc_count("chat.messages.list")
            .saturating_sub(desk_list_before_8b);
        ensure!(
            desk_list_delta_8b == 1,
            "Phase 8b Desktop MONOTONIC SYNC harness VIOLATION: expected exactly 1 chat.messages.list RPC, got {desk_list_delta_8b}"
        );
        let desk_monotonic_ok = {
            let tid = phase7_tid.clone();
            let mid = latest_devpc_bot.id.clone();
            s.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid).is_some_and(|st| {
                        st.messages.iter().any(|msg| {
                            msg.id == mid
                                && msg.status == ChatMessageStatus::Completed
                                && msg_text(msg).contains("AsymmetricWanPart2")
                        })
                    })
                })
            })?
        };
        ensure!(
            desk_monotonic_ok,
            "Phase 8b Desktop MONOTONIC SYNC VIOLATION: delayed stale chat.messages.list truncated or rewound Completed message"
        );
        // First ensure Mobile already holds the completed `AsymmetricWanPart2` message (and assert
        // it explicitly BEFORE injecting `stale_chat_list_override`!), then bump epoch so Mobile
        // issues a `chat.messages.list` RPC intercepted with the delayed stale/truncated payload!
        ms.sync_world_snapshot(world)?;
        {
            let tid = phase7_tid.clone();
            ms.act(move |ui, st| {
                st.pop();
                st.push_chat(tid);
                ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
            })?;
        }
        ms.pump_until(world, 5_000, true, |sess, _| {
            let tid = phase7_tid.clone();
            let mid = latest_devpc_bot.id.clone();
            let loaded = sess.read(move |ui, _| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid).is_some_and(|st| {
                        !st.loading
                            && st.messages.iter().any(|msg| {
                                msg.id == mid
                                    && msg.status == ChatMessageStatus::Completed
                                    && msg_text(msg).contains("AsymmetricWanPart2")
                            })
                    })
                })
            })?;
            Ok(loaded && sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        // Explicit pre-override assertion on Mobile!
        let mob_pre_override_loaded = {
            let tid = phase7_tid.clone();
            let mid = latest_devpc_bot.id.clone();
            ms.read(move |ui, _| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid).is_some_and(|st| {
                        st.messages.iter().any(|msg| {
                            msg.id == mid
                                && msg.status == ChatMessageStatus::Completed
                                && msg_text(msg).contains("AsymmetricWanPart2")
                        })
                    })
                })
            })?
        };
        ensure!(
            mob_pre_override_loaded,
            "Phase 8b Mobile pre-override check failed: AsymmetricWanPart2 not loaded before stale injection"
        );
        ms.stale_chat_list_override = Some(stale_devpc_list);
        {
            let tid = phase7_tid.clone();
            ms.act(move |ui, st| {
                // Force a full-page `chat.messages.list` refetch while preserving all loaded
                // `Completed` messages in `ui.chats.threads[tid].messages`.
                ui.chats.threads.update(|m| {
                    if let Some(entry) = m.get_mut(&tid) {
                        entry.highwater_sequence = 0;
                    }
                });
                st.pop();
                st.push_chat(tid);
                ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
            })?;
        }
        ms.pump_until(world, 5_000, false, |sess, _| {
            let tid = phase7_tid.clone();
            let loading = sess.read(move |ui, _| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).is_some_and(|st| st.loading))
            })?;
            Ok(sess.stale_chat_list_override.is_none()
                && !loading
                && sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty())
        })?;
        let mob_monotonic_ok = {
            let tid = phase7_tid.clone();
            let mid = latest_devpc_bot.id.clone();
            ms.read(move |ui, _| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid).is_some_and(|st| {
                        st.messages.iter().any(|msg| {
                            msg.id == mid
                                && msg.status == ChatMessageStatus::Completed
                                && msg_text(msg).contains("AsymmetricWanPart2")
                        })
                    })
                })
            })?
        };
        ensure!(
            mob_monotonic_ok,
            "Phase 8b Mobile MONOTONIC SYNC VIOLATION: delayed stale chat.messages.list truncated or rewound Completed message"
        );
        // Phase 8b WebUI: intercept a REAL mounted `mobile::screen` `chat.messages.list` RPC
        // (NOT direct `eng.record_online_read(...)`) and verify monotonic merge in BOTH mounted UI
        // state AND `WebSyncEngine`'s `ReadCache`!
        {
            let web_list_params = json!({ "thread_id": web_tid, "limit": 100 });
            // [B-ORACLE] Read authoritative server messages to build stale-response regression fixture.
            let web_auth = world.server_call(
                "local-server",
                "chat.messages.list",
                web_list_params.clone(),
            )?;
            let web_bot = serde_json::from_value::<Vec<ChatMessage>>(web_auth["messages"].clone())?
                .into_iter()
                .rev()
                .find(|m| web_msg_text(m).contains("WebChunkFinal"))
                .context("Phase 8b: WebChunkFinal missing")?;
            let mut web_stale = web_auth;
            if let Some(arr) = web_stale["messages"].as_array_mut()
                && let Some(entry) = arr
                    .iter_mut()
                    .find(|v| v["id"].as_str() == Some(web_bot.id.as_str()))
            {
                entry["status"] = json!("streaming");
                entry["parts"] = json!([{ "type": "text", "text": "WebChunk" }]);
            }
            // Pre-assert mounted WebUI already holds Completed `WebChunkFinal`.
            let web_pre_loaded = {
                let tid = web_tid.clone();
                let mid = web_bot.id.clone();
                web.read(move |ui, _| {
                    ui.chats.threads.with_untracked(|m| {
                        m.get(&tid).is_some_and(|st| {
                            st.messages.iter().any(|msg| {
                                msg.id == mid
                                    && msg.status == ChatMessageStatus::Completed
                                    && web_msg_text(msg).contains("WebChunkFinal")
                            })
                        })
                    })
                })?
            };
            ensure!(
                web_pre_loaded,
                "Phase 8b WebUI pre-override check failed: WebChunkFinal not loaded on mounted WebUI"
            );
            web.stale_chat_list_override = Some(web_stale);
            {
                let tid = web_tid.clone();
                web.act(move |ui, st| {
                    // Force a full-page `chat.messages.list` refetch while preserving all loaded
                    // `Completed` messages in `ui.chats.threads[tid].messages`.
                    ui.chats.threads.update(|m| {
                        if let Some(entry) = m.get_mut(&tid) {
                            entry.highwater_sequence = 0;
                        }
                    });
                    st.pop();
                    st.push_chat(tid);
                    ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
                })?;
            }
            web.pump_until(world, 5_000, false, |sess, _| {
                let tid = web_tid.clone();
                let loading = sess.read(move |ui, _| {
                    ui.chats
                        .threads
                        .with_untracked(|m| m.get(&tid).is_some_and(|st| st.loading))
                })?;
                Ok(sess.stale_chat_list_override.is_none()
                    && !loading
                    && !sess.has_in_flight_or_pending())
            })?;
            let web_ui_ok = {
                let tid = web_tid.clone();
                let mid = web_bot.id.clone();
                web.read(move |ui, _| {
                    ui.chats.threads.with_untracked(|m| {
                        m.get(&tid).is_some_and(|st| {
                            st.messages.iter().any(|msg| {
                                msg.id == mid
                                    && msg.status == ChatMessageStatus::Completed
                                    && web_msg_text(msg).contains("WebChunkFinal")
                            })
                        })
                    })
                })?
            };
            let web_cache_ok = {
                let mut eng = web.engine().lock().unwrap();
                let cached = eng
                    .cached_read("chat.messages.list", &web_list_params, world.now_ms())
                    .context("Phase 8b WebUI cached_read missing")?;
                let cached_msgs: Vec<ChatMessage> =
                    serde_json::from_value(cached["messages"].clone())?;
                cached_msgs.iter().any(|m| {
                    m.id == web_bot.id
                        && m.status == ChatMessageStatus::Completed
                        && web_msg_text(m).contains("WebChunkFinal")
                })
            };
            ensure!(
                web_ui_ok && web_cache_ok,
                "Phase 8b WebUI MONOTONIC SYNC VIOLATION: delayed stale chat.messages.list truncated or rewound Completed message (ui_ok={web_ui_ok}, cache_ok={web_cache_ok})"
            );
        }
        world.hit("multihost_ui.item6_wan_jitter_and_monotonic_sync");

        // 8c. 50-chunk streaming turn (`inter_chunk_delay_ms = 40`) with `include_host_events = true`
        //     on already-open Desktop thread -> assert **0 `PushEvent::StateChanged` frames** during
        //     streaming (kills Sabotage P7A!), `<= 1` `devpc.app_state_call_count()` delta, `0`
        //     `chat.messages.list` RPCs, AND `if_none_match` (`unchanged: true`, `<= 160B`) on `devpc`
        //     (kills Sabotage P7B!).
        s.pump_until(world, 5_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        for _ in 0..3 {
            s.step_world(world, true)?;
        }
        let mut fifty_updates = Vec::with_capacity(50);
        for i in 0..50 {
            fifty_updates.push(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("F{i:02}-") }
            }));
        }
        if let Some(acp) = world.acp("devpc") {
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: fifty_updates,
                inter_chunk_delay_ms: 40,
                ..SimAcpScriptedTurn::default()
            });
        }
        s.clear_rpc_log();
        let _ = world.drain_client_events();
        let devpc_conn_id = world.wire_connection_id(PRIMARY_CLIENT, "devpc");
        // [B-ORACLE] Read server `app.state` counter for efficiency telemetry.
        let devpc_app_state_before_50 = world.server("devpc").unwrap().app_state_call_count();
        s.act(|ui| {
            ui.chats.draft.set("Run 50-chunk efficiency turn".into());
            chats_state::send_message(ui);
        })?;
        let mut seen_inc_chunks = 0usize;
        let mut state_changed_during_50 = 0usize;
        let mut turn50_done = false;
        let mut suppress_window_active = false;
        let mut list_rpcs_at_c2: Option<usize> = None;
        let pump_50_res = s.pump_until(world, 25_000, true, |sess, w| {
            for ev in w.drain_client_events() {
                match ev {
                    ClientEvent::ChatDelta {
                        host_id,
                        thread_id,
                        patch: Some(patch_val),
                        ..
                    } if host_id == "devpc"
                        && canban_types::unqualified_entity_id(&thread_id) == raw_phase7_tid =>
                    {
                        if let Ok(parsed) =
                            serde_json::from_value::<canban_bots::ChatDeltaPatch>(patch_val)
                        {
                            match parsed {
                                canban_bots::ChatDeltaPatch::AppendText { .. }
                                | canban_bots::ChatDeltaPatch::AppendThinking { .. }
                                | canban_bots::ChatDeltaPatch::UpsertPart { .. } => {
                                    seen_inc_chunks += 1;
                                    // Start suppression after chunk 5 so the initial `chat.send`
                                    // `StateChanged` (debounced 30ms + 1 RTT in MultiHostClient)
                                    // has already settled; any chunk-induced StateChanged across
                                    // chunks 5..45 immediately fails both WireDedupAudit and P7A.
                                    if !suppress_window_active && (5..45).contains(&seen_inc_chunks)
                                    {
                                        w.wire_dedup_audit().set_suppress_state_changed_window(
                                            WireChannel::NodeSync,
                                            &devpc_conn_id,
                                            true,
                                        );
                                        suppress_window_active = true;
                                    } else if suppress_window_active && seen_inc_chunks >= 45 {
                                        w.wire_dedup_audit().set_suppress_state_changed_window(
                                            WireChannel::NodeSync,
                                            &devpc_conn_id,
                                            false,
                                        );
                                        suppress_window_active = false;
                                    }
                                }
                                canban_bots::ChatDeltaPatch::FullMessage { message } => {
                                    if message.status == ChatMessageStatus::Completed
                                        && seen_inc_chunks > 0
                                    {
                                        turn50_done = true;
                                        if suppress_window_active {
                                            w.wire_dedup_audit().set_suppress_state_changed_window(
                                                WireChannel::NodeSync,
                                                &devpc_conn_id,
                                                false,
                                            );
                                            suppress_window_active = false;
                                        }
                                    }
                                }
                                canban_bots::ChatDeltaPatch::SessionTokenUsage { .. } => {}
                            }
                        }
                    }
                    ClientEvent::Host {
                        host_id,
                        event: canban_types::AppEvent::Changed { topic, .. },
                    } if host_id == "devpc"
                        && topic != "hosts"
                        && (5..49).contains(&seen_inc_chunks)
                        && !turn50_done =>
                    {
                        state_changed_during_50 += 1;
                    }
                    _ => {}
                }
            }
            if list_rpcs_at_c2.is_none() && sess.mounted.text("F05-") {
                list_rpcs_at_c2 = Some(sess.rpc_count("chat.messages.list"));
            }
            Ok(sess.mounted.text("F49-"))
        });
        if suppress_window_active {
            world.wire_dedup_audit().set_suppress_state_changed_window(
                WireChannel::NodeSync,
                &devpc_conn_id,
                false,
            );
        }
        pump_50_res?;
        // [B-ORACLE] Read server `app.state` counter for efficiency telemetry.
        let devpc_app_state_after_50 = world.server("devpc").unwrap().app_state_call_count();
        let app_state_delta_50 = devpc_app_state_after_50.saturating_sub(devpc_app_state_before_50);
        let list_rpcs_during_50 = s.rpc_count("chat.messages.list");
        let list_rpcs_mid_stream = list_rpcs_during_50.saturating_sub(list_rpcs_at_c2.unwrap_or(0));
        ensure!(
            seen_inc_chunks >= 40,
            "Phase 8c STREAMING COVERAGE VIOLATION: expected >= 40 incremental ChatDelta wire frames over turmoil TCP, got {seen_inc_chunks}"
        );
        ensure!(
            state_changed_during_50 == 0,
            "Phase 8c P7A VIOLATION: 50-chunk turn emitted {state_changed_during_50} StateChanged wire frames during streaming (expected 0)"
        );
        world
            .wire_dedup_audit()
            .assert_all_clean()
            .map_err(|msg| anyhow!("Phase 8c WireDedupAudit violation: {msg}"))?;
        ensure!(
            app_state_delta_50 <= 1,
            "Phase 8c EFFICIENCY VIOLATION: 50-chunk turn triggered {app_state_delta_50} app.state calls on devpc (expected <= 1)"
        );
        ensure!(
            list_rpcs_during_50 <= 1 && list_rpcs_mid_stream == 0,
            "Phase 8c EFFICIENCY VIOLATION: 50-chunk turn triggered {list_rpcs_during_50} chat.messages.list RPCs total ({list_rpcs_mid_stream} mid-stream) on already-open Desktop thread (expected <=1 total, 0 mid-stream)"
        );
        // Verify `if_none_match` (`unchanged: true`, `<= 160B`) on `devpc` over real `turmoil` TCP (P7B)!
        {
            let s1 = world.client_call(
                "app.state",
                json!({ "host_id": "devpc", "view": "mobile" }),
                None,
            )?;
            let etag = s1["snapshot"]["state_hash"]
                .as_str()
                .or_else(|| s1["state_hash"].as_str())
                .context("Phase 8c: devpc app.state missing state_hash")?
                .to_owned();
            let s2 = world.client_call(
                "app.state",
                json!({ "host_id": "devpc", "view": "mobile", "if_none_match": etag }),
                None,
            )?;
            let s2_bytes = serde_json::to_vec(&s2)?.len();
            ensure!(
                s2["unchanged"].as_bool() == Some(true) && s2_bytes <= 160,
                "Phase 8c P7B VIOLATION: devpc if_none_match expected unchanged=true & <=160B, got bytes={s2_bytes}, resp={s2}"
            );
        }

        // 8d. 60s virtual idle across ALL 3 hosts (`local-server`, `devpc`, `remote-b`) with
        //     periodic UI ticks every 10s -> assert **0** `app.state` RPCs and **0** `chat.messages.list` RPCs!
        world.heal_and_quiesce(10_000)?;
        for _ in 0..4 {
            s.step_world(world, true)?;
            ms.step_world(world, true)?;
            web.step_world(world, true)?;
        }
        s.pump_until(world, 5_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        ms.pump_until(world, 5_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        web.pump_until(world, 5_000, true, |sess, _| {
            Ok(!sess.has_in_flight_or_pending())
        })?;
        world.heal_and_quiesce(5_000)?;
        for _ in 0..4 {
            s.step_world(world, true)?;
            ms.step_world(world, true)?;
            web.step_world(world, true)?;
        }
        s.pump_until(world, 5_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        let local_as_idle_before = world.server("local-server").unwrap().app_state_call_count();
        let devpc_as_idle_before = world.server("devpc").unwrap().app_state_call_count();
        let remoteb_as_idle_before = world.server("remote-b").unwrap().app_state_call_count();
        s.clear_rpc_log();
        ms.clear_rpc_log();
        web.rpc_log.clear();
        for _ in 0..6 {
            world.advance(Duration::from_secs(10))?;
            s.step_world(world, true)?;
            ms.step_world(world, true)?;
            web.step_world(world, true)?;
        }
        let local_as_idle_delta = world
            .server("local-server")
            .unwrap()
            .app_state_call_count()
            .saturating_sub(local_as_idle_before);
        let devpc_as_idle_delta = world
            .server("devpc")
            .unwrap()
            .app_state_call_count()
            .saturating_sub(devpc_as_idle_before);
        let remoteb_as_idle_delta = world
            .server("remote-b")
            .unwrap()
            .app_state_call_count()
            .saturating_sub(remoteb_as_idle_before);
        let idle_list_rpcs = s.rpc_count("chat.messages.list")
            + ms.rpc_count("chat.messages.list")
            + web
                .rpc_log
                .iter()
                .filter(|r| r.method == "chat.messages.list")
                .count();
        ensure!(
            local_as_idle_delta == 0 && devpc_as_idle_delta == 0 && remoteb_as_idle_delta == 0,
            "Phase 8d 3-host 60s IDLE VIOLATION: app.state RPCs fired during 60s idle (local={local_as_idle_delta}, devpc={devpc_as_idle_delta}, remote-b={remoteb_as_idle_delta})"
        );
        ensure!(
            idle_list_rpcs == 0,
            "Phase 8d 3-host 60s IDLE VIOLATION: {idle_list_rpcs} chat.messages.list RPCs fired during 60s idle"
        );
        world.hit("multihost_ui.item7_idle_zero_rpc_and_streaming_efficiency");

        // =====================================================================
        // PHASE 9: Extreme-Network Content Completeness & Zero-Duplicate Stress
        //   High WAN latency (1500ms-3000ms RTT) + jitter/packet-loss + mid-stream
        //   partition/TCP drop + reconnect across Remote Desktop (`PRIMARY_CLIENT`),
        //   Mobile (`mobile-client` + mounted `ms`), and WebUI (`web-client` -> `devpc`)
        //   verifying Task + Conversation (`Thinking`+`ToolCall`+`Text`+`RichEmbed`)
        //   + Bot (`bot.update`+`bot.memory`+`bot.schedule`+`PendingAction`) parity
        //   and universal `WireDedupAudit` cleanliness!
        // =====================================================================
        {
            const MOBILE_CLIENT: &str = "mobile-client";
            world.add_client(MOBILE_CLIENT, false)?;
            world.heal_and_quiesce(15_000)?;
            let mut web_devpc = WebUiSimSession::new(world, "devpc", seed ^ 0x9E7D, 120, 180)?;

            // Apply extreme WAN latency (1500ms-3000ms RTT = 750ms..=1500ms one-way) + jitter + loss.
            let apply_extreme_wan = |w: &mut SimWorld, with_loss: bool| {
                w.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(750));
                w.set_link_max_message_latency(
                    PRIMARY_CLIENT,
                    "devpc",
                    Duration::from_millis(1_500),
                );
                w.set_link_latency(MOBILE_CLIENT, "devpc", Duration::from_millis(800));
                w.set_link_max_message_latency(
                    MOBILE_CLIENT,
                    "devpc",
                    Duration::from_millis(1_500),
                );
                w.set_link_latency(WEB_CLIENT_HOST, "devpc", Duration::from_millis(750));
                w.set_link_max_message_latency(
                    WEB_CLIENT_HOST,
                    "devpc",
                    Duration::from_millis(1_500),
                );
                if with_loss {
                    w.set_link_fail_rate(PRIMARY_CLIENT, "devpc", 0.02);
                    w.set_link_fail_rate(MOBILE_CLIENT, "devpc", 0.02);
                }
                w.stream_fault_policy().set_for_host(
                    "devpc",
                    StreamFaultConfig {
                        extra_read_latency_ms: 80,
                        extra_write_latency_ms: 40,
                        ..StreamFaultConfig::default()
                    },
                );
            };
            let restore_normal_wan = |w: &mut SimWorld| {
                w.repair_all();
                w.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
                w.set_link_max_message_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(20));
                w.set_link_latency(MOBILE_CLIENT, "devpc", Duration::from_millis(5));
                w.set_link_max_message_latency(MOBILE_CLIENT, "devpc", Duration::from_millis(20));
                w.set_link_latency(WEB_CLIENT_HOST, "devpc", Duration::from_millis(5));
                w.set_link_max_message_latency(WEB_CLIENT_HOST, "devpc", Duration::from_millis(20));
            };

            // 9a. Task content: rich card create/update/move + multi-client comments under extreme WAN + loss + partition.
            apply_extreme_wan(world, true);
            let rich_body_v1 = format!(
                "# Extreme WAN Task ({seed})\n\n- [x] Initial spec\n- [ ] Multi-client parity\n\n```rust\nfn parity() -> bool {{ true }}\n```\n"
            );
            let rich_body_v2 = format!(
                "{rich_body_v1}\n## Updated Under 3s WAN RTT\nUnicode check: ✅ ΔΣΩ — zero truncation."
            );
            let extreme_title_v1 = format!("Extreme WAN Card {seed}");
            let extreme_title_v2 = format!("Extreme WAN Card Updated {seed}");
            let extreme_card = world.client_call(
                "card.create",
                json!({
                    "host_id": "devpc",
                    "project_id": devpc_proj,
                    "title": extreme_title_v1,
                    "body": rich_body_v1,
                    "request_key": format!("extreme-card-create-{seed}"),
                }),
                Some(&devpc_proj),
            )?;
            let mut extreme_card_id = extreme_card["id"]
                .as_str()
                .context("Phase 9a: extreme card.create missing id")?
                .to_owned();
            let extreme_card_rev = extreme_card["revision"].as_u64().unwrap_or(1);

            // Use `card.update` ONLY for offline-queueable fields (`title`/`body`/`revision`)
            // and `card.move` for stage transitions (matching real UI behavior so packet-loss
            // induced disconnects queue and replay cleanly without RejectOffline!).
            let updated_extreme_card = world.client_call(
                "card.update",
                json!({
                    "host_id": "devpc",
                    "card_id": extreme_card_id,
                    "revision": extreme_card_rev,
                    "title": extreme_title_v2,
                    "body": rich_body_v2,
                    "request_key": format!("extreme-card-update-{seed}"),
                }),
                Some(&devpc_proj),
            )?;
            let extreme_card_rev_after_update = updated_extreme_card["revision"]
                .as_u64()
                .unwrap_or(extreme_card_rev + 1);
            let _ = world.client_call(
                "card.move",
                json!({
                    "host_id": "devpc",
                    "card_id": extreme_card_id,
                    "revision": extreme_card_rev_after_update,
                    "stage": "review",
                    "request_key": format!("extreme-card-move-{seed}"),
                }),
                Some(&devpc_proj),
            )?;
            // Add comment from Remote Desktop (offline-queueable via MultiHostClient).
            let _ = world.client_call(
                "comment.add",
                json!({
                    "host_id": "devpc",
                    "card_id": extreme_card_id,
                    "body": format!("Desktop comment under 3s WAN ({seed})"),
                    "request_key": format!("extreme-cmt-desk-{seed}"),
                }),
                Some(&devpc_proj),
            )?;

            // If packet loss caused `card.create` to queue offline with a synthetic pending ID,
            // wait for PRIMARY_CLIENT to flush it under extreme WAN and resolve the canonical
            // server card ID so Mobile and WebUI comment on the committed card.
            let raw_extreme_card_id = {
                let initial_raw = canban_types::unqualified_entity_id(&extreme_card_id).to_owned();
                let mut committed_raw = None;
                let expected_t1 = extreme_title_v1.clone();
                let expected_t2 = extreme_title_v2.clone();
                let find_committed = |w: &SimWorld| -> Result<Option<String>> {
                    let snap = w.server("devpc").unwrap().snapshot()?;
                    if let Some(c) = snap.cards.iter().find(|c| {
                        c.id == initial_raw || c.title == expected_t2 || c.title == expected_t1
                    }) {
                        return Ok(Some(c.id.clone()));
                    }
                    Ok(None)
                };
                if let Some(id) = find_committed(world)? {
                    committed_raw = Some(id);
                } else {
                    let _ = world.wait_until(20_000, |w| {
                        if let Some(id) = find_committed(w)? {
                            committed_raw = Some(id);
                            return Ok(true);
                        }
                        Ok(false)
                    });
                    if committed_raw.is_none() {
                        // Severe loss streak during flush: temporarily lift loss while keeping
                        // extreme WAN latency so the idempotent outbox drains, then re-arm loss.
                        world.set_link_fail_rate(PRIMARY_CLIENT, "devpc", 0.0);
                        world.wait_until(20_000, |w| {
                            if let Some(id) = find_committed(w)? {
                                committed_raw = Some(id);
                                return Ok(true);
                            }
                            Ok(false)
                        })?;
                        world.set_link_fail_rate(PRIMARY_CLIENT, "devpc", 0.02);
                    }
                }
                committed_raw.context("Phase 9a: extreme card did not commit on devpc")?
            };
            extreme_card_id = canban_types::qualify_host_id("devpc", &raw_extreme_card_id);

            // Add comments from Mobile and WebUI over real turmoil TCP (retrying with the same
            // `request_key` if extreme WAN packet loss causes a transient disconnect/timeout).
            let _ = world.client_call_on(
                MOBILE_CLIENT,
                "comment.add",
                json!({
                    "host_id": "devpc",
                    "card_id": extreme_card_id,
                    "body": format!("Mobile comment under 3s WAN ({seed})"),
                    "request_key": format!("extreme-cmt-mob-{seed}"),
                }),
                Some(&devpc_proj),
            )?;
            {
                let web_cmt_params = json!({
                    "card_id": raw_extreme_card_id,
                    "body": format!("WebUI comment under 3s WAN ({seed})"),
                    "request_key": format!("extreme-cmt-web-{seed}"),
                });
                let mut last_err = None;
                for _attempt in 0..4 {
                    match world.web_rpc(
                        "devpc",
                        web_devpc.session_token(),
                        "comment.add",
                        web_cmt_params.clone(),
                    ) {
                        Ok(_) => {
                            last_err = None;
                            break;
                        }
                        Err(err) => {
                            last_err = Some(err);
                            world.advance(Duration::from_millis(500))?;
                        }
                    }
                }
                if let Some(err) = last_err {
                    return Err(err);
                }
            }

            // Transient partition + reconnect after task writes.
            world.partition(PRIMARY_CLIENT, "devpc");
            world.partition(MOBILE_CLIENT, "devpc");
            world.advance(Duration::from_millis(500))?;
            restore_normal_wan(world);
            world.heal_and_quiesce(20_000)?;
            web_devpc.set_wan_latency(world, 20, 20);
            let _ = web_devpc.refresh_server_snapshot_if_changed_world(world)?;

            // [B-ORACLE] Compare authoritative Server DB snapshot & timeline events against Desktop, Mobile, WebUI!
            let srv_snap_9a = world.server("devpc").unwrap().snapshot()?;
            let empty_conflicts = BTreeSet::new();
            assert_host_converged(
                "devpc",
                &srv_snap_9a,
                &world.client_merged_snapshot()?,
                &empty_conflicts,
            )?;
            assert_host_converged(
                "devpc",
                &srv_snap_9a,
                &world.client_merged_snapshot_on(MOBILE_CLIENT)?,
                &empty_conflicts,
            )?;
            assert_webui_snapshot_converged(&srv_snap_9a, &web_devpc.merged_snapshot(), "devpc")?;

            let mut srv_card_events: Vec<canban_types::Event> = world
                .server("devpc")
                .unwrap()
                .events()?
                .into_iter()
                .filter(|e| e.card_id == raw_extreme_card_id)
                .collect();
            srv_card_events.sort_by_key(|e| e.sequence);
            let comment_count = srv_card_events
                .iter()
                .filter(|e| e.kind == "comment.created")
                .count();
            ensure!(
                comment_count >= 3,
                "Phase 9a: expected >= 3 comment.created events on extreme card, got {comment_count} (total events={})",
                srv_card_events.len()
            );
            let desk_tl: Vec<canban_types::Event> = serde_json::from_value(
                world.client_call(
                    "timeline.list",
                    json!({ "host_id": "devpc", "card_id": extreme_card_id, "limit": 200, "view": "full" }),
                    Some(&devpc_proj),
                )?["events"]
                    .clone(),
            )?;
            let mob_tl: Vec<canban_types::Event> = serde_json::from_value(
                world.client_call_on(
                    MOBILE_CLIENT,
                    "timeline.list",
                    json!({ "host_id": "devpc", "card_id": extreme_card_id, "limit": 200, "view": "full" }),
                    Some(&devpc_proj),
                )?["events"]
                    .clone(),
            )?;
            let web_tl: Vec<canban_types::Event> = serde_json::from_value(
                world.web_rpc(
                    "devpc",
                    web_devpc.session_token(),
                    "timeline.list",
                    json!({ "card_id": raw_extreme_card_id, "limit": 200, "view": "full" }),
                )?["events"]
                    .clone(),
            )?;
            assert_task_timeline_events_parity(&srv_card_events, &desk_tl, "phase9a][desktop")?;
            assert_task_timeline_events_parity(&srv_card_events, &mob_tl, "phase9a][mobile")?;
            assert_task_timeline_events_parity(&srv_card_events, &web_tl, "phase9a][webui")?;

            // 9b. Conversation content: multi-part streaming (`Thinking` + `ToolCall` + `Text` + `RichEmbed`)
            //     with mid-stream TCP partition/drop + reconnect across Desktop, Mobile, AND WebUI!
            let extreme_tid = world.client_call(
                "chat.thread.create",
                json!({
                    "host_id": "devpc",
                    "project_id": devpc_proj,
                    "title": format!("Extreme WAN Multi-Part Thread {seed}"),
                }),
                Some(&devpc_proj),
            )?["thread"]["id"]
                .as_str()
                .context("Phase 9b: chat.thread.create missing id")?
                .to_owned();
            let raw_extreme_tid = canban_types::unqualified_entity_id(&extreme_tid).to_owned();
            // Seed a promotable message and promote it to create a real live `RichEmbed(kind: "card")`!
            let promo_seed = world.client_call(
                "chat.send",
                json!({
                    "host_id": "devpc",
                    "thread_id": extreme_tid,
                    "client_request_key": format!("extreme-promo-src-{seed}"),
                    "text": format!("# Extreme Embed Card {seed}\nPromote to card for RichEmbed parity."),
                    "trigger_turn": false,
                }),
                Some(&devpc_proj),
            )?;
            let promo_msg_id = promo_seed["message"]["id"]
                .as_str()
                .context("Phase 9b: promo_seed missing message.id")?
                .to_owned();
            let _ = world.client_call(
                "chat.promote_to_card",
                json!({
                    "host_id": "devpc",
                    "thread_id": extreme_tid,
                    "message_id": promo_msg_id,
                }),
                Some(&devpc_proj),
            )?;
            world.heal_and_quiesce(15_000)?;
            s.sync_world_snapshot(world)?;
            ms.sync_world_snapshot(world)?;
            let _ = web_devpc.refresh_server_snapshot_if_changed_world(world)?;

            // Open the extreme thread in Desktop (`s`), Mobile (`ms`), and WebUI (`web_devpc`).
            let qualified_extreme_tid = world
                .client_merged_snapshot()?
                .chat_threads
                .iter()
                .find(|t| canban_types::unqualified_entity_id(&t.id) == raw_extreme_tid)
                .map(|t| t.id.clone())
                .unwrap_or_else(|| extreme_tid.clone());
            {
                let tid = qualified_extreme_tid.clone();
                s.act(move |ui| chats_state::open_thread(ui, tid))?;
                let tid_m = qualified_extreme_tid.clone();
                ms.act(move |_, st| {
                    st.pop();
                    st.push_chat(tid_m);
                })?;
                let tid_w = raw_extreme_tid.clone();
                web_devpc.act(move |_, st| {
                    st.push_chat(tid_w);
                })?;
            }
            s.pump_until(world, 10_000, true, |sess, _| {
                let tid = qualified_extreme_tid.clone();
                sess.read(move |ui| {
                    ui.chats
                        .threads
                        .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
                })
            })?;
            ms.pump_until(world, 10_000, true, |sess, _| {
                Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
            })?;
            web_devpc.pump_until(world, 10_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending())
            })?;

            // Enqueue a rich multi-part turn: `Thinking` + `ToolCall` + `Text`!
            let mut multipart_updates = Vec::new();
            for i in 0..4 {
                multipart_updates.push(json!({
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": format!("ExtremeThink-{i:02} ") }
                }));
            }
            multipart_updates.push(json!({
                "sessionUpdate": "tool_call",
                "toolCallId": format!("tc-extreme-{seed}"),
                "title": "Verify extreme WAN streaming",
                "status": "running",
                "rawInput": { "seed": seed, "host": "devpc" }
            }));
            multipart_updates.push(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": format!("tc-extreme-{seed}"),
                "title": "Verify extreme WAN streaming",
                "status": "completed",
                "rawOutput": { "verified": true, "parts": 4 }
            }));
            for i in 0..10 {
                multipart_updates.push(json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("ExtremePart-{i:02}|") }
                }));
            }
            if let Some(acp) = world.acp("devpc") {
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: multipart_updates,
                    inter_chunk_delay_ms: 90,
                    ..SimAcpScriptedTurn::default()
                });
            }

            // Re-apply extreme WAN latency + jitter (no loss on initial send, then hard mid-stream partition!).
            apply_extreme_wan(world, false);
            s.act(|ui| {
                ui.chats.draft.set("Run extreme WAN multi-part turn".into());
                chats_state::send_message(ui);
            })?;

            // Wait for initial chunks to begin arriving over 1500ms-3000ms WAN, then sever TCP mid-stream!
            s.pump_until(world, 20_000, true, |sess, _| {
                Ok(sess.mounted.text("ExtremePart-00|") || sess.mounted.text("ExtremeThink-00"))
            })?;
            world.partition(PRIMARY_CLIENT, "devpc");
            world.partition(MOBILE_CLIENT, "devpc");
            world.partition(WEB_CLIENT_HOST, "devpc");
            web_devpc.set_offline(world, true)?;
            world.advance(Duration::from_millis(1_400))?;

            // Heal network partitions, reconnect WebUI WS, and let all clients catch up cleanly.
            web_devpc.set_wan_latency(world, 20, 20);
            restore_normal_wan(world);
            web_devpc.set_offline(world, false)?;
            world.heal_and_quiesce(25_000)?;
            s.sync_world_snapshot(world)?;
            ms.sync_world_snapshot(world)?;
            let _ = web_devpc.refresh_server_snapshot_if_changed_world(world)?;

            // [B-ORACLE] Wait until the multi-part assistant turn is Completed on `devpc` DB.
            world.wait_until(15_000, |w| {
                let list = w.server("devpc").unwrap().call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_extreme_tid, "limit": 100 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs.iter().any(|m| {
                    m.status == ChatMessageStatus::Completed
                        && msg_text(m).contains("ExtremePart-09|")
                }))
            })?;

            // Pump Desktop, Mobile, and WebUI post-reconnect catch-up.
            for _ in 0..4 {
                s.step_world(world, true)?;
                ms.step_world(world, true)?;
                web_devpc.step_world(world, true)?;
            }
            {
                let tid = qualified_extreme_tid.clone();
                s.act(move |ui| {
                    ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
                    chats_state::open_thread(ui, tid);
                })?;
                let tid_m = qualified_extreme_tid.clone();
                ms.act(move |ui, st| {
                    st.pop();
                    st.push_chat(tid_m);
                    ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
                })?;
                let tid_w = raw_extreme_tid.clone();
                web_devpc.act(move |ui, st| {
                    st.pop();
                    st.push_chat(tid_w);
                    ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
                })?;
            }
            s.pump_until(world, 10_000, true, |sess, _| {
                Ok(sess.in_flight.is_empty()
                    && sess.driver.lock().requests.is_empty()
                    && sess.mounted.text("ExtremePart-09|"))
            })?;
            ms.pump_until(world, 10_000, true, |sess, _| {
                Ok(sess.in_flight.is_empty()
                    && sess.driver.lock().requests.is_empty()
                    && sess.mounted.text("ExtremePart-09|"))
            })?;
            web_devpc.pump_until(world, 10_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending() && sess.mounted.text("ExtremePart-09|"))
            })?;

            // [B-ORACLE] Read authoritative server messages and verify all 4 part kinds exist!
            let srv_extreme_msgs: Vec<ChatMessage> = serde_json::from_value(
                world.server_call(
                    "devpc",
                    "chat.messages.list",
                    json!({ "thread_id": raw_extreme_tid, "limit": 100 }),
                )?["messages"]
                    .clone(),
            )?;
            let has_thinking = srv_extreme_msgs.iter().any(|m| {
                m.parts
                    .iter()
                    .any(|p| matches!(p, ChatContentPart::Thinking { text } if text.contains("ExtremeThink-03")))
            });
            let has_tool = srv_extreme_msgs.iter().any(|m| {
                m.parts
                    .iter()
                    .any(|p| matches!(p, ChatContentPart::ToolCall { .. }))
            });
            let has_text = srv_extreme_msgs.iter().any(|m| {
                m.parts
                    .iter()
                    .any(|p| matches!(p, ChatContentPart::Text { text } if text.contains("ExtremePart-09|")))
            });
            let has_embed = srv_extreme_msgs.iter().any(|m| {
                m.parts
                    .iter()
                    .any(|p| matches!(p, ChatContentPart::RichEmbed(_)))
            });
            ensure!(
                has_thinking && has_tool && has_text && has_embed,
                "Phase 9b: server thread missing required multi-part kinds (thinking={has_thinking}, tool={has_tool}, text={has_text}, embed={has_embed})"
            );

            // Verify `assert_chat_messages_content_complete` on Remote Desktop, Mobile, AND WebUI!
            let desk_rpc_msgs: Vec<ChatMessage> = serde_json::from_value(
                world.client_call(
                    "chat.messages.list",
                    json!({ "host_id": "devpc", "thread_id": extreme_tid, "limit": 100 }),
                    Some(&devpc_proj),
                )?["messages"]
                    .clone(),
            )?;
            let mob_rpc_msgs: Vec<ChatMessage> = serde_json::from_value(
                world.client_call_on(
                    MOBILE_CLIENT,
                    "chat.messages.list",
                    json!({ "host_id": "devpc", "thread_id": extreme_tid, "limit": 100 }),
                    Some(&devpc_proj),
                )?["messages"]
                    .clone(),
            )?;
            let web_rpc_msgs: Vec<ChatMessage> = serde_json::from_value(
                world.web_rpc(
                    "devpc",
                    web_devpc.session_token(),
                    "chat.messages.list",
                    json!({ "thread_id": raw_extreme_tid, "limit": 100 }),
                )?["messages"]
                    .clone(),
            )?;
            let desk_ui_msgs = {
                let tid = qualified_extreme_tid.clone();
                s.read(move |ui| {
                    ui.chats.threads.with_untracked(|m| {
                        m.get(&tid)
                            .map(|st| st.messages.clone())
                            .unwrap_or_default()
                    })
                })?
            };
            let mob_ui_msgs = {
                let tid = qualified_extreme_tid.clone();
                ms.read(move |ui, _| {
                    ui.chats.threads.with_untracked(|m| {
                        m.get(&tid)
                            .map(|st| st.messages.clone())
                            .unwrap_or_default()
                    })
                })?
            };
            let (_, web_auth_msgs) = web_devpc
                .authoritative_snapshot_and_thread_messages(&raw_extreme_tid, world.now_ms())?;

            assert_chat_messages_content_complete(
                &srv_extreme_msgs,
                &desk_rpc_msgs,
                "phase9b][desktop_rpc",
            )?;
            assert_chat_messages_content_complete(
                &srv_extreme_msgs,
                &desk_ui_msgs,
                "phase9b][desktop_ui",
            )?;
            assert_chat_messages_content_complete(
                &srv_extreme_msgs,
                &mob_rpc_msgs,
                "phase9b][mobile_rpc",
            )?;
            assert_chat_messages_content_complete(
                &srv_extreme_msgs,
                &mob_ui_msgs,
                "phase9b][mobile_ui",
            )?;
            assert_chat_messages_content_complete(
                &srv_extreme_msgs,
                &web_rpc_msgs,
                "phase9b][webui_rpc",
            )?;
            assert_chat_messages_content_complete(
                &srv_extreme_msgs,
                &web_auth_msgs,
                "phase9b][webui_cache",
            )?;

            // 9c. Bot content: `bot.update` + `bot.memory.update` + `bot.schedule.create` + `PendingAction`
            //     under extreme WAN -> verify `assert_bots_snapshot_parity`, `assert_webui_snapshot_converged`,
            //     and `assert_bot_memory_rpc_parity` across Desktop, Mobile, AND WebUI!
            apply_extreme_wan(world, true);
            let wait_devpc_connected = |w: &mut SimWorld| -> Result<()> {
                let _ = w.wait_until(45_000, |w| {
                    Ok(w.client_host_summaries()
                        .iter()
                        .any(|s| s.id == "devpc" && s.is_connected()))
                });
                Ok(())
            };
            let call_9c_retry = |w: &mut SimWorld, method: &str, params: Value| -> Result<Value> {
                let mut last_err = None;
                for attempt in 0..4 {
                    match w.client_call(method, params.clone(), None) {
                        Ok(val) => return Ok(val),
                        Err(err) => {
                            last_err = Some(err);
                            if attempt >= 1 {
                                restore_normal_wan(w);
                                let _ = w.client_reconnect(Some("devpc"));
                                wait_devpc_connected(w)?;
                                apply_extreme_wan(w, false);
                            } else {
                                wait_devpc_connected(w)?;
                            }
                        }
                    }
                }
                Err(last_err.unwrap())
            };
            let _ = call_9c_retry(
                world,
                "bot.update",
                json!({
                    "host_id": "devpc",
                    "bot_id": MAIN_BOT_ID,
                    "role_instruction": format!("Extreme WAN verified role instruction ({seed})."),
                    "model": "claude-sonnet-extreme-sim",
                    "enabled_toolsets": ["core", "schedule", "kanban"],
                }),
            )?;
            let _ = call_9c_retry(
                world,
                "bot.memory.update",
                json!({
                    "host_id": "devpc",
                    "bot_id": MAIN_BOT_ID,
                    "content": format!("# Extreme WAN Bot Memory ({seed})\n- Verified zero-truncation memory sync.\n- Parity across Desktop, Mobile, WebUI."),
                }),
            )?;
            let sched_name_9c = format!("Extreme WAN Audit Schedule {seed}");
            let mut sched_last_err = None;
            for attempt in 0..4 {
                if world
                    .server("devpc")
                    .and_then(|s| s.snapshot().ok())
                    .is_some_and(|snap| {
                        snap.bot_schedules.iter().any(|sc| sc.name == sched_name_9c)
                    })
                {
                    sched_last_err = None;
                    break;
                }
                match world.client_call(
                    "bot.schedule.create",
                    json!({
                        "host_id": "devpc",
                        "bot_id": MAIN_BOT_ID,
                        "name": sched_name_9c,
                        "cron": "0 9 * * *",
                        "prompt": "Audit extreme WAN bot content parity.",
                        "enabled": true,
                    }),
                    None,
                ) {
                    Ok(_) => {
                        sched_last_err = None;
                        break;
                    }
                    Err(err) => {
                        sched_last_err = Some(err);
                        if attempt >= 1 {
                            world.set_link_fail_rate(PRIMARY_CLIENT, "devpc", 0.0);
                        }
                        wait_devpc_connected(world)?;
                    }
                }
            }
            if let Some(err) = sched_last_err {
                return Err(err);
            }
            world.set_link_fail_rate(PRIMARY_CLIENT, "devpc", 0.02);
            // Trigger a live `PendingAction` on `devpc`.
            if let Some(acp) = world.acp("devpc") {
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("ExtremePermResolved-{seed}") }
                    })],
                    permission_request: Some(SimAcpPermissionSpec::default()),
                    ..SimAcpScriptedTurn::default()
                });
            }
            let mut send_last_err = None;
            for attempt in 0..4 {
                match world.client_call(
                    "chat.send",
                    json!({
                        "host_id": "devpc",
                        "thread_id": extreme_tid,
                        "client_request_key": format!("extreme-bot-perm-{seed}"),
                        "text": "Trigger extreme WAN pending action",
                        "trigger_turn": true,
                    }),
                    Some(&devpc_proj),
                ) {
                    Ok(v) if v["queued"].as_bool() != Some(true) => {
                        send_last_err = None;
                        break;
                    }
                    Ok(_) => {
                        send_last_err = None;
                        world.set_link_fail_rate(PRIMARY_CLIENT, "devpc", 0.0);
                        let _ = world.client_clear_retry_backoff("devpc");
                        wait_devpc_connected(world)?;
                        world.wait_until(60_000, |w| Ok(w.client().sync_items().is_empty()))?;
                        break;
                    }
                    Err(err) => {
                        send_last_err = Some(err);
                        if attempt >= 1 {
                            world.set_link_fail_rate(PRIMARY_CLIENT, "devpc", 0.0);
                        }
                        wait_devpc_connected(world)?;
                    }
                }
            }
            if let Some(err) = send_last_err {
                return Err(err);
            }
            let extreme_action_id = {
                let mut found = None;
                // [B-ORACLE] Wait until `PendingAction` opens on authoritative `devpc` snapshot.
                world.wait_until(15_000, |w| {
                    let snap = w.server("devpc").unwrap().snapshot()?;
                    if let Some(pa) = snap
                        .pending_actions
                        .iter()
                        .find(|a| a.thread_id == raw_extreme_tid && a.status.is_open())
                    {
                        found = Some(pa.id.clone());
                        return Ok(true);
                    }
                    Ok(false)
                })?;
                found.context("Phase 9c: open PendingAction missing on devpc")?
            };

            // Brief partition + heal before checking Bot snapshot + memory parity!
            world.partition(PRIMARY_CLIENT, "devpc");
            world.advance(Duration::from_millis(400))?;
            restore_normal_wan(world);
            world.heal_and_quiesce(20_000)?;
            let _ = web_devpc.refresh_server_snapshot_if_changed_world(world)?;

            // [B-ORACLE] Compare authoritative Server DB bot state + memory against Desktop, Mobile, WebUI!
            let srv_snap_9c = world.server("devpc").unwrap().snapshot()?;
            ensure!(
                srv_snap_9c
                    .pending_actions
                    .iter()
                    .any(|a| a.id == extreme_action_id && a.status.is_open()),
                "Phase 9c: expected open PendingAction {extreme_action_id} on devpc"
            );
            assert_bots_snapshot_parity(
                &srv_snap_9c,
                &world.client_merged_snapshot()?,
                "devpc",
                PRIMARY_CLIENT,
            )?;
            assert_bots_snapshot_parity(
                &srv_snap_9c,
                &world.client_merged_snapshot_on(MOBILE_CLIENT)?,
                "devpc",
                MOBILE_CLIENT,
            )?;
            assert_webui_snapshot_converged(&srv_snap_9c, &web_devpc.merged_snapshot(), "devpc")?;

            // [B-ORACLE] Read authoritative `bot.memory.get` from Server DB and compare against all 3 clients!
            let srv_mem =
                world.server_call("devpc", "bot.memory.get", json!({ "bot_id": MAIN_BOT_ID }))?;
            let desk_mem = world.client_call(
                "bot.memory.get",
                json!({ "host_id": "devpc", "bot_id": MAIN_BOT_ID }),
                None,
            )?;
            let mob_mem = world.client_call_on(
                MOBILE_CLIENT,
                "bot.memory.get",
                json!({ "host_id": "devpc", "bot_id": MAIN_BOT_ID }),
                None,
            )?;
            let web_mem = world.web_rpc(
                "devpc",
                web_devpc.session_token(),
                "bot.memory.get",
                json!({ "bot_id": MAIN_BOT_ID }),
            )?;
            assert_bot_memory_rpc_parity(&srv_mem, &desk_mem, "phase9c][desktop")?;
            assert_bot_memory_rpc_parity(&srv_mem, &mob_mem, "phase9c][mobile")?;
            assert_bot_memory_rpc_parity(&srv_mem, &web_mem, "phase9c][webui")?;

            // Cleanly resolve the pending action over real `turmoil` TCP so no active turn lingers.
            let _ = world.client_call(
                "action.resolve",
                json!({
                    "host_id": "devpc",
                    "action_id": extreme_action_id,
                    "decision": "allow_once",
                }),
                None,
            )?;
            // [B-ORACLE] Wait until the permission-gated turn finishes cleanly.
            world.wait_until(10_000, |w| {
                let snap = w.server("devpc").unwrap().snapshot()?;
                Ok(!snap
                    .acp_sessions
                    .iter()
                    .any(|sess| sess.thread_id == raw_extreme_tid && sess.state.is_active()))
            })?;
            world.heal_and_quiesce(15_000)?;

            // 9d. Universal WireDedupAudit check with non-zero audited frames across all 3 domains!
            let wire_audit = world.wire_dedup_audit();
            wire_audit
                .assert_all_clean()
                .map_err(|msg| anyhow!("Phase 9d WireDedupAudit failed: {msg}"))?;
            let wire_summary = wire_audit.summary();
            ensure!(
                wire_summary.chat_delta_frames > 0
                    && wire_summary.list_rpc_responses > 0
                    && wire_summary.app_state_transfers > 0,
                "Phase 9d WireDedupAudit coverage violation: expected non-zero ChatDelta/list_rpc/app_state frames, got {wire_summary:?}"
            );
            world.hit("wire_dedup.zero_duplicate_streaming_and_lists_verified");
            world.hit("content_parity.extreme_network_task_conv_bot_verified");
        }

        // Phase 12: Desktop OS Sleep -> WebUI Concurrent Writes -> Desktop Wakeup Auto-Catchup.
        // Reproduces and locks down the exact production bug where a sleeping Desktop client missed
        // intermediate WebUI messages on wake, only syncing subsequent post-wake messages.
        {
            let mut desk_sleep = DesktopSimSession::new(world, seed ^ 0x51EE_0001)?;
            assert_desktop_sleep_resume_webui_sync(
                world,
                &mut desk_sleep,
                "local-server",
                "local",
                seed ^ 0x51EE_0002,
                "Phase 12 (Desktop Sleep-Resume)",
            )?;
            world.hit("multihost_ui.desktop_sleep_resume_webui_sync_verified");
        }
        world.heal_and_quiesce(8_000)?;

        // Final full quiescence & universal invariants check!
        oracle.check_final_invariants(world)?;
        check_bots_invariants(world)?;

        Ok(finalize_digest(world))
    })
}

/// Phase 10 — Stuck `"Writing…"` Recovery Regression Suite (RC1–RC5, RC6a/6c/6d/6e).
///
/// Reproduces all 6 fixed stuck-`"Writing…"` failure modes end-to-end through real mounted
/// Desktop (`frame::screen`), Mobile (`mobile::screen`), and WebUI (`WebUiSimSession`) sessions,
/// real `MultiHostClient`, real `canban-web` over `turmoil` TCP, and real `AppServer`.
fn run_phase_10_stuck_writing_regressions(
    world: &mut SimWorld,
    s: &mut DesktopSimSession,
    ms: &mut MobileSimSession,
    web_devpc: &mut WebUiSimSession,
    devpc_proj: &str,
    seed: u64,
) -> Result<()> {
    use canban_types::AppEvent;

    fn strip_host(id: &str) -> &str {
        id.strip_prefix("host::")
            .and_then(|rest| rest.split_once("::").map(|(_, raw)| raw))
            .unwrap_or(id)
    }

    let clear_devpc_acp = |w: &SimWorld| {
        if let Some(acp) = w.acp("devpc") {
            acp.failpoints().clear();
            let mut st = acp.state().lock().unwrap();
            st.scripted_turns.clear();
            st.hold_merge_queue_turns = false;
            st.handshake_delay_ms = 0;
        }
    };

    let create_devpc_thread = |w: &mut SimWorld, title: &str| -> Result<(String, String)> {
        let created = w.client_call(
            "chat.thread.create",
            json!({
                "host_id": "devpc",
                "scope_id": canban_types::GLOBAL_PROJECT_ID,
                "title": title,
            }),
            Some(devpc_proj),
        )?;
        let tid = created["thread"]["id"]
            .as_str()
            .with_context(|| format!("Phase 10: chat.thread.create({title}) missing thread.id"))?
            .to_owned();
        let raw_tid = strip_host(&tid).to_owned();
        w.heal_and_quiesce(10_000)?;
        let qualified_tid = w
            .client_merged_snapshot()?
            .chat_threads
            .iter()
            .find(|t| t.title == title)
            .map(|t| t.id.clone())
            .unwrap_or(tid);
        Ok((raw_tid, qualified_tid))
    };

    // -------------------------------------------------------------------------
    // Test 10a — RC1: Mobile & WebUI `push_tx` lag -> `resync` drops terminal
    // `FullMessage(Completed)` while reply text is visible (`last_sequence` UNCHANGED).
    // -------------------------------------------------------------------------
    let (raw_t10a, q_t10a) = create_devpc_thread(world, &format!("Phase 10a RC1 Thread {seed}"))?;
    s.sync_world_snapshot(world)?;
    ms.sync_world_snapshot(world)?;
    web_devpc.refresh_server_snapshot_world(world)?;
    {
        let tid_m = q_t10a.clone();
        ms.act(move |_, st| {
            st.pop();
            st.push_chat(tid_m);
        })?;
        let tid_w = raw_t10a.clone();
        web_devpc.act(move |_, st| {
            st.pop();
            st.push_chat(tid_w);
        })?;
    }
    ms.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;
    web_devpc.pump_until(world, 8_000, true, |sess, _| {
        Ok(!sess.has_in_flight_or_pending())
    })?;

    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10a-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10a-Final-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 600,
            ..SimAcpScriptedTurn::default()
        });
    }
    ms.type_composer(&format!("Phase 10a RC1 prompt {seed}"))?;
    ms.press("Send")?;

    let p10a_part1 = format!("P10a-Part1-{seed}-");
    let p10a_final = format!("P10a-Final-{seed}");
    // Pump both Mobile and WebUI until chunk 1 arrives (`msg.status == Streaming` + `"Writing…"`).
    let start_10a = world.now_ms();
    loop {
        if ms.mounted.text(&p10a_part1)
            && ms.mounted.text("Writing…")
            && web_devpc.mounted.text(&p10a_part1)
            && web_devpc.mounted.text("Writing…")
        {
            break;
        }
        ensure!(
            world.now_ms().saturating_sub(start_10a) < 12_000,
            "Test 10a: timed out waiting for streaming chunk 1 + Writing… on Mobile & WebUI (mob_text={}, mob_w={}, web_text={}, web_w={})",
            ms.mounted.text(&p10a_part1),
            ms.mounted.text("Writing…"),
            web_devpc.mounted.text(&p10a_part1),
            web_devpc.mounted.text("Writing…"),
        );
        ms.step_world(world, true)?;
        web_devpc.step_world(world, true)?;
    }

    // [B-ORACLE] Capture server `last_sequence` while assistant message is still Streaming.
    let seq_10a_streaming = world
        .server("devpc")
        .unwrap()
        .snapshot()?
        .chat_threads
        .iter()
        .find(|t| t.id == raw_t10a)
        .map(|t| t.last_sequence)
        .context("Test 10a: thread missing on devpc")?;

    // Pause WebUI WS by taking it offline right before completion so it misses `FullMessage(Completed)`,
    // while advancing `world` until `devpc` finalizes the assistant message in-place.
    web_devpc.set_offline(world, true)?;
    world.wait_until(12_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10a, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Completed && msg_text(m).contains(&p10a_final)))
    })?;
    world.heal_and_quiesce(8_000)?;

    // [B-ORACLE] Confirm `last_sequence` is UNCHANGED after in-place finalization!
    let seq_10a_completed = world
        .server("devpc")
        .unwrap()
        .snapshot()?
        .chat_threads
        .iter()
        .find(|t| t.id == raw_t10a)
        .map(|t| t.last_sequence)
        .context("Test 10a: thread missing on devpc after completion")?;
    ensure!(
        seq_10a_completed == seq_10a_streaming,
        "Test 10a: expected in-place finalization with unchanged last_sequence ({seq_10a_streaming}), got {seq_10a_completed}"
    );

    // Simulate `push_tx` lag on Mobile: drop queued `FullMessage(Completed)` deltas, then deliver
    // ONLY `StateChanged { topic: "resync" }` + snapshot refresh (`active_acp_state -> None`).
    ms.drop_backend_events();
    ensure!(
        ms.mounted.text("Writing…"),
        "Test 10a: expected Mobile to still render Writing… before resync"
    );
    let mob_lists_before_10a = ms.rpc_count("chat.messages.list");
    ms.sync_world_snapshot(world)?;
    ms.act(|ui, _| {
        canban_ui::handle_backend_events(
            ui,
            vec![BackendEvent::Host {
                host_id: "devpc".into(),
                event: AppEvent::Changed {
                    topic: "resync",
                    card_id: None,
                },
            }],
        );
    })?;
    ms.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10a_final))
    })?;
    let mob_lists_after_10a = ms.rpc_count("chat.messages.list");
    let mob_10a_completed = {
        let tid = q_t10a.clone();
        let needle = p10a_final.clone();
        ms.read(move |ui, _| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid).is_some_and(|st| {
                    st.messages.iter().any(|msg| {
                        msg.status == ChatMessageStatus::Completed
                            && msg_text(msg).contains(&needle)
                    })
                })
            })
        })?
    };
    ensure!(
        mob_lists_after_10a > mob_lists_before_10a,
        "Test 10a RC1 VIOLATION: Mobile did not issue chat.messages.list on resync (before={mob_lists_before_10a}, after={mob_lists_after_10a})"
    );
    ensure!(
        mob_10a_completed
            && !ms.mounted.text("Writing…")
            && ms.mounted.node(composer_ui::STOP_TOOLTIP).is_none()
            && ms.mounted.node("Send").is_some(),
        "Test 10a RC1 VIOLATION: Mobile stuck after resync (completed={mob_10a_completed}, writing={}, stop={}, send={})",
        ms.mounted.text("Writing…"),
        ms.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
        ms.mounted.node("Send").is_some(),
    );

    // Zero-bandwidth regression check: once non-streaming & caught up, unrelated `ui.chats.epoch`
    // bumps MUST NOT trigger redundant `chat.messages.list` RPCs!
    let mob_lists_idle_10a = ms.rpc_count("chat.messages.list");
    for _ in 0..3 {
        ms.act(|ui, _| {
            ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
        })?;
        ms.step_world(world, true)?;
    }
    ensure!(
        ms.rpc_count("chat.messages.list") == mob_lists_idle_10a,
        "Test 10a RC1 BANDWIDTH VIOLATION: unrelated ui.chats.epoch bumps triggered {} redundant chat.messages.list RPCs",
        ms.rpc_count("chat.messages.list") - mob_lists_idle_10a
    );

    // WebUI RC1 recovery: bring WebUI back online (missed `FullMessage(Completed)` while offline),
    // refresh snapshot (`active_acp_state -> None`) + resync epoch, verify `"Writing…"` clears!
    web_devpc.set_offline(world, false)?;
    let _ = web_devpc.refresh_server_snapshot_if_changed_world(world)?;
    web_devpc.act(|ui, _| {
        ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
    })?;
    web_devpc.pump_until(world, 10_000, true, |sess, _| {
        Ok(!sess.has_in_flight_or_pending() && sess.mounted.text(&p10a_final))
    })?;
    ensure!(
        !web_devpc.mounted.text("Writing…")
            && web_devpc.mounted.node(composer_ui::STOP_TOOLTIP).is_none()
            && web_devpc.mounted.node("Send").is_some(),
        "Test 10a RC1 VIOLATION: WebUI stuck on Writing… after resync (writing={}, stop={}, send={})",
        web_devpc.mounted.text("Writing…"),
        web_devpc.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
        web_devpc.mounted.node("Send").is_some(),
    );
    world.hit("stuck_writing.mobile_resync_recovered");

    // -------------------------------------------------------------------------
    // Test 10b — RC2: Non-tail `Streaming` message `seq = N` + concurrent
    // `seq = N+1` message -> Desktop AND Mobile cursor rewind (`after_sequence <= N - 1`).
    // -------------------------------------------------------------------------
    let (raw_t10b, q_t10b) = create_devpc_thread(world, &format!("Phase 10b RC2 Thread {seed}"))?;
    s.sync_world_snapshot(world)?;
    ms.sync_world_snapshot(world)?;
    {
        let tid_d = q_t10b.clone();
        s.act(move |ui| chats_state::open_thread(ui, tid_d))?;
        let tid_m = q_t10b.clone();
        ms.act(move |_, st| {
            st.pop();
            st.push_chat(tid_m);
        })?;
    }
    s.pump_until(world, 8_000, true, |sess, _| {
        let tid = q_t10b.clone();
        sess.read(move |ui| {
            ui.chats
                .threads
                .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
        })
    })?;
    ms.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;

    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10b-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10b-Final-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 1_500,
            ..SimAcpScriptedTurn::default()
        });
    }
    s.act(move |ui| {
        ui.chats.draft.set(format!("Phase 10b RC2 prompt {seed}"));
        chats_state::send_message(ui);
    })?;

    let p10b_part1 = format!("P10b-Part1-{seed}-");
    let p10b_final = format!("P10b-Final-{seed}");
    let start_10b = world.now_ms();
    loop {
        if s.mounted.text(&p10b_part1)
            && s.mounted.text("Writing…")
            && ms.mounted.text(&p10b_part1)
            && ms.mounted.text("Writing…")
        {
            break;
        }
        ensure!(
            world.now_ms().saturating_sub(start_10b) < 12_000,
            "Test 10b: timed out waiting for msg-A streaming on Desktop & Mobile"
        );
        s.step_world(world, true)?;
        ms.step_world(world, true)?;
    }

    // Identify `msg-A`'s sequence `N` while it is Streaming.
    let msg_a_seq_10b = {
        let tid = q_t10b.clone();
        let needle = p10b_part1.clone();
        s.read(move |ui| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid).and_then(|st| {
                    st.messages
                        .iter()
                        .find(|msg| {
                            msg.status == ChatMessageStatus::Streaming
                                && msg_text(msg).contains(&needle)
                        })
                        .map(|msg| msg.sequence)
                })
            })
        })?
        .context("Test 10b: streaming msg-A missing on Desktop")?
    };

    // Append a concurrent newer message at `seq = N + 1` while `msg-A` is still Streaming!
    let p10b_n_plus_1 = format!("P10b-Concurrent-N+1-{seed}");
    let _ = world.client_call(
        "chat.send",
        json!({
            "host_id": "devpc",
            "thread_id": raw_t10b,
            "client_request_key": format!("p10b-n-plus-1-{seed}"),
            "text": p10b_n_plus_1,
            "trigger_turn": false,
        }),
        Some(devpc_proj),
    )?;
    // Pump Desktop & Mobile so BOTH advance `highwater_sequence >= N + 1` while `msg-A` is still Streaming!
    let start_10b_n1 = world.now_ms();
    loop {
        let desk_hw = {
            let tid = q_t10b.clone();
            s.read(move |ui| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).map_or(0, |st| st.highwater_sequence))
            })?
        };
        let mob_hw = {
            let tid = q_t10b.clone();
            ms.read(move |ui, _| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).map_or(0, |st| st.highwater_sequence))
            })?
        };
        if desk_hw > msg_a_seq_10b && mob_hw > msg_a_seq_10b {
            break;
        }
        ensure!(
            world.now_ms().saturating_sub(start_10b_n1) < 8_000,
            "Test 10b: timed out waiting for N+1 highwater (desk_hw={desk_hw}, mob_hw={mob_hw}, N={msg_a_seq_10b})"
        );
        s.step_world(world, true)?;
        ms.step_world(world, true)?;
    }

    // Advance `world` until `msg-A` is finalized in-place to `Completed` on `devpc` DB,
    // without delivering `msg-A`'s `FullMessage(Completed)` delta to Desktop or Mobile!
    world.wait_until(12_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10b, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs.iter().any(|m| {
            m.sequence == msg_a_seq_10b
                && m.status == ChatMessageStatus::Completed
                && msg_text(m).contains(&p10b_final)
        }))
    })?;
    world.heal_and_quiesce(8_000)?;
    s.drop_backend_events();
    ms.drop_backend_events();

    ensure!(
        s.mounted.text("Writing…") && ms.mounted.text("Writing…"),
        "Test 10b: expected both Desktop and Mobile still showing Writing… before incremental reload"
    );

    let desk_log_before_10b = s.rpc_log.len();
    let mob_log_before_10b = ms.rpc_log.len();
    s.sync_world_snapshot(world)?;
    ms.sync_world_snapshot(world)?;
    s.act(|ui| {
        canban_ui::handle_backend_events(
            ui,
            vec![BackendEvent::Host {
                host_id: "devpc".into(),
                event: AppEvent::Changed {
                    topic: "resync",
                    card_id: None,
                },
            }],
        );
    })?;
    ms.act(|ui, _| {
        canban_ui::handle_backend_events(
            ui,
            vec![BackendEvent::Host {
                host_id: "devpc".into(),
                event: AppEvent::Changed {
                    topic: "resync",
                    card_id: None,
                },
            }],
        );
    })?;
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10b_final))
    })?;
    ms.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10b_final))
    })?;

    let expected_max_after = msg_a_seq_10b.saturating_sub(1);
    let desk_rewound = s.rpc_log[desk_log_before_10b..].iter().any(|r| {
        r.method == "chat.messages.list"
            && r.params
                .get("after_sequence")
                .and_then(Value::as_u64)
                .is_none_or(|after| after <= expected_max_after)
    });
    let mob_rewound = ms.rpc_log[mob_log_before_10b..].iter().any(|r| {
        r.method == "chat.messages.list"
            && r.params
                .get("after_sequence")
                .and_then(Value::as_u64)
                .is_none_or(|after| after <= expected_max_after)
    });
    ensure!(
        desk_rewound && mob_rewound,
        "Test 10b RC2 VIOLATION: cursor did not rewind to <= {expected_max_after} (desk_rewound={desk_rewound}, mob_rewound={mob_rewound})"
    );

    let (desk_10b_done, desk_10b_reactive) = {
        let tid = q_t10b.clone();
        let needle = p10b_final.clone();
        s.read(move |ui| {
            let done = ui.chats.threads.with_untracked(|m| {
                m.get(&tid).is_some_and(|st| {
                    st.messages.iter().any(|msg| {
                        msg.sequence == msg_a_seq_10b
                            && msg.status == ChatMessageStatus::Completed
                            && msg_text(msg).contains(&needle)
                    })
                })
            });
            (done, chats_state::thread_is_streaming_reactive(ui, &tid))
        })?
    };
    let (mob_10b_done, mob_10b_reactive) = {
        let tid = q_t10b.clone();
        let needle = p10b_final.clone();
        ms.read(move |ui, _| {
            let done = ui.chats.threads.with_untracked(|m| {
                m.get(&tid).is_some_and(|st| {
                    st.messages.iter().any(|msg| {
                        msg.sequence == msg_a_seq_10b
                            && msg.status == ChatMessageStatus::Completed
                            && msg_text(msg).contains(&needle)
                    })
                })
            });
            (done, chats_state::thread_is_streaming_reactive(ui, &tid))
        })?
    };
    ensure!(
        desk_10b_done
            && !desk_10b_reactive
            && !s.mounted.text("Writing…")
            && mob_10b_done
            && !mob_10b_reactive
            && !ms.mounted.text("Writing…"),
        "Test 10b RC2 VIOLATION: non-tail Streaming message did not recover cleanly (desk_done={desk_10b_done}, desk_reactive={desk_10b_reactive}, desk_w={}, mob_done={mob_10b_done}, mob_reactive={mob_10b_reactive}, mob_w={})",
        s.mounted.text("Writing…"),
        ms.mounted.text("Writing…"),
    );
    world.hit("stuck_writing.non_tail_cursor_rewound");

    // -------------------------------------------------------------------------
    // Test 10c — RC3 & RC4: `MultiHostClient::subscribe_mapped` `RecvError::Lagged`
    // -> deterministic `topic: "resync"` + `plan_backend_events` preserves `topic: "chat"`.
    // -------------------------------------------------------------------------
    let (raw_t10c, q_t10c) = create_devpc_thread(world, &format!("Phase 10c RC3 Thread {seed}"))?;
    s.sync_world_snapshot(world)?;
    {
        let tid_d = q_t10c.clone();
        s.act(move |ui| chats_state::open_thread(ui, tid_d))?;
    }
    s.pump_until(world, 8_000, true, |sess, _| {
        let tid = q_t10c.clone();
        sess.read(move |ui| {
            ui.chats
                .threads
                .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
        })
    })?;
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10c-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10c-Final-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 500,
            ..SimAcpScriptedTurn::default()
        });
    }
    s.act(move |ui| {
        ui.chats.draft.set(format!("Phase 10c RC3 prompt {seed}"));
        chats_state::send_message(ui);
    })?;
    let p10c_part1 = format!("P10c-Part1-{seed}-");
    let p10c_final = format!("P10c-Final-{seed}");
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.mounted.text(&p10c_part1) && sess.mounted.text("Writing…"))
    })?;
    world.wait_until(12_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10c, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Completed && msg_text(m).contains(&p10c_final)))
    })?;
    world.heal_and_quiesce(8_000)?;
    s.drop_backend_events();

    // Drive REAL `MultiHostClient::subscribe_mapped` `RecvError::Lagged` on `mobile-client`
    // (bursting >2048 non-resync `UtilitiesChanged` events while its runtime is paused!).
    let mobile_client = world
        .client_named("mobile-client")
        .context("Test 10c: mobile-client missing")?;
    let mut lag_rx = mobile_client.subscribe_mapped(|ev| ev);
    {
        use std::pin::Pin;
        use std::task::{Context as TaskContext, Poll, Waker};
        let waker = Waker::noop();
        let mut cx = TaskContext::from_waker(waker);
        for i in 0..2_060u32 {
            let fut = mobile_client.call_routed_async(
                "utilities.configure",
                json!({ "notification_sound": i % 2 == 0 }),
                None,
            );
            let mut fut = std::pin::pin!(fut);
            let poll = Pin::as_mut(&mut fut).poll(&mut cx);
            ensure!(
                matches!(poll, Poll::Ready(Ok(_))),
                "Test 10c: synchronous local utilities.configure burst failed at i={i}"
            );
        }
    }
    world.step_once()?;
    let mut lag_resync_events = Vec::new();
    while let Ok(ev) = lag_rx.try_recv() {
        if let ClientEvent::Host {
            host_id,
            event:
                AppEvent::Changed {
                    topic: "resync",
                    card_id,
                },
        } = ev
        {
            lag_resync_events.push(BackendEvent::Host {
                host_id,
                event: AppEvent::Changed {
                    topic: "resync",
                    card_id,
                },
            });
        }
    }
    ensure!(
        lag_resync_events.iter().any(|ev| matches!(
            ev,
            BackendEvent::Host {
                host_id,
                event: AppEvent::Changed { topic: "resync", .. }
            } if host_id == "devpc"
        )),
        "Test 10c RC3 VIOLATION: MultiHostClient::subscribe_mapped did not synthesize topic=\"resync\" for devpc on RecvError::Lagged (got {} events)",
        lag_resync_events.len()
    );

    // Feed the lag-synthesized `resync` event into Desktop UI and verify `"Writing…"` clears!
    s.sync_world_snapshot(world)?;
    s.act(move |ui| {
        canban_ui::handle_backend_events(ui, lag_resync_events);
    })?;
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10c_final))
    })?;
    ensure!(
        !s.mounted.text("Writing…"),
        "Test 10c RC3 VIOLATION: Desktop still showing Writing… after lag-synthesized resync"
    );

    // RC4: verify `AppClient`'s real `static_event_topic` mapping preserves `"chat"` (with equal
    // `previous`/`params` so fallback `change_topic` would return `"state"` if broken), then feed
    // its output into `plan_backend_events` (`bump_chat_epoch == true`).
    let same_marker = json!({ "revision": 42 });
    let mapped_chat_topic = canban_app_server::AppClient::map_push_event_topic(
        Some("chat"),
        &same_marker,
        &same_marker,
    );
    ensure!(
        mapped_chat_topic == "chat",
        "Test 10c RC4 VIOLATION: AppClient::map_push_event_topic(Some(\"chat\")) returned {mapped_chat_topic:?}, expected \"chat\""
    );
    let chat_plan = canban_ui::plan_backend_events(
        vec![BackendEvent::Host {
            host_id: "devpc".into(),
            event: AppEvent::Changed {
                topic: mapped_chat_topic,
                card_id: None,
            },
        }],
        true,
    );
    ensure!(
        chat_plan.bump_chat_epoch,
        "Test 10c RC4 VIOLATION: plan_backend_events dropped topic={mapped_chat_topic:?} (bump_chat_epoch=false)"
    );

    // -------------------------------------------------------------------------
    // Test 10d — RC5: Mobile `delta_log` 256-entry rollover recovery.
    // -------------------------------------------------------------------------
    let (raw_t10d, q_t10d) = create_devpc_thread(world, &format!("Phase 10d RC5 Active {seed}"))?;
    let (_raw_t10d_noise, q_t10d_noise) =
        create_devpc_thread(world, &format!("Phase 10d RC5 Noise {seed}"))?;
    ms.sync_world_snapshot(world)?;
    {
        let tid_m = q_t10d.clone();
        ms.act(move |_, st| {
            st.pop();
            st.push_chat(tid_m);
        })?;
    }
    ms.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;

    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10d-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10d-Final-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 500,
            ..SimAcpScriptedTurn::default()
        });
    }
    ms.type_composer(&format!("Phase 10d RC5 prompt {seed}"))?;
    ms.press("Send")?;

    let p10d_part1 = format!("P10d-Part1-{seed}-");
    let p10d_final = format!("P10d-Final-{seed}");
    ms.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.mounted.text(&p10d_part1) && sess.mounted.text("Writing…"))
    })?;

    // Test 10d-streaming (P0-2): `delta_log` 256-entry rollover DURING an active `Streaming` turn
    // with surviving `AppendText` patches for the active thread MUST NOT double-append chunks.
    let streaming_msg_id_10d = {
        let tid = q_t10d.clone();
        ms.read(move |ui, _| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid).and_then(|st| {
                    st.messages
                        .iter()
                        .find(|msg| msg.status == ChatMessageStatus::Streaming)
                        .map(|msg| msg.id.clone())
                })
            })
        })?
        .context("Test 10d-streaming: active Streaming assistant message missing on Mobile")?
    };
    {
        let noise_tid_stream = q_t10d_noise.clone();
        let active_tid_stream = q_t10d.clone();
        let active_msg_id = streaming_msg_id_10d.clone();
        ms.act(move |ui, _| {
            let mut batch_events = Vec::with_capacity(270);
            for i in 0..250u64 {
                let patch = serde_json::to_value(canban_types::ChatDeltaPatch::AppendText {
                    message_id: format!("noise-stream-msg-{seed}"),
                    part_index: 0,
                    delta: format!("ns{i}"),
                })
                .expect("serialize streaming noise ChatDeltaPatch");
                batch_events.push(BackendEvent::ChatDelta {
                    host_id: "devpc".into(),
                    thread_id: noise_tid_stream.clone(),
                    patch: Some(patch),
                    message: None,
                });
            }
            for i in 0..20u64 {
                let patch = serde_json::to_value(canban_types::ChatDeltaPatch::AppendText {
                    message_id: active_msg_id.clone(),
                    part_index: 0,
                    delta: format!(" ROLLCHUNK-{i:02}-{seed}"),
                })
                .expect("serialize active streaming ChatDeltaPatch");
                batch_events.push(BackendEvent::ChatDelta {
                    host_id: "devpc".into(),
                    thread_id: active_tid_stream.clone(),
                    patch: Some(patch),
                    message: None,
                });
            }
            canban_ui::handle_backend_events(ui, batch_events);
        })?;
    }
    let visible_texts_10d = ms.mounted.all_visible_texts();
    for i in 0..20u64 {
        let marker = format!("ROLLCHUNK-{i:02}-{seed}");
        let occurrences: usize = visible_texts_10d
            .iter()
            .map(|t| t.matches(&marker).count())
            .sum();
        ensure!(
            occurrences == 1,
            "Test 10d-streaming P0-2 VIOLATION: Mobile delta_log rollover during active Streaming rendered marker '{marker}' {occurrences} times (expected exactly 1; double-append regression!)"
        );
    }

    world.wait_until(12_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10d, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Completed && msg_text(m).contains(&p10d_final)))
    })?;
    world.heal_and_quiesce(8_000)?;
    ms.drop_backend_events();

    // Advance `ui.chats.delta_log` by >256 entries on `q_t10d_noise` in a single batch so
    // Mobile's `delta_log` (capacity 256) rolls over (`first > prev_seq + 1`) before its effect runs!
    let mob_lists_before_10d = ms.rpc_count("chat.messages.list");
    let noise_tid_for_delta = q_t10d_noise.clone();
    ms.act(move |ui, _| {
        let mut noise_events = Vec::with_capacity(260);
        for i in 0..260u64 {
            let patch = serde_json::to_value(canban_types::ChatDeltaPatch::AppendText {
                message_id: format!("noise-msg-{seed}"),
                part_index: 0,
                delta: format!("n{i}"),
            })
            .expect("serialize noise ChatDeltaPatch");
            noise_events.push(BackendEvent::ChatDelta {
                host_id: "devpc".into(),
                thread_id: noise_tid_for_delta.clone(),
                patch: Some(patch),
                message: None,
            });
        }
        canban_ui::handle_backend_events(ui, noise_events);
    })?;
    ms.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10d_final))
    })?;
    let mob_10d_completed = {
        let tid = q_t10d.clone();
        let needle = p10d_final.clone();
        ms.read(move |ui, _| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid).is_some_and(|st| {
                    st.messages.iter().any(|msg| {
                        msg.status == ChatMessageStatus::Completed
                            && msg_text(msg).contains(&needle)
                    })
                })
            })
        })?
    };
    ensure!(
        ms.rpc_count("chat.messages.list") > mob_lists_before_10d
            && mob_10d_completed
            && !ms.mounted.text("Writing…"),
        "Test 10d RC5 VIOLATION: Mobile delta_log 256-entry rollover did not trigger reload & clear Writing… (lists={}->{}, completed={mob_10d_completed}, writing={})",
        mob_lists_before_10d,
        ms.rpc_count("chat.messages.list"),
        ms.mounted.text("Writing…"),
    );
    world.hit("stuck_writing.delta_log_rollover_recovered");

    // -------------------------------------------------------------------------
    // Test 10e — RC6d & RC6e: `settled_turns` concurrent `N+1` vs schedule trigger
    // + Desktop split-pane Right pane recovery.
    // -------------------------------------------------------------------------
    // 10e-1: Concurrent mid-turn `N+1` message must not expose stale `active_acp_state` after settlement.
    let (raw_t10e, q_t10e) = create_devpc_thread(world, &format!("Phase 10e RC6d Thread {seed}"))?;
    s.sync_world_snapshot(world)?;
    {
        let tid_d = q_t10e.clone();
        s.act(move |ui| chats_state::open_thread(ui, tid_d))?;
    }
    s.pump_until(world, 8_000, true, |sess, _| {
        let tid = q_t10e.clone();
        sess.read(move |ui| {
            ui.chats
                .threads
                .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
        })
    })?;
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-T1-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-T1-Final-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 1_500,
            ..SimAcpScriptedTurn::default()
        });
    }
    s.act(move |ui| {
        ui.chats.draft.set(format!("Phase 10e T1 prompt {seed}"));
        chats_state::send_message(ui);
    })?;
    let p10e_t1_part1 = format!("P10e-T1-Part1-{seed}-");
    let p10e_t1_final = format!("P10e-T1-Final-{seed}");
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.mounted.text(&p10e_t1_part1) && sess.mounted.text("Writing…"))
    })?;
    let msg1_seq_10e = {
        let tid = q_t10e.clone();
        let needle = p10e_t1_part1.clone();
        s.read(move |ui| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid).and_then(|st| {
                    st.messages
                        .iter()
                        .find(|msg| {
                            msg.status == ChatMessageStatus::Streaming
                                && msg_text(msg).contains(&needle)
                        })
                        .map(|msg| msg.sequence)
                })
            })
        })?
        .context("Test 10e-1: streaming msg1 missing on Desktop")?
    };

    // Append concurrent `N+1` message while Turn 1 is still Streaming, then sync Desktop snapshot
    // so Desktop holds stale `active_acp_state == Some(Running)` AND `last_sequence == N + 1`!
    let _ = world.client_call(
        "chat.send",
        json!({
            "host_id": "devpc",
            "thread_id": raw_t10e,
            "client_request_key": format!("p10e-mid-n1-{seed}"),
            "text": format!("P10e-MidTurn-N+1-{seed}"),
            "trigger_turn": false,
        }),
        Some(devpc_proj),
    )?;
    s.pump_until(world, 8_000, true, |sess, _| {
        let tid = q_t10e.clone();
        sess.read(move |ui| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid)
                    .is_some_and(|st| st.highwater_sequence > msg1_seq_10e)
            })
        })
    })?;
    s.sync_world_snapshot(world)?;
    let snap_has_active_10e1 = {
        let tid = q_t10e.clone();
        s.read(move |ui| {
            ui.snapshot.with_untracked(|snap| {
                snap.chat_threads
                    .iter()
                    .find(|t| t.id == tid)
                    .is_some_and(|t| t.active_acp_state.is_some())
            })
        })?
    };
    ensure!(
        snap_has_active_10e1,
        "Test 10e-1: expected stale snapshot active_acp_state.is_some() before delivering Turn 1 completion delta"
    );

    // Let Turn 1 complete on `devpc`, then deliver ONLY `ChatDelta` (`include_host_events = false`)
    // so `s.ui.snapshot` retains stale `active_acp_state == Some(Running)` with `last_sequence == N + 1`!
    world.wait_until(12_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10e, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs.iter().any(|m| {
            m.sequence == msg1_seq_10e
                && m.status == ChatMessageStatus::Completed
                && msg_text(m).contains(&p10e_t1_final)
        }))
    })?;
    s.pump_until(world, 8_000, false, |sess, _| {
        Ok(sess.mounted.text(&p10e_t1_final))
    })?;
    let (settled_seq_10e, reactive_10e_stale) = {
        let tid = q_t10e.clone();
        s.read(move |ui| {
            let seq = ui
                .chats
                .settled_turns
                .with_untracked(|m| m.get(&tid).map_or(0, |mk| mk.sequence));
            (seq, chats_state::thread_is_streaming_reactive(ui, &tid))
        })?
    };
    ensure!(
        settled_seq_10e > msg1_seq_10e && !reactive_10e_stale && !s.mounted.text("Writing…"),
        "Test 10e-1 RC6d VIOLATION: concurrent N+1 exposed stale active_acp_state (settled_seq={settled_seq_10e}, expected>={}, reactive={reactive_10e_stale}, writing={})",
        msg1_seq_10e + 1,
        s.mounted.text("Writing…"),
    );

    // 10e-2: Post-settlement `schedule:` / `System` turn trigger at `seq = N + 1` MUST NOT be
    // falsely suppressed (`thread_is_streaming_reactive == true` while Turn 2 runs, then `false`).
    let sched_created = world.client_call(
        "bot.schedule.create",
        json!({
            "host_id": "devpc",
            "bot_id": MAIN_BOT_ID,
            "name": format!("Phase 10e Schedule {seed}"),
            "cron": "0 10 * * *",
            "prompt": format!("Phase 10e scheduled check {seed}"),
            "enabled": true,
        }),
        None,
    )?;
    let sched_id_raw = strip_host(
        sched_created["schedule"]["id"]
            .as_str()
            .context("Test 10e-2: bot.schedule.create missing schedule.id")?,
    )
    .to_owned();
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("P10e-SchedT1-{seed}") }
            })],
            inter_chunk_delay_ms: 80,
            ..SimAcpScriptedTurn::default()
        });
    }
    let trig1 = world.client_call(
        "bot.schedule.trigger",
        json!({ "host_id": "devpc", "id": sched_id_raw }),
        None,
    )?;
    let sched_tid_raw = strip_host(
        trig1["thread_id"]
            .as_str()
            .context("Test 10e-2: bot.schedule.trigger missing thread_id")?,
    )
    .to_owned();
    let p10e_sched_t1 = format!("P10e-SchedT1-{seed}");
    world.wait_until(12_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": sched_tid_raw, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs.iter().any(|m| {
            m.status == ChatMessageStatus::Completed && msg_text(m).contains(&p10e_sched_t1)
        }))
    })?;
    world.heal_and_quiesce(8_000)?;
    let q_sched_tid = {
        let snap = world.client_merged_snapshot()?;
        snap.chat_threads
            .iter()
            .find(|t| strip_host(&t.id) == sched_tid_raw && snap.host_of(&t.id) == "devpc")
            .map(|t| t.id.clone())
            .unwrap_or_else(|| format!("host::devpc::{sched_tid_raw}"))
    };
    s.sync_world_snapshot(world)?;
    {
        let tid = q_sched_tid.clone();
        s.act(move |ui| chats_state::open_thread(ui, tid))?;
    }
    s.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.mounted.text(&p10e_sched_t1))
    })?;

    // Run Turn 1b while `q_sched_tid` is open on Desktop so `settled_turns[q_sched_tid]` is
    // populated on Turn 1b's completion before Turn 2's `schedule:` trigger arrives!
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-SchedT1b-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-SchedT1b-Done-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 400,
            ..SimAcpScriptedTurn::default()
        });
    }
    let _ = world.client_call(
        "bot.schedule.trigger",
        json!({ "host_id": "devpc", "id": sched_id_raw }),
        None,
    )?;
    let p10e_sched_t1b_p1 = format!("P10e-SchedT1b-Part1-{seed}-");
    let p10e_sched_t1b_done = format!("P10e-SchedT1b-Done-{seed}");
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.mounted.text(&p10e_sched_t1b_p1))
    })?;
    s.sync_world_snapshot(world)?;
    s.pump_until(world, 10_000, false, |sess, _| {
        Ok(sess.mounted.text(&p10e_sched_t1b_done))
    })?;
    let settled_t1b_seq = {
        let tid = q_sched_tid.clone();
        s.read(move |ui| {
            ui.chats
                .settled_turns
                .with_untracked(|m| m.get(&tid).map(|mk| mk.sequence))
        })?
    };
    let settled_t1b_seq = settled_t1b_seq.context(
        "Test 10e-2: expected settled_turns[q_sched_tid] to be populated after Turn 1b completion",
    )?;
    world.wait_until(10_000, |w| {
        let snap = w.server("devpc").unwrap().snapshot()?;
        Ok(!snap
            .acp_sessions
            .iter()
            .any(|sess| sess.thread_id == sched_tid_raw && sess.state.is_active()))
    })?;

    // Trigger Turn 2 via `bot.schedule.trigger` (appends `schedule:` `System` message at `N+1`!).
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-SchedT2-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-SchedT2-Done-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 800,
            ..SimAcpScriptedTurn::default()
        });
    }
    let _ = world.client_call(
        "bot.schedule.trigger",
        json!({ "host_id": "devpc", "id": sched_id_raw }),
        None,
    )?;
    // Wait until `devpc` has started Turn 2 (`active_acp_state.is_some()` and `last_sequence > settled_t1b_seq`),
    // then drop Turn 2's assistant `Streaming` ChatDelta so `msg_streaming == false` on Desktop!
    // This guarantees `thread_is_streaming_reactive` exercises `settled_turns` /
    // `snapshot_active_suppressed_by_settled` without short-circuiting on `msg_streaming == true`.
    world.wait_until(8_000, |w| {
        let snap = w.server("devpc").unwrap().snapshot()?;
        Ok(snap.chat_threads.iter().any(|t| {
            t.id == sched_tid_raw
                && t.active_acp_state.is_some()
                && t.last_sequence > settled_t1b_seq
        }))
    })?;
    world.wait_until(8_000, |w| {
        let snap = w.client_merged_snapshot()?;
        Ok(snap.chat_threads.iter().any(|t| {
            t.id == q_sched_tid && t.active_acp_state.is_some() && t.last_sequence > settled_t1b_seq
        }))
    })?;
    s.drop_backend_events();
    s.sync_world_snapshot(world)?;
    let (msg_streaming_before_delta_t2, reactive_during_sched_t2) = {
        let tid = q_sched_tid.clone();
        s.read(move |ui| {
            let msg_streaming = ui.chats.threads.with_untracked(|m| {
                m.get(&tid).is_some_and(|st| {
                    st.messages
                        .iter()
                        .any(|msg| msg.status == ChatMessageStatus::Streaming)
                })
            });
            (
                msg_streaming,
                chats_state::thread_is_streaming_reactive(ui, &tid),
            )
        })?
    };
    ensure!(
        !msg_streaming_before_delta_t2 && reactive_during_sched_t2,
        "Test 10e-2 RC6d VIOLATION: post-settlement schedule: trigger check failed (msg_streaming={msg_streaming_before_delta_t2} expected false, reactive={reactive_during_sched_t2} expected true)"
    );
    let p10e_sched_t2_done = format!("P10e-SchedT2-Done-{seed}");
    s.act(|ui| {
        ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
    })?;
    s.pump_until(world, 12_000, true, |sess, _| {
        Ok(sess.mounted.text(&p10e_sched_t2_done))
    })?;
    world.wait_until(10_000, |w| {
        let snap = w.server("devpc").unwrap().snapshot()?;
        Ok(!snap
            .acp_sessions
            .iter()
            .any(|sess| sess.thread_id == sched_tid_raw && sess.state.is_active()))
    })?;
    world.heal_and_quiesce(8_000)?;
    s.sync_world_snapshot(world)?;
    s.step_world(world, true)?;
    let reactive_after_sched_t2 = {
        let tid = q_sched_tid.clone();
        s.read(move |ui| chats_state::thread_is_streaming_reactive(ui, &tid))?
    };
    ensure!(
        !reactive_after_sched_t2 && !s.mounted.text("Writing…"),
        "Test 10e-2 RC6d VIOLATION: schedule Turn 2 did not settle cleanly (reactive={reactive_after_sched_t2}, writing={})",
        s.mounted.text("Writing…"),
    );

    // 10e-3: Desktop split-pane (`other_visible_pane()`) Right pane recovery from missed `FullMessage`.
    let right_title = format!("Phase 10e Right Pane {seed}");
    let (raw_t10e_right, q_t10e_right) = create_devpc_thread(world, &right_title)?;
    s.sync_world_snapshot(world)?;
    // Keep Left pane on `q_t10a`, open Right split pane, and open `q_t10e_right` in the Right pane!
    {
        let left_tid = q_t10a.clone();
        s.act(move |ui| {
            chats_state::open_thread(ui, left_tid);
            canban_ui::commands::execute(ui, "open-other-pane");
        })?;
    }
    s.pump()?;
    // Click `right_title` in the mounted sidebar — since Right pane is `focused_pane()`, this opens
    // `q_t10e_right` in the Right pane while Left pane stays on `q_t10a`!
    s.press_enabled_button(&right_title)?;
    s.pump_until(world, 8_000, true, |sess, _| {
        let tid = q_t10e_right.clone();
        sess.read(move |ui| {
            ui.chats
                .threads
                .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
        })
    })?;
    let left_selected_after_split = s.read(|ui| ui.chats.selected_thread.get_untracked())?;
    ensure!(
        left_selected_after_split == q_t10a,
        "Test 10e-3: expected Left pane to remain on {q_t10a}, got {left_selected_after_split}"
    );

    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-Right-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-Right-Final-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 500,
            ..SimAcpScriptedTurn::default()
        });
    }
    let _ = world.client_call(
        "chat.send",
        json!({
            "host_id": "devpc",
            "thread_id": raw_t10e_right,
            "client_request_key": format!("p10e-right-send-{seed}"),
            "text": format!("Phase 10e Right pane prompt {seed}"),
            "trigger_turn": true,
        }),
        Some(devpc_proj),
    )?;
    let p10e_right_part1 = format!("P10e-Right-Part1-{seed}-");
    let p10e_right_final = format!("P10e-Right-Final-{seed}");
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.mounted.text(&p10e_right_part1) && sess.mounted.text("Writing…"))
    })?;
    world.wait_until(12_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10e_right, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs.iter().any(|m| {
            m.status == ChatMessageStatus::Completed && msg_text(m).contains(&p10e_right_final)
        }))
    })?;
    world.heal_and_quiesce(8_000)?;
    s.drop_backend_events();
    ensure!(
        s.mounted.text("Writing…"),
        "Test 10e-3: expected Right split pane to still show Writing… before resync"
    );
    s.sync_world_snapshot(world)?;
    s.act(|ui| {
        canban_ui::handle_backend_events(
            ui,
            vec![BackendEvent::Host {
                host_id: "devpc".into(),
                event: AppEvent::Changed {
                    topic: "resync",
                    card_id: None,
                },
            }],
        );
    })?;
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10e_right_final))
    })?;
    ensure!(
        !s.mounted.text("Writing…"),
        "Test 10e-3 RC6e VIOLATION: Right split pane stayed stuck on Writing… after resync"
    );
    s.act(|ui| canban_ui::commands::execute(ui, "close-pane"))?;
    s.pump()?;
    world.hit("stuck_writing.settled_turns_and_split_pane_verified");

    // -------------------------------------------------------------------------
    // Test 10f — RC6a/6c: Server `cancel_acp_turn` with multiple `acp_sessions` rows
    // + clean `ActiveTurnGuard` termination on Desktop, Mobile, AND WebUI.
    // -------------------------------------------------------------------------
    let (raw_t10f, q_t10f) = create_devpc_thread(world, &format!("Phase 10f RC6a/6c {seed}"))?;
    s.sync_world_snapshot(world)?;
    ms.sync_world_snapshot(world)?;
    web_devpc.refresh_server_snapshot_world(world)?;
    {
        let tid_d = q_t10f.clone();
        s.act(move |ui| chats_state::open_thread(ui, tid_d))?;
        let tid_m = q_t10f.clone();
        ms.act(move |_, st| {
            st.pop();
            st.push_chat(tid_m);
        })?;
        let tid_w = raw_t10f.clone();
        web_devpc.act(move |_, st| {
            st.pop();
            st.push_chat(tid_w);
        })?;
    }
    s.pump_until(world, 8_000, true, |sess, _| {
        let tid = q_t10f.clone();
        sess.read(move |ui| {
            ui.chats
                .threads
                .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
        })
    })?;
    ms.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;
    web_devpc.pump_until(world, 8_000, true, |sess, _| {
        Ok(!sess.has_in_flight_or_pending())
    })?;

    // Turn 1 -> creates first `acp_sessions` row, then `chat.new_context` so Turn 2 creates a 2nd row!
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("P10f-Turn1-{seed}") }
            })],
            ..SimAcpScriptedTurn::default()
        });
    }
    let _ = world.client_call(
        "chat.send",
        json!({
            "host_id": "devpc",
            "thread_id": raw_t10f,
            "client_request_key": format!("p10f-t1-{seed}"),
            "text": format!("Phase 10f Turn 1 {seed}"),
            "trigger_turn": true,
        }),
        Some(devpc_proj),
    )?;
    let p10f_t1 = format!("P10f-Turn1-{seed}");
    world.wait_until(10_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10f, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Completed && msg_text(m).contains(&p10f_t1)))
    })?;
    let _ = world.client_call(
        "chat.new_context",
        json!({ "host_id": "devpc", "thread_id": raw_t10f }),
        Some(devpc_proj),
    )?;
    world.heal_and_quiesce(8_000)?;
    s.sync_world_snapshot(world)?;
    ms.sync_world_snapshot(world)?;
    let _ = web_devpc.refresh_server_snapshot_if_changed_world(world)?;

    // Turn 2: stays active on a permission request with non-empty text -> `"Writing…"` on all 3 UIs!
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("P10f-Cancel-Part1-{seed}-") }
            })],
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });
    }
    s.act(move |ui| {
        ui.chats
            .draft
            .set(format!("Phase 10f Turn 2 cancel {seed}"));
        chats_state::send_message(ui);
    })?;
    let p10f_cancel_p1 = format!("P10f-Cancel-Part1-{seed}-");
    let start_10f = world.now_ms();
    loop {
        if s.mounted.text(&p10f_cancel_p1)
            && ms.mounted.text(&p10f_cancel_p1)
            && web_devpc.mounted.text(&p10f_cancel_p1)
        {
            break;
        }
        ensure!(
            world.now_ms().saturating_sub(start_10f) < 12_000,
            "Test 10f: timed out waiting for Turn 2 streaming across Desktop/Mobile/WebUI"
        );
        s.step_world(world, true)?;
        ms.step_world(world, true)?;
        web_devpc.step_world(world, true)?;
    }

    // Cancel via REAL mounted Desktop Stop button!
    s.press(composer_ui::STOP_TOOLTIP)?;
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;
    world.wait_until(10_000, |w| {
        let snap = w.server("devpc").unwrap().snapshot()?;
        Ok(!snap
            .acp_sessions
            .iter()
            .any(|sess| sess.thread_id == raw_t10f && sess.state.is_active()))
    })?;
    world.heal_and_quiesce(8_000)?;
    s.sync_world_snapshot(world)?;
    ms.sync_world_snapshot(world)?;
    let _ = web_devpc.refresh_server_snapshot_if_changed_world(world)?;
    for _ in 0..4 {
        s.step_world(world, true)?;
        ms.step_world(world, true)?;
        web_devpc.step_world(world, true)?;
    }

    // [B-ORACLE] Assert multiple `acp_sessions` rows exist (>= 2), ZERO `status == Streaming`
    // messages, and ZERO active `acp_sessions` rows!
    let srv_snap_10f = world.server("devpc").unwrap().snapshot()?;
    let total_sessions_10f = srv_snap_10f
        .acp_sessions
        .iter()
        .filter(|sess| sess.thread_id == raw_t10f)
        .count();
    let active_sessions_10f = srv_snap_10f
        .acp_sessions
        .iter()
        .filter(|sess| sess.thread_id == raw_t10f && sess.state.is_active())
        .count();
    ensure!(
        total_sessions_10f >= 2,
        "Test 10f: expected >= 2 acp_sessions rows for {raw_t10f} to exercise multi-row cancel cleanup, got {total_sessions_10f}"
    );
    // [B-ORACLE] Direct server DB read to verify zero lingering Streaming messages.
    let srv_msgs_10f: Vec<ChatMessage> = serde_json::from_value(
        world.server_call(
            "devpc",
            "chat.messages.list",
            json!({ "thread_id": raw_t10f, "limit": 100 }),
        )?["messages"]
            .clone(),
    )?;
    let streaming_msgs_10f = srv_msgs_10f
        .iter()
        .filter(|m| m.status == ChatMessageStatus::Streaming)
        .count();
    ensure!(
        active_sessions_10f == 0
            && streaming_msgs_10f == 0
            && !s.mounted.text("Writing…")
            && !ms.mounted.text("Writing…")
            && !web_devpc.mounted.text("Writing…"),
        "Test 10f RC6a/6c VIOLATION after cancel_acp_turn: active_sessions={active_sessions_10f}, streaming_msgs={streaming_msgs_10f}, desk_w={}, mob_w={}, web_w={}",
        s.mounted.text("Writing…"),
        ms.mounted.text("Writing…"),
        web_devpc.mounted.text("Writing…"),
    );

    // Turn 3: mid-stream EOF -> verify `ActiveTurnGuard` / failure path leaves ZERO Streaming
    // messages and ZERO active `acp_sessions` rows in SQLite AND clears `"Writing…"`!
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("P10f-Eof-Part1-{seed}-") }
            })],
            inject_mid_stream_eof: true,
            ..SimAcpScriptedTurn::default()
        });
    }
    s.act(move |ui| {
        ui.chats.draft.set(format!("Phase 10f Turn 3 EOF {seed}"));
        chats_state::send_message(ui);
    })?;
    s.flush_queued_rpcs_to_world(world)?;
    world.wait_until(12_000, |w| {
        let snap = w.server("devpc").unwrap().snapshot()?;
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10f, "limit": 100 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        let saw_eof_msg = msgs
            .iter()
            .any(|m| msg_text(m).contains(&format!("P10f-Eof-Part1-{seed}-")));
        let any_streaming = msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Streaming);
        let any_active = snap
            .acp_sessions
            .iter()
            .any(|sess| sess.thread_id == raw_t10f && sess.state.is_active());
        Ok(saw_eof_msg && !any_streaming && !any_active)
    })?;
    world.heal_and_quiesce(8_000)?;
    s.sync_world_snapshot(world)?;
    for _ in 0..4 {
        s.step_world(world, true)?;
    }
    ensure!(
        !s.mounted.text("Writing…"),
        "Test 10f RC6c VIOLATION: Desktop stuck on Writing… after mid-stream EOF termination"
    );

    // -------------------------------------------------------------------------
    // Test 10g — Mounted UI live `chat.send("continue")` (after Turn 3 EOF) ->
    // mid-stream `chat.steer` -> agent reply -> switch to another thread and
    // switch back: rendered order BEFORE switch == rendered order AFTER switch
    // == strict causal order `[continue < steer < post_steer_reply]`!
    // -------------------------------------------------------------------------
    let (_raw_t10g_other, q_t10g_other) =
        create_devpc_thread(world, &format!("Phase 10g Switch Target {seed}"))?;
    s.sync_world_snapshot(world)?;

    let p10g_send_text = format!("continue after EOF {seed}");
    let p10g_steer_text = format!("Steer UI order check {seed}");
    let p10g_part1 = format!("P10g-Continue-Part1-{seed}-");
    let p10g_steered = format!("P10g-Steered-Reply-{seed}");

    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": p10g_part1 }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "never-unsteered-tail" }
                }),
            ],
            inter_chunk_delay_ms: 1_200,
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": p10g_steered }
            })],
            ..SimAcpScriptedTurn::default()
        });
    }

    {
        let txt = p10g_send_text.clone();
        s.act(move |ui| {
            ui.chats.draft.set(txt);
            chats_state::send_message(ui);
        })?;
    }
    s.pump_until(world, 12_000, true, |sess, w| {
        let phase_ok = w
            .server("devpc")
            .and_then(|srv| srv.live_acp_session_phase(&raw_t10f))
            .is_some_and(|p| p.can_native_steer());
        Ok(phase_ok && sess.mounted.text(&p10g_part1))
    })?;

    // Send live mid-stream `chat.steer` through the real mounted Desktop UI presenter!
    {
        let tid = q_t10f.clone();
        let steer_txt = p10g_steer_text.clone();
        s.act(move |ui| {
            chats_state::send_payload(ui, tid, steer_txt, Vec::new(), "chat.steer", false);
        })?;
    }
    s.pump_until(world, 12_000, true, |sess, w| {
        let srv = w.server("devpc").unwrap();
        let list = srv.call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10f, "limit": 100 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        let any_streaming = msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Streaming);
        let completed_steered = msgs.iter().any(|m| {
            m.sender_kind != ChatSenderKind::User
                && m.status == ChatMessageStatus::Completed
                && msg_text(m).contains(&p10g_steered)
        });
        Ok(!any_streaming
            && completed_steered
            && sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10g_steered))
    })?;
    for _ in 0..3 {
        s.step_world(world, true)?;
    }

    type RenderedMsgRow = (String, u64, ChatSenderKind, ChatMessageStatus, String);
    let read_rendered_order =
        |sess: &mut DesktopSimSession, tid: &str| -> Result<Vec<RenderedMsgRow>> {
            let tid = tid.to_owned();
            sess.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid)
                        .map(|st| {
                            st.messages
                                .iter()
                                .map(|msg| {
                                    (
                                        msg.id.clone(),
                                        msg.sequence,
                                        msg.sender_kind,
                                        msg.status,
                                        msg_text(msg),
                                    )
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default()
                })
            })
        };

    let rendered_before_switch = read_rendered_order(s, &q_t10f)?;

    // Switch to another thread and switch back (reloading authoritative DB order from server)!
    {
        let other = q_t10g_other.clone();
        s.act(move |ui| chats_state::open_thread(ui, other))?;
    }
    s.pump_until(world, 8_000, true, |sess, _| {
        let other = q_t10g_other.clone();
        sess.read(move |ui| {
            ui.chats
                .threads
                .with_untracked(|m| m.get(&other).is_some_and(|st| st.initialized))
        })
    })?;
    {
        let tid = q_t10f.clone();
        s.act(move |ui| {
            chats_state::open_thread(ui, tid.clone());
            chats_state::load_thread_messages(ui, tid, false);
        })?;
    }
    s.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;
    for _ in 0..3 {
        s.step_world(world, true)?;
    }

    let rendered_after_switch = read_rendered_order(s, &q_t10f)?;

    let find_indices = |list: &[RenderedMsgRow], label: &str| -> Result<(usize, usize, usize)> {
        let send_idx = list
            .iter()
            .position(|(_, _, kind, _, txt)| {
                *kind == ChatSenderKind::User && txt.contains(&p10g_send_text)
            })
            .with_context(|| {
                format!("Test 10g ({label}): send message missing from rendered list: {list:?}")
            })?;
        let steer_idx = list
            .iter()
            .position(|(_, _, kind, _, txt)| {
                *kind == ChatSenderKind::User && txt.contains(&p10g_steer_text)
            })
            .with_context(|| {
                format!("Test 10g ({label}): steer message missing from rendered list: {list:?}")
            })?;
        let reply_idx = list
            .iter()
            .position(|(_, _, kind, status, txt)| {
                *kind != ChatSenderKind::User
                    && *status == ChatMessageStatus::Completed
                    && txt.contains(&p10g_steered)
            })
            .with_context(|| {
                format!("Test 10g ({label}): steered reply missing from rendered list: {list:?}")
            })?;
        Ok((send_idx, steer_idx, reply_idx))
    };

    let (before_send, before_steer, before_reply) =
        find_indices(&rendered_before_switch, "before_switch")?;
    let (after_send, after_steer, after_reply) =
        find_indices(&rendered_after_switch, "after_switch")?;

    ensure!(
        before_send < before_steer && before_steer < before_reply,
        "Test 10g MOUNTED UI CAUSAL ORDER VIOLATION (BEFORE switch): send_idx={before_send}, steer_idx={before_steer}, reply_idx={before_reply} | rendered={rendered_before_switch:?}"
    );
    ensure!(
        after_send < after_steer && after_steer < after_reply,
        "Test 10g MOUNTED UI CAUSAL ORDER VIOLATION (AFTER switch-away & switch-back): send_idx={after_send}, steer_idx={after_steer}, reply_idx={after_reply} | rendered={rendered_after_switch:?}"
    );
    let ids_before: Vec<&str> = rendered_before_switch
        .iter()
        .map(|(id, ..)| unqualified_entity_id(id))
        .collect();
    let ids_after: Vec<&str> = rendered_after_switch
        .iter()
        .map(|(id, ..)| unqualified_entity_id(id))
        .collect();
    ensure!(
        ids_before == ids_after,
        "Test 10g MOUNTED UI THREAD-SWITCH ORDER FLIP: rendered order changed after switching threads!\n  before={rendered_before_switch:?}\n  after={rendered_after_switch:?}"
    );
    world.hit("multihost_ui.steer_switch_thread_causal_order_verified");

    // -------------------------------------------------------------------------
    // Test 10h — Background unread count after mid-stream `chat.steer` + immediate
    // switch-away BEFORE the steered reply completes: because `chat.steer` advances
    // `last_read_sequence` to `steer_user.sequence`, the completed steered reply
    // MUST land at `sequence > steer_user.sequence` and increment `unread_count >= 1`!
    // -------------------------------------------------------------------------
    let p10h_send_text = format!("P10h background send {seed}");
    let p10h_steer_text = format!("P10h background steer {seed}");
    let p10h_pre = format!("P10h-Bg-Pre-{seed}-");
    let p10h_steered_final = format!("P10h-Bg-Steered-Final-{seed}");

    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": p10h_pre }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "never-bg-tail" }
                }),
            ],
            inter_chunk_delay_ms: 1_200,
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": p10h_steered_final }
            })],
            pre_first_chunk_delay_ms: 600,
            ..SimAcpScriptedTurn::default()
        });
    }
    {
        let txt = p10h_send_text.clone();
        s.act(move |ui| {
            ui.chats.draft.set(txt);
            chats_state::send_message(ui);
        })?;
    }
    s.pump_until(world, 12_000, true, |sess, w| {
        let phase_ok = w
            .server("devpc")
            .and_then(|srv| srv.live_acp_session_phase(&raw_t10f))
            .is_some_and(|p| p.can_native_steer());
        Ok(phase_ok && sess.mounted.text(&p10h_pre))
    })?;
    {
        let tid = q_t10f.clone();
        let steer_txt = p10h_steer_text.clone();
        s.act(move |ui| {
            chats_state::send_payload(ui, tid, steer_txt, Vec::new(), "chat.steer", false);
        })?;
    }
    // Wait until the steer user message is persisted on devpc (while steered reply is still
    // in its 600ms pre-first-chunk delay), then immediately switch away to `q_t10g_other`!
    s.pump_until(world, 8_000, true, |_sess, w| {
        let srv = w.server("devpc").unwrap();
        let list = srv.call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10f, "limit": 100 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs.iter().any(|m| {
            m.sender_kind == ChatSenderKind::User && msg_text(m).contains(&p10h_steer_text)
        }))
    })?;
    {
        let other = q_t10g_other.clone();
        s.act(move |ui| chats_state::open_thread(ui, other))?;
    }
    // Wait for the background thread's steered reply to complete while Desktop is viewing `other`.
    s.pump_until(world, 12_000, true, |_sess, w| {
        let srv = w.server("devpc").unwrap();
        let list = srv.call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10f, "limit": 100 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        let any_streaming = msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Streaming);
        let has_final = msgs.iter().any(|m| {
            m.sender_kind != ChatSenderKind::User
                && m.status == ChatMessageStatus::Completed
                && msg_text(m).contains(&p10h_steered_final)
        });
        Ok(!any_streaming && has_final)
    })?;
    let bg_thread_after_steer = world
        .server("devpc")
        .unwrap()
        .snapshot()?
        .chat_threads
        .into_iter()
        .find(|t| t.id == raw_t10f)
        .context("Test 10h background thread missing from devpc snapshot")?;
    ensure!(
        bg_thread_after_steer.unread_count >= 1,
        "Test 10h BACKGROUND UNREAD VIOLATION: switching away before steered reply completed left unread_count={} (expected >= 1; likely inverted <= steer.sequence!)",
        bg_thread_after_steer.unread_count
    );
    world.hit("multihost_ui.steer_background_unread_count_verified");

    // -------------------------------------------------------------------------
    // Test 10i — Native Mobile UI (`crates/ui/src/mobile/chats.rs`) live
    // `chat.send` -> mid-stream Queue + `"Steer now"` (`chat.steer`) -> reply ->
    // switch to another thread and switch back: rendered DOM order BEFORE ==
    // AFTER == strict causal `[send < steer < post_steer_reply]`!
    // -------------------------------------------------------------------------
    let (raw_t10i, q_t10i) = create_devpc_thread(world, &format!("Phase 10i Mobile Steer {seed}"))?;
    ms.sync_world_snapshot(world)?;
    {
        let tid_m = q_t10i.clone();
        ms.act(move |_, st| {
            st.pop();
            st.push_chat(tid_m);
        })?;
    }
    ms.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;

    let p10i_send_text = format!("P10i mobile send {seed}");
    let p10i_steer_text = format!("P10i mobile steer {seed}");
    let p10i_pre = format!("P10i-Mob-Pre-{seed}-");
    let p10i_steered = format!("P10i-Mob-Steered-{seed}");

    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": p10i_pre }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "never-mob-steer-tail" }
                }),
            ],
            inter_chunk_delay_ms: 1_500,
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": p10i_steered }
            })],
            ..SimAcpScriptedTurn::default()
        });
    }

    ms.type_composer(&p10i_send_text)?;
    ms.press("Send")?;
    ms.pump_until(world, 12_000, true, |sess, w| {
        let phase_ok = w
            .server("devpc")
            .and_then(|srv| srv.live_acp_session_phase(&raw_t10i))
            .is_some_and(|p| p.can_native_steer());
        Ok(phase_ok && sess.mounted.text(&p10i_pre))
    })?;
    ms.type_composer(&p10i_steer_text)?;
    ms.press("Queue")?;
    ms.pump_until(world, 5_000, true, |sess, _| {
        Ok(sess.mounted.node("Steer now").is_some())
    })?;
    ms.press("Steer now")?;
    ms.pump_until(world, 12_000, true, |sess, w| {
        let srv = w.server("devpc").unwrap();
        let list = srv.call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10i, "limit": 100 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        let any_streaming = msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Streaming);
        let completed_steered = msgs.iter().any(|m| {
            m.sender_kind != ChatSenderKind::User
                && m.status == ChatMessageStatus::Completed
                && msg_text(m).contains(&p10i_steered)
        });
        Ok(!any_streaming
            && completed_steered
            && sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10i_steered))
    })?;
    for _ in 0..3 {
        ms.step_world(world, true)?;
    }

    let mob_dom_before = ms.mounted.all_visible_texts();
    // Switch Mobile UI away to `q_t10g_other` and switch back to `q_t10i` (reloading from DB).
    {
        let other = q_t10g_other.clone();
        ms.act(move |_, st| {
            st.pop();
            st.push_chat(other);
        })?;
    }
    ms.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;
    {
        let tid_m = q_t10i.clone();
        ms.act(move |_, st| {
            st.pop();
            st.push_chat(tid_m);
        })?;
    }
    ms.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10i_steered))
    })?;
    for _ in 0..3 {
        ms.step_world(world, true)?;
    }
    let mob_dom_after = ms.mounted.all_visible_texts();

    let find_dom_order = |texts: &[String], label: &str| -> Result<(usize, usize, usize)> {
        // Use `rposition` so we match the active chat transcript messages (mounted after the
        // thread-list sidebar, whose row preview also displays the latest reply text).
        let send_i = texts
            .iter()
            .rposition(|t| t.contains(&p10i_send_text))
            .with_context(|| {
                format!("Test 10i ({label}): send text missing from Mobile DOM: {texts:?}")
            })?;
        let steer_i = texts
            .iter()
            .rposition(|t| t.contains(&p10i_steer_text))
            .with_context(|| {
                format!("Test 10i ({label}): steer text missing from Mobile DOM: {texts:?}")
            })?;
        let reply_i = texts
            .iter()
            .rposition(|t| t.contains(&p10i_steered))
            .with_context(|| {
                format!("Test 10i ({label}): steered reply missing from Mobile DOM: {texts:?}")
            })?;
        Ok((send_i, steer_i, reply_i))
    };
    let (mb_send, mb_steer, mb_reply) = find_dom_order(&mob_dom_before, "before_switch")?;
    let (ma_send, ma_steer, ma_reply) = find_dom_order(&mob_dom_after, "after_switch")?;
    ensure!(
        mb_send < mb_steer && mb_steer < mb_reply,
        "Test 10i MOBILE UI CAUSAL ORDER VIOLATION (BEFORE switch): send={mb_send}, steer={mb_steer}, reply={mb_reply} | dom={mob_dom_before:?}"
    );
    ensure!(
        ma_send < ma_steer && ma_steer < ma_reply,
        "Test 10i MOBILE UI CAUSAL ORDER VIOLATION (AFTER switch-away & switch-back): send={ma_send}, steer={ma_steer}, reply={ma_reply} | dom={mob_dom_after:?}"
    );
    world.hit("multihost_ui.mobile_steer_switch_thread_causal_order_verified");

    // Let any trailing `chat.mark_read` from `s.step_world` propagate to `mobile-client` before
    // final universal invariants run.
    world.heal_and_quiesce(8_000)?;
    Ok(())
}

/// Assert rendered DOM transcript completeness, zero cancelled-tail leakage, zero duplicate
/// transcript entries, and strict top-to-bottom causal order starting at `ordered_markers[0]`
/// (the first user prompt of a fresh thread, which never appears in the thread-list preview).
fn assert_rendered_dom_causal_order(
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

/// Phase 11 — Deterministic Bug #3 Pending Placeholder Chronological Merge Order +
/// All-4-ACP-Backend (`Agy`, `Codex`, `Claude`, `Pi`) Wire-to-DB-to-Rendered-UI-DOM Parity +
/// BUG-P5 Failed-Tool Error+Output Rendering Parity.
fn run_phase_11_wire_to_dom_parity_and_placeholder_order(
    world: &mut SimWorld,
    s: &mut DesktopSimSession,
    ms: &mut MobileSimSession,
    devpc_proj: &str,
    seed: u64,
) -> Result<()> {
    let mut phase11_failures: Vec<String> = Vec::new();

    let clear_devpc_acp = |w: &SimWorld| {
        if let Some(acp) = w.acp("devpc") {
            acp.failpoints().clear();
            let mut st = acp.state().lock().unwrap();
            st.scripted_turns.clear();
            st.hold_merge_queue_turns = false;
            st.handshake_delay_ms = 0;
        }
    };

    let create_devpc_thread = |w: &mut SimWorld, title: &str| -> Result<(String, String)> {
        let created = w.client_call(
            "chat.thread.create",
            json!({
                "host_id": "devpc",
                "scope_id": canban_types::GLOBAL_PROJECT_ID,
                "title": title,
            }),
            Some(devpc_proj),
        )?;
        let tid = created["thread"]["id"]
            .as_str()
            .with_context(|| format!("Phase 11: chat.thread.create({title}) missing thread.id"))?
            .to_owned();
        let raw_tid = unqualified_entity_id(&tid).to_owned();
        w.heal_and_quiesce(10_000)?;
        let qualified_tid = w
            .client_merged_snapshot()?
            .chat_threads
            .iter()
            .find(|t| t.title == title)
            .map(|t| t.id.clone())
            .unwrap_or(tid);
        Ok((raw_tid, qualified_tid))
    };

    let create_devpc_bot_thread =
        |w: &mut SimWorld, name: &str, profile_id: &str| -> Result<(String, String)> {
            let bot = w.client_call(
                "bot.create",
                json!({
                    "host_id": "devpc",
                    "name": name,
                    "profile_id": profile_id,
                }),
                None,
            )?;
            let bot_id = bot["bot"]["id"]
                .as_str()
                .with_context(|| format!("Phase 11: bot.create({profile_id}) missing bot.id"))?;
            let raw_tid = format!("thread:bot:{}", unqualified_entity_id(bot_id));
            w.heal_and_quiesce(10_000)?;
            let qualified_tid = w
                .client_merged_snapshot()?
                .chat_threads
                .iter()
                .find(|t| unqualified_entity_id(&t.id) == raw_tid)
                .map(|t| t.id.clone())
                .unwrap_or_else(|| format!("host::devpc::{raw_tid}"));
            Ok((raw_tid, qualified_tid))
        };

    let (_raw_switch_other, q_switch_other) =
        create_devpc_thread(world, &format!("Phase 11 Switch Target {seed}"))?;
    s.sync_world_snapshot(world)?;
    ms.sync_world_snapshot(world)?;

    // =========================================================================
    // Test 11b — All-4-ACP-Backend (`Agy`, `Codex`, `Claude`, `Pi`) Wire -> DB
    //            -> Desktop & Mobile Rendered DOM Exact Content & Order Parity
    //            (Runs before Bug #3 checks so all 4 backends always execute.)
    // =========================================================================
    for (backend_label, profile_id, uses_native_steer) in [
        ("agy", "agy", true),
        ("codex", "codex", true),
        // `canban_runtimes::AcpBackendKind` currently has `Agy`/`Codex`/`Pi`; Claude Code
        // (`claude-agent-acp`) wire frames (`_meta.claudeCode`) run over an ACP v1 session
        // just like `acp_subagent_protocols.rs`.
        ("claude", "agy", true),
        ("pi", "pi", false),
    ] {
        let backend_id = backend_label;
        let (raw_tid, q_tid) = create_devpc_bot_thread(
            world,
            &format!("Phase 11 Parity {backend_id} {seed}"),
            profile_id,
        )?;
        s.sync_world_snapshot(world)?;
        ms.sync_world_snapshot(world)?;
        {
            let tid_d = q_tid.clone();
            s.act(move |ui| chats_state::open_thread(ui, tid_d))?;
            let tid_m = q_tid.clone();
            ms.act(move |_, st| {
                st.pop();
                st.push_chat(tid_m);
            })?;
        }
        s.pump_until(world, 8_000, true, |sess, _| {
            let tid = q_tid.clone();
            let init = sess.read(move |ui| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
            })?;
            Ok(init && sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        ms.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;

        let warm_send = format!("P11-{backend_id}-WarmSend-{seed}");
        let warm_thought = format!("P11-{backend_id}-WarmThought-{seed}");
        let warm_tool_id = format!("p11-tc-{backend_id}-{seed}");
        let warm_tool_title = format!("P11-{backend_id}-Tool-{seed}");
        let warm_tool_out = if backend_id == "pi" {
            format!("P11-Pi-Content-{seed}")
        } else {
            format!("P11-{backend_id}-ToolOut-{seed}")
        };
        let warm_reply_a = format!("P11-{backend_id}-WarmReplyA-{seed}-");
        let warm_reply_b = format!("P11-{backend_id}-WarmReplyB-{seed}");
        let warm_reply_full = format!("{warm_reply_a}{warm_reply_b}");

        let steer_send = format!("P11-{backend_id}-SteerSend-{seed}");
        let pre_steer = format!("P11-{backend_id}-PreSteer-{seed}-");
        let never_tail = format!("never-p11-{backend_id}-tail-{seed}");
        let codex_post_steer_cont = format!("P11-codex-PostSteerCont-{seed}");
        let steer_txt = format!("P11-{backend_id}-SteerMid-{seed}");
        let steered_a = format!("P11-{backend_id}-SteeredA-{seed}-");
        let steered_b = format!("P11-{backend_id}-SteeredB-{seed}");
        let expected_steered_reply = if backend_id == "codex" {
            format!("[steered: {steer_txt}]{codex_post_steer_cont}")
        } else {
            format!("{steered_a}{steered_b}")
        };

        clear_devpc_acp(world);
        {
            let acp = world.acp("devpc").context("Phase 11b: devpc acp missing")?;
            let tool_update = if backend_id == "pi" {
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": warm_tool_id,
                    "title": warm_tool_title,
                    "status": "completed",
                    "content": [{
                        "type": "content",
                        "content": { "type": "text", "text": warm_tool_out }
                    }]
                })
            } else {
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": warm_tool_id,
                    "title": warm_tool_title,
                    "status": "completed",
                    "rawOutput": { "ok": true, "detail": warm_tool_out }
                })
            };
            let tool_call_frame = if backend_id == "claude" {
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": warm_tool_id,
                    "title": warm_tool_title,
                    "status": "in_progress",
                    "rawInput": { "backend": backend_id },
                    "_meta": {
                        "claudeCode": {
                            "toolName": "Read"
                        }
                    }
                })
            } else {
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": warm_tool_id,
                    "title": warm_tool_title,
                    "status": "in_progress",
                    "rawInput": { "backend": backend_id }
                })
            };
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": warm_thought }
                    }),
                    tool_call_frame,
                    tool_update,
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": warm_reply_a }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": warm_reply_b }
                    }),
                ],
                inter_chunk_delay_ms: 25,
                ..SimAcpScriptedTurn::default()
            });
            let second_chunk_text = if backend_id == "codex" {
                codex_post_steer_cont.clone()
            } else {
                never_tail.clone()
            };
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": pre_steer }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": second_chunk_text }
                    }),
                ],
                inter_chunk_delay_ms: 4_000,
                ..SimAcpScriptedTurn::default()
            });
            if backend_id != "codex" {
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": steered_a }
                        }),
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": steered_b }
                        }),
                    ],
                    inter_chunk_delay_ms: 25,
                    ..SimAcpScriptedTurn::default()
                });
            }
        }

        // Turn 1: Warm multi-part turn driven from Desktop UI.
        {
            let txt = warm_send.clone();
            s.act(move |ui| {
                ui.chats.draft.set(txt);
                chats_state::send_message(ui);
            })?;
        }
        s.pump_until(world, 15_000, true, |sess, w| {
            let list = w.server("devpc").unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": raw_tid, "limit": 100 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let done = msgs.iter().any(|m| {
                m.sender_kind != ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains(&warm_reply_full)
            });
            Ok(!any_streaming
                && done
                && sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&warm_reply_full))
        })?;

        // Turn 2: Start slow turn, wait until pre_steer is rendered in Desktop DOM, then steer!
        {
            let txt = steer_send.clone();
            s.act(move |ui| {
                ui.chats.draft.set(txt);
                chats_state::send_message(ui);
            })?;
        }
        s.pump_until(world, 15_000, true, |sess, w| {
            let phase_ok = if uses_native_steer {
                w.server("devpc")
                    .and_then(|srv| srv.live_acp_session_phase(&raw_tid))
                    .is_some_and(|p| p.can_native_steer())
            } else {
                true
            };
            Ok(phase_ok && sess.mounted.text(&pre_steer))
        })?;
        {
            let tid = q_tid.clone();
            let txt = steer_txt.clone();
            s.act(move |ui| {
                chats_state::send_payload(ui, tid, txt, Vec::new(), "chat.steer", false);
            })?;
        }
        s.pump_until(world, 15_000, true, |sess, w| {
            let list = w.server("devpc").unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": raw_tid, "limit": 100 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let done = msgs.iter().any(|m| {
                m.sender_kind != ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains(&expected_steered_reply)
            });
            Ok(!any_streaming
                && done
                && sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&expected_steered_reply))
        })?;
        for _ in 0..3 {
            s.step_world(world, true)?;
        }

        // Sync Mobile UI so it receives all live ChatDeltas/snapshots for this thread as well.
        ms.sync_world_snapshot(world)?;
        ms.pump_until(world, 10_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&expected_steered_reply))
        })?;
        for _ in 0..3 {
            ms.step_world(world, true)?;
        }

        let db_msgs: Vec<ChatMessage> = serde_json::from_value(
            world.server("devpc").unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": raw_tid, "limit": 100 }),
            )?["messages"]
                .clone(),
        )?;
        let db_ids: Vec<&str> = db_msgs.iter().map(|m| m.id.as_str()).collect();

        let desk_dom_before = s.mounted.all_visible_texts();
        let mob_dom_before = ms.mounted.all_visible_texts();
        let desk_ids_before: Vec<String> = {
            let tid = q_tid.clone();
            s.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid)
                        .map(|st| {
                            st.messages
                                .iter()
                                .map(|msg| unqualified_entity_id(&msg.id).to_owned())
                                .collect()
                        })
                        .unwrap_or_default()
                })
            })?
        };

        // Switch BOTH Desktop and Mobile away to `q_switch_other` and back to `q_tid`.
        {
            let other_d = q_switch_other.clone();
            s.act(move |ui| chats_state::open_thread(ui, other_d))?;
            let other_m = q_switch_other.clone();
            ms.act(move |_, st| {
                st.pop();
                st.push_chat(other_m);
            })?;
        }
        s.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        ms.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        {
            let tid_d = q_tid.clone();
            s.act(move |ui| {
                chats_state::open_thread(ui, tid_d.clone());
                chats_state::load_thread_messages(ui, tid_d, false);
            })?;
            let tid_m = q_tid.clone();
            ms.act(move |_, st| {
                st.pop();
                st.push_chat(tid_m);
            })?;
        }
        s.pump_until(world, 10_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&expected_steered_reply))
        })?;
        ms.pump_until(world, 10_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&expected_steered_reply))
        })?;
        for _ in 0..3 {
            s.step_world(world, true)?;
            ms.step_world(world, true)?;
        }

        let desk_dom_after = s.mounted.all_visible_texts();
        let mob_dom_after = ms.mounted.all_visible_texts();
        let desk_ids_after: Vec<String> = {
            let tid = q_tid.clone();
            s.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid)
                        .map(|st| {
                            st.messages
                                .iter()
                                .map(|msg| unqualified_entity_id(&msg.id).to_owned())
                                .collect()
                        })
                        .unwrap_or_default()
                })
            })?
        };
        let mob_ids_after: Vec<String> = {
            let tid = q_tid.clone();
            ms.read(move |ui, _| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid)
                        .map(|st| {
                            st.messages
                                .iter()
                                .map(|msg| unqualified_entity_id(&msg.id).to_owned())
                                .collect()
                        })
                        .unwrap_or_default()
                })
            })?
        };

        let ordered_markers: Vec<(&str, &str)> = vec![
            ("warm_send", warm_send.as_str()),
            ("warm_reply_full", warm_reply_full.as_str()),
            ("steer_send", steer_send.as_str()),
            ("pre_steer", pre_steer.as_str()),
            ("steer_msg", steer_txt.as_str()),
            ("steered_reply", expected_steered_reply.as_str()),
        ];
        let forbidden: Vec<&str> = if backend_id == "codex" {
            Vec::new()
        } else {
            vec![never_tail.as_str()]
        };
        for (label, dom) in [
            (
                format!("Phase 11b ({backend_id}) Desktop before_switch"),
                &desk_dom_before,
            ),
            (
                format!("Phase 11b ({backend_id}) Desktop after_switch"),
                &desk_dom_after,
            ),
            (
                format!("Phase 11b ({backend_id}) Mobile before_switch"),
                &mob_dom_before,
            ),
            (
                format!("Phase 11b ({backend_id}) Mobile after_switch"),
                &mob_dom_after,
            ),
        ] {
            if let Err(err) =
                assert_rendered_dom_causal_order(dom, &ordered_markers, &forbidden, &label)
            {
                phase11_failures.push(err.to_string());
            }
        }

        let desk_before_refs: Vec<&str> = desk_ids_before.iter().map(String::as_str).collect();
        let desk_after_refs: Vec<&str> = desk_ids_after.iter().map(String::as_str).collect();
        let mob_after_refs: Vec<&str> = mob_ids_after.iter().map(String::as_str).collect();
        if db_ids != desk_before_refs || db_ids != desk_after_refs || db_ids != mob_after_refs {
            phase11_failures.push(format!(
                "Phase 11b ({backend_id}) DB<->Desktop<->Mobile ID order divergence: db={db_ids:?}, desk_before={desk_before_refs:?}, desk_after={desk_after_refs:?}, mob_after={mob_after_refs:?}"
            ));
        }

        // Wire-emitted -> DB -> Desktop DOM -> Mobile DOM completeness check (non-vacuous!).
        // Note: `acp_fake` records completed turns in `untainted_emitted_parent_replies()`; for
        // cancel-then-prompt (`pi`), the cancelled turn's `pre_steer` chunk is already verified in
        // DB & Desktop/Mobile DOM above, while all completed turns' chunks MUST appear here.
        let devpc_acp = world.acp("devpc").context("Phase 11b: devpc acp missing")?;
        let wire_chunks: Vec<String> = devpc_acp
            .untainted_emitted_parent_replies()
            .into_iter()
            .filter(|e| {
                e.kind == crate::acp_fake::SimAcpEmittedPartKind::Text
                    && e.thread_id.as_deref() == Some(raw_tid.as_str())
            })
            .map(|e| e.text)
            .collect();
        ensure!(
            !wire_chunks.is_empty()
                && wire_chunks.iter().any(|t| t.contains(&warm_reply_a))
                && wire_chunks.iter().any(|t| t.contains(&warm_reply_b))
                && (!uses_native_steer || wire_chunks.iter().any(|t| t.contains(&pre_steer))),
            "Phase 11b ({backend_id}): untainted wire telemetry missing expected warm/pre_steer chunks: {wire_chunks:?}"
        );
        if backend_id == "codex" {
            ensure!(
                wire_chunks
                    .iter()
                    .any(|t| t.contains(&format!("[steered: {steer_txt}]")))
                    && wire_chunks
                        .iter()
                        .any(|t| t.contains(&codex_post_steer_cont)),
                "Phase 11b (codex): wire telemetry missing expected steered chunks: {wire_chunks:?}"
            );
        } else {
            ensure!(
                wire_chunks.iter().any(|t| t.contains(&steered_a))
                    && wire_chunks.iter().any(|t| t.contains(&steered_b)),
                "Phase 11b ({backend_id}): wire telemetry missing expected steered chunks: {wire_chunks:?}"
            );
        }
        let desk_joined = desk_dom_after.join("\n");
        let mob_joined = mob_dom_after.join("\n");
        for chunk in &wire_chunks {
            let trimmed = chunk.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !db_msgs.iter().any(|m| msg_text(m).contains(trimmed)) {
                phase11_failures.push(format!(
                    "Phase 11b ({backend_id}) wire->DB loss: wire chunk {chunk:?} missing from DB"
                ));
            }
            if !desk_joined.contains(trimmed) {
                phase11_failures.push(format!(
                    "Phase 11b ({backend_id}) wire->Desktop DOM loss: wire chunk {chunk:?} missing from Desktop DOM"
                ));
            }
            if !mob_joined.contains(trimmed) {
                phase11_failures.push(format!(
                    "Phase 11b ({backend_id}) wire->Mobile DOM loss: wire chunk {chunk:?} missing from Mobile DOM"
                ));
            }
        }

        // Verify persisted Thinking + ToolCall parts (title, "completed", output/content) in DB
        // AND expand the tool+thought group via real button presses on Desktop & Mobile to verify
        // rendered DOM parity (honestly catching Pi BUG-P2 content loss in DB & UI DOM!).
        let warm_asst_db = db_msgs
            .iter()
            .find(|m| {
                m.sender_kind != ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains(&warm_reply_full)
            })
            .with_context(|| {
                format!("Phase 11b ({backend_id}): warm assistant message missing from DB")
            })?;
        if !warm_asst_db.parts.iter().any(|p| {
            matches!(
                p,
                ChatContentPart::Thinking { text } if text.contains(&warm_thought)
            )
        }) {
            phase11_failures.push(format!(
                "Phase 11b ({backend_id}) DB missing Thinking part {warm_thought:?}: parts={:?}",
                warm_asst_db.parts
            ));
        }
        let db_tc = warm_asst_db.parts.iter().find_map(|p| match p {
            ChatContentPart::ToolCall {
                id,
                name,
                status,
                output,
                ..
            } if id == &warm_tool_id => Some((name.clone(), status.clone(), output.clone())),
            _ => None,
        });
        match db_tc {
            None => {
                phase11_failures.push(format!(
                    "Phase 11b ({backend_id}) DB missing ToolCall '{warm_tool_id}': parts={:?}",
                    warm_asst_db.parts
                ));
            }
            Some((name, status, output)) => {
                if !name.contains(&warm_tool_title) || status != "completed" {
                    phase11_failures.push(format!(
                        "Phase 11b ({backend_id}) DB ToolCall mismatch: name={name:?} (expected {warm_tool_title:?}), status={status:?}"
                    ));
                }
                let out_str = output
                    .as_ref()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| v.to_string())
                    })
                    .unwrap_or_default();
                if !out_str.contains(&warm_tool_out) {
                    phase11_failures.push(format!(
                        "Phase 11b ({backend_id}) DB ToolCall output missing {warm_tool_out:?} (BUG-P2 on Pi): output={output:?}"
                    ));
                }
            }
        }
        // Expand `"Ran 1 tool"` group + tool row on Desktop and Mobile via real button presses.
        let desk_group_btn = s.mounted.find_button("Ran 1 tool").with_context(|| {
            format!(
                "Phase 11b ({backend_id}): Desktop missing \"Ran 1 tool\" button | dom={desk_dom_after:?}"
            )
        })?;
        s.event(desk_group_btn, EventKind::Press, &EventPayload::None)?;
        let mob_group_btn = ms.mounted.find_button("Ran 1 tool").with_context(|| {
            format!(
                "Phase 11b ({backend_id}): Mobile missing \"Ran 1 tool\" button | dom={mob_dom_after:?}"
            )
        })?;
        ms.event(mob_group_btn, EventKind::Press, &EventPayload::None)?;
        if let Some(btn) = s.mounted.find_button(&warm_tool_title) {
            s.event(btn, EventKind::Press, &EventPayload::None)?;
        }
        if let Some(btn) = ms.mounted.find_button(&warm_tool_title) {
            ms.event(btn, EventKind::Press, &EventPayload::None)?;
        }
        let desk_expanded_dom = s.mounted.all_visible_texts().join("\n");
        let mob_expanded_dom = ms.mounted.all_visible_texts().join("\n");
        for (surface, expanded_dom) in [
            ("Desktop", &desk_expanded_dom),
            ("Mobile", &mob_expanded_dom),
        ] {
            if !expanded_dom.contains(&warm_thought) {
                phase11_failures.push(format!(
                    "Phase 11b ({backend_id}) {surface} expanded DOM missing Thinking {warm_thought:?}"
                ));
            }
            if !expanded_dom.contains(&warm_tool_title) {
                phase11_failures.push(format!(
                    "Phase 11b ({backend_id}) {surface} expanded DOM missing ToolCall title {warm_tool_title:?}"
                ));
            }
            if !expanded_dom.contains(&warm_tool_out) {
                phase11_failures.push(format!(
                    "Phase 11b ({backend_id}) {surface} expanded DOM missing ToolCall output {warm_tool_out:?} (BUG-P2 on Pi)"
                ));
            }
        }

        if backend_id == "pi" {
            let pi_swarms = world.server("devpc").unwrap().call(
                "swarm.list",
                json!({ "thread_id": raw_tid, "include_completed": true }),
            )?;
            let pi_runs = world.server("devpc").unwrap().call(
                "agent.runs.list",
                json!({ "thread_id": raw_tid, "include_nested": true }),
            )?;
            let swarms_empty = pi_swarms["swarms"].as_array().is_some_and(Vec::is_empty);
            let runs_empty = pi_runs["runs"].as_array().is_some_and(Vec::is_empty);
            if !swarms_empty || !runs_empty {
                phase11_failures.push(format!(
                    "Phase 11b (pi) subagent negative-gating violated: swarms={pi_swarms}, runs={pi_runs}"
                ));
            }
        }
    }

    // =========================================================================
    // Test 11c — BUG-P5 Desktop vs Mobile Rendering Parity:
    //   1) Failed-Tool `error` + `output` parity: a single failed `tool_call`
    //      carrying BOTH `error` and `rawOutput` MUST render BOTH on Desktop &
    //      Mobile (Mobile `mobile/chats.rs` uses `if let Some(err) ... else if
    //      let Some(out_str) ...`, dropping `output`!).
    //   2) Empty `Plan` (`entries: []`) header parity: neither Desktop nor
    //      Mobile may render an orphan `"Plan"` header (Desktop `chats/view.rs`
    //      renders an empty `"Plan"` header when `steps.is_empty()`!).
    // =========================================================================
    {
        let (raw_p5_tid, q_p5_tid) =
            create_devpc_bot_thread(world, &format!("Phase 11c Tool Parity Pi {seed}"), "pi")?;
        s.sync_world_snapshot(world)?;
        ms.sync_world_snapshot(world)?;
        {
            let td = q_p5_tid.clone();
            s.act(move |ui| chats_state::open_thread(ui, td))?;
            let tm = q_p5_tid.clone();
            ms.act(move |_, st| {
                st.pop();
                st.push_chat(tm);
            })?;
        }
        s.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        ms.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;

        let tool_title = format!("P11c Failed Tool {seed}");
        let err_marker = format!("P11C_TOOL_ERROR_DETAIL_{seed}");
        let out_marker = format!("P11C_TOOL_STDOUT_DETAIL_{seed}");
        let final_txt = format!("P11c-After-Failed-Tool-{seed}");
        clear_devpc_acp(world);
        {
            let acp = world.acp("devpc").context("Phase 11c: devpc acp missing")?;
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": format!("p11c-tc-{seed}"),
                        "title": tool_title,
                        "status": "in_progress",
                        "rawInput": { "cmd": "check" }
                    }),
                    json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": format!("p11c-tc-{seed}"),
                        "title": tool_title,
                        "status": "failed",
                        "error": err_marker,
                        "rawOutput": out_marker
                    }),
                    // Empty ACP v1 `plan` update (reproduces Desktop's orphan `"Plan"` header!).
                    json!({
                        "sessionUpdate": "plan",
                        "entries": []
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": final_txt }
                    }),
                ],
                inter_chunk_delay_ms: 20,
                ..SimAcpScriptedTurn::default()
            });
        }
        s.act(move |ui| {
            ui.chats
                .draft
                .set(format!("Trigger failed tool parity {seed}"));
            chats_state::send_message(ui);
        })?;
        s.pump_until(world, 15_000, true, |sess, w| {
            let list = w.server("devpc").unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": raw_p5_tid, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            let done = msgs.iter().any(|m| {
                m.status == ChatMessageStatus::Completed && msg_text(m).contains(&final_txt)
            });
            Ok(done
                && sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&final_txt))
        })?;
        ms.sync_world_snapshot(world)?;
        ms.pump_until(world, 10_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&final_txt))
        })?;

        // Check empty `Plan` header parity BEFORE/AFTER expanding the failed tool.
        let desk_p5_nodes = s.mounted.all_visible_texts();
        let mob_p5_nodes = ms.mounted.all_visible_texts();
        let mut empty_plan_ok = true;
        if desk_p5_nodes.iter().any(|t| t.trim() == "Plan") {
            empty_plan_ok = false;
            phase11_failures.push(format!(
                "Phase 11c BUG-P5 Desktop empty-Plan parity violation: rendered orphan \"Plan\" header for empty Plan steps | dom={desk_p5_nodes:?}"
            ));
        }
        if mob_p5_nodes.iter().any(|t| t.trim() == "Plan") {
            empty_plan_ok = false;
            phase11_failures.push(format!(
                "Phase 11c BUG-P5 Mobile empty-Plan parity violation: rendered orphan \"Plan\" header for empty Plan steps | dom={mob_p5_nodes:?}"
            ));
        }
        if empty_plan_ok {
            world.hit("multihost_ui.empty_plan_header_desktop_mobile_parity_verified");
        }

        // Expand the single-tool summary row ("Ran 1 tool (1 failed)") on BOTH Desktop and Mobile
        // via real button press.
        let tool_summary_label = "Ran 1 tool (1 failed)";
        let desk_tool_btn = s
            .mounted
            .find_button(tool_summary_label)
            .with_context(|| {
                format!(
                    "Phase 11c: Desktop missing failed-tool summary button {tool_summary_label:?} | dom={:?}",
                    s.mounted.all_visible_texts()
                )
            })?;
        s.event(desk_tool_btn, EventKind::Press, &EventPayload::None)?;
        let mob_tool_btn = ms
            .mounted
            .find_button(tool_summary_label)
            .with_context(|| {
                format!(
                    "Phase 11c: Mobile missing failed-tool summary button {tool_summary_label:?} | dom={:?}",
                    ms.mounted.all_visible_texts()
                )
            })?;
        ms.event(mob_tool_btn, EventKind::Press, &EventPayload::None)?;
        let desk_p5_dom = s.mounted.all_visible_texts().join("\n");
        let mob_p5_dom = ms.mounted.all_visible_texts().join("\n");
        let mut p5_ok = true;
        if !desk_p5_dom.contains(&err_marker) || !desk_p5_dom.contains(&out_marker) {
            p5_ok = false;
            phase11_failures.push(format!(
                "Phase 11c BUG-P5 Desktop failed-tool missing error/output: has_err={}, has_out={}",
                desk_p5_dom.contains(&err_marker),
                desk_p5_dom.contains(&out_marker)
            ));
        }
        if !mob_p5_dom.contains(&err_marker) || !mob_p5_dom.contains(&out_marker) {
            p5_ok = false;
            phase11_failures.push(format!(
                "Phase 11c BUG-P5 Mobile failed-tool parity violation (drops output when error is present): has_err={}, has_out={}",
                mob_p5_dom.contains(&err_marker),
                mob_p5_dom.contains(&out_marker)
            ));
        }
        if p5_ok {
            world.hit("multihost_ui.tool_error_output_desktop_mobile_parity_verified");
        }
    }

    // =========================================================================
    // Test 11a — Bug #3 Deterministic Reproduction: Multiple Pending
    //            `optimistic:*` Placeholders Under Full-Page `chat.messages.list`
    //            Merge (`merge_chat_messages_monotonic`) MUST Preserve
    //            Chronological Insertion Order (NEVER Scramble Into Alphabetical
    //            ID Order!)
    // =========================================================================
    {
        // Sub-case A: Desktop UI — `optimistic:chat-steer-...` (sent FIRST) +
        // `optimistic:chat-send-...` (sent SECOND) while an earlier full-page
        // `chat.messages.list` RPC lands first over high WAN latency!
        let (_raw_b3a, q_b3a) =
            create_devpc_thread(world, &format!("Phase 11a Bug3 Steer+Send {seed}"))?;
        s.sync_world_snapshot(world)?;
        {
            let tid = q_b3a.clone();
            s.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        s.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;

        // Slow the devpc link so an in-flight `chat.messages.list` started at T0
        // returns BEFORE sends started at T0 + 200ms settle!
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(600));
        world.set_link_max_message_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(650));

        let b3a_first = format!("Bug3A-First-Chrono-Steer-{seed}");
        let b3a_second = format!("Bug3A-Second-Chrono-Send-{seed}");
        let list_completed_before = s.completed_rpc_count("chat.messages.list");
        {
            let tid = q_b3a.clone();
            s.act(move |ui| chats_state::load_thread_messages(ui, tid, false))?;
        }
        s.flush_queued_rpcs_to_world(world)?;
        world.advance(Duration::from_millis(200))?;
        {
            let tid = q_b3a.clone();
            let first = b3a_first.clone();
            let second = b3a_second.clone();
            s.act_at_now(move |ui| {
                // First inserted: `optimistic:chat-steer-...` (lexicographically GREATER!)
                chats_state::send_payload(ui, tid.clone(), first, Vec::new(), "chat.steer", false);
                // Second inserted: `optimistic:chat-send-...` (lexicographically SMALLER!)
                chats_state::send_payload(ui, tid, second, Vec::new(), "chat.send", false);
            })?;
        }
        // Verify pre-merge chronological order in BOTH state and mounted DOM.
        let dom_pre_b3a = s.mounted.all_visible_texts();
        assert_rendered_dom_causal_order(
            &dom_pre_b3a,
            &[("first", &b3a_first), ("second", &b3a_second)],
            &[],
            "Phase 11a Bug #3A pre-merge",
        )?;

        // Wait until the earlier full-page `chat.messages.list` RPC lands while BOTH optimistic
        // placeholders are still pending (their send RPCs are still in flight across the WAN!).
        s.flush_queued_rpcs_to_world(world)?;
        s.pump_until(world, 5_000, true, |sess, _| {
            Ok(sess.completed_rpc_count("chat.messages.list") > list_completed_before)
        })?;

        let state_after_b3a: Vec<(String, String)> = {
            let tid = q_b3a.clone();
            s.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid)
                        .map(|st| {
                            st.messages
                                .iter()
                                .map(|msg| (msg.id.clone(), msg_text(msg)))
                                .collect()
                        })
                        .unwrap_or_default()
                })
            })?
        };
        let dom_after_b3a = s.mounted.all_visible_texts();
        let mut bug3_ok = true;
        let p1_state = state_after_b3a
            .iter()
            .position(|(_, t)| t.contains(&b3a_first));
        let p2_state = state_after_b3a
            .iter()
            .position(|(_, t)| t.contains(&b3a_second));
        if !matches!((p1_state, p2_state), (Some(i1), Some(i2)) if i1 < i2) {
            bug3_ok = false;
            phase11_failures.push(format!(
                "Phase 11a Bug #3A (Desktop steer+send full-page merge) PLACEHOLDER ORDER SCRAMBLED in ui.chats.threads: first={p1_state:?}, second={p2_state:?} | msgs={state_after_b3a:?}"
            ));
        }
        if let Err(err) = assert_rendered_dom_causal_order(
            &dom_after_b3a,
            &[("first", &b3a_first), ("second", &b3a_second)],
            &[],
            "Phase 11a Bug #3A Desktop DOM post-merge",
        ) {
            bug3_ok = false;
            phase11_failures.push(err.to_string());
        }

        // Restore low latency and drain remaining in-flight RPCs cleanly.
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.set_link_max_message_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(15));
        s.pump_until(world, 15_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;

        // Sub-case B: Fresh `DesktopSimSession` exercising unpadded counter wrap
        // `optimistic:chat-send-{now_ms}-9` (FIRST) vs `optimistic:chat-send-{now_ms}-10` (SECOND)
        // at the exact same `now_ms`, undergoing full-page `chat.messages.list` merge!
        let (_raw_b3b_scratch, q_b3b_scratch) =
            create_devpc_thread(world, &format!("Phase 11a Bug3 Scratch {seed}"))?;
        let (_raw_b3b, q_b3b) =
            create_devpc_thread(world, &format!("Phase 11a Bug3 Counter 9-vs-10 {seed}"))?;
        let mut desk_b3 = DesktopSimSession::new(world, seed ^ 0xB063)?;
        {
            let scratch = q_b3b_scratch.clone();
            desk_b3.act(move |ui| chats_state::open_thread(ui, scratch))?;
        }
        desk_b3.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        // Advance `desk_b3`'s internal `request_seq` to 8 via 8 queued items on the scratch thread
        // (each `enqueue_current` calls `next_request_key("queue", ...)` without touching ACP!).
        desk_b3.act_at_now(move |ui| {
            for i in 0..8 {
                ui.chats.draft.set(format!("bump-seq-{i}"));
                chats_state::enqueue_current(ui);
            }
        })?;
        {
            let tid = q_b3b.clone();
            desk_b3.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        desk_b3.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;

        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(600));
        world.set_link_max_message_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(650));

        let b3b_9 = format!("Bug3B-Seq9-First-{seed}");
        let b3b_10 = format!("Bug3B-Seq10-Second-{seed}");
        let b3b_list_before = desk_b3.completed_rpc_count("chat.messages.list");
        {
            let tid = q_b3b.clone();
            desk_b3.act(move |ui| chats_state::load_thread_messages(ui, tid, false))?;
        }
        desk_b3.flush_queued_rpcs_to_world(world)?;
        world.advance(Duration::from_millis(200))?;
        {
            let tid = q_b3b.clone();
            let msg9 = b3b_9.clone();
            let msg10 = b3b_10.clone();
            desk_b3.act_at_now(move |ui| {
                // seq=9 -> `optimistic:chat-send-{t}-9` (FIRST chronologically, GREATER alphabetically!)
                chats_state::send_payload(ui, tid.clone(), msg9, Vec::new(), "chat.send", false);
                // seq=10 -> `optimistic:chat-send-{t}-10` (SECOND chronologically, SMALLER alphabetically!)
                chats_state::send_payload(ui, tid, msg10, Vec::new(), "chat.send", false);
            })?;
        }
        desk_b3.flush_queued_rpcs_to_world(world)?;
        desk_b3.pump_until(world, 5_000, true, |sess, _| {
            Ok(sess.completed_rpc_count("chat.messages.list") > b3b_list_before)
        })?;

        let state_after_b3b: Vec<(String, String)> = {
            let tid = q_b3b.clone();
            desk_b3.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid)
                        .map(|st| {
                            st.messages
                                .iter()
                                .map(|msg| (msg.id.clone(), msg_text(msg)))
                                .collect()
                        })
                        .unwrap_or_default()
                })
            })?
        };
        let dom_after_b3b = desk_b3.mounted.all_visible_texts();
        let p9 = state_after_b3b.iter().position(|(_, t)| t.contains(&b3b_9));
        let p10 = state_after_b3b
            .iter()
            .position(|(_, t)| t.contains(&b3b_10));
        if !matches!((p9, p10), (Some(i9), Some(i10)) if i9 < i10) {
            bug3_ok = false;
            phase11_failures.push(format!(
                "Phase 11a Bug #3B (Desktop unpadded -9 vs -10 full-page merge) PLACEHOLDER ORDER SCRAMBLED: seq9={p9:?}, seq10={p10:?} | msgs={state_after_b3b:?}"
            ));
        }
        if let Err(err) = assert_rendered_dom_causal_order(
            &dom_after_b3b,
            &[("seq9_first", &b3b_9), ("seq10_second", &b3b_10)],
            &[],
            "Phase 11a Bug #3B Desktop DOM (-9 vs -10) post-merge",
        ) {
            bug3_ok = false;
            phase11_failures.push(err.to_string());
        }

        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.set_link_max_message_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(15));
        desk_b3.pump_until(world, 15_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;

        // Sub-case C: Mobile UI (`MobileSimSession`) full-page `chat.messages.list` merge
        // (`mobile/chats.rs` -> `merge_chat_messages_monotonic(..., true)`) with pending
        // `optimistic:chat-steer-...` (FIRST) + `optimistic:chat-send-...` (SECOND).
        let (raw_b3c, q_b3c) =
            create_devpc_thread(world, &format!("Phase 11a Bug3 Mobile Merge {seed}"))?;
        // Seed 1 persisted message directly on `devpc` (simulating another client/bot so
        // `PRIMARY_CLIENT`'s `ReadCache` is cold while `thread.last_sequence == 1`), guaranteeing
        // Mobile issues a real full-page `chat.messages.list` RPC when opening `q_b3c`.
        let _ = world.server("devpc").unwrap().call(
            "chat.send",
            json!({
                "thread_id": raw_b3c,
                "text": format!("Bug3C-Mobile-Seed-{seed}"),
                "client_request_key": format!("p11a-b3c-seed-{seed}"),
                "trigger_turn": false,
            }),
        )?;
        world.heal_and_quiesce(8_000)?;
        ms.sync_world_snapshot(world)?;
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(600));
        world.set_link_max_message_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(650));

        let b3c_first = format!("Bug3C-Mobile-First-Steer-{seed}");
        let b3c_second = format!("Bug3C-Mobile-Second-Send-{seed}");
        let b3c_list_before = ms.completed_rpc_count("chat.messages.list");
        {
            let tid = q_b3c.clone();
            ms.act(move |ui, st| {
                st.pop();
                st.push_chat(tid.clone());
                chats_state::load_thread_messages(ui, tid, false);
            })?;
        }
        ms.flush_queued_rpcs_to_world(world)?;
        world.advance(Duration::from_millis(200))?;
        {
            let tid = q_b3c.clone();
            let first = b3c_first.clone();
            let second = b3c_second.clone();
            ms.act_at_now(move |ui, _| {
                chats_state::send_payload(ui, tid.clone(), first, Vec::new(), "chat.steer", false);
                chats_state::send_payload(ui, tid, second, Vec::new(), "chat.send", false);
            })?;
        }
        ms.flush_queued_rpcs_to_world(world)?;
        ms.pump_until(world, 5_000, true, |sess, _| {
            Ok(sess.completed_rpc_count("chat.messages.list") > b3c_list_before)
        })?;
        let state_after_b3c: Vec<(String, String)> = {
            let tid = q_b3c.clone();
            ms.read(move |ui, _| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid)
                        .map(|st| {
                            st.messages
                                .iter()
                                .map(|msg| (msg.id.clone(), msg_text(msg)))
                                .collect()
                        })
                        .unwrap_or_default()
                })
            })?
        };
        let dom_after_b3c = ms.mounted.all_visible_texts();
        let pc1 = state_after_b3c
            .iter()
            .position(|(_, t)| t.contains(&b3c_first));
        let pc2 = state_after_b3c
            .iter()
            .position(|(_, t)| t.contains(&b3c_second));
        if !matches!((pc1, pc2), (Some(i1), Some(i2)) if i1 < i2) {
            bug3_ok = false;
            phase11_failures.push(format!(
                "Phase 11a Bug #3C (Mobile full-page merge) PLACEHOLDER ORDER SCRAMBLED: first={pc1:?}, second={pc2:?} | msgs={state_after_b3c:?}"
            ));
        }
        if let Err(err) = assert_rendered_dom_causal_order(
            &dom_after_b3c,
            &[("mob_first", &b3c_first), ("mob_second", &b3c_second)],
            &[],
            "Phase 11a Bug #3C Mobile DOM post-merge",
        ) {
            bug3_ok = false;
            phase11_failures.push(err.to_string());
        }

        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.set_link_max_message_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(15));
        ms.pump_until(world, 15_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;

        if bug3_ok {
            world.hit("multihost_ui.pending_placeholder_full_page_merge_order_preserved");
        }
    }

    ensure!(
        phase11_failures.is_empty(),
        "Phase 11 reproduced {} production bug(s):\n  - {}",
        phase11_failures.len(),
        phase11_failures.join("\n  - ")
    );
    world.hit("multihost_ui.all_4_acp_backends_wire_to_dom_parity_verified");
    world.heal_and_quiesce(8_000)?;
    Ok(())
}

/// Deterministic verifier for Issue #2 (Desktop sleep/suspend -> WebUI writes during sleep ->
/// Desktop wake/reconnect auto-catches up ALL intermediate messages BEFORE any post-wake op,
/// plus post-wake op arrives with zero gaps or duplicates).
///
/// Called both from `multihost_ui_interaction` (Phase 12) and from `run_ui_wan_swarm_chaos_slice`
/// (random `chaos` swarm seeds) with randomized sleep duration and intermediate message count.
fn assert_desktop_sleep_resume_webui_sync(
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

/// Randomized Swarm UI/WebUI Chaos Driver wired into `chaos.rs` (Item #3).
///
/// Deterministically drives randomized sequences of Desktop (`frame::screen`), Native Mobile
/// (`mobile::screen` + `ClientBackend`), and WebUI (`WebUiSimSession`: `mobile::screen` +
/// `WebSyncEngine` + real `canban-web` gateway) interactions (send, queue, steer, stop, switch
/// thread, card move/update, action.resolve, offline/reload/reconnect) under randomized WAN
/// latency and faults, asserting `t=0ms` non-blocking optimistic TTFF and global zero-duplicate
/// ACP delivery.
pub(crate) fn run_ui_wan_swarm_chaos_slice(
    world: &mut SimWorld,
    seed: u64,
    desktop_local: bool,
    target_remote: Option<&str>,
) -> Result<()> {
    use rand::{Rng, SeedableRng, rngs::StdRng};

    let mut rng = StdRng::seed_from_u64(seed ^ 0x8B1A_77E5_C0DE_51A9);
    let wan_up_ms = rng.random_range(100..=600);
    let wan_down_ms = rng.random_range(150..=900);

    // Register simulated ACP binaries on all chaos servers so host-scoped `acp.runtimes.list`
    // (introduced by Multi-Host Bots) reports installed runtimes matching `SimAcpTransport`.
    let server_names: Vec<String> = world.servers.keys().cloned().collect();
    for host_name in &server_names {
        if let Some(exec) = world.exec_runner(host_name) {
            for bin in ["agy", "codex", "claude", "pi", "pi-acp"] {
                exec.register_executable(bin, format!("/sim/bin/{bin}"));
            }
        }
    }

    // Pick a live server host for mounted WebUI (`WebSyncEngine` + real `canban-web` gateway),
    // preferring a host with no active workflow runs so `max_agents` is free.
    let web_host = if desktop_local && world.server("local-server").is_some() {
        "local-server".to_owned()
    } else if let Some(idle_srv) = world.servers.keys().find(|h| {
        world
            .server(h)
            .and_then(|s| s.snapshot().ok())
            .is_some_and(|snap| snap.workflow_runs.is_empty())
    }) {
        idle_srv.clone()
    } else if let Some(rem) = target_remote.filter(|r| world.server(r).is_some()) {
        rem.to_owned()
    } else {
        let Some(first) = world.servers.keys().next().cloned() else {
            return Ok(());
        };
        first
    };
    // [B-SETUP] Ensure the selected host has agent concurrency headroom above any running workflows/terminals.
    let _ = world.server_call(
        &web_host,
        "scheduler.configure",
        json!({ "max_agents": 64 }),
    );

    // 1. Mounted WebUI (`mobile::screen` + `WebSyncEngine` + real `canban-web` `/api/rpc` + WS `/api/events`):
    if world.server(&web_host).is_some() {
        let mut web = WebUiSimSession::new(world, &web_host, seed, 20, 20)
            .with_context(|| format!("CHAOS UI SWARM: WebUiSimSession::new({web_host}) failed"))?;
        let web_tid = match world.web_rpc(
            &web_host,
            web.session_token(),
            "chat.thread.create",
            json!({
                "scope_id": canban_types::GLOBAL_PROJECT_ID,
                "title": format!("Chaos WebUI Swarm Thread {seed}"),
            }),
        ) {
            Ok(v) => v["thread"]["id"].as_str().map(str::to_owned),
            Err(_) => None,
        };
        if let Some(web_tid) = web_tid {
            web.refresh_server_snapshot_world(world)?;
            {
                let tid = web_tid.clone();
                web.act(move |_, st| st.push_chat(tid))?;
            }
            web.pump_until(world, 3_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending())
            })?;
            web.set_wan_latency(world, wan_up_ms, wan_down_ms);

            // Clear any leftover scripted turns or transient failpoints from earlier chaos ops
            // so this mounted UI slice deterministically consumes its own scripted turn.
            if let Some(acp) = world.acp(&web_host) {
                acp.failpoints().clear();
                let mut st = acp.state().lock().unwrap();
                st.scripted_turns.clear();
                st.hold_merge_queue_turns = false;
                st.handshake_delay_ms = 0;
                drop(st);
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("ChaosWebReply-{seed}") }
                    })],
                    inter_chunk_delay_ms: 40,
                    ..SimAcpScriptedTurn::default()
                });
            }
            let t0 = world.now_ms();
            // Arm continuous 0-rebuild guard across focus, soft keyboard open/close/reopen,
            // typing, Send, live streaming `chat.delta`, and reply completion.
            web.watch_chat_composer_zero_rebuild("chaos_webui_send_and_keyboard")?;
            web.focus_composer()?;
            web.set_web_keyboard(true, 300.0)?;
            web.set_web_keyboard(false, 0.0)?;
            web.set_web_keyboard(true, 300.0)?;
            web.type_composer(&format!("Chaos WebUI send {seed}"))?;
            web.press("Send")?;
            ensure!(
                world.now_ms() == t0 && web.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
                "CHAOS UI SWARM (WebUI): Send did not provide t=0ms Stop feedback"
            );
            web.pump_until(world, 20_000, true, |sess, _| {
                Ok(sess.mounted.text(&format!("ChaosWebReply-{seed}")))
            })?;
            web.set_web_keyboard(false, 0.0)?;
            web.clear_zero_rebuild_watch();

            // Mounted WebUI (`WebUiSimSession` + `WebSyncEngine` + real `canban-web` WS `/api/events`)
            // live mid-stream `chat.steer` + thread switch + browser reload + full rendered DOM
            // content & causal order parity `[send < pre_steer < steer < post_steer]`.
            let web_steer_bot = world.web_rpc(
                &web_host,
                web.session_token(),
                "bot.create",
                json!({
                    "name": format!("Chaos WebUI Steer Agy {seed}"),
                    "profile_id": "agy",
                }),
            )?;
            let web_steer_bot_id = web_steer_bot["bot"]["id"]
                .as_str()
                .context("CHAOS UI SWARM (WebUI): steer bot.create missing bot.id")?;
            let web_steer_tid = format!("thread:bot:{}", unqualified_entity_id(web_steer_bot_id));
            web.refresh_server_snapshot_world(world)?;
            {
                let tid = web_steer_tid.clone();
                web.act(move |_, st| {
                    st.pop();
                    st.push_chat(tid);
                })?;
            }
            web.pump_until(world, 10_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending())
            })?;

            let web_send_txt = format!("ChaosWebSteerSend-{seed}");
            let web_pre_txt = format!("ChaosWebSteerPre-{seed}-");
            let web_never_tail = format!("never-chaos-web-steer-tail-{seed}");
            let web_steer_txt = format!("ChaosWebSteerMid-{seed}");
            let web_reply_a = format!("ChaosWebSteerReplyA-{seed}-");
            let web_reply_b = format!("ChaosWebSteerReplyB-{seed}");
            let web_reply_full = format!("{web_reply_a}{web_reply_b}");
            if let Some(acp) = world.acp(&web_host) {
                acp.failpoints().clear();
                let mut st = acp.state().lock().unwrap();
                st.scripted_turns.clear();
                st.hold_merge_queue_turns = false;
                st.handshake_delay_ms = 0;
                drop(st);
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": web_pre_txt }
                        }),
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": web_never_tail }
                        }),
                    ],
                    inter_chunk_delay_ms: 15_000,
                    ..SimAcpScriptedTurn::default()
                });
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": web_reply_a }
                        }),
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": web_reply_b }
                        }),
                    ],
                    inter_chunk_delay_ms: 40,
                    ..SimAcpScriptedTurn::default()
                });
            }
            web.watch_chat_composer_zero_rebuild("chaos_webui_steer_and_stream")?;
            web.focus_composer()?;
            web.set_web_keyboard(true, 300.0)?;
            web.type_composer(&web_send_txt)?;
            web.press("Send")?;
            web.pump_until(world, 25_000, true, |sess, w| {
                let phase_ok = w
                    .server(&web_host)
                    .and_then(|srv| srv.live_acp_session_phase(&web_steer_tid))
                    .is_some_and(|p| p.can_native_steer());
                Ok(phase_ok && sess.mounted.text(&web_pre_txt))
            })
            .context("CHAOS UI SWARM (WebUI): steer target did not reach can_native_steer + visible pre-steer chunk")?;
            // Toggle soft keyboard mid-stream while typing & queuing a steer message:
            // must preserve exact composer container & input NodeId (0 rebuilds).
            web.set_web_keyboard(false, 0.0)?;
            web.focus_composer()?;
            web.set_web_keyboard(true, 300.0)?;
            web.type_composer(&web_steer_txt)?;
            web.press("Queue")?;
            web.pump_until(world, 8_000, true, |sess, _| {
                Ok(sess.mounted.node("Steer now").is_some())
            })?;
            web.press("Steer now")?;
            web.pump_until(world, 25_000, true, |sess, w| {
                let srv = w.server(&web_host).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": web_steer_tid, "limit": 100 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                let any_streaming = msgs
                    .iter()
                    .any(|m| m.status == ChatMessageStatus::Streaming);
                let done = msgs.iter().any(|m| {
                    m.sender_kind != ChatSenderKind::User
                        && m.status == ChatMessageStatus::Completed
                        && web_msg_text(m).contains(&web_reply_full)
                });
                Ok(!any_streaming
                    && done
                    && !sess.has_in_flight_or_pending()
                    && sess.mounted.text(&web_reply_full))
            })?;
            web.set_web_keyboard(false, 0.0)?;
            ensure!(
                web.zero_rebuild_pumps_checked() >= 4,
                "CHAOS UI SWARM (WebUI): expected >=4 continuous 0-rebuild pump checks, got {}",
                web.zero_rebuild_pumps_checked()
            );
            web.clear_zero_rebuild_watch();
            world.hit("chaos.webui.composer_zero_rebuild_verified");
            for _ in 0..3 {
                web.step_world(world, true)?;
            }
            let web_db_msgs: Vec<ChatMessage> = serde_json::from_value(
                world.server(&web_host).unwrap().call(
                    "chat.messages.list",
                    json!({ "thread_id": web_steer_tid, "limit": 100 }),
                )?["messages"]
                    .clone(),
            )?;
            let web_db_ids: Vec<&str> = web_db_msgs.iter().map(|m| m.id.as_str()).collect();
            let web_dom_before = web.mounted.all_visible_texts();
            // Switch away to `web_tid` and back to `web_steer_tid`.
            {
                let other = web_tid.clone();
                web.act(move |_, st| {
                    st.pop();
                    st.push_chat(other);
                })?;
            }
            web.pump_until(world, 12_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending())
            })?;
            {
                let tid = web_steer_tid.clone();
                web.act(move |_, st| {
                    st.pop();
                    st.push_chat(tid);
                })?;
            }
            web.pump_until(world, 12_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending() && sess.mounted.text(&web_reply_full))
            })?;
            for _ in 0..3 {
                web.step_world(world, true)?;
            }
            let web_dom_after_switch = web.mounted.all_visible_texts();
            // Full browser reload (`WebSyncEngine` localStorage JSON reload + unmount/remount).
            let (_, web_restored_cache) = web.simulate_browser_reload(world.now_ms())?;
            ensure!(
                web_restored_cache,
                "CHAOS UI SWARM (WebUI): simulate_browser_reload failed to restore ReadCache"
            );
            web.act(move |ui, st| {
                ui.chats.threads.update(|m| {
                    m.clear();
                });
                st.pop();
            })?;
            web.pump()?;
            {
                let tid = web_steer_tid.clone();
                web.act(move |_, st| st.push_chat(tid))?;
            }
            web.pump_until(world, 15_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending() && sess.mounted.text(&web_reply_full))
            })?;
            for _ in 0..3 {
                web.step_world(world, true)?;
            }
            let web_dom_after_reload = web.mounted.all_visible_texts();
            let web_ids_after_reload: Vec<String> = {
                let tid = web_steer_tid.clone();
                web.read(move |ui, _| {
                    ui.chats.threads.with_untracked(|m| {
                        m.get(&tid)
                            .map(|st| st.messages.iter().map(|msg| msg.id.clone()).collect())
                            .unwrap_or_default()
                    })
                })?
            };
            let web_markers = [
                ("send", web_send_txt.as_str()),
                ("pre_steer", web_pre_txt.as_str()),
                ("steer", web_steer_txt.as_str()),
                ("post_steer_reply", web_reply_full.as_str()),
            ];
            let web_forbid = [web_never_tail.as_str()];
            assert_rendered_dom_causal_order(
                &web_dom_before,
                &web_markers,
                &web_forbid,
                "CHAOS UI SWARM (WebUI) before_switch",
            )?;
            assert_rendered_dom_causal_order(
                &web_dom_after_switch,
                &web_markers,
                &web_forbid,
                "CHAOS UI SWARM (WebUI) after_switch",
            )?;
            assert_rendered_dom_causal_order(
                &web_dom_after_reload,
                &web_markers,
                &web_forbid,
                "CHAOS UI SWARM (WebUI) after_reload",
            )?;
            let web_reload_refs: Vec<&str> =
                web_ids_after_reload.iter().map(String::as_str).collect();
            ensure!(
                web_db_ids == web_reload_refs,
                "CHAOS UI SWARM (WebUI) DB<->UI ID ORDER DIVERGENCE: db={web_db_ids:?}, reload={web_reload_refs:?}"
            );
            let web_acp = world
                .acp(&web_host)
                .context("CHAOS UI SWARM (WebUI): server acp missing")?;
            let web_wire_chunks: Vec<String> = web_acp
                .untainted_emitted_parent_replies()
                .into_iter()
                .filter(|e| {
                    e.kind == crate::acp_fake::SimAcpEmittedPartKind::Text
                        && e.thread_id.as_deref() == Some(web_steer_tid.as_str())
                })
                .map(|e| e.text)
                .collect();
            ensure!(
                !web_wire_chunks.is_empty()
                    && web_wire_chunks.iter().any(|t| t.contains(&web_pre_txt))
                    && web_wire_chunks.iter().any(|t| t.contains(&web_reply_a))
                    && web_wire_chunks.iter().any(|t| t.contains(&web_reply_b)),
                "CHAOS UI SWARM (WebUI): wire telemetry missing expected steer chunks: {web_wire_chunks:?}"
            );
            let joined = web_dom_after_reload.join("\n");
            for chunk in &web_wire_chunks {
                let trimmed = chunk.trim();
                if trimmed.is_empty() {
                    continue;
                }
                ensure!(
                    joined.contains(trimmed),
                    "CHAOS UI SWARM (WebUI) wire->DOM loss: wire chunk {chunk:?} missing from reloaded WebUI DOM"
                );
            }
            world.hit("chaos.ui_wan_swarm.webui_steer_causal_order");

            // Restore normal WAN latency before setting up the large-history slow-WAN slice.
            web.set_wan_latency(world, 20, 20);
            {
                let large_tid = WebUiSimSession::seed_large_chat_history_thread(
                    world,
                    &web_host,
                    web.session_token(),
                    &format!("Chaos Large History {seed}"),
                    &format!("ChaosLarge-{seed}"),
                    36,
                    12 * 1024,
                )?;
                web.refresh_server_snapshot_world(world)?;
                let slow_bps = 45_000 + ((seed % 4) * 15_000);
                web.set_wan_latency(world, wan_up_ms.min(1_500), wan_down_ms.min(2_000));
                web.set_wan_bandwidth_bps(Some(slow_bps));
                let timeouts_before = web.http_timeouts_triggered;
                {
                    let tid = large_tid.clone();
                    web.act(move |_, st| {
                        st.pop();
                        st.push_chat(tid);
                    })?;
                }
                {
                    let tid = large_tid.clone();
                    web.pump_until(world, 30_000, true, move |sess, _| {
                        let loaded = sess.read({
                            let tid = tid.clone();
                            move |ui, _| {
                                ui.chats.threads.with_untracked(|m| {
                                    m.get(&tid)
                                        .is_some_and(|st| st.initialized && !st.messages.is_empty())
                                })
                            }
                        })?;
                        Ok(loaded
                            && sess
                                .mounted
                                .text(&format!("ChaosLarge-{seed}-36 assistant reply")))
                    })?;
                }
                ensure!(
                    web.http_timeouts_triggered == timeouts_before,
                    "CHAOS UI SWARM (WebUI): large-history cold open timed out on slow WAN ({slow_bps} B/s)"
                );
                if web.mounted.node("Load earlier").is_some() {
                    web.press("Load earlier")?;
                    web.pump_until(world, 25_000, true, |sess, _| {
                        Ok(!sess.has_in_flight_or_pending())
                    })?;
                }
                let seqs = web.read({
                    let tid = large_tid.clone();
                    move |ui, _| {
                        ui.chats.threads.with_untracked(|m| {
                            m.get(&tid)
                                .map(|st| {
                                    st.messages
                                        .iter()
                                        .map(|msg| msg.sequence)
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default()
                        })
                    }
                })?;
                ensure!(
                    !seqs.is_empty() && seqs.windows(2).all(|w| w[0] < w[1]),
                    "CHAOS UI SWARM (WebUI): large-history sequences not strictly ascending: {seqs:?}"
                );
                web.set_wan_bandwidth_bps(None);
                web.set_wan_latency(world, 20, 20);
                world.hit("chaos.ui_wan_swarm.webui_large_history_slow_wan");
            }

            // Restore normal WAN latency before setting up the offline burst fixtures via real WebUI HTTP RPCs.
            web.set_wan_latency(world, 20, 20);
            let chaos_card = world.web_rpc(
                &web_host,
                web.session_token(),
                "card.create",
                json!({
                    "project_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": format!("Chaos WebUI Card {seed}"),
                }),
            )?;
            let chaos_card_id = chaos_card["id"]
                .as_str()
                .context("chaos_card id missing")?
                .to_owned();
            let chaos_perm_tid = world.web_rpc(
                &web_host,
                web.session_token(),
                "chat.thread.create",
                json!({
                    "scope_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": format!("Chaos WebUI Perm Thread {seed}"),
                }),
            )?["thread"]["id"]
                .as_str()
                .context("chaos_perm_tid missing")?
                .to_owned();
            if let Some(acp) = world.acp(&web_host) {
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("ChaosWebPermOK-{seed}") }
                    })],
                    permission_request: Some(SimAcpPermissionSpec::default()),
                    ..SimAcpScriptedTurn::default()
                });
            }
            let _ = world.web_rpc(
                &web_host,
                web.session_token(),
                "chat.send",
                json!({
                    "thread_id": chaos_perm_tid,
                    "client_request_key": format!("chaos-web-perm-{seed}"),
                    "text": "Trigger chaos WebUI permission action",
                    "trigger_turn": true,
                }),
            )?;
            let chaos_action_id = {
                let mut found = None;
                world.wait_until(8_000, |w| {
                    let snap = w.server(&web_host).unwrap().snapshot()?;
                    if let Some(pa) = snap
                        .pending_actions
                        .iter()
                        .find(|a| a.thread_id == chaos_perm_tid && a.status.is_open())
                    {
                        found = Some(pa.id.clone());
                        return Ok(true);
                    }
                    Ok(false)
                })?;
                found.context("chaos_action_id missing")?
            };

            // Randomized offline burst: mounted `card.move`, `card.update`, `action.resolve` +
            // offline `chat.thread.create`/`send`/`steer`/`cancel` -> browser JSON reload -> reconnect FIFO drain!
            web.refresh_server_snapshot_world(world)?;
            {
                let tid = chaos_perm_tid.clone();
                web.act(move |_, st| {
                    st.pop();
                    st.push_chat(tid);
                })?;
            }
            web.pump_until(world, 5_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending()
                    && sess.mounted.find_button("Allow once").is_some())
            })?;
            web.set_offline(world, true)?;
            // Drive REAL mounted controls offline: `action.resolve`, `card.move`, `card.hold_auto_merge`!
            web.press_enabled_button("Allow once")?;
            {
                let cid = chaos_card_id.clone();
                web.act(move |ui, _| {
                    canban_ui::presenter::move_card(ui, &cid, "review");
                    canban_ui::presenter::hold_auto_merge(ui, &cid, 1, true);
                })?;
            }
            web.step_world(world, false)?;
            let off_now = world.now_ms();
            let off_tid = format!("thread:conv-chaos-web-{seed}");
            let mut queued_ops = 3usize;
            {
                let mut eng = web.engine().lock().unwrap();
                let _ = eng
                    .try_enqueue_offline(
                        "chat.thread.create",
                        &json!({
                            "thread_id": off_tid,
                            "scope_id": canban_types::GLOBAL_PROJECT_ID,
                            "title": format!("Chaos WebUI Offline Thread {seed}"),
                        }),
                        off_now,
                    )
                    .context("chat.thread.create must queue offline")??;
                queued_ops += 1;
                let op_count = rng.random_range(2..=4);
                for i in 0..op_count {
                    match rng.random_range(0..3) {
                        0 => {
                            let _ = eng
                                .try_enqueue_offline(
                                    "chat.send",
                                    &json!({
                                        "thread_id": off_tid,
                                        "client_request_key": format!("chaos-web-off-s-{seed}-{i}"),
                                        "text": format!("Chaos web offline send {i}"),
                                        "trigger_turn": false,
                                    }),
                                    off_now + 1 + i as u64,
                                )
                                .context("chat.send must queue offline")??;
                            queued_ops += 1;
                        }
                        1 => {
                            let _ = eng
                                .try_enqueue_offline(
                                    "chat.steer",
                                    &json!({
                                        "thread_id": off_tid,
                                        "client_request_key": format!("chaos-web-off-st-{seed}-{i}"),
                                        "text": format!("Chaos web offline steer {i}"),
                                    }),
                                    off_now + 1 + i as u64,
                                )
                                .context("chat.steer must queue offline")??;
                            queued_ops += 1;
                        }
                        _ => {
                            let _ = eng
                                .try_enqueue_offline(
                                    "chat.cancel",
                                    &json!({ "thread_id": off_tid }),
                                    off_now + 1 + i as u64,
                                )
                                .context("chat.cancel must queue offline")??;
                            queued_ops += 1;
                        }
                    }
                }
            }
            web.push_projected_snapshot_to_ui(world.now_ms())?;
            let expected_pending = web.engine().lock().unwrap().pending_count();
            ensure!(
                expected_pending >= 1 && expected_pending <= queued_ops,
                "CHAOS UI SWARM (WebUI): unexpected offline outbox count {expected_pending} (queued {queued_ops})"
            );
            let (reloaded_ob, _) = web.simulate_browser_reload(world.now_ms())?;
            ensure!(
                reloaded_ob && web.engine().lock().unwrap().pending_count() == expected_pending,
                "CHAOS UI SWARM (WebUI): browser reload lost offline outbox ops (expected {expected_pending}, got {})",
                web.engine().lock().unwrap().pending_count()
            );
            web.set_offline(world, false)?;
            web.pump_until(world, 15_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending())
            })?;
            let snap_after_chaos_web = world.server(&web_host).unwrap().snapshot()?;
            ensure!(
                snap_after_chaos_web
                    .cards
                    .iter()
                    .any(|c| c.id == chaos_card_id && c.stage == "review")
                    && !snap_after_chaos_web
                        .pending_actions
                        .iter()
                        .any(|a| a.id == chaos_action_id && a.status.is_open()),
                "CHAOS UI SWARM (WebUI): offline mounted card.move / action.resolve did not commit on {web_host}"
            );
            world.hit("chaos.ui_wan_swarm.webui");
        }
    }

    // 2. Mounted Desktop (`frame::screen`) OR Native Mobile (`mobile::screen` + `ClientBackend`)
    //    operating against a live host under randomized WAN latency (prefer an idle remote
    //    without active workflow runs when available):
    let idle_remote = world
        .servers
        .keys()
        .find(|h| {
            h.as_str() != "local-server"
                && world
                    .server(h)
                    .and_then(|s| s.snapshot().ok())
                    .is_some_and(|snap| snap.workflow_runs.is_empty())
        })
        .cloned();
    let client_host = if let Some(rem) = idle_remote {
        rem
    } else if let Some(rem) = target_remote.filter(|r| world.server(r).is_some()) {
        rem.to_owned()
    } else if desktop_local {
        "local".to_owned()
    } else {
        return Ok(());
    };
    let ui_thread_title = format!("Chaos UI Swarm Thread {seed}");
    // Ensure any stale half-open remote stream from earlier chaos packet-loss ops is
    // healed and connected before setup RPCs (`chat.thread.create` + non-outbox `bot.create`).
    // Natural recovery without forced reconnect was already verified in `quiesce_natural_with`.
    if client_host != "local" {
        world.heal_and_quiesce(10_000)?;
    }
    let created_tid = match world.client_call(
        "chat.thread.create",
        json!({
            "host_id": client_host,
            "scope_id": canban_types::GLOBAL_PROJECT_ID,
            "title": ui_thread_title,
        }),
        None,
    ) {
        Ok(v) => v["thread"]["id"].as_str().map(str::to_owned),
        Err(_) => None,
    };
    let Some(created_tid) = created_tid else {
        return Ok(());
    };
    if client_host != "local" {
        let connected = world
            .client_host_summaries_on(PRIMARY_CLIENT)
            .iter()
            .find(|s| s.id == client_host)
            .is_some_and(|s| s.is_connected());
        if !connected {
            world.heal_and_quiesce(10_000)?;
        }
    }
    // Create a deterministic Agy steer bot on `client_host` BEFORE injecting WAN latency so
    // Desktop & Mobile steer checks NEVER silently skip due to missing `other_tid` or
    // non-native-steer default agent mutations in chaos!
    let steer_bot_created = world.client_call(
        "bot.create",
        json!({
            "host_id": client_host,
            "name": format!("Chaos UI Steer Agy {seed}"),
            "profile_id": "agy",
        }),
        None,
    )?;
    let steer_bot_id = steer_bot_created["bot"]["id"]
        .as_str()
        .context("CHAOS UI SWARM: steer bot.create missing bot.id")?;
    let steer_raw_tid = format!("thread:bot:{}", unqualified_entity_id(steer_bot_id));
    // Ensure PRIMARY_CLIENT's merged snapshot & entity_hosts include the new remote threads
    // before mounting Desktop/Mobile UI and injecting WAN latency.
    world.heal_and_quiesce(10_000)?;
    let merged_snap_for_ui = world.client_merged_snapshot()?;
    let ui_tid = merged_snap_for_ui
        .chat_threads
        .iter()
        .find(|t| t.title == ui_thread_title)
        .map(|t| t.id.clone())
        .unwrap_or(created_tid);
    let steer_ui_tid = merged_snap_for_ui
        .chat_threads
        .iter()
        .find(|t| unqualified_entity_id(&t.id) == steer_raw_tid)
        .map(|t| t.id.clone())
        .unwrap_or_else(|| {
            if client_host == "local" {
                steer_raw_tid.clone()
            } else {
                format!("host::{client_host}::{steer_raw_tid}")
            }
        });
    let acp_server_key = if client_host == "local" {
        "local-server"
    } else {
        client_host.as_str()
    };
    // [B-SETUP] Ensure chaos UI host has agent concurrency headroom.
    let _ = world.server_call(
        acp_server_key,
        "scheduler.configure",
        json!({ "max_agents": 64 }),
    );
    if client_host != "local" {
        let wan_base_ms = rng.random_range(500..=1_400);
        let wan_max_ms = wan_base_ms + rng.random_range(300..=1_200);
        let asym_read_ms = rng.random_range(30..=90);
        let asym_write_ms = rng.random_range(10..=35);
        world.set_link_latency(
            PRIMARY_CLIENT,
            &client_host,
            Duration::from_millis(wan_base_ms),
        );
        world.set_link_max_message_latency(
            PRIMARY_CLIENT,
            &client_host,
            Duration::from_millis(wan_max_ms),
        );
        world.stream_fault_policy().set_for_host(
            client_host.clone(),
            StreamFaultConfig {
                extra_read_latency_ms: asym_read_ms,
                extra_write_latency_ms: asym_write_ms,
                ..StreamFaultConfig::default()
            },
        );
    }

    let mut mid_stream_spiked = false;
    if desktop_local {
        let mut desk = DesktopSimSession::new(world, seed ^ 0xD35E)?;
        {
            let tid = ui_tid.clone();
            desk.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        desk.pump_until(world, 8_000, true, |sess, _| {
            let tid = ui_tid.clone();
            sess.read(move |ui| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
            })
        })?;
        if let Some(acp) = world.acp(acp_server_key) {
            acp.failpoints().clear();
            let mut st = acp.state().lock().unwrap();
            st.scripted_turns.clear();
            st.hold_merge_queue_turns = false;
            st.handshake_delay_ms = 0;
            drop(st);
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("ChaosDeskPart1-{seed}-") }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("ChaosDeskReply-{seed}") }
                    }),
                ],
                inter_chunk_delay_ms: 140,
                ..SimAcpScriptedTurn::default()
            });
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("ChaosDeskPart1-{seed}-") }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("ChaosDeskFollowup-{seed}") }
                    }),
                ],
                inter_chunk_delay_ms: 140,
                ..SimAcpScriptedTurn::default()
            });
        }
        let t_send = world.now_ms();
        desk.act(move |ui| {
            ui.chats.draft.set(format!("Chaos desktop prompt {seed}"));
            chats_state::send_message(ui);
        })?;
        ensure!(
            world.now_ms() == t_send && desk.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
            "CHAOS UI SWARM (Desktop): Send did not produce t=0ms Stop button"
        );
        // Randomly queue a follow-up or inject a mid-stream latency spike + press Stop/complete!
        let do_stop = rng.random_bool(0.35);
        if do_stop {
            let p1 = format!("ChaosDeskPart1-{seed}-");
            let spike_host = client_host.clone();
            desk.pump_until(world, 60_000, true, |sess, w| {
                if !mid_stream_spiked && sess.mounted.text(&p1) {
                    mid_stream_spiked = true;
                    if spike_host != "local" {
                        w.stream_fault_policy().set_for_host(
                            spike_host.clone(),
                            StreamFaultConfig {
                                extra_read_latency_ms: 180,
                                extra_write_latency_ms: 50,
                                ..StreamFaultConfig::default()
                            },
                        );
                    }
                    return Ok(true);
                }
                Ok(false)
            })?;
            desk.press(composer_ui::STOP_TOOLTIP)?;
            desk.pump_until(world, 30_000, true, |sess, _| {
                Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
            })?;
        } else {
            desk.act(move |ui| {
                ui.chats.draft.set(format!("Chaos desktop queued {seed}"));
            })?;
            desk.press_prefix("Queue (")?;
            let p1 = format!("ChaosDeskPart1-{seed}-");
            let followup = format!("ChaosDeskFollowup-{seed}");
            let spike_host = client_host.clone();
            desk.pump_until(world, 60_000, true, |sess, w| {
                if !mid_stream_spiked && sess.mounted.text(&p1) {
                    mid_stream_spiked = true;
                    if spike_host != "local" {
                        w.stream_fault_policy().set_for_host(
                            spike_host.clone(),
                            StreamFaultConfig {
                                extra_read_latency_ms: 180,
                                extra_write_latency_ms: 50,
                                ..StreamFaultConfig::default()
                            },
                        );
                    }
                }
                Ok(sess.mounted.text(&followup))
            })?;
        }
        // Mounted Desktop UI live `chat.send` -> mid-stream `chat.steer` -> agent reply ->
        // switch to another thread (`ui_tid`) and switch back (`steer_ui_tid`):
        // NO silent skip — explicitly targets deterministic Agy thread `steer_ui_tid`, asserts
        // `can_native_steer()`, and verifies FULL rendered DOM order & content parity
        // `[send < pre_steer_reply < steer < post_steer_reply]` BEFORE AND AFTER switch!
        {
            let tid = steer_ui_tid.clone();
            desk.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        desk.pump_until(world, 30_000, true, |sess, _| {
            let tid = steer_ui_tid.clone();
            let init = sess.read(move |ui| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
            })?;
            Ok(init && sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        let steer_send_txt = format!("ChaosDeskSteerSend-{seed}");
        let steer_mid_txt = format!("ChaosDeskSteerMid-{seed}");
        let steer_p1 = format!("ChaosDeskSteerPart1-{seed}-");
        let steer_never_tail = format!("never-chaos-steer-tail-{seed}");
        let steer_reply_a = format!("ChaosDeskSteerReplyA-{seed}-");
        let steer_reply_b = format!("ChaosDeskSteerReplyB-{seed}");
        let steer_reply_full = format!("{steer_reply_a}{steer_reply_b}");
        if let Some(acp) = world.acp(acp_server_key) {
            acp.failpoints().clear();
            let mut st = acp.state().lock().unwrap();
            st.scripted_turns.clear();
            st.hold_merge_queue_turns = false;
            st.handshake_delay_ms = 0;
            drop(st);
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": steer_p1 }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": steer_never_tail }
                    }),
                ],
                inter_chunk_delay_ms: 25_000,
                ..SimAcpScriptedTurn::default()
            });
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": steer_reply_a }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": steer_reply_b }
                    }),
                ],
                inter_chunk_delay_ms: 40,
                ..SimAcpScriptedTurn::default()
            });
        }
        {
            let txt = steer_send_txt.clone();
            desk.act(move |ui| {
                ui.chats.draft.set(txt);
                chats_state::send_message(ui);
            })?;
        }
        desk.pump_until(world, 30_000, true, |sess, w| {
            let phase_ok = w
                .server(acp_server_key)
                .and_then(|srv| srv.live_acp_session_phase(&steer_raw_tid))
                .is_some_and(|p| p.can_native_steer());
            Ok(phase_ok && sess.mounted.text(&steer_p1))
        })
        .context("CHAOS UI SWARM (Desktop): steer target did not reach can_native_steer + visible pre-steer chunk")?;
        {
            let tid = steer_ui_tid.clone();
            let txt = steer_mid_txt.clone();
            desk.act(move |ui| {
                chats_state::send_payload(ui, tid, txt, Vec::new(), "chat.steer", false);
            })?;
        }
        desk.pump_until(world, 30_000, true, |sess, w| {
            let srv = w.server(acp_server_key).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": steer_raw_tid, "limit": 200 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let done = msgs.iter().any(|m| {
                m.sender_kind != ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains(&steer_reply_full)
            });
            Ok(!any_streaming
                && done
                && sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&steer_reply_full))
        })?;
        for _ in 0..3 {
            desk.step_world(world, true)?;
        }
        type RenderedMsgRow = (String, u64, ChatSenderKind, ChatMessageStatus, String);
        let snapshot_rendered =
            |sess: &mut DesktopSimSession, tid: &str| -> Result<Vec<RenderedMsgRow>> {
                let tid = tid.to_owned();
                sess.read(move |ui| {
                    ui.chats.threads.with_untracked(|m| {
                        m.get(&tid)
                            .map(|st| {
                                st.messages
                                    .iter()
                                    .map(|msg| {
                                        (
                                            msg.id.clone(),
                                            msg.sequence,
                                            msg.sender_kind,
                                            msg.status,
                                            msg_text(msg),
                                        )
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default()
                    })
                })
            };
        let before_switch = snapshot_rendered(&mut desk, &steer_ui_tid)?;
        let desk_dom_before = desk.mounted.all_visible_texts();
        {
            let other = ui_tid.clone();
            desk.act(move |ui| chats_state::open_thread(ui, other))?;
        }
        desk.pump_until(world, 15_000, true, |sess, _| {
            let other = ui_tid.clone();
            sess.read(move |ui| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&other).is_some_and(|st| st.initialized))
            })
        })
        .context("CHAOS UI SWARM (Desktop): switch-away thread did not initialize")?;
        {
            let tid = steer_ui_tid.clone();
            desk.act(move |ui| {
                chats_state::open_thread(ui, tid.clone());
                chats_state::load_thread_messages(ui, tid, false);
            })?;
        }
        desk.pump_until(world, 20_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&steer_reply_full))
        })?;
        for _ in 0..3 {
            desk.step_world(world, true)?;
        }
        let after_switch = snapshot_rendered(&mut desk, &steer_ui_tid)?;
        let desk_dom_after = desk.mounted.all_visible_texts();
        let desk_db_msgs: Vec<ChatMessage> = serde_json::from_value(
            world.server(acp_server_key).unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": steer_raw_tid, "limit": 200 }),
            )?["messages"]
                .clone(),
        )?;
        let desk_db_ids: Vec<&str> = desk_db_msgs.iter().map(|m| m.id.as_str()).collect();
        let ids_before: Vec<&str> = before_switch
            .iter()
            .map(|(id, ..)| unqualified_entity_id(id))
            .collect();
        let ids_after: Vec<&str> = after_switch
            .iter()
            .map(|(id, ..)| unqualified_entity_id(id))
            .collect();
        ensure!(
            ids_before == ids_after && ids_before == desk_db_ids,
            "CHAOS UI SWARM (Desktop) DB<->UI THREAD-SWITCH ORDER DIVERGENCE:\n  db={desk_db_ids:?}\n  before={before_switch:?}\n  after={after_switch:?}"
        );
        let desk_markers = [
            ("send", steer_send_txt.as_str()),
            ("pre_steer_reply", steer_p1.as_str()),
            ("steer", steer_mid_txt.as_str()),
            ("post_steer_reply", steer_reply_full.as_str()),
        ];
        let desk_forbid = [steer_never_tail.as_str()];
        assert_rendered_dom_causal_order(
            &desk_dom_before,
            &desk_markers,
            &desk_forbid,
            "CHAOS UI SWARM (Desktop) DOM before_switch",
        )?;
        assert_rendered_dom_causal_order(
            &desk_dom_after,
            &desk_markers,
            &desk_forbid,
            "CHAOS UI SWARM (Desktop) DOM after_switch",
        )?;
        let desk_acp = world
            .acp(acp_server_key)
            .context("CHAOS UI SWARM (Desktop): server acp missing")?;
        let desk_wire_chunks: Vec<String> = desk_acp
            .untainted_emitted_parent_replies()
            .into_iter()
            .filter(|e| {
                e.kind == crate::acp_fake::SimAcpEmittedPartKind::Text
                    && e.thread_id.as_deref() == Some(steer_raw_tid.as_str())
            })
            .map(|e| e.text)
            .collect();
        ensure!(
            !desk_wire_chunks.is_empty()
                && desk_wire_chunks.iter().any(|t| t.contains(&steer_p1))
                && desk_wire_chunks.iter().any(|t| t.contains(&steer_reply_a))
                && desk_wire_chunks.iter().any(|t| t.contains(&steer_reply_b)),
            "CHAOS UI SWARM (Desktop): wire telemetry missing expected steer chunks: {desk_wire_chunks:?}"
        );
        let joined = desk_dom_after.join("\n");
        for chunk in &desk_wire_chunks {
            let trimmed = chunk.trim();
            if trimmed.is_empty() {
                continue;
            }
            ensure!(
                joined.contains(trimmed),
                "CHAOS UI SWARM (Desktop) wire->DOM loss: wire chunk {chunk:?} missing from Desktop DOM"
            );
        }
        desk_acp.state().lock().unwrap().scripted_turns.clear();
        world.hit("chaos.ui_wan_swarm.desktop_steer_causal_order");
        assert_desktop_sleep_resume_webui_sync(
            world,
            &mut desk,
            acp_server_key,
            &client_host,
            seed ^ 0x51EE_C4A0,
            "CHAOS UI SWARM (Desktop Sleep-Resume)",
        )?;
        world.hit("chaos.ui_wan_swarm.desktop_sleep_resume_webui_sync");
        world.hit("chaos.ui_wan_swarm.desktop");
    } else {
        let mut mob = MobileSimSession::new(world, seed ^ 0xA0B1)?;
        {
            let tid = ui_tid.clone();
            mob.act(move |_, st| st.push_chat(tid))?;
        }
        mob.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        if let Some(acp) = world.acp(acp_server_key) {
            acp.failpoints().clear();
            let mut st = acp.state().lock().unwrap();
            st.scripted_turns.clear();
            st.hold_merge_queue_turns = false;
            st.handshake_delay_ms = 0;
            drop(st);
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("ChaosMobPart1-{seed}-") }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("ChaosMobReply-{seed}") }
                    }),
                ],
                inter_chunk_delay_ms: 80,
                ..SimAcpScriptedTurn::default()
            });
        }
        let t_send = world.now_ms();
        mob.type_composer(&format!("Chaos mobile prompt {seed}"))?;
        mob.press("Send")?;
        ensure!(
            world.now_ms() == t_send && mob.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
            "CHAOS UI SWARM (Mobile): Send did not produce t=0ms Stop button"
        );
        let p1 = format!("ChaosMobPart1-{seed}-");
        let reply = format!("ChaosMobReply-{seed}");
        let spike_host = client_host.clone();
        mob.pump_until(world, 25_000, true, |sess, w| {
            if !mid_stream_spiked && sess.mounted.text(&p1) {
                mid_stream_spiked = true;
                if spike_host != "local" {
                    w.stream_fault_policy().set_for_host(
                        spike_host.clone(),
                        StreamFaultConfig {
                            extra_read_latency_ms: 180,
                            extra_write_latency_ms: 50,
                            ..StreamFaultConfig::default()
                        },
                    );
                }
            }
            Ok(sess.mounted.text(&reply))
        })?;

        // Mounted Mobile UI live mid-stream `chat.steer` + switch-away (`ui_tid`) / switch-back
        // (`steer_ui_tid`) + full rendered DOM content & causal order parity
        // `[send < pre_steer_reply < steer < post_steer_reply]`.
        {
            let tid = steer_ui_tid.clone();
            mob.act(move |_, st| {
                st.pop();
                st.push_chat(tid);
            })?;
        }
        mob.pump_until(world, 15_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        let mob_steer_send = format!("ChaosMobSteerSend-{seed}");
        let mob_steer_p1 = format!("ChaosMobSteerPre-{seed}-");
        let mob_steer_never = format!("never-chaos-mob-steer-tail-{seed}");
        let mob_steer_mid = format!("ChaosMobSteerMid-{seed}");
        let mob_steer_reply_a = format!("ChaosMobSteerReplyA-{seed}-");
        let mob_steer_reply_b = format!("ChaosMobSteerReplyB-{seed}");
        let mob_steer_reply_full = format!("{mob_steer_reply_a}{mob_steer_reply_b}");
        if let Some(acp) = world.acp(acp_server_key) {
            acp.failpoints().clear();
            let mut st = acp.state().lock().unwrap();
            st.scripted_turns.clear();
            st.hold_merge_queue_turns = false;
            st.handshake_delay_ms = 0;
            drop(st);
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": mob_steer_p1 }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": mob_steer_never }
                    }),
                ],
                inter_chunk_delay_ms: 25_000,
                ..SimAcpScriptedTurn::default()
            });
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": mob_steer_reply_a }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": mob_steer_reply_b }
                    }),
                ],
                inter_chunk_delay_ms: 40,
                ..SimAcpScriptedTurn::default()
            });
        }
        mob.type_composer(&mob_steer_send)?;
        mob.press("Send")?;
        mob.pump_until(world, 30_000, true, |sess, w| {
            let phase_ok = w
                .server(acp_server_key)
                .and_then(|srv| srv.live_acp_session_phase(&steer_raw_tid))
                .is_some_and(|p| p.can_native_steer());
            Ok(phase_ok && sess.mounted.text(&mob_steer_p1))
        })
        .context("CHAOS UI SWARM (Mobile): steer target did not reach can_native_steer + visible pre-steer chunk")?;
        mob.type_composer(&mob_steer_mid)?;
        mob.press("Queue")?;
        mob.pump_until(world, 10_000, true, |sess, _| {
            Ok(sess.mounted.node("Steer now").is_some())
        })?;
        mob.press("Steer now")?;
        mob.pump_until(world, 30_000, true, |sess, w| {
            let srv = w.server(acp_server_key).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": steer_raw_tid, "limit": 200 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let done = msgs.iter().any(|m| {
                m.sender_kind != ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains(&mob_steer_reply_full)
            });
            Ok(!any_streaming
                && done
                && sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&mob_steer_reply_full))
        })?;
        for _ in 0..3 {
            mob.step_world(world, true)?;
        }
        let mob_dom_before = mob.mounted.all_visible_texts();
        {
            let other = ui_tid.clone();
            mob.act(move |_, st| {
                st.pop();
                st.push_chat(other);
            })?;
        }
        mob.pump_until(world, 15_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        {
            let tid = steer_ui_tid.clone();
            mob.act(move |_, st| {
                st.pop();
                st.push_chat(tid);
            })?;
        }
        mob.pump_until(world, 20_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&mob_steer_reply_full))
        })?;
        for _ in 0..3 {
            mob.step_world(world, true)?;
        }
        let mob_dom_after = mob.mounted.all_visible_texts();
        let mob_db_msgs: Vec<ChatMessage> = serde_json::from_value(
            world.server(acp_server_key).unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": steer_raw_tid, "limit": 200 }),
            )?["messages"]
                .clone(),
        )?;
        let mob_db_ids: Vec<&str> = mob_db_msgs.iter().map(|m| m.id.as_str()).collect();
        let mob_ui_ids: Vec<String> = {
            let tid = steer_ui_tid.clone();
            mob.read(move |ui, _| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid)
                        .map(|st| {
                            st.messages
                                .iter()
                                .map(|msg| unqualified_entity_id(&msg.id).to_owned())
                                .collect()
                        })
                        .unwrap_or_default()
                })
            })?
        };
        let mob_ui_refs: Vec<&str> = mob_ui_ids.iter().map(String::as_str).collect();
        ensure!(
            mob_db_ids == mob_ui_refs,
            "CHAOS UI SWARM (Mobile) DB<->UI ID ORDER DIVERGENCE: db={mob_db_ids:?}, mob={mob_ui_refs:?}"
        );
        let mob_markers = [
            ("send", mob_steer_send.as_str()),
            ("pre_steer_reply", mob_steer_p1.as_str()),
            ("steer", mob_steer_mid.as_str()),
            ("post_steer_reply", mob_steer_reply_full.as_str()),
        ];
        let mob_forbid = [mob_steer_never.as_str()];
        assert_rendered_dom_causal_order(
            &mob_dom_before,
            &mob_markers,
            &mob_forbid,
            "CHAOS UI SWARM (Mobile) DOM before_switch",
        )?;
        assert_rendered_dom_causal_order(
            &mob_dom_after,
            &mob_markers,
            &mob_forbid,
            "CHAOS UI SWARM (Mobile) DOM after_switch",
        )?;
        let mob_acp = world
            .acp(acp_server_key)
            .context("CHAOS UI SWARM (Mobile): server acp missing")?;
        let mob_wire_chunks: Vec<String> = mob_acp
            .untainted_emitted_parent_replies()
            .into_iter()
            .filter(|e| {
                e.kind == crate::acp_fake::SimAcpEmittedPartKind::Text
                    && e.thread_id.as_deref() == Some(steer_raw_tid.as_str())
            })
            .map(|e| e.text)
            .collect();
        ensure!(
            !mob_wire_chunks.is_empty()
                && mob_wire_chunks.iter().any(|t| t.contains(&mob_steer_p1))
                && mob_wire_chunks
                    .iter()
                    .any(|t| t.contains(&mob_steer_reply_a))
                && mob_wire_chunks
                    .iter()
                    .any(|t| t.contains(&mob_steer_reply_b)),
            "CHAOS UI SWARM (Mobile): wire telemetry missing expected steer chunks: {mob_wire_chunks:?}"
        );
        let joined = mob_dom_after.join("\n");
        for chunk in &mob_wire_chunks {
            let trimmed = chunk.trim();
            if trimmed.is_empty() {
                continue;
            }
            ensure!(
                joined.contains(trimmed),
                "CHAOS UI SWARM (Mobile) wire->DOM loss: wire chunk {chunk:?} missing from Mobile DOM"
            );
        }
        mob_acp.state().lock().unwrap().scripted_turns.clear();
        world.hit("chaos.ui_wan_swarm.mobile_steer_causal_order");
        world.hit("chaos.ui_wan_swarm.mobile");
    }

    if client_host != "local" {
        ensure!(
            mid_stream_spiked,
            "CHAOS UI SWARM: mid-stream WAN latency spike did not fire on {client_host}"
        );
        world.stream_fault_policy().clear_for_host(&client_host);
        world.set_link_latency(PRIMARY_CLIENT, &client_host, Duration::from_millis(5));
        world.set_link_max_message_latency(PRIMARY_CLIENT, &client_host, Duration::from_millis(20));
    }
    check_bots_invariants(world)?;
    if client_host != "local" {
        world.hit("chaos.wan.asymmetric_jitter_spike");
    }
    Ok(())
}
