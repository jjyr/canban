//! Mobile navigation chrome DOM bounds, settings layout & push status, and WebUI
//! safe-area / keyboard / ambient-status / reconnect recovery DST verifiers.

use super::Mounted;
use crate::scenarios::ui_harness::{MountedProbeSession, ProbeInitialPump, ProbeMountOptions};
use crate::trace::record_coverage_hit;
use crate::ui_probe::SimPropHandle;
use anyhow::{Context, Result, ensure};
use canban_types::{
    ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, ChatThreadSummary,
    HostConnectionState, HostSummary, MAIN_BOT_ID, Snapshot, ThreadOwner,
};
use canban_ui::{
    chats::state::AcpRuntimesState,
    mobile::{self, MobileState, MobileTab},
    presenter::Ui,
};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, NodeId, ViewKind,
    element::{Environment, Root},
    geometry::size,
    prelude::*,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;

const NAV_TAB_CHATS: &str = "Nav stress tab chats";
const NAV_TAB_BOARD: &str = "Nav stress tab board";
const NAV_TAB_SETTINGS: &str = "Nav stress tab settings";
const NAV_PUSH_CHAT: &str = "Nav stress push chat";
const NAV_PUSH_CARD: &str = "Nav stress push card";
const NAV_PUSH_TERM: &str = "Nav stress push terminal";
const NAV_POP: &str = "Nav stress pop";

#[derive(Clone, PartialEq, Props)]
struct MobileNavStressProbeProps {
    #[prop(default)]
    snapshot: Prop<Value>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    terminal_id: Prop<String>,
    #[prop(default)]
    card_id: Prop<String>,
    #[prop(default)]
    thread_id: Prop<String>,
}

#[component]
fn MobileNavStressProbe(props: MobileNavStressProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    let state = MobileState::new();
    let snapshot: Snapshot =
        serde_json::from_value(props.snapshot.get_untracked()).expect("simulated snapshot");
    let hosts = snapshot.client.host_summaries.values().cloned().collect();
    batch(move || {
        ui.runtime_clock.set(now_ms);
        ui.apply_hosts(hosts);
        ui.snapshot.set(snapshot);
    });
    let terminal_id = props.terminal_id.get_untracked();
    let card_id = props.card_id.get_untracked();
    let thread_id = props.thread_id.get_untracked();

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .label(NAV_TAB_CHATS)
                .on_press(move |_: &()| state.select_tab(mobile::MobileTab::Chats)),
        )
        .child(
            view()
                .absolute()
                .label(NAV_TAB_BOARD)
                .on_press(move |_: &()| state.select_tab(mobile::MobileTab::Board)),
        )
        .child(
            view()
                .absolute()
                .label(NAV_TAB_SETTINGS)
                .on_press(move |_: &()| state.select_tab(mobile::MobileTab::Settings)),
        )
        .child(
            view()
                .absolute()
                .label(NAV_PUSH_CHAT)
                .on_press(move |_: &()| state.push_chat(thread_id.clone())),
        )
        .child(
            view()
                .absolute()
                .label(NAV_PUSH_CARD)
                .on_press(move |_: &()| {
                    state.push_card(card_id.clone(), mobile::CardSegment::Conversation)
                }),
        )
        .child(
            view()
                .absolute()
                .label(NAV_PUSH_TERM)
                .on_press(move |_: &()| state.push_terminal(terminal_id.clone())),
        )
        .child(
            view()
                .absolute()
                .label(NAV_POP)
                .on_press(move |_: &()| state.pop()),
        )
        .child(mobile::screen(ui, state))
}

pub(super) fn verify_rapid_navigation_dom_bound(
    now_ms: u64,
    terminal_id: &str,
    card_id: &str,
    thread_id: &str,
    snapshot: &Snapshot,
) -> Result<()> {
    let snap_val = json!(snapshot);
    let terminal_id = terminal_id.to_owned();
    let card_id = card_id.to_owned();
    let thread_id = thread_id.to_owned();
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
        412.,
        915.,
        now_ms,
        &Root::new::<MobileNavStressProbe>(move || MobileNavStressProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            terminal_id: terminal_id.clone().into(),
            card_id: card_id.clone().into(),
            thread_id: thread_id.clone().into(),
        }),
    )
    .into_parts();
    let _clock = clock.enter();

    let mut baseline_settled: Option<usize> = None;
    let mut baseline_peak: Option<usize> = None;

    for cycle in 1..=10usize {
        let mut cycle_peak = mounted.live_nodes();

        mounted.press(&mut core, &clock, NAV_TAB_CHATS)?;
        mounted.press(&mut core, &clock, NAV_PUSH_CHAT)?;
        cycle_peak = cycle_peak.max(mounted.live_nodes());
        mounted.press(&mut core, &clock, NAV_POP)?;

        mounted.press(&mut core, &clock, NAV_TAB_BOARD)?;
        mounted.press(&mut core, &clock, NAV_PUSH_CARD)?;
        cycle_peak = cycle_peak.max(mounted.live_nodes());
        mounted.press(&mut core, &clock, NAV_POP)?;

        mounted.press(&mut core, &clock, NAV_TAB_SETTINGS)?;
        mounted.press(&mut core, &clock, NAV_PUSH_TERM)?;
        cycle_peak = cycle_peak.max(mounted.live_nodes());
        mounted.press(&mut core, &clock, NAV_POP)?;

        mounted.press(&mut core, &clock, NAV_TAB_CHATS)?;
        let settled = mounted.live_nodes();
        ensure!(
            settled > 0,
            "mobile rapid-nav stress cycle {cycle} ended with 0 mounted nodes"
        );
        if let Some(base) = baseline_settled {
            ensure!(
                settled <= base,
                "mobile rapid-nav DOM node leak detected at cycle {cycle}: live nodes={settled} > cycle-1 baseline={base}"
            );
        } else {
            baseline_settled = Some(settled);
        }
        if let Some(base_peak) = baseline_peak {
            ensure!(
                cycle_peak <= base_peak,
                "mobile rapid-nav peak DOM node growth detected at cycle {cycle}: peak={cycle_peak} > cycle-1 peak={base_peak}"
            );
        } else {
            baseline_peak = Some(cycle_peak);
        }
    }

    Ok(())
}

#[derive(Clone, PartialEq, Props)]
struct MobileSettingsProbeProps {
    #[prop(default)]
    snapshot: Prop<Value>,
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn MobileSettingsProbe(props: MobileSettingsProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    let state = MobileState::new();
    let snapshot: Snapshot =
        serde_json::from_value(props.snapshot.get_untracked()).expect("simulated snapshot");
    let hosts = snapshot.client.host_summaries.values().cloned().collect();
    let mut runtimes = AcpRuntimesState::fallback_preview();
    runtimes.loaded = true;
    batch(move || {
        ui.runtime_clock.set(now_ms);
        ui.apply_hosts(hosts);
        ui.snapshot.set(snapshot);
        ui.chats.acp_runtimes.set(runtimes);
        state.select_tab(MobileTab::Settings);
    });

    view().size_full().child(mobile::screen(ui, state))
}

pub(super) fn verify_mobile_settings_layout_and_push_status(
    now_ms: u64,
    base_snapshot: &Snapshot,
) -> Result<()> {
    use canban_ui::mobile::settings::{format_acp_runtime_subtitle, resolve_push_status_display};
    use canban_ui_kit::Tone;

    // 1. Verify ACP runtime subtitle formatting (singular/plural + unavailable).
    ensure!(
        format_acp_runtime_subtitle(true, 2, 2, true) == "Ready · 2 models · 2 modes · images",
        "unexpected multi-model/mode subtitle"
    );
    ensure!(
        format_acp_runtime_subtitle(true, 1, 0, true) == "Ready · 1 model · images",
        "unexpected singular model subtitle"
    );
    ensure!(
        format_acp_runtime_subtitle(true, 0, 1, false) == "Ready · 1 mode",
        "unexpected singular mode subtitle"
    );
    ensure!(
        format_acp_runtime_subtitle(true, 0, 0, false) == "Ready",
        "unexpected minimal Ready subtitle"
    );
    ensure!(
        format_acp_runtime_subtitle(false, 2, 2, true) == "Unavailable",
        "unexpected Unavailable subtitle"
    );

    // 2. Verify Web Push diagnostic status mapping across all capability/permission states:
    //    `can_toggle == true` renders a switch (no redundant Off/Enabled pill);
    //    `can_toggle == false` renders a status label.
    let enabled = resolve_push_status_display(true, "granted", true, "");
    ensure!(
        enabled.label == "Enabled"
            && enabled.tone == Tone::Success
            && enabled.is_enabled
            && enabled.can_toggle,
        "unexpected Enabled push status mapping: {enabled:?}"
    );

    let off = resolve_push_status_display(true, "default", false, "");
    ensure!(
        off.label == "Off" && off.tone == Tone::Neutral && !off.is_enabled && off.can_toggle,
        "unexpected Off push status mapping: {off:?}"
    );

    let granted_unsub = resolve_push_status_display(true, "granted", false, "");
    ensure!(
        granted_unsub.label == "Off"
            && granted_unsub.tone == Tone::Neutral
            && !granted_unsub.is_enabled
            && granted_unsub.can_toggle,
        "unexpected granted-but-unsubscribed push status mapping: {granted_unsub:?}"
    );

    let denied = resolve_push_status_display(true, "denied", false, "");
    ensure!(
        denied.label == "Denied"
            && denied.tone == Tone::Danger
            && !denied.is_enabled
            && !denied.can_toggle,
        "unexpected Denied push status mapping: {denied:?}"
    );

    let home_screen = resolve_push_status_display(false, "default", false, "Home Screen required");
    ensure!(
        home_screen.label == "Home Screen required"
            && home_screen.tone == Tone::Neutral
            && !home_screen.is_enabled
            && !home_screen.can_toggle,
        "unexpected Home Screen required push status mapping: {home_screen:?}"
    );

    let https_req = resolve_push_status_display(false, "default", false, "HTTPS required");
    ensure!(
        https_req.label == "HTTPS required"
            && https_req.tone == Tone::Neutral
            && !https_req.is_enabled
            && !https_req.can_toggle,
        "unexpected HTTPS required push status mapping: {https_req:?}"
    );

    let push_api = resolve_push_status_display(false, "unsupported", false, "Push API unavailable");
    ensure!(
        push_api.label == "Push API unavailable"
            && push_api.tone == Tone::Neutral
            && !push_api.is_enabled
            && !push_api.can_toggle,
        "unexpected Push API unavailable push status mapping: {push_api:?}"
    );

    let unavailable = resolve_push_status_display(false, "unsupported", false, "   ");
    ensure!(
        unavailable.label == "Unavailable"
            && unavailable.tone == Tone::Neutral
            && !unavailable.is_enabled
            && !unavailable.can_toggle,
        "unexpected Unavailable fallback push status mapping: {unavailable:?}"
    );

    // 2. Mount Mobile Settings in a 390px iPhone viewport with a long host name and verify
    //    all primary sections render with zero horizontal overflow and zero overlapping rows.
    let mut snapshot = base_snapshot.clone();
    if let Some(first_host) = snapshot.client.host_summaries.values_mut().next() {
        first_host.name =
            "production-build-workstation-with-a-very-long-hostname-for-390px-truncation".into();
    }

    let viewport_w = 390.0_f32;
    let snap_val = json!(snapshot);
    let (_core, mounted, _clock) = MountedProbeSession::mount_standard(
        viewport_w,
        844.,
        now_ms,
        &Root::new::<MobileSettingsProbe>(move || MobileSettingsProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
        }),
    )
    .into_parts();

    for required in [
        "HOSTS",
        "AGENT RUNTIMES",
        "Antigravity (agy)",
        "Ready · 7 models · 2 modes · images",
        "Codex (codex)",
        "Ready · 1 model · images",
        "Pi (pi)",
        "Unavailable",
        "PREFERENCES",
        "Theme",
        "Schedules",
        "Channels",
        "SYNC",
        "Offline Sync Queue",
    ] {
        ensure!(
            mounted.has_text(required),
            "Mobile Settings missing expected label '{required}'"
        );
    }

    // Unified Settings rows must not render boxed inline `Set Default` buttons or redundant
    // `Installed` / `Missing` / `Default` pills.
    for forbidden in ["Set Default", "Installed", "Missing", "Default"] {
        ensure!(
            !mounted.has_text(forbidden),
            "Mobile Settings rendered legacy boxed control or redundant pill '{forbidden}'"
        );
    }

    // Every rendered text node must stay within the 390px viewport width.
    for (id, text_val) in mounted.text_nodes() {
        if let Some((x, _y, w, h)) = mounted.abs_rect(id)
            && w > 0.0
            && h > 0.0
        {
            ensure!(
                x >= -0.5 && x + w <= viewport_w + 0.5,
                "Mobile Settings text '{text_val}' overflowed 390px viewport: rect=({x}, {_y}, {w}, {h})"
            );
        }
    }

    type LabeledRect = (&'static str, (f32, f32, f32, f32));

    // Primary section headers must be strictly ordered vertically without overlap.
    let section_rects: Vec<LabeledRect> = ["HOSTS", "AGENT RUNTIMES", "PREFERENCES", "SYNC"]
        .into_iter()
        .map(|label| {
            let id = mounted
                .exact_text_node(label)
                .with_context(|| format!("missing section header node '{label}'"))?;
            let rect = mounted
                .abs_rect(id)
                .with_context(|| format!("missing section header rect '{label}'"))?;
            Ok((label, rect))
        })
        .collect::<Result<_>>()?;
    for pair in section_rects.windows(2) {
        let (a_lbl, a) = pair[0];
        let (b_lbl, b) = pair[1];
        ensure!(
            a.1 + a.3 <= b.1 + 0.5,
            "Mobile Settings section '{a_lbl}' ({a:?}) overlapped '{b_lbl}' ({b:?})"
        );
    }

    // ACP RUNTIMES rows must be strictly stacked without overlap and maintain consistent leading alignment.
    let runtime_rects: Vec<LabeledRect> = ["Antigravity (agy)", "Codex (codex)", "Pi (pi)"]
        .into_iter()
        .map(|label| {
            let id = mounted
                .exact_text_node(label)
                .with_context(|| format!("missing ACP runtime row '{label}'"))?;
            let rect = mounted
                .abs_rect(id)
                .with_context(|| format!("missing ACP runtime row rect '{label}'"))?;
            Ok((label, rect))
        })
        .collect::<Result<_>>()?;
    for pair in runtime_rects.windows(2) {
        let (a_lbl, a) = pair[0];
        let (b_lbl, b) = pair[1];
        ensure!(
            a.1 + a.3 <= b.1 + 0.5,
            "Mobile Settings runtime row '{a_lbl}' ({a:?}) overlapped '{b_lbl}' ({b:?})"
        );
        ensure!(
            (a.0 - b.0).abs() <= 0.5,
            "Mobile Settings runtime row '{a_lbl}' (x={}) misaligned with '{b_lbl}' (x={})",
            a.0,
            b.0
        );
    }

    // Preference rows (`Theme`, `Schedules`, `Channels`) must be strictly stacked without overlap
    // and maintain consistent leading alignment.
    let pref_rects: Vec<LabeledRect> = ["Theme", "Schedules", "Channels"]
        .into_iter()
        .map(|label| {
            let id = mounted
                .exact_text_node(label)
                .with_context(|| format!("missing preference row '{label}'"))?;
            let rect = mounted
                .abs_rect(id)
                .with_context(|| format!("missing preference row rect '{label}'"))?;
            Ok((label, rect))
        })
        .collect::<Result<_>>()?;
    for pair in pref_rects.windows(2) {
        let (a_lbl, a) = pair[0];
        let (b_lbl, b) = pair[1];
        ensure!(
            a.1 + a.3 <= b.1 + 0.5,
            "Mobile Settings row '{a_lbl}' ({a:?}) overlapped '{b_lbl}' ({b:?})"
        );
        ensure!(
            (a.0 - b.0).abs() <= 0.5,
            "Mobile Settings row '{a_lbl}' (x={}) misaligned with '{b_lbl}' (x={})",
            a.0,
            b.0
        );
    }

    Ok(())
}

pub(super) fn verify_mobile_web_layout_and_safe_areas(
    now_ms: u64,
    _base_card_id: &str,
    base_snapshot: &Snapshot,
) -> Result<()> {
    use canban_types::{SyncAction, SyncItemView, WorkflowRun};
    use canban_ui::{
        backend::{BackendEvent, UiBackend},
        mobile::{
            CardSegment, MOBILE_HEADER_RECONNECT_A11Y_LABEL, MobileAmbientKind, MobileSheet,
            chrome::web_tab_bar_height, compute_mobile_ambient_status_for_target,
        },
        web_sync::WebSyncEngine,
    };
    use nsh_core::{EdgeInsets, platform::Idiom};
    use std::path::PathBuf;
    use tokio::sync::mpsc;

    // 1. Pure tab bar height contract across Face ID iPhone, Android, and keyboard-open states.
    //    Full bottom safe-area inset (34pt) must be preserved without 14px Home Indicator clip.
    ensure!(
        (web_tab_bar_height(34.0, 0.0) - 89.0).abs() < 0.01,
        "web_tab_bar_height(34., 0.) must be 89.0 (55 + full 34 safe_bottom), got {}",
        web_tab_bar_height(34.0, 0.0)
    );
    ensure!(
        (web_tab_bar_height(0.0, 0.0) - 55.0).abs() < 0.01,
        "web_tab_bar_height(0., 0.) must be 55.0, got {}",
        web_tab_bar_height(0.0, 0.0)
    );
    ensure!(
        (web_tab_bar_height(34.0, 336.0) - 55.0).abs() < 0.01,
        "web_tab_bar_height(34., 336.) must collapse safe-area spacer when keyboard is open, got {}",
        web_tab_bar_height(34.0, 336.0)
    );

    type WebRpcReq = (&'static str, Value, String, oneshot::Sender<Result<Value>>);
    type WebAction = Box<dyn FnOnce(Ui, MobileState) + Send>;

    struct MobileWebCacheBackend {
        engine: Arc<Mutex<WebSyncEngine>>,
        now_ms: u64,
    }

    impl UiBackend for MobileWebCacheBackend {
        fn call_routed(&self, method: &str, params: Value, _proj: Option<&str>) -> Result<Value> {
            self.engine
                .lock()
                .unwrap()
                .cached_read(method, &params, self.now_ms)
                .ok_or_else(|| anyhow::anyhow!("uncached {method}"))
        }
        fn call_local(&self, method: &str, params: Value) -> Result<Value> {
            self.call_routed(method, params, None)
        }
        fn call_all_hosts(&self, _method: &str, _params: Value) -> Vec<(String, Result<Value>)> {
            Vec::new()
        }
        fn merged_snapshot(&self) -> Result<Snapshot> {
            Ok(Snapshot::default())
        }
        fn merged_runtime_state(&self) -> Result<Option<canban_types::RuntimeState>> {
            Ok(None)
        }
        fn host_summaries(&self) -> Vec<HostSummary> {
            Vec::new()
        }
        fn config_for_host(&self, _host_id: &str) -> canban_types::Config {
            canban_types::Config::default()
        }
        fn resolve_target_host(
            &self,
            _method: &str,
            _params: &Value,
            _active_project_id: Option<&str>,
        ) -> String {
            "local".to_owned()
        }
        fn cached_read(
            &self,
            method: &str,
            params: &Value,
            _active_project_id: Option<&str>,
        ) -> Option<Value> {
            self.engine
                .lock()
                .unwrap()
                .cached_read(method, params, self.now_ms)
        }
        fn server_notice(&self) -> Option<String> {
            None
        }
        fn subscribe(&self) -> mpsc::UnboundedReceiver<BackendEvent> {
            mpsc::unbounded_channel().1
        }
        fn home_for(&self, _host_id: &str) -> String {
            String::new()
        }
        fn local_home(&self) -> Option<PathBuf> {
            None
        }
        fn has_host_registry(&self) -> bool {
            false
        }
        fn saved_hosts(&self) -> Vec<canban_types::SavedHost> {
            Vec::new()
        }
        fn reconnect_host(&self, _host_id: Option<&str>) {}
        fn poll_remotes_once(&self) {}
        fn sync_items(&self) -> Vec<SyncItemView> {
            self.engine.lock().unwrap().sync_items()
        }
        fn sync_action(&self, _host_id: &str, mutation_id: &str, action: SyncAction) -> Result<()> {
            self.engine
                .lock()
                .unwrap()
                .sync_action(mutation_id, action, self.now_ms)
        }
        fn capabilities(&self) -> canban_client::ClientCapabilities {
            canban_client::ClientCapabilities::mobile()
        }
        fn on_foreground(&self) {}
        fn remote_client(&self) -> Option<Arc<canban_client::RemoteClient>> {
            None
        }
    }

    #[derive(Default)]
    struct MobileWebDriverState {
        next: Option<WebAction>,
        requests: VecDeque<WebRpcReq>,
        sync_engine: Arc<Mutex<WebSyncEngine>>,
    }
    type MobileWebDriver = SimPropHandle<MobileWebDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct MobileWebProbeProps {
        #[prop(default)]
        snapshot: Prop<Value>,
        #[prop(default)]
        now_ms: Prop<u64>,
        #[prop(default)]
        project_id: Prop<String>,
        #[prop(default)]
        driver: Prop<MobileWebDriver>,
    }

    #[component]
    fn MobileWebProbe(props: MobileWebProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let now_ms = props.now_ms.get_untracked();
        let driver = props.driver.get_untracked();
        let ui = Ui::with_clock(move || now_ms);
        let state = MobileState::new();
        state.set_web_layout_preview(true);
        ui.set_backend(Arc::new(MobileWebCacheBackend {
            engine: driver.lock().sync_engine.clone(),
            now_ms,
        }));
        let req_driver = driver.clone();
        ui.set_rpc_dispatcher(
            canban_types::deterministic_id_gen(2026),
            move |method, params, project| {
                let (tx, rx) = oneshot::channel();
                req_driver
                    .lock()
                    .requests
                    .push_back((method, params, project, tx));
                async move { rx.await? }
            },
        );
        let snapshot: Snapshot =
            serde_json::from_value(props.snapshot.get_untracked()).expect("mobile web snapshot");
        let hosts = snapshot.client.host_summaries.values().cloned().collect();
        let pid = props.project_id.get_untracked();
        let mut runtimes = AcpRuntimesState::fallback_preview();
        runtimes.loaded = true;
        batch(move || {
            ui.runtime_clock.set(now_ms);
            ui.apply_hosts(hosts);
            ui.chats.acp_runtimes.set(runtimes);
            ui.project.set(pid);
            ui.snapshot.set(snapshot);
            ui.snapshot_ready.set(true);
        });

        view()
            .size_full()
            .child(
                view()
                    .absolute()
                    .label("__web_act")
                    .on_press(move |_: &()| {
                        let action = driver.lock().next.take().expect("queued mobile web action");
                        action(ui, state);
                    }),
            )
            .child(mobile::screen(ui, state))
    }

    let is_visible_node = |mounted: &Mounted, id: NodeId| -> bool {
        let Some(frame) = mounted.nodes.get(&id).and_then(|n| n.frame) else {
            return false;
        };
        if frame.size.width.0 <= 0.5 || frame.size.height.0 <= 0.5 {
            return false;
        }
        let mut cur = mounted.parent_of(id);
        while let Some(pid) = cur {
            if let Some(pf) = mounted.nodes.get(&pid).and_then(|n| n.frame)
                && (pf.size.width.0 <= 0.5 || pf.size.height.0 <= 0.5)
            {
                return false;
            }
            cur = mounted.parent_of(pid);
        }
        true
    };

    let assert_visible_targets_and_bounds = |mounted: &Mounted,
                                             device: &str,
                                             screen_name: &str,
                                             viewport_w: f32|
     -> Result<()> {
        for (&id, node) in &mounted.nodes {
            if !node.events.contains(EventKind::Press) {
                continue;
            }
            if node.label.as_deref() == Some("__web_act") {
                continue;
            }
            if !is_visible_node(mounted, id) {
                continue;
            }
            let Some(rect) = mounted.abs_rect(id) else {
                continue;
            };
            let lbl = node.label.as_deref().unwrap_or("<pressable>");
            ensure!(
                rect.2 >= 43.5 && rect.3 >= 43.5,
                "[{device} · {screen_name}] interactive target {lbl:?} ({id:?}) below 44x44 minimum: {rect:?}"
            );
            ensure!(
                rect.0 >= -0.5 && rect.0 + rect.2 <= viewport_w + 0.5,
                "[{device} · {screen_name}] interactive target {lbl:?} ({id:?}) overflowed {viewport_w}px width: {rect:?}"
            );
        }
        Ok(())
    };

    let press_ancestor_rect = |mounted: &Mounted, label: &str| -> Result<(f32, f32, f32, f32)> {
        let text_id = mounted
            .exact_text_node(label)
            .with_context(|| format!("missing text node {label:?}"))?;
        let mut cur = Some(text_id);
        while let Some(id) = cur {
            if mounted
                .nodes
                .get(&id)
                .is_some_and(|n| n.events.contains(EventKind::Press))
            {
                return mounted
                    .abs_rect(id)
                    .with_context(|| format!("missing rect for press ancestor of {label:?}"));
            }
            cur = mounted.parent_of(id);
        }
        anyhow::bail!("no press ancestor found for {label:?}")
    };

    // Build a deterministic snapshot with a project, a workspace card ready for rework & deliver,
    // and an active chat thread.
    let mut snap = base_snapshot.clone();
    let proj = snap
        .projects
        .first()
        .cloned()
        .context("mobile web layout probe requires a project")?;
    let pid = proj.id.clone();
    let host_id = snap
        .client
        .host_summaries
        .keys()
        .next()
        .cloned()
        .unwrap_or_else(|| "local".into());
    let diff_card_id = "card-mobile-web-diff".to_owned();
    let mut diff_card = snap
        .cards
        .first()
        .cloned()
        .context("mobile web layout probe requires a card")?;
    diff_card.id = diff_card_id.clone();
    diff_card.project_id = pid.clone();
    diff_card.number = 88;
    diff_card.title = "Mobile Web Safe Area & Diff Card".into();
    diff_card.stage = "review".into();
    diff_card.worktree = Some("/tmp/mobile-web-wt".into());
    diff_card.branch = Some("feat/mobile-web-layout".into());
    diff_card.delivery = None;
    diff_card.revision = 3;
    snap.cards.push(diff_card);
    snap.client
        .entity_hosts
        .insert(diff_card_id.clone(), host_id.clone());

    let wf_run = WorkflowRun {
        id: "run-mobile-web-rework".into(),
        project_id: pid.clone(),
        card_id: Some(diff_card_id.clone()),
        workflow_id: "default".into(),
        definition_revision: 1,
        definition: canban_types::WorkflowDefinition {
            id: "default".into(),
            name: "Default".into(),
            scope: Default::default(),
            columns: Vec::new(),
            entries: std::collections::BTreeMap::new(),
            steps: std::collections::BTreeMap::new(),
            env: std::collections::BTreeMap::new(),
            workspace: Default::default(),
            max_steps: 100,
            max_reworks: None,
        },
        state: "waiting_approval".into(),
        step: Some("review".into()),
        visit: 1,
        terminal_id: None,
        trigger_event_id: None,
        input_digest: String::new(),
        inputs: json!({}),
        outputs: std::collections::BTreeMap::new(),
        history: Vec::new(),
        error: None,
        created_at: now_ms,
        updated_at: now_ms,
    };
    snap.workflow_runs.push(wf_run);

    let chat_tid = "thread:conv-mobile-web-layout".to_owned();
    snap.chat_threads.push(ChatThreadSummary {
        id: chat_tid.clone(),
        owner: ThreadOwner::conversation("conv-mobile-web-layout", pid.clone()),
        scope_id: Some(pid.clone()),
        bot_id: Some(MAIN_BOT_ID.to_owned()),
        title: "Mobile Web Layout Thread With Long Title To Verify Truncation".into(),
        acp_agent: Some("agy".into()),
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms,
        last_sequence: 1,
        last_read_sequence: 0,
        unread_count: 0,
        last_preview: Some("Ready".into()),
        active_acp_state: None,
        active_orchestration: None,
        last_error: None,
        has_unread_error: false,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms,
    });
    snap.client.entity_hosts.insert(chat_tid.clone(), host_id);

    let diff_response = json!({
        "total_additions": 3,
        "total_deletions": 1,
        "truncated": false,
        "files": [{
            "filename": "src/mobile_layout_diff.rs",
            "status": "modified",
            "additions": 3,
            "deletions": 1,
            "patch": "@@ -1,3 +1,5 @@\n fn safe_bottom() -> f32 {\n-    58.0\n+    let very_long_mobile_web_diff_line_for_horizontal_scroll_background_verification_0123456789_abcdef_ghijkl = 71.0;\n+    very_long_mobile_web_diff_line_for_horizontal_scroll_background_verification_0123456789_abcdef_ghijkl\n }\n"
        }]
    });
    let chat_msg = ChatMessage {
        id: "msg-mobile-web-1".into(),
        thread_id: chat_tid.clone(),
        sequence: 1,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.into(),
        profile_id: None,
        parts: vec![ChatContentPart::Text {
            text: "Safe-area check:\n```rust\nlet long_code_line_that_must_scroll_horizontally_on_mobile_without_clipping_0123456789 = true;\n```".into(),
        }],
        status: ChatMessageStatus::Completed,
        external_sender: None,
        created_at: now_ms,
        updated_at: now_ms,
    };

    let drain_default_rpcs = |driver: &MobileWebDriver, diff_payload: &Value, msg: &ChatMessage| {
        let (pending, sync_engine) = {
            let mut state = driver.lock();
            (
                state.requests.drain(..).collect::<Vec<_>>(),
                state.sync_engine.clone(),
            )
        };
        for (method, params, _, tx) in pending {
            match method {
                "git.compare" => {
                    let _ = sync_engine.lock().unwrap().record_online_read(
                        "git.compare",
                        &params,
                        diff_payload,
                        now_ms,
                    );
                    let _ = tx.send(Ok(diff_payload.clone()));
                }
                "chat.messages.list" => {
                    let resp = json!({ "messages": [msg] });
                    let _ = sync_engine.lock().unwrap().record_online_read(
                        "chat.messages.list",
                        &params,
                        &resp,
                        now_ms,
                    );
                    let _ = tx.send(Ok(resp));
                }
                "acp.commands.list" => {
                    let _ = tx.send(Ok(json!({ "commands": [] })));
                }
                "acp.runtimes.list" => {
                    let _ = tx.send(Ok(json!({
                        "default_acp_agent": "agy",
                        "runtimes": [{
                            "id": "agy",
                            "name": "Antigravity (agy)",
                            "installed": true,
                            "capabilities": { "models": [] }
                        }],
                    })));
                }
                "chat.mark_read" => {
                    let _ = tx.send(Ok(json!({ "ok": true })));
                }
                "swarm.get" => {
                    let _ = tx.send(Ok(json!({
                        "swarm": {
                            "id": "swarm-mobile-hdr-1",
                            "title": "Mobile Swarm Header Check",
                            "status": "running",
                            "workers": [],
                        }
                    })));
                }
                "swarm.board.list" => {
                    let _ = tx.send(Ok(json!({ "messages": [], "has_more": false })));
                }
                _ => {
                    let _ = tx.send(Ok(json!({})));
                }
            }
        }
    };

    let assert_header_no_overlap = |mounted: &Mounted,
                                    device: &str,
                                    screen_name: &str,
                                    safe_top: f32,
                                    viewport_w: f32|
     -> Result<()> {
        let header_limit_y = safe_top + 60.0;
        type HeaderBtn = (NodeId, String, (f32, f32, f32, f32));
        let mut header_btns: Vec<HeaderBtn> = Vec::new();
        for (&id, node) in &mounted.nodes {
            if !node.events.contains(EventKind::Press) {
                continue;
            }
            if node.label.as_deref() == Some("__web_act") {
                continue;
            }
            if !is_visible_node(mounted, id) {
                continue;
            }
            let Some(rect) = mounted.abs_rect(id) else {
                continue;
            };
            if rect.1 < header_limit_y && rect.1 + rect.3 <= header_limit_y + 24.0 {
                let lbl = node.label.clone().unwrap_or_else(|| format!("{id:?}"));
                ensure!(
                    rect.0 >= -0.5 && rect.0 + rect.2 <= viewport_w + 0.5,
                    "[{device} · {screen_name}] header button {lbl:?} overflowed {viewport_w}px: {rect:?}"
                );
                header_btns.push((id, lbl, rect));
            }
        }
        // Compare only controls belonging to the SAME header bar (lowest common ancestor height <= 80px),
        // skipping ancestor/descendant pairs and occluded controls on lower NavStack pages.
        let ancestors = |mut id: NodeId| -> Vec<NodeId> {
            let mut out = Vec::new();
            while let Some(p) = mounted.parent_of(id) {
                out.push(p);
                id = p;
            }
            out
        };
        let is_ancestor = |a: NodeId, b: NodeId| -> bool { ancestors(b).contains(&a) };
        let same_header_bar = |a: NodeId, b: NodeId| -> bool {
            let anc_a = ancestors(a);
            let anc_b = ancestors(b);
            for p in anc_a {
                if anc_b.contains(&p) {
                    return mounted
                        .nodes
                        .get(&p)
                        .and_then(|n| n.frame)
                        .is_some_and(|f| f.size.height.0 <= 80.0);
                }
            }
            false
        };
        for i in 0..header_btns.len() {
            for j in (i + 1)..header_btns.len() {
                let (id_a, ref lbl_a, a) = header_btns[i];
                let (id_b, ref lbl_b, b) = header_btns[j];
                if is_ancestor(id_a, id_b) || is_ancestor(id_b, id_a) {
                    continue;
                }
                if !same_header_bar(id_a, id_b) {
                    continue;
                }
                let x_overlap = a.0.max(b.0) < (a.0 + a.2).min(b.0 + b.2) - 0.5;
                let y_overlap = a.1.max(b.1) < (a.1 + a.3).min(b.1 + b.3) - 0.5;
                ensure!(
                    !(x_overlap && y_overlap),
                    "[{device} · {screen_name}] header buttons overlapped: {lbl_a:?}={a:?} vs {lbl_b:?}={b:?}"
                );
            }
        }
        Ok(())
    };

    // 2. Multi-device geometry & safe-area verification across 4 phone viewports
    //    (375x667 iPhone SE, 390x844 iPhone Face ID, 412x915 Android, 430x932 iPhone Pro Max).
    let devices: [(&str, f32, f32, f32, f32, f32); 4] = [
        ("iPhone Face ID", 390.0, 844.0, 59.0, 34.0, 336.0),
        ("iPhone SE", 375.0, 667.0, 0.0, 0.0, 260.0),
        ("Android", 412.0, 915.0, 0.0, 0.0, 300.0),
        ("iPhone Pro Max", 430.0, 932.0, 59.0, 34.0, 346.0),
    ];

    for (device, w, h, safe_top, safe_bottom, kb_h) in devices {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let _rt = runtime.enter();
        let env_closed = Environment {
            window: size(px(w), px(h)),
            safe_area: EdgeInsets {
                top: px(safe_top),
                right: px(0.0),
                bottom: px(safe_bottom),
                left: px(0.0),
            },
            keyboard_height: px(0.0),
            idiom: Idiom::Phone,
            ..Default::default()
        };
        let driver = MobileWebDriver::default();
        let cap = driver.clone();
        let snap_val = json!(snap);
        let pid_prop = pid.clone();
        let (mut core, mut mounted, clock) = MountedProbeSession::mount_with_options(
            w,
            h,
            now_ms,
            ProbeMountOptions {
                header_heights: Some(nsh_core::NO_NATIVE_HEADER),
                env: Some(env_closed),
                initial_pump: ProbeInitialPump::Standard,
                ..Default::default()
            },
            &Root::new::<MobileWebProbe>(move || MobileWebProbeProps {
                snapshot: snap_val.clone().into(),
                now_ms: now_ms.into(),
                project_id: pid_prop.clone().into(),
                driver: cap.clone().into(),
            }),
            "initial mount of MobileWebProbe",
        )?
        .into_parts();
        let _time = clock.enter();

        let act = |core: &mut Core<ApproxTextEngine>,
                   mounted: &mut Mounted,
                   f: WebAction|
         -> Result<()> {
            driver.lock().next.replace(f);
            mounted.press(core, &clock, "__web_act")
        };

        // 2a. Root Chats tab with keyboard closed: tab bar height & zero overlap / zero dead gap with retained_web_tab_layer.
        let expected_tab_h = web_tab_bar_height(safe_bottom, 0.0);
        let tab_bar_id = mounted
            .node("Mobile tab bar")
            .with_context(|| format!("[{device}] missing Mobile tab bar"))?;
        let tab_bar_rect = mounted
            .abs_rect(tab_bar_id)
            .with_context(|| format!("[{device}] missing Mobile tab bar rect"))?;
        ensure!(
            (tab_bar_rect.3 - expected_tab_h).abs() <= 1.0,
            "[{device}] Mobile tab bar height must equal {expected_tab_h}, got {tab_bar_rect:?}"
        );
        ensure!(
            ((tab_bar_rect.1 + tab_bar_rect.3) - h).abs() <= 1.0,
            "[{device}] Mobile tab bar must sit flush at bottom {h}, got {tab_bar_rect:?}"
        );
        let chats_scroll_id = mounted
            .nodes
            .iter()
            .filter_map(|(&id, node)| {
                (node.kind == Some(ViewKind::Scroll) && is_visible_node(&mounted, id))
                    .then(|| mounted.abs_rect(id).map(|r| (id, r.3)))
                    .flatten()
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(id, _)| id)
            .with_context(|| format!("[{device}] missing visible Chats tab scroll"))?;
        let chats_scroll_rect = mounted
            .abs_rect(chats_scroll_id)
            .with_context(|| format!("[{device}] missing Chats tab scroll rect"))?;
        let layer_bottom = chats_scroll_rect.1 + chats_scroll_rect.3;
        ensure!(
            (layer_bottom - tab_bar_rect.1).abs() <= 1.0,
            "[{device}] retained_web_tab_layer bottom ({layer_bottom}) and Mobile tab bar top ({}) must meet with <= 1px gap/overlap",
            tab_bar_rect.1
        );
        assert_visible_targets_and_bounds(&mounted, device, "root-tabs", w)?;
        assert_header_no_overlap(&mounted, device, "root-tabs", safe_top, w)?;

        // 2a-ii. Zero layout shift (<= 1px) across ALL 6 ambient status transitions:
        //        Connected <-> Syncing <-> Degraded <-> Reconnecting <-> Offline <-> Conflict.
        let base_host_id = snap
            .client
            .host_summaries
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| "local".into());
        let base_host_template = snap
            .client
            .host_summaries
            .get(&base_host_id)
            .cloned()
            .unwrap_or_else(|| HostSummary {
                id: base_host_id.clone(),
                name: "Primary".into(),
                is_local: false,
                transport_label: "web".into(),
                endpoint_label: "http://127.0.0.1:4000".into(),
                ssh_target: None,
                server_id: None,
                server_pubkey_fingerprint: None,
                connection: HostConnectionState::Connected {
                    rtt_ms: 42,
                    api_version: 123,
                    version: "sim".into(),
                    platform: "wasm".into(),
                },
                active_agents: 0,
                max_agents: 4,
                project_count: 1,
                reconnect_count: 0,
                last_synced_at: Some(now_ms),
                pending_mutations: 0,
                sync_conflicts: 0,
                next_retry_at: None,
            });
        let ambient_btn_id_0 = mounted
            .node(MOBILE_HEADER_RECONNECT_A11Y_LABEL)
            .with_context(|| format!("[{device}] missing ambient status button on root header"))?;
        let ambient_rect_0 = mounted
            .abs_rect(ambient_btn_id_0)
            .with_context(|| format!("[{device}] missing ambient status button rect"))?;
        ensure!(
            (ambient_rect_0.2 - 44.0).abs() <= 0.5 && (ambient_rect_0.3 - 44.0).abs() <= 0.5,
            "[{device}] ambient status button must be fixed 44x44, got {ambient_rect_0:?}"
        );
        let ambient_cases: [(MobileAmbientKind, HostConnectionState, usize, usize); 7] = [
            (
                MobileAmbientKind::Connected,
                HostConnectionState::Connected {
                    rtt_ms: 42,
                    api_version: 123,
                    version: "sim".into(),
                    platform: "wasm".into(),
                },
                0,
                0,
            ),
            (
                MobileAmbientKind::Syncing,
                HostConnectionState::Connected {
                    rtt_ms: 42,
                    api_version: 123,
                    version: "sim".into(),
                    platform: "wasm".into(),
                },
                3,
                0,
            ),
            (
                MobileAmbientKind::Degraded,
                HostConnectionState::Connected {
                    rtt_ms: 3_200,
                    api_version: 123,
                    version: "sim".into(),
                    platform: "wasm".into(),
                },
                0,
                0,
            ),
            (
                MobileAmbientKind::Reconnecting,
                HostConnectionState::Reconnecting {
                    attempt: 2,
                    error: "wan jitter".into(),
                },
                2,
                0,
            ),
            (
                MobileAmbientKind::Offline,
                HostConnectionState::Offline {
                    error: "network offline".into(),
                    cached_at: Some(now_ms),
                },
                1,
                0,
            ),
            (
                MobileAmbientKind::Conflict,
                HostConnectionState::Connected {
                    rtt_ms: 42,
                    api_version: 123,
                    version: "sim".into(),
                    platform: "wasm".into(),
                },
                0,
                2,
            ),
            (
                MobileAmbientKind::Connected,
                HostConnectionState::Connected {
                    rtt_ms: 42,
                    api_version: 123,
                    version: "sim".into(),
                    platform: "wasm".into(),
                },
                0,
                0,
            ),
        ];
        for (expected_kind, conn, pending, conflicts) in ambient_cases {
            let mut h_sum = base_host_template.clone();
            h_sum.is_local = false;
            h_sum.connection = conn;
            h_sum.pending_mutations = pending;
            h_sum.sync_conflicts = conflicts;
            let computed_st = compute_mobile_ambient_status_for_target(
                None,
                std::slice::from_ref(&h_sum),
                now_ms,
                false,
            );
            ensure!(
                computed_st.kind == expected_kind,
                "[{device}] expected ambient kind {expected_kind:?}, got {:?}",
                computed_st.kind
            );
            let h_id = base_host_id.clone();
            let h_apply = h_sum.clone();
            act(
                &mut core,
                &mut mounted,
                Box::new(move |ui, _| {
                    ui.apply_hosts(vec![h_apply.clone()]);
                    ui.snapshot.update(|s| {
                        s.client.host_summaries.insert(h_id, h_apply);
                    });
                }),
            )?;
            let btn_id = mounted
                .node(MOBILE_HEADER_RECONNECT_A11Y_LABEL)
                .with_context(|| {
                    format!("[{device}] ambient button disappeared in state {expected_kind:?}")
                })?;
            let btn_rect = mounted.abs_rect(btn_id).with_context(|| {
                format!("[{device}] ambient button rect missing in {expected_kind:?}")
            })?;
            let scroll_rect_now = mounted.abs_rect(chats_scroll_id).with_context(|| {
                format!("[{device}] content scroll rect missing in {expected_kind:?}")
            })?;
            ensure!(
                (btn_rect.2 - 44.0).abs() <= 0.5 && (btn_rect.3 - 44.0).abs() <= 0.5,
                "[{device}] ambient button changed size in {expected_kind:?}: {btn_rect:?}"
            );
            ensure!(
                (btn_rect.0 - ambient_rect_0.0).abs() <= 1.0
                    && (btn_rect.1 - ambient_rect_0.1).abs() <= 1.0,
                "[{device}] ambient button shifted > 1px in {expected_kind:?}: base={ambient_rect_0:?} now={btn_rect:?}"
            );
            ensure!(
                (scroll_rect_now.0 - chats_scroll_rect.0).abs() <= 1.0
                    && (scroll_rect_now.1 - chats_scroll_rect.1).abs() <= 1.0
                    && (scroll_rect_now.2 - chats_scroll_rect.2).abs() <= 1.0
                    && (scroll_rect_now.3 - chats_scroll_rect.3).abs() <= 1.0,
                "[{device}] content scroll shifted > 1px in {expected_kind:?}: base={chats_scroll_rect:?} now={scroll_rect_now:?}"
            );
            assert_header_no_overlap(&mounted, device, "root-ambient", safe_top, w)?;
        }

        // 2b. Keyboard opens: #app shrinks to (h - kb_h), tab bar hides cleanly, tab layer expands to full height.
        let app_kb_h = h - kb_h;
        core.set_viewport(size(px(w), px(app_kb_h)));
        core.set_environment(Environment {
            window: size(px(w), px(app_kb_h)),
            safe_area: EdgeInsets {
                top: px(safe_top),
                right: px(0.0),
                bottom: px(safe_bottom),
                left: px(0.0),
            },
            keyboard_height: px(kb_h),
            idiom: Idiom::Phone,
            ..Default::default()
        });
        mounted.pump(&mut core, &clock);
        let tab_bar_hidden = mounted
            .node("Mobile tab bar")
            .is_none_or(|id| !is_visible_node(&mounted, id));
        ensure!(
            tab_bar_hidden,
            "[{device}] Mobile tab bar must be visually hidden/unmounted when keyboard is open"
        );
        let chats_scroll_kb_rect = mounted
            .abs_rect(chats_scroll_id)
            .with_context(|| format!("[{device}] missing Chats scroll rect under keyboard"))?;
        ensure!(
            ((chats_scroll_kb_rect.1 + chats_scroll_kb_rect.3) - app_kb_h).abs() <= 1.0,
            "[{device}] retained_web_tab_layer must collapse bottom inset to 0 under keyboard: rect={chats_scroll_kb_rect:?} app_kb_h={app_kb_h}"
        );

        // 2c. Bottom sheet stays within #app bounds when keyboard is open.
        let pid_sheet = pid.clone();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |_, st| st.open_sheet(MobileSheet::CreateCard(pid_sheet))),
        )?;
        let sheet_id = mounted
            .node("Mobile sheet")
            .with_context(|| format!("[{device}] missing Mobile sheet under keyboard"))?;
        let sheet_rect = mounted
            .abs_rect(sheet_id)
            .with_context(|| format!("[{device}] missing Mobile sheet rect"))?;
        ensure!(
            sheet_rect.1 >= -0.5
                && sheet_rect.1 + sheet_rect.3 <= app_kb_h + 0.5
                && sheet_rect.0 >= -0.5
                && sheet_rect.0 + sheet_rect.2 <= w + 0.5,
            "[{device}] Mobile sheet escaped #app bounds ({w}x{app_kb_h}) when keyboard opened: {sheet_rect:?}"
        );
        act(&mut core, &mut mounted, Box::new(|_, st| st.close_sheet()))?;

        // Restore keyboard closed for pushed Chat thread verification.
        core.set_viewport(size(px(w), px(h)));
        core.set_environment(env_closed);
        mounted.pump(&mut core, &clock);

        // 2d. Pushed Chat thread: safe-area composer padding, SubmitBehavior::Newline, balanced header, keyboard clearance.
        let tid_push = chat_tid.clone();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |_, st| st.push_chat(tid_push)),
        )?;
        drain_default_rpcs(&driver, &diff_response, &chat_msg);
        mounted.pump(&mut core, &clock);

        ensure!(
            mounted
                .node("Mobile tab bar")
                .is_none_or(|id| !is_visible_node(&mounted, id)),
            "[{device}] Mobile tab bar must be unmounted/hidden on pushed Chat conversation so it never occludes the composer"
        );

        let composer_input = mounted
            .input_configs()
            .find_map(|(id, cfg)| {
                (cfg.placeholder == "Message, #Task, @agent, /command…"
                    || cfg.placeholder == "Queue follow-up…"
                    || cfg.placeholder == "Message (queues offline)…"
                    || cfg.placeholder.starts_with("Reply as @"))
                .then_some(id)
            })
            .with_context(|| format!("[{device}] missing mobile chat composer input"))?;
        ensure!(
            mounted
                .input_config(composer_input)
                .is_some_and(|c| c.submit() == SubmitBehavior::Newline),
            "[{device}] mobile chat composer must use SubmitBehavior::Newline"
        );
        let send_id = mounted
            .node("Send")
            .with_context(|| format!("[{device}] missing Chat Send button"))?;
        let send_rect = mounted
            .abs_rect(send_id)
            .with_context(|| format!("[{device}] missing Chat Send rect"))?;
        ensure!(
            send_rect.1 + send_rect.3 <= h - safe_bottom + 0.5,
            "[{device}] Chat Send button ({send_rect:?}) overlapped bottom safe area (limit={})",
            h - safe_bottom
        );
        let composer_id = mounted
            .node("Chat composer")
            .with_context(|| format!("[{device}] missing Chat composer container"))?;
        let composer_rect = mounted
            .abs_rect(composer_id)
            .with_context(|| format!("[{device}] missing Chat composer rect"))?;
        ensure!(
            composer_rect.1 + composer_rect.3 <= h + 0.5
                && send_rect.1 + send_rect.3
                    <= composer_rect.1 + composer_rect.3 - safe_bottom.max(10.0) + 1.0,
            "[{device}] Chat composer ({composer_rect:?}) did not apply reactive bottom safe padding for Send ({send_rect:?})"
        );
        assert_visible_targets_and_bounds(&mounted, device, "chat-thread-kb-closed", w)?;
        assert_header_no_overlap(&mounted, device, "chat-thread-kb-closed", safe_top, w)?;

        // 2d-ii. Chat composer draft survives navigating Back and returning to the same thread.
        let draft_text = format!("Mobile draft survives nav on {device}");
        mounted.set_input_value(composer_input, draft_text.clone());
        ensure!(
            core.component_event(
                composer_input,
                EventKind::ChangeText,
                &EventPayload::Text {
                    text: draft_text.clone(),
                    count: 1,
                },
            ),
            "[{device}] chat composer rejected draft text"
        );
        mounted.pump(&mut core, &clock);
        act(&mut core, &mut mounted, Box::new(|_, st| st.pop()))?;
        let tid_reopen = chat_tid.clone();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |_, st| st.push_chat(tid_reopen)),
        )?;
        drain_default_rpcs(&driver, &diff_response, &chat_msg);
        mounted.pump(&mut core, &clock);
        let reopened_composer = mounted
            .input_configs()
            .find_map(|(id, cfg)| {
                (cfg.placeholder == "Message, #Task, @agent, /command…"
                    || cfg.placeholder == "Queue follow-up…"
                    || cfg.placeholder == "Message (queues offline)…"
                    || cfg.placeholder.starts_with("Reply as @"))
                .then_some(id)
            })
            .with_context(|| format!("[{device}] missing reopened mobile chat composer input"))?;
        ensure!(
            mounted.input_value(reopened_composer) == Some(draft_text.as_str()),
            "[{device}] chat composer draft lost across Back + re-open: got {:?}",
            mounted.input_value(reopened_composer)
        );
        // Clear draft so keyboard check runs cleanly on the same thread.
        mounted.set_input_value(reopened_composer, String::new());
        let _ = core.component_event(
            reopened_composer,
            EventKind::ChangeText,
            &EventPayload::Text {
                text: String::new(),
                count: 2,
            },
        );
        mounted.pump(&mut core, &clock);
        let send_id = mounted
            .node("Send")
            .with_context(|| format!("[{device}] missing Chat Send button after reopen"))?;

        // 2d-iii. Pushed `MobileRoute::Swarm` renders its OWN fixed 44x44 ambient status button in its header.
        let ambient_before_swarm: std::collections::BTreeSet<NodeId> = mounted
            .nodes
            .iter()
            .filter_map(|(&id, node)| {
                (node.label.as_deref() == Some(MOBILE_HEADER_RECONNECT_A11Y_LABEL)
                    && is_visible_node(&mounted, id))
                .then_some(id)
            })
            .collect();
        let swarm_tid = chat_tid.clone();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |_, st| {
                st.push_swarm(
                    swarm_tid,
                    "swarm-mobile-hdr-1".into(),
                    "Mobile Swarm Header Check".into(),
                );
            }),
        )?;
        drain_default_rpcs(&driver, &diff_response, &chat_msg);
        mounted.pump(&mut core, &clock);
        let swarm_ambient_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, node)| {
                (node.label.as_deref() == Some(MOBILE_HEADER_RECONNECT_A11Y_LABEL)
                    && is_visible_node(&mounted, id)
                    && !ambient_before_swarm.contains(&id))
                .then_some(id)
            })
            .with_context(|| {
                format!("[{device}] Swarm header did not mount its own ambient status button")
            })?;
        let swarm_ambient_rect = mounted
            .abs_rect(swarm_ambient_id)
            .with_context(|| format!("[{device}] Swarm header ambient status rect missing"))?;
        ensure!(
            (swarm_ambient_rect.2 - 44.0).abs() <= 0.5
                && (swarm_ambient_rect.3 - 44.0).abs() <= 0.5
                && swarm_ambient_rect.0 >= -0.5
                && swarm_ambient_rect.0 + swarm_ambient_rect.2 <= w + 0.5,
            "[{device}] Swarm header ambient status button must be 44x44 within viewport {w}px, got {swarm_ambient_rect:?}"
        );
        assert_header_no_overlap(&mounted, device, "swarm-header", safe_top, w)?;
        ensure!(
            core.component_event(swarm_ambient_id, EventKind::Press, &EventPayload::None),
            "[{device}] Swarm header ambient status button rejected Press"
        );
        mounted.pump(&mut core, &clock);
        let swarm_sheet_opened = Arc::new(Mutex::new(None));
        let swarm_sheet_out = swarm_sheet_opened.clone();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |_, st| {
                *swarm_sheet_out.lock().unwrap() = st.sheet.get_untracked();
                st.close_sheet();
                st.pop();
            }),
        )?;
        ensure!(
            *swarm_sheet_opened.lock().unwrap() == Some(MobileSheet::NetworkSync),
            "[{device}] tapping Swarm header ambient button must open MobileSheet::NetworkSync, got {:?}",
            *swarm_sheet_opened.lock().unwrap()
        );

        // Open keyboard on pushed Chat thread: Send clears keyboard cleanly (without extra safe_bottom gap)
        // and the composer input node stays mounted in place (zero remount / focus loss).
        core.set_viewport(size(px(w), px(app_kb_h)));
        core.set_environment(Environment {
            window: size(px(w), px(app_kb_h)),
            safe_area: EdgeInsets {
                top: px(safe_top),
                right: px(0.0),
                bottom: px(safe_bottom),
                left: px(0.0),
            },
            keyboard_height: px(kb_h),
            idiom: Idiom::Phone,
            ..Default::default()
        });
        mounted.pump(&mut core, &clock);
        let composer_under_kb = mounted
            .input_configs()
            .find_map(|(id, cfg)| {
                (cfg.placeholder == "Message, #Task, @agent, /command…"
                    || cfg.placeholder == "Queue follow-up…"
                    || cfg.placeholder == "Message (queues offline)…"
                    || cfg.placeholder.starts_with("Reply as @"))
                .then_some(id)
            })
            .with_context(|| {
                format!("[{device}] missing mobile chat composer input under keyboard")
            })?;
        ensure!(
            composer_under_kb == reopened_composer,
            "[{device}] chat composer input remounted when keyboard opened (before={reopened_composer:?} after={composer_under_kb:?})"
        );
        let send_kb_rect = mounted
            .abs_rect(send_id)
            .with_context(|| format!("[{device}] missing Chat Send rect under keyboard"))?;
        let send_kb_bottom = send_kb_rect.1 + send_kb_rect.3;
        ensure!(
            send_kb_bottom <= app_kb_h - 8.0 + 0.5 && send_kb_bottom >= app_kb_h - 10.0 - 1.5,
            "[{device}] Chat Send button ({send_kb_rect:?}) must sit 8-10px above keyboard top ({app_kb_h}) without wasted safe-area gap"
        );
        assert_visible_targets_and_bounds(&mounted, device, "chat-thread-kb-open", w)?;

        // Restore keyboard closed and switch to Card Diff segment.
        core.set_viewport(size(px(w), px(h)));
        core.set_environment(env_closed);
        let diff_cid_push = diff_card_id.clone();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |_, st| {
                st.pop();
                st.push_card(diff_cid_push, CardSegment::Diff);
            }),
        )?;
        drain_default_rpcs(&driver, &diff_response, &chat_msg);
        mounted.pump(&mut core, &clock);

        // 2e. Diff sticky bottom bar clears safe_area.bottom and copy button is >= 44x44.
        let deliver_rect = press_ancestor_rect(&mounted, "Deliver…")?;
        let rework_rect = press_ancestor_rect(&mounted, "Return for Rework")?;
        ensure!(
            deliver_rect.1 + deliver_rect.3 <= h - safe_bottom + 0.5
                && rework_rect.1 + rework_rect.3 <= h - safe_bottom + 0.5,
            "[{device}] Diff sticky bar buttons overlapped safe_area.bottom (limit={}): deliver={deliver_rect:?} rework={rework_rect:?}",
            h - safe_bottom
        );
        let copy_path_id = mounted
            .node("Copy file path src/mobile_layout_diff.rs")
            .with_context(|| format!("[{device}] missing Diff file-path copy button"))?;
        let copy_path_rect = mounted
            .abs_rect(copy_path_id)
            .with_context(|| format!("[{device}] missing Diff file-path copy rect"))?;
        ensure!(
            copy_path_rect.2 >= 43.5 && copy_path_rect.3 >= 43.5,
            "[{device}] Diff file-path copy button must be >= 44x44, got {copy_path_rect:?}"
        );
        ensure!(
            copy_path_rect.0 + copy_path_rect.2 <= w + 0.5,
            "[{device}] Diff file-path copy button overflowed viewport width {w}: {copy_path_rect:?}"
        );
        assert_visible_targets_and_bounds(&mounted, device, "card-diff", w)?;
        assert_header_no_overlap(&mounted, device, "card-diff", safe_top, w)?;

        // 2f. Offline cached `git.compare` Diff renders cached file cleanly (never "Diff unavailable while offline")
        //     with ZERO outbound `git.compare` RPCs while offline.
        let offline_hid = base_host_id.clone();
        let mut offline_host = base_host_template.clone();
        offline_host.is_local = false;
        offline_host.connection = HostConnectionState::Offline {
            error: "offline diff check".into(),
            cached_at: Some(now_ms),
        };
        let diff_cid_offline = diff_card_id.clone();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |ui, st| {
                st.pop();
                ui.review_state.compare_data.set(Value::Null);
                ui.apply_hosts(vec![offline_host.clone()]);
                ui.snapshot.update(|s| {
                    s.client.host_summaries.insert(offline_hid, offline_host);
                });
            }),
        )?;
        driver.lock().requests.clear();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |_, st| {
                st.push_card(diff_cid_offline, CardSegment::Diff);
            }),
        )?;
        let offline_diff_rpcs: Vec<&'static str> =
            driver.lock().requests.drain(..).map(|r| r.0).collect();
        ensure!(
            !offline_diff_rpcs.contains(&"git.compare"),
            "[{device}] offline cached Diff must NOT dispatch git.compare RPC: {offline_diff_rpcs:?}"
        );
        ensure!(
            mounted.contains_text("src/mobile_layout_diff.rs"),
            "[{device}] offline cached git.compare Diff must render cached file 'src/mobile_layout_diff.rs'"
        );
        ensure!(
            !mounted.contains_text("Diff unavailable while offline"),
            "[{device}] offline cached git.compare Diff must NOT show 'Diff unavailable while offline'"
        );
    }

    record_coverage_hit("mobile_ui.ambient_status_zero_layout_shift");
    record_coverage_hit("mobile_ui.chat_draft_survives_nav");
    record_coverage_hit("mobile_ui.swarm_header_ambient_status");
    record_coverage_hit("mobile_ui.offline_cached_diff_renders");

    // 3. Chat thread transient `chat.messages.list` failure -> `ui.bump_reconnect_epoch()` auto-recovery
    //    with ZERO manual Retry clicks (both empty-thread error recovery and cached-messages suppression).
    {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let _rt = runtime.enter();
        let driver = MobileWebDriver::default();
        let cap = driver.clone();
        let snap_val = json!(snap);
        let pid_prop = pid.clone();
        let (mut core, mut mounted, clock) = MountedProbeSession::mount_with_options(
            390.,
            844.,
            now_ms,
            ProbeMountOptions {
                header_heights: Some(nsh_core::NO_NATIVE_HEADER),
                initial_pump: ProbeInitialPump::Standard,
                ..Default::default()
            },
            &Root::new::<MobileWebProbe>(move || MobileWebProbeProps {
                snapshot: snap_val.clone().into(),
                now_ms: now_ms.into(),
                project_id: pid_prop.clone().into(),
                driver: cap.clone().into(),
            }),
            "initial mount of MobileWebProbe reconnect recovery",
        )?
        .into_parts();
        let _time = clock.enter();

        let act = |core: &mut Core<ApproxTextEngine>,
                   mounted: &mut Mounted,
                   f: WebAction|
         -> Result<()> {
            driver.lock().next.replace(f);
            mounted.press(core, &clock, "__web_act")
        };

        let tid_push = chat_tid.clone();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |_, st| st.push_chat(tid_push)),
        )?;

        // Fail initial `chat.messages.list` transiently.
        let mut failed_initial = false;
        {
            let mut st = driver.lock();
            let q = &mut st.requests;
            while let Some((method, _, _, tx)) = q.pop_front() {
                if method == "chat.messages.list" {
                    let _ = tx.send(Err(anyhow::anyhow!("transient gateway drop")));
                    failed_initial = true;
                } else if method == "acp.runtimes.list" {
                    let _ = tx.send(Ok(json!({
                        "default_acp_agent": "agy",
                        "runtimes": [{
                            "id": "agy",
                            "name": "Antigravity (agy)",
                            "installed": true,
                            "capabilities": { "models": [] }
                        }],
                    })));
                } else {
                    let _ = tx.send(Ok(json!({ "commands": [] })));
                }
            }
        }
        ensure!(
            failed_initial,
            "expected initial chat.messages.list RPC on pushed Chat thread"
        );
        mounted.pump(&mut core, &clock);
        ensure!(
            mounted.contains_text("transient gateway drop") && mounted.has_text("Retry"),
            "empty Chat thread must display load_error banner on initial failure"
        );

        // Bump `ui.reconnect_epoch` WITHOUT clicking Retry -> auto-retries, clears load_error, renders server messages.
        act(
            &mut core,
            &mut mounted,
            Box::new(|ui, _| ui.bump_reconnect_epoch()),
        )?;
        let recovered_msg = ChatMessage {
            id: "msg-recovered-1".into(),
            thread_id: chat_tid.clone(),
            sequence: 2,
            client_request_key: None,
            sender_kind: ChatSenderKind::Bot,
            sender_id: MAIN_BOT_ID.into(),
            profile_id: None,
            parts: vec![ChatContentPart::Text {
                text: "Recovered automatically on reconnect epoch bump".into(),
            }],
            status: ChatMessageStatus::Completed,
            external_sender: None,
            created_at: now_ms + 1000,
            updated_at: now_ms + 1000,
        };
        let mut retried_list = false;
        {
            let mut st = driver.lock();
            let q = &mut st.requests;
            while let Some((method, _, _, tx)) = q.pop_front() {
                if method == "chat.messages.list" {
                    let _ = tx.send(Ok(json!({ "messages": [recovered_msg.clone()] })));
                    retried_list = true;
                } else if method == "acp.runtimes.list" {
                    let _ = tx.send(Ok(json!({
                        "default_acp_agent": "agy",
                        "runtimes": [{
                            "id": "agy",
                            "name": "Antigravity (agy)",
                            "installed": true,
                            "capabilities": { "models": [] }
                        }],
                    })));
                } else {
                    let _ = tx.send(Ok(json!({ "ok": true })));
                }
            }
        }
        ensure!(
            retried_list,
            "bumping ui.reconnect_epoch must automatically re-dispatch chat.messages.list without manual Retry"
        );
        mounted.pump(&mut core, &clock);
        ensure!(
            !mounted.contains_text("transient gateway drop"),
            "load_error banner must clear after reconnect_epoch recovery"
        );
        ensure!(
            mounted.contains_text("Recovered automatically on reconnect epoch bump"),
            "server messages must render after reconnect_epoch auto-recovery"
        );

        // Cached messages suppression: a subsequent transient failure must NOT show a red error banner.
        act(
            &mut core,
            &mut mounted,
            Box::new(|ui, _| ui.bump_reconnect_epoch()),
        )?;
        let mut retried_cached_list = false;
        {
            let mut st = driver.lock();
            let q = &mut st.requests;
            while let Some((method, _, _, tx)) = q.pop_front() {
                if method == "chat.messages.list" {
                    let _ = tx.send(Err(anyhow::anyhow!("transient cached refresh drop")));
                    retried_cached_list = true;
                } else if method == "acp.runtimes.list" {
                    let _ = tx.send(Ok(json!({
                        "default_acp_agent": "agy",
                        "runtimes": [{
                            "id": "agy",
                            "name": "Antigravity (agy)",
                            "installed": true,
                            "capabilities": { "models": [] }
                        }],
                    })));
                } else {
                    let _ = tx.send(Ok(json!({ "ok": true })));
                }
            }
        }
        ensure!(
            retried_cached_list,
            "second ui.bump_reconnect_epoch() must re-dispatch chat.messages.list even with cached messages"
        );
        mounted.pump(&mut core, &clock);
        ensure!(
            !mounted.contains_text("transient cached refresh drop"),
            "transient chat.messages.list failure must NOT show red error banner when cached messages exist"
        );
        ensure!(
            mounted.contains_text("Recovered automatically on reconnect epoch bump"),
            "cached messages must remain visible during transient refresh failure"
        );

        // Diff segment transient `git.compare` failure -> `ui.bump_reconnect_epoch()` auto-recovery
        // with ZERO manual Retry clicks.
        let diff_cid_recover = diff_card_id.clone();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |_, st| {
                st.pop();
                st.push_card(diff_cid_recover, CardSegment::Diff);
            }),
        )?;
        let mut failed_diff = false;
        {
            let mut st = driver.lock();
            let q = &mut st.requests;
            while let Some((method, _, _, tx)) = q.pop_front() {
                if method == "git.compare" {
                    let _ = tx.send(Err(anyhow::anyhow!("transient diff gateway drop")));
                    failed_diff = true;
                } else {
                    let _ = tx.send(Ok(json!({ "ok": true })));
                }
            }
        }
        ensure!(
            failed_diff,
            "expected initial git.compare RPC on pushed Card Diff segment"
        );
        mounted.pump(&mut core, &clock);
        ensure!(
            mounted.contains_text("transient diff gateway drop") && mounted.has_text("Retry"),
            "Diff segment must display error banner with inline Retry on transient git.compare failure"
        );

        act(
            &mut core,
            &mut mounted,
            Box::new(|ui, _| ui.bump_reconnect_epoch()),
        )?;
        let mut retried_diff = false;
        {
            let mut st = driver.lock();
            let q = &mut st.requests;
            while let Some((method, _, _, tx)) = q.pop_front() {
                if method == "git.compare" {
                    let _ = tx.send(Ok(diff_response.clone()));
                    retried_diff = true;
                } else {
                    let _ = tx.send(Ok(json!({ "ok": true })));
                }
            }
        }
        ensure!(
            retried_diff,
            "bumping ui.reconnect_epoch must automatically re-dispatch git.compare without manual Retry"
        );
        mounted.pump(&mut core, &clock);
        ensure!(
            !mounted.contains_text("transient diff gateway drop"),
            "Diff error banner must clear after reconnect_epoch recovery"
        );
        ensure!(
            mounted.contains_text("src/mobile_layout_diff.rs"),
            "Diff viewer must render recovered file diff after reconnect_epoch bump"
        );
    }

    record_coverage_hit("mobile_ui.web_safe_area_and_reconnect_recovery_verified");
    Ok(())
}
