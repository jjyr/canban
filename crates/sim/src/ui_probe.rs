//! Shared headless `nsh_core::Core` DOM-tree probe, generic `SimPropHandle<T>` driver wrapper,
//! and common fixture helpers for UI DST scenarios.

use anyhow::{Context, Result, bail, ensure};
use canban_types::{HostConnectionState, HostSummary};
use nsh_core::{
    ApproxTextEngine, Command, Core, EllipsizeMode, EventKind, EventMask, EventPayload,
    InputConfig, MountItem, NodeId, PointerEvents, ViewKind,
    element::{JsEvent, JsHost, JsIn, JsOwned, JsValue, Local, PropError, TsTypes},
    geometry::{Bounds, Points, size},
    prelude::px,
    tailwind::state,
    time::Clock,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, UNIX_EPOCH},
};

/// Generic `Arc<Mutex<T>>` prop wrapper for Rust-only headless `nsh_core` probe drivers.
///
/// Implements `Clone`, pointer-equality `PartialEq`, `Local`, and `JsValue` once so UI DST
/// scenarios do not duplicate driver boilerplate.
pub struct SimPropHandle<T>(pub Arc<Mutex<T>>);

impl<T> SimPropHandle<T> {
    pub fn new(value: T) -> Self {
        Self(Arc::new(Mutex::new(value)))
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.0.lock().unwrap()
    }
}

impl<T> Clone for SimPropHandle<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T: Default> Default for SimPropHandle<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> PartialEq for SimPropHandle<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<T: Default + Send + 'static> Local for SimPropHandle<T> {}

impl<T: Default + Send + 'static> JsValue for SimPropHandle<T> {
    fn ts_type(_: &mut TsTypes) -> String {
        "never".into()
    }

    fn from_js(_: JsIn<'_>) -> std::result::Result<Self, PropError> {
        Err(PropError("Rust-only simulation probe handle".into()))
    }

    fn to_js<'a>(&self, _: &'a dyn JsHost) -> std::result::Result<JsOwned<'a>, PropError> {
        Err(PropError("Rust-only simulation probe handle".into()))
    }
}

/// Cumulative or per-pump `nsh_core` mount operation counters for UI performance budgets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpCounts {
    pub creates: usize,
    pub deletes: usize,
    pub removes: usize,
    pub inserts: usize,
    pub set_attrs: usize,
    pub text_updates: usize,
    pub total_items: usize,
    pub frames: usize,
}

impl OpCounts {
    pub fn add_assign(&mut self, other: &OpCounts) {
        self.creates += other.creates;
        self.deletes += other.deletes;
        self.removes += other.removes;
        self.inserts += other.inserts;
        self.set_attrs += other.set_attrs;
        self.text_updates += other.text_updates;
        self.total_items += other.total_items;
        self.frames += other.frames;
    }

    pub fn structural(&self) -> usize {
        self.creates + self.deletes
    }
}

/// Per-pump structural and hover-tracking delta telemetry for hover stability checks.
#[derive(Default)]
pub struct MountChanges {
    pub created: Vec<NodeId>,
    pub detached: Vec<NodeId>,
    pub deleted: Vec<NodeId>,
    pub hover_tracking_lost: BTreeSet<NodeId>,
}

/// Unified per-node state captured from `nsh_core::MountItem` batches.
#[derive(Default)]
pub struct SimNode {
    pub kind: Option<ViewKind>,
    pub label: Option<String>,
    pub text: String,
    pub has_text: bool,
    pub max_lines: u32,
    pub ellipsize: Option<EllipsizeMode>,
    pub overflow_hidden: bool,
    pub hidden: bool,
    pub opacity_zero: bool,
    pub opacity: Option<f32>,
    pub pointer_events_none: bool,
    pub events: EventMask,
    pub states: u16,
    pub selected: bool,
    pub disabled: bool,
    pub input_config: Option<InputConfig>,
    pub input_value: Option<String>,
    pub parent: Option<NodeId>,
    pub frame: Option<Bounds<Points>>,
}

impl SimNode {
    pub fn hoverable(&self) -> bool {
        self.states & state::HOVERED != 0
    }

    pub fn interactive_excluding(&self, ignored_label: Option<&str>) -> bool {
        if let Some(ignored) = ignored_label
            && self.label.as_deref() == Some(ignored)
        {
            return false;
        }
        self.hoverable() || self.events.contains(EventKind::Press)
    }

    pub fn text_lines(&self) -> Option<(Option<usize>, EllipsizeMode)> {
        self.ellipsize.map(|ellipsize| {
            (
                (self.max_lines > 0).then_some(self.max_lines as usize),
                ellipsize,
            )
        })
    }
}

/// Configuration knobs for `SimMountedTree::pump_with`.
#[derive(Clone, Copy, Debug)]
pub struct PumpOptions {
    pub max_frames: usize,
    pub quiet_frames: usize,
    pub require_no_wants_frame: bool,
    pub require_no_paced_mounts: bool,
    pub advance_clock: bool,
    pub dispatch_events: bool,
    pub record_frame_texts: bool,
    pub bail_on_timeout: bool,
}

/// Telemetry returned by `SimMountedTree::pump_with`.
#[derive(Default)]
pub struct PumpReport {
    pub counts: OpCounts,
    pub changes: MountChanges,
}

/// Unified headless `nsh_core::Core` DOM-tree probe shared across UI DST scenarios.
#[derive(Default)]
pub struct SimMountedTree {
    pub keymap: Arc<nsh_core::keymap::Keymap>,
    pub nodes: BTreeMap<NodeId, SimNode>,
    pub order: Vec<NodeId>,
    pub has_tree_order: bool,
    pub text_links: BTreeMap<NodeId, Vec<(String, NodeId, EventMask)>>,
    pub focus_requests: usize,
    pub blur_requests: usize,
    pub last_focus_node: Option<NodeId>,
    pub refresh_animations: usize,
    pub file_requests: Vec<(u32, nsh_core::file_dialog::FileRequest)>,
    pub frame_texts: Vec<Vec<String>>,
    pub counts: OpCounts,
}

fn utf16_slice(text: &str, start: u32, end: u32) -> Option<String> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let s = start as usize;
    let e = end as usize;
    if s > e || e > units.len() {
        return None;
    }
    String::from_utf16(&units[s..e]).ok()
}

impl SimMountedTree {
    pub fn pump_with(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
        opts: PumpOptions,
    ) -> Result<PumpReport> {
        if opts.record_frame_texts {
            self.frame_texts.clear();
        }
        let mut report = PumpReport::default();
        let mut quiet = 0usize;
        let mut events = Vec::new();
        for _ in 0..opts.max_frames {
            if opts.advance_clock {
                clock.advance_to(clock.now() + Duration::from_millis(16));
            }
            core.run_frame(clock.now());
            if opts.dispatch_events {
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
            }
            core.run_component_tasks();
            let Some(batch) = core.commit() else {
                quiet += 1;
                let ready_quiet = quiet >= opts.quiet_frames;
                let ready_frame = !opts.require_no_wants_frame || !core.wants_frame();
                let ready_paced = !opts.require_no_paced_mounts || !core.has_paced_mounts();
                if ready_quiet && ready_frame && ready_paced {
                    self.counts.add_assign(&report.counts);
                    return Ok(report);
                }
                continue;
            };
            quiet = 0;
            report.counts.frames += 1;
            self.apply_items(batch.items, &mut report);
            if opts.record_frame_texts {
                let visible_texts = self
                    .order
                    .iter()
                    .copied()
                    .filter(|id| self.visible(*id))
                    .filter_map(|id| {
                        let node = self.nodes.get(&id)?;
                        node.has_text.then(|| node.text.clone())
                    })
                    .collect();
                self.frame_texts.push(visible_texts);
            }
        }
        self.counts.add_assign(&report.counts);
        if opts.bail_on_timeout {
            bail!(
                "headless mount did not settle within {} manual frames",
                opts.max_frames
            );
        }
        Ok(report)
    }

    fn apply_items(&mut self, items: Vec<MountItem>, report: &mut PumpReport) {
        let counts = &mut report.counts;
        let changes = &mut report.changes;
        for item in items {
            counts.total_items += 1;
            match item {
                MountItem::Keymap(keys) => self.keymap = keys,
                MountItem::TreeOrder(order) => {
                    self.has_tree_order = true;
                    self.order = order;
                }
                MountItem::Create { id, kind } => {
                    counts.creates += 1;
                    changes.created.push(id);
                    self.nodes.insert(
                        id,
                        SimNode {
                            kind: Some(kind),
                            ..SimNode::default()
                        },
                    );
                }
                MountItem::Insert { child, parent, .. } => {
                    counts.inserts += 1;
                    self.nodes.entry(child).or_default().parent = Some(parent);
                }
                MountItem::Remove { id } => {
                    counts.removes += 1;
                    changes.detached.push(id);
                    self.nodes.entry(id).or_default().parent = None;
                }
                MountItem::Delete { id } => {
                    counts.deletes += 1;
                    changes.deleted.push(id);
                    self.nodes.remove(&id);
                    self.text_links.remove(&id);
                }
                MountItem::Frame { id, frame } => {
                    counts.set_attrs += 1;
                    self.nodes.entry(id).or_default().frame = Some(frame);
                }
                MountItem::ViewStyle { id, style } => {
                    counts.set_attrs += 1;
                    let node = self.nodes.entry(id).or_default();
                    node.overflow_hidden = style.overflow_hidden;
                    node.hidden = style.hidden;
                    node.opacity_zero = style.opacity == 0.0;
                    node.opacity = Some(style.opacity);
                }
                MountItem::Text { id, text, .. } => {
                    counts.set_attrs += 1;
                    counts.text_updates += 1;
                    if text.links.is_empty() {
                        self.text_links.remove(&id);
                    } else {
                        let links: Vec<_> = text
                            .links
                            .iter()
                            .filter_map(|link| {
                                utf16_slice(&text.text, link.start, link.end)
                                    .map(|label| (label, link.node, link.events))
                            })
                            .collect();
                        if links.is_empty() {
                            self.text_links.remove(&id);
                        } else {
                            self.text_links.insert(id, links);
                        }
                    }
                    let node = self.nodes.entry(id).or_default();
                    node.text.clone_from(&text.text);
                    node.has_text = true;
                    node.max_lines = text.max_lines;
                    node.ellipsize = Some(text.ellipsize);
                }
                MountItem::Input { id, config } => {
                    counts.set_attrs += 1;
                    self.nodes.entry(id).or_default().input_config = Some(*config);
                }
                MountItem::InputValue { id, text, .. } => {
                    counts.set_attrs += 1;
                    self.nodes.entry(id).or_default().input_value = Some(text);
                }
                MountItem::Events { id, events } => {
                    counts.set_attrs += 1;
                    self.nodes.entry(id).or_default().events = events;
                }
                MountItem::TrackStates { id, states } => {
                    counts.set_attrs += 1;
                    let node = self.nodes.entry(id).or_default();
                    // NSH forgets reported state bits as soon as they stop being tracked.
                    if node.hoverable() && states & state::HOVERED == 0 {
                        changes.hover_tracking_lost.insert(id);
                    }
                    node.states = states;
                }
                MountItem::ProjectStates { id, states } => {
                    counts.set_attrs += 1;
                    self.nodes.entry(id).or_default().selected = states & state::SELECTED != 0;
                }
                MountItem::ViewProps { id, props } => {
                    counts.set_attrs += 1;
                    let node = self.nodes.entry(id).or_default();
                    node.pointer_events_none = props.pointer_events == PointerEvents::None;
                    node.disabled = props.accessibility.state.disabled;
                    if props.accessibility.state.selected {
                        node.selected = true;
                    }
                    node.label = props.accessibility.label.as_ref().map(ToString::to_string);
                }
                MountItem::AccessibilityLabel { id, label } => {
                    counts.set_attrs += 1;
                    self.nodes.entry(id).or_default().label =
                        label.as_ref().map(ToString::to_string);
                }
                MountItem::Command {
                    id,
                    command: Command::Focus,
                } => {
                    self.focus_requests += 1;
                    self.last_focus_node = Some(id);
                }
                MountItem::Command {
                    command: Command::Blur,
                    ..
                } => {
                    self.blur_requests += 1;
                }
                MountItem::Command {
                    command: Command::FileRequest { id, request },
                    ..
                } => {
                    self.file_requests.push((id, *request));
                }
                MountItem::Refreshing { refreshing, .. } => {
                    counts.set_attrs += 1;
                    if refreshing {
                        self.refresh_animations += 1;
                    }
                }
                MountItem::Image { .. }
                | MountItem::ScrollConfig { .. }
                | MountItem::ScrollContent { .. }
                | MountItem::Overflow { .. } => {
                    counts.set_attrs += 1;
                }
                _ => {}
            }
        }
    }

    /// Standard 16-frame settle pump (mobile / file editor / standalone git / swarm UI probes).
    pub fn pump(&mut self, core: &mut Core<ApproxTextEngine>, clock: &Clock) {
        let _ = self.pump_with(
            core,
            clock,
            PumpOptions {
                max_frames: 16,
                quiet_frames: 3,
                require_no_wants_frame: true,
                require_no_paced_mounts: false,
                advance_clock: true,
                dispatch_events: false,
                record_frame_texts: false,
                bail_on_timeout: false,
            },
        );
    }

    /// Short 8-frame settle pump (workbench probe).
    pub fn pump_short(&mut self, core: &mut Core<ApproxTextEngine>, clock: &Clock) {
        let _ = self.pump_with(
            core,
            clock,
            PumpOptions {
                max_frames: 8,
                quiet_frames: 1,
                require_no_wants_frame: false,
                require_no_paced_mounts: false,
                advance_clock: true,
                dispatch_events: false,
                record_frame_texts: false,
                bail_on_timeout: false,
            },
        );
    }

    /// 64-frame settle pump that waits for paced mounts (chat links probe).
    pub fn pump_paced(&mut self, core: &mut Core<ApproxTextEngine>, clock: &Clock) {
        let _ = self.pump_with(
            core,
            clock,
            PumpOptions {
                max_frames: 64,
                quiet_frames: 3,
                require_no_wants_frame: true,
                require_no_paced_mounts: true,
                advance_clock: true,
                dispatch_events: false,
                record_frame_texts: false,
                bail_on_timeout: false,
            },
        );
    }

    /// 32-frame strict settle pump returning `MountChanges` (hover stability probe).
    pub fn pump_changes(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
    ) -> Result<MountChanges> {
        Ok(self
            .pump_with(
                core,
                clock,
                PumpOptions {
                    max_frames: 32,
                    quiet_frames: 1,
                    require_no_wants_frame: true,
                    require_no_paced_mounts: false,
                    advance_clock: true,
                    dispatch_events: false,
                    record_frame_texts: false,
                    bail_on_timeout: true,
                },
            )?
            .changes)
    }

    /// Iterative layout-event dispatch pump returning aggregated `MountChanges`.
    pub fn pump_with_layout(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
    ) -> Result<MountChanges> {
        let mut total_changes = MountChanges::default();
        let mut events = Vec::new();
        for _ in 0..8 {
            let changes = self.pump_changes(core, clock)?;
            total_changes.created.extend(changes.created);
            total_changes.detached.extend(changes.detached);
            total_changes.deleted.extend(changes.deleted);
            total_changes
                .hover_tracking_lost
                .extend(changes.hover_tracking_lost);
            events.clear();
            core.take_events(&mut events);
            let mut dispatched = false;
            for ev in events.drain(..) {
                if let JsEvent::Event(id, kind, payload) = ev
                    && kind == EventKind::Layout
                {
                    dispatched |= core.component_event(id, kind, &payload);
                }
            }
            if !dispatched && !core.wants_frame() {
                return Ok(total_changes);
            }
        }
        Ok(total_changes)
    }

    /// 120-frame performance & anti-flash pump dispatching layout/scroll events.
    pub fn pump_perf(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
    ) -> Result<OpCounts> {
        Ok(self
            .pump_with(
                core,
                clock,
                PumpOptions {
                    max_frames: 120,
                    quiet_frames: 3,
                    require_no_wants_frame: false,
                    require_no_paced_mounts: false,
                    advance_clock: true,
                    dispatch_events: true,
                    record_frame_texts: true,
                    bail_on_timeout: true,
                },
            )?
            .counts)
    }

    /// 160-frame strict settle pump dispatching layout/scroll events (multihost UI probe).
    pub fn pump_settled(&mut self, core: &mut Core<ApproxTextEngine>, clock: &Clock) -> Result<()> {
        self.pump_with(
            core,
            clock,
            PumpOptions {
                max_frames: 160,
                quiet_frames: 3,
                require_no_wants_frame: false,
                require_no_paced_mounts: false,
                advance_clock: true,
                dispatch_events: true,
                record_frame_texts: false,
                bail_on_timeout: true,
            },
        )?;
        Ok(())
    }

    /// 160-frame strict settle pump without advancing `clock`.
    pub fn pump_settled_at_now(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
    ) -> Result<()> {
        self.pump_with(
            core,
            clock,
            PumpOptions {
                max_frames: 160,
                quiet_frames: 3,
                require_no_wants_frame: false,
                require_no_paced_mounts: false,
                advance_clock: false,
                dispatch_events: true,
                record_frame_texts: false,
                bail_on_timeout: true,
            },
        )?;
        Ok(())
    }

    /// 160-frame best-effort settle pump dispatching layout/scroll events (WebUI probe).
    pub fn pump_web(&mut self, core: &mut Core<ApproxTextEngine>, clock: &Clock) -> Result<()> {
        let _ = self.pump_web_changes(core, clock)?;
        Ok(())
    }

    /// 160-frame best-effort settle pump returning [`MountChanges`] for 0-rebuild assertions.
    pub fn pump_web_changes(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
    ) -> Result<MountChanges> {
        let report = self.pump_with(
            core,
            clock,
            PumpOptions {
                max_frames: 160,
                quiet_frames: 3,
                require_no_wants_frame: false,
                require_no_paced_mounts: false,
                advance_clock: true,
                dispatch_events: true,
                record_frame_texts: false,
                bail_on_timeout: false,
            },
        )?;
        Ok(report.changes)
    }

    pub fn visible(&self, mut id: NodeId) -> bool {
        loop {
            if let Some(node) = self.nodes.get(&id) {
                if node.opacity_zero || node.hidden {
                    return false;
                }
                let Some(parent) = node.parent else {
                    return true;
                };
                id = parent;
            } else {
                return true;
            }
        }
    }

    pub fn is_disabled(&self, id: NodeId) -> bool {
        self.ancestors(id)
            .any(|nid| self.nodes.get(&nid).is_some_and(|n| n.disabled))
    }

    pub fn ancestors(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(Some(id), |nid| self.nodes.get(nid).and_then(|n| n.parent))
    }

    pub fn live_nodes(&self) -> usize {
        self.nodes.values().filter(|n| n.kind.is_some()).count()
    }

    pub fn abs_rect(&self, id: NodeId) -> Option<(f32, f32, f32, f32)> {
        let frame = self.nodes.get(&id)?.frame?;
        let mut x = frame.origin.x.0;
        let mut y = frame.origin.y.0;
        let mut cur = self.nodes.get(&id)?.parent;
        while let Some(pid) = cur {
            let Some(pnode) = self.nodes.get(&pid) else {
                break;
            };
            if let Some(pframe) = pnode.frame {
                x += pframe.origin.x.0;
                y += pframe.origin.y.0;
            }
            cur = pnode.parent;
        }
        Some((x, y, frame.size.width.0, frame.size.height.0))
    }

    pub fn focus_changes(&self) -> (usize, usize) {
        (self.focus_requests, self.blur_requests)
    }

    pub fn set_input_value(&mut self, id: NodeId, text: impl Into<String>) {
        self.nodes.entry(id).or_default().input_value = Some(text.into());
    }

    pub fn input_value(&self, id: NodeId) -> Option<&str> {
        self.nodes.get(&id)?.input_value.as_deref()
    }

    pub fn input_config(&self, id: NodeId) -> Option<&InputConfig> {
        self.nodes.get(&id)?.input_config.as_ref()
    }

    pub fn label_of(&self, id: NodeId) -> Option<&str> {
        self.nodes.get(&id)?.label.as_deref()
    }

    pub fn text_of(&self, id: NodeId) -> Option<&str> {
        let node = self.nodes.get(&id)?;
        node.has_text.then_some(node.text.as_str())
    }

    pub fn parent_of(&self, id: NodeId) -> Option<NodeId> {
        self.nodes.get(&id)?.parent
    }

    pub fn text_nodes(&self) -> impl Iterator<Item = (NodeId, &str)> + '_ {
        self.nodes
            .iter()
            .filter_map(|(&id, n)| n.has_text.then_some((id, n.text.as_str())))
    }

    pub fn input_configs(&self) -> impl Iterator<Item = (NodeId, &InputConfig)> + '_ {
        self.nodes
            .iter()
            .filter_map(|(&id, n)| n.input_config.as_ref().map(|c| (id, c)))
    }

    // --- Visible + tree-order queries (PerfMounted / MountedTree / WebMountedTree semantics) ---

    pub fn visible_node(&self, label: &str) -> Option<NodeId> {
        self.order.iter().copied().find(|id| {
            self.visible(*id)
                && self
                    .nodes
                    .get(id)
                    .and_then(|n| n.label.as_deref())
                    .is_some_and(|found| found == label)
        })
    }

    pub fn visible_node_prefix(&self, prefix: &str) -> Option<NodeId> {
        self.order.iter().copied().find(|id| {
            self.visible(*id)
                && self
                    .nodes
                    .get(id)
                    .and_then(|n| n.label.as_deref())
                    .is_some_and(|found| found.starts_with(prefix))
        })
    }

    pub fn visible_text_node(&self, needle: &str) -> Option<NodeId> {
        self.order.iter().copied().find(|id| {
            self.visible(*id) && self.text_of(*id).is_some_and(|text| text.contains(needle))
        })
    }

    pub fn visible_text(&self, needle: &str) -> bool {
        self.visible_text_node(needle).is_some()
    }

    pub fn visible_text_node_in_x_range(&self, needle: &str, min_x: f32) -> Option<NodeId> {
        self.order.iter().copied().find(|id| {
            self.visible(*id)
                && self.text_of(*id).is_some_and(|text| text.contains(needle))
                && self.abs_rect(*id).is_some_and(|(x, _, _, _)| x >= min_x)
        })
    }

    pub fn all_visible_texts(&self) -> Vec<String> {
        self.order
            .iter()
            .copied()
            .filter(|id| self.visible(*id))
            .filter_map(|id| self.text_of(id).map(str::to_owned))
            .collect()
    }

    pub fn focusable_nodes(&self) -> Vec<NodeId> {
        self.order
            .iter()
            .copied()
            .filter(|id| {
                self.visible(*id)
                    && self
                        .nodes
                        .get(id)
                        .is_some_and(|n| n.events.contains(EventKind::Focus))
            })
            .collect()
    }

    pub fn input_by_placeholder(&self, needle: &str) -> Option<NodeId> {
        self.order.iter().copied().find(|id| {
            self.visible(*id)
                && self
                    .input_config(*id)
                    .is_some_and(|cfg| cfg.placeholder.contains(needle))
        })
    }

    /// Finds a visible pressable button matching either accessibility label or inner text `label`.
    pub fn find_button(&self, label: &str) -> Option<NodeId> {
        if let Some(id) = self.visible_node(label)
            && self
                .nodes
                .get(&id)
                .is_some_and(|n| n.events.contains(EventKind::Press))
        {
            return Some(id);
        }
        for &id in &self.order {
            if !self.visible(id) {
                continue;
            }
            if self.text_of(id).is_some_and(|t| t.trim() == label) {
                let mut cur = id;
                loop {
                    if self
                        .nodes
                        .get(&cur)
                        .is_some_and(|n| n.events.contains(EventKind::Press))
                    {
                        return Some(cur);
                    }
                    let Some(p) = self.parent_of(cur) else {
                        break;
                    };
                    cur = p;
                }
            }
        }
        None
    }

    pub fn no_flash(&self, needles: &[&str]) -> Result<()> {
        for frame in &self.frame_texts {
            for needle in needles {
                ensure!(
                    !frame.iter().any(|text| text == needle),
                    "flashed {needle:?}"
                );
            }
        }
        Ok(())
    }

    // --- Unfiltered live-node queries (mobile_ui / file_editor_ui / hover stability semantics) ---

    pub fn node_prefix(&self, prefix: &str) -> Option<NodeId> {
        self.visible_node_prefix(prefix)
    }

    pub fn text(&self, needle: &str) -> bool {
        self.visible_text(needle)
    }

    pub fn node(&self, label: &str) -> Option<NodeId> {
        if self.has_tree_order {
            self.visible_node(label)
        } else {
            self.nodes
                .iter()
                .find_map(|(&id, n)| (n.label.as_deref() == Some(label)).then_some(id))
        }
    }

    pub fn contains_text(&self, needle: &str) -> bool {
        self.nodes
            .values()
            .any(|n| n.has_text && n.text.contains(needle))
    }

    pub fn has_text(&self, expected: &str) -> bool {
        self.nodes
            .values()
            .any(|n| n.has_text && n.text == expected)
    }

    pub fn exact_text_node(&self, expected: &str) -> Option<NodeId> {
        self.nodes
            .iter()
            .find_map(|(&id, n)| (n.has_text && n.text == expected).then_some(id))
    }

    pub fn all_texts(&self) -> Vec<String> {
        self.nodes
            .values()
            .filter(|n| n.has_text)
            .map(|n| n.text.clone())
            .collect()
    }

    pub fn terminal_input(&self) -> Option<NodeId> {
        self.nodes.iter().find_map(|(&id, n)| {
            (n.label.as_deref() == Some("Terminal") && n.kind == Some(ViewKind::Input))
                .then_some(id)
        })
    }

    pub fn press(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
        label: &str,
    ) -> Result<()> {
        let node = self
            .node(label)
            .with_context(|| format!("missing {label}"))?;
        ensure!(
            core.component_event(node, EventKind::Press, &EventPayload::None),
            "no press handler for {label}"
        );
        self.pump(core, clock);
        Ok(())
    }

    pub fn press_label(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
        label: &str,
    ) -> Result<()> {
        self.press(core, clock, label)
    }

    pub fn press_short(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
        label: &str,
    ) -> Result<()> {
        let node = self
            .node(label)
            .with_context(|| format!("missing {label}"))?;
        ensure!(
            core.component_event(node, EventKind::Press, &EventPayload::None),
            "no press handler for {label}"
        );
        self.pump_short(core, clock);
        Ok(())
    }

    pub fn press_label_paced(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
        label: &str,
    ) -> Result<()> {
        let node = self
            .node(label)
            .with_context(|| format!("missing labeled node {label}"))?;
        ensure!(
            core.component_event(node, EventKind::Press, &EventPayload::None),
            "no press handler for {label}"
        );
        self.pump_paced(core, clock);
        Ok(())
    }

    pub fn press_text_exact(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
        expected: &str,
    ) -> Result<()> {
        let candidates: Vec<NodeId> = self
            .nodes
            .iter()
            .filter_map(|(&id, n)| (n.has_text && n.text == expected).then_some(id))
            .collect();
        ensure!(!candidates.is_empty(), "missing exact text '{expected}'");
        for start in candidates {
            let mut cur = Some(start);
            while let Some(node) = cur {
                if core.listens(node, EventKind::Press)
                    && core.component_event(node, EventKind::Press, &EventPayload::None)
                {
                    self.pump(core, clock);
                    return Ok(());
                }
                cur = self.parent_of(node);
            }
        }
        bail!("no press handler on or above exact text '{expected}'")
    }

    pub fn press_text_contains(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
        needle: &str,
    ) -> Result<()> {
        let candidates: Vec<NodeId> = self
            .nodes
            .iter()
            .filter_map(|(&id, n)| (n.has_text && n.text.contains(needle)).then_some(id))
            .collect();
        ensure!(!candidates.is_empty(), "missing text containing '{needle}'");
        for start in candidates {
            let mut cur = Some(start);
            while let Some(node) = cur {
                if core.listens(node, EventKind::Press)
                    && core.component_event(node, EventKind::Press, &EventPayload::None)
                {
                    self.pump(core, clock);
                    return Ok(());
                }
                cur = self.parent_of(node);
            }
        }
        bail!("no press handler on or above text '{needle}'")
    }

    pub fn find_pressable_text(&self, text: &str) -> Option<NodeId> {
        for links in self.text_links.values() {
            for (label, node, events) in links {
                if label == text && events.contains(EventKind::Press) {
                    return Some(*node);
                }
            }
        }
        for (&id, n) in &self.nodes {
            if !n.has_text || n.text != text {
                continue;
            }
            let mut cur = Some(id);
            while let Some(nid) = cur {
                if self
                    .nodes
                    .get(&nid)
                    .is_some_and(|node| node.events.contains(EventKind::Press))
                {
                    return Some(nid);
                }
                cur = self.parent_of(nid);
            }
        }
        None
    }

    pub fn press_link_text(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
        link_text: &str,
    ) -> Result<()> {
        let node = self
            .find_pressable_text(link_text)
            .with_context(|| format!("missing pressable link text `{link_text}`"))?;
        ensure!(
            core.component_event(node, EventKind::Press, &EventPayload::None),
            "failed to dispatch Press to link `{link_text}`"
        );
        self.pump_paced(core, clock);
        Ok(())
    }

    /// Maps every interactive node in tree order to its display name (for hover stability checks).
    pub fn controls(&self, ignored_label: Option<&str>) -> BTreeMap<NodeId, String> {
        let mut names = BTreeMap::new();
        for &id in &self.order {
            if let Some(node) = self.nodes.get(&id)
                && node.interactive_excluding(ignored_label)
                && let Some(label) = &node.label
            {
                names.insert(id, label.clone());
            }
        }
        for &id in &self.order {
            let Some(node) = self.nodes.get(&id) else {
                continue;
            };
            let text = node.text.trim();
            if !text.chars().any(char::is_alphabetic) {
                continue;
            }
            let mut ancestor = Some(id);
            while let Some(cur) = ancestor {
                let Some(anode) = self.nodes.get(&cur) else {
                    break;
                };
                if anode.interactive_excluding(ignored_label) {
                    names.entry(cur).or_insert_with(|| text.to_owned());
                    break;
                }
                ancestor = anode.parent;
            }
        }
        for &id in &self.order {
            if self
                .nodes
                .get(&id)
                .is_some_and(|n| n.interactive_excluding(ignored_label))
            {
                names
                    .entry(id)
                    .or_insert_with(|| "Unlabelled control".into());
            }
        }
        names
    }
}

/// Shared helper to construct a `Core<ApproxTextEngine>` + deterministic `Clock` for UI probes.
pub fn new_headless_core(width: f32, height: f32, now_ms: u64) -> (Core<ApproxTextEngine>, Clock) {
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let mut core = Core::new(ApproxTextEngine, size(px(width), px(height)));
    core.set_components(nsh_base::registry());
    (core, clock)
}

/// Shared baseline `HostSummary` fixture builder; callers can override individual fields via struct
/// update syntax (`HostSummary { project_count: 2, ..sim_host_summary(...) }`).
pub fn sim_host_summary(
    id: &str,
    name: &str,
    is_local: bool,
    connection: HostConnectionState,
    now_ms: u64,
) -> HostSummary {
    let connected = matches!(connection, HostConnectionState::Connected { .. });
    HostSummary {
        id: id.into(),
        name: name.into(),
        is_local,
        transport_label: if is_local { "Local" } else { "TCP" }.into(),
        endpoint_label: if is_local {
            "This Mac".into()
        } else {
            format!("{id}:7680")
        },
        ssh_target: None,
        server_id: Some(format!("srv-{id}")),
        server_pubkey_fingerprint: None,
        connection,
        active_agents: 0,
        max_agents: 4,
        project_count: 1,
        reconnect_count: 0,
        last_synced_at: connected.then_some(now_ms),
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    }
}
