use crate::trace::record_coverage_hit;
use crate::world::{PRIMARY_CLIENT, SimWorld};
use anyhow::{Context, Result, ensure};
use canban_terminal::{AccessoryKey, MobileTerminalSink, mobile_bar::encode_accessory_key};
use canban_types::{
    AcpSessionState, ActionCard, ActionCardOption, AppEvent, Bot, ChatContentPart, ChatMessage,
    ChatMessageStatus, ChatSenderKind, ChatThread, ChatThreadSummary, ExternalChannelMeta,
    GLOBAL_PROJECT_ID, HostConnectionState, HostSummary, MAIN_BOT_ID, MAIN_THREAD_ID,
    PendingAction, PendingActionStatus, Project, ResourceRef, RichEmbed, Snapshot, SourceTrust,
    ThreadOwner, qualify_host_id,
};
use canban_ui::{
    chats::state::{AcpRuntimesState, ThreadMessagesState},
    mobile::{self, MobileRoute, MobileState, MobileTab},
    presenter::Ui,
};
use nsh_base::TerminalModes;
use nsh_core::{
    ApproxTextEngine, Command, Core, EllipsizeMode, EventKind, EventMask, EventPayload,
    InputConfig, MountItem, NodeId, SubmitBehavior, ViewKind,
    element::{Environment, Root},
    geometry::{Bounds, Points, point, size},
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

pub const MOBILE_COMPOSER_QUEUE_BAR_COVERAGE: &str =
    "mobile_ui.composer_queue_bar_non_overlap_verified";
const APPLY: &str = "Apply simulated snapshot";
const OPEN: &str = "Open standalone terminal";
const OPEN_CARD_SHELL: &str = "Open card shell";
const NAV_TAB_CHATS: &str = "Nav stress tab chats";
const NAV_TAB_BOARD: &str = "Nav stress tab board";
const NAV_TAB_SETTINGS: &str = "Nav stress tab settings";
const NAV_PUSH_CHAT: &str = "Nav stress push chat";
const NAV_PUSH_CARD: &str = "Nav stress push card";
const NAV_PUSH_TERM: &str = "Nav stress push terminal";
const NAV_POP: &str = "Nav stress pop";
const LONG_UNBROKEN_ACTION_TITLE: &str = "ApproveVeryLongUnbrokenActionCardTitleWithoutSpacesToVerifyMobileWrappingAndNoOverflow1234567890";
const LONG_UNBROKEN_ACTION_BODY: &str = "https://example.invalid/very/long/unbroken/path/segment/without/spaces/that/must/wrap/cleanly/on/mobile/viewport/width_412px_without_overflow_0123456789abcdef";
const BACKGROUND_NON_STREAMING_MSG: &str =
    "Background non-streaming bot reply delivered after mount";

#[derive(Clone, PartialEq, Props)]
struct MobileProbeProps {
    #[prop(default)]
    frames: Prop<Value>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    terminal_id: Prop<String>,
    #[prop(default)]
    card_id: Prop<String>,
    #[prop(default)]
    open_conversation: Prop<bool>,
}

#[component]
fn MobileProbe(props: MobileProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    let state = MobileState::new();
    let frames: Vec<Snapshot> =
        serde_json::from_value(props.frames.get_untracked()).expect("simulated snapshots");
    let terminal_id = props.terminal_id.get_untracked();
    let index = stored(0_usize);
    let apply = move |index: usize| {
        let snapshot = frames[index].clone();
        let hosts = snapshot.host_summaries.values().cloned().collect();
        batch(move || {
            ui.runtime_clock.set(now_ms);
            ui.refreshing.set(index > 0);
            ui.apply_hosts(hosts);
            ui.snapshot.set(snapshot);
        });
    };
    apply(0);
    let card_id = props.card_id.get_untracked();
    let card_id_for_shell = card_id.clone();
    if props.open_conversation.get_untracked() && !card_id.is_empty() {
        state.push_card(card_id, mobile::CardSegment::Conversation);
    }

    view()
        .size_full()
        .child(view().absolute().label(APPLY).on_press(move |_: &()| {
            let next = index.get() + 1;
            index.replace(next);
            apply(next);
        }))
        .child(view().absolute().label(OPEN).on_press(move |_: &()| {
            state.push_terminal(terminal_id.clone());
        }))
        .child(
            view()
                .absolute()
                .label(OPEN_CARD_SHELL)
                .on_press(move |_: &()| {
                    state.push_card(card_id_for_shell.clone(), mobile::CardSegment::Shell);
                }),
        )
        .child(mobile::screen(ui, state))
}

#[derive(Clone, PartialEq, Props)]
struct MobileChatProbeProps {
    #[prop(default)]
    frames: Prop<Value>,
    #[prop(default)]
    message_frames: Prop<Value>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    thread_id: Prop<String>,
}

#[component]
fn MobileChatProbe(props: MobileChatProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    let state = MobileState::new();
    let frames: Vec<Snapshot> =
        serde_json::from_value(props.frames.get_untracked()).expect("simulated chat snapshots");
    let message_frames: Vec<Vec<ChatMessage>> =
        serde_json::from_value(props.message_frames.get_untracked())
            .expect("simulated chat message frames");
    let thread_id = props.thread_id.get_untracked();
    let index = stored(0_usize);
    let apply = move |idx: usize| {
        let snapshot = frames[idx].clone();
        let hosts = snapshot.host_summaries.values().cloned().collect();
        let msgs = message_frames[idx].clone();
        let tid = thread_id.clone();
        let highwater = msgs.iter().map(|m| m.sequence).max().unwrap_or(0);
        batch(move || {
            ui.runtime_clock.set(now_ms);
            ui.apply_hosts(hosts);
            ui.snapshot.set(snapshot);
            ui.chats.threads.update(|map| {
                map.insert(
                    tid,
                    ThreadMessagesState {
                        messages: msgs,
                        loading: false,
                        initialized: true,
                        highwater_sequence: highwater,
                        error: String::new(),
                    },
                );
            });
        });
    };
    let mut runtimes = AcpRuntimesState::fallback_preview();
    runtimes.loaded = true;
    ui.chats.acp_runtimes.set(runtimes);
    apply(0);
    state.push_chat(props.thread_id.get_untracked());

    view()
        .size_full()
        .child(view().absolute().label(APPLY).on_press(move |_: &()| {
            let next = index.get() + 1;
            index.replace(next);
            apply(next);
        }))
        .child(mobile::screen(ui, state))
}

#[derive(Default)]
pub(super) struct Mounted {
    pub(super) keymap: std::sync::Arc<nsh_core::keymap::Keymap>,
    labels: HashMap<NodeId, String>,
    texts: HashMap<NodeId, String>,
    kinds: HashMap<NodeId, ViewKind>,
    parent: HashMap<NodeId, NodeId>,
    frames: HashMap<NodeId, Bounds<Points>>,
    overflow_hidden: HashMap<NodeId, bool>,
    text_lines: HashMap<NodeId, (Option<usize>, EllipsizeMode)>,
    pub(super) input_configs: HashMap<NodeId, InputConfig>,
    events: HashMap<NodeId, EventMask>,
    input_values: HashMap<NodeId, String>,
    focus_requests: usize,
    blur_requests: usize,
    last_focus_node: Option<NodeId>,
    refresh_animations: usize,
    pub(super) file_requests: Vec<(u32, nsh_core::file_dialog::FileRequest)>,
}

impl Mounted {
    pub(super) fn pump(&mut self, core: &mut Core<ApproxTextEngine>, clock: &Clock) {
        let mut quiet = 0;
        for _ in 0..16 {
            clock.advance_to(clock.now() + Duration::from_millis(16));
            core.run_frame(clock.now());
            core.run_component_tasks();
            let Some(batch) = core.commit() else {
                quiet += 1;
                if quiet >= 3 && !core.wants_frame() {
                    return;
                }
                continue;
            };
            quiet = 0;
            for item in batch.items {
                match item {
                    MountItem::Keymap(keys) => self.keymap = keys,
                    MountItem::Create { id, kind } => {
                        self.kinds.insert(id, kind);
                    }
                    MountItem::Insert { child, parent, .. } => {
                        self.parent.insert(child, parent);
                    }
                    MountItem::Remove { id } => {
                        self.parent.remove(&id);
                    }
                    MountItem::Delete { id } => {
                        self.labels.remove(&id);
                        self.texts.remove(&id);
                        self.kinds.remove(&id);
                        self.parent.remove(&id);
                        self.frames.remove(&id);
                        self.overflow_hidden.remove(&id);
                        self.text_lines.remove(&id);
                        self.input_configs.remove(&id);
                        self.events.remove(&id);
                        self.input_values.remove(&id);
                    }
                    MountItem::Frame { id, frame } => {
                        self.frames.insert(id, frame);
                    }
                    MountItem::ViewStyle { id, style } => {
                        self.overflow_hidden.insert(id, style.overflow_hidden);
                    }
                    MountItem::Text { id, text, .. } => {
                        self.texts.insert(id, text.text.clone());
                        self.text_lines.insert(
                            id,
                            (
                                (text.max_lines > 0).then_some(text.max_lines as usize),
                                text.ellipsize,
                            ),
                        );
                    }
                    MountItem::Input { id, config } => {
                        self.input_configs.insert(id, *config);
                    }
                    MountItem::InputValue { id, text, .. } => {
                        self.input_values.insert(id, text);
                    }
                    MountItem::Events { id, events } => {
                        self.events.insert(id, events);
                    }
                    MountItem::ViewProps { id, props } => {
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
                    MountItem::Refreshing {
                        refreshing: true, ..
                    } => self.refresh_animations += 1,
                    MountItem::Command {
                        command: Command::FileRequest { id, request },
                        ..
                    } => self.file_requests.push((id, *request)),
                    _ => {}
                }
            }
        }
    }

    pub(super) fn node(&self, label: &str) -> Option<NodeId> {
        self.labels
            .iter()
            .find_map(|(id, found)| (found == label).then_some(*id))
    }

    fn contains_text(&self, needle: &str) -> bool {
        self.texts.values().any(|t| t.contains(needle))
    }

    fn has_text(&self, expected: &str) -> bool {
        self.texts.values().any(|t| t == expected)
    }

    fn text_node(&self, expected: &str) -> Option<NodeId> {
        self.texts
            .iter()
            .find_map(|(&id, text)| (text == expected).then_some(id))
    }

    fn abs_rect(&self, id: NodeId) -> Option<(f32, f32, f32, f32)> {
        let frame = *self.frames.get(&id)?;
        let mut x = frame.origin.x.0;
        let mut y = frame.origin.y.0;
        let mut cur = self.parent.get(&id).copied();
        while let Some(pid) = cur {
            if let Some(pframe) = self.frames.get(&pid) {
                x += pframe.origin.x.0;
                y += pframe.origin.y.0;
            }
            cur = self.parent.get(&pid).copied();
        }
        Some((x, y, frame.size.width.0, frame.size.height.0))
    }

    pub(super) fn focus_changes(&self) -> (usize, usize) {
        (self.focus_requests, self.blur_requests)
    }

    fn terminal_input(&self) -> Option<NodeId> {
        self.labels.iter().find_map(|(id, label)| {
            (label == "Terminal" && self.kinds.get(id) == Some(&ViewKind::Input)).then_some(*id)
        })
    }

    pub(super) fn press(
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

    pub(super) fn all_texts(&self) -> Vec<String> {
        self.texts.values().cloned().collect()
    }

    pub(super) fn press_label(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
        label: &str,
    ) -> Result<()> {
        self.press(core, clock, label)
    }

    pub(super) fn press_text_exact(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
        expected: &str,
    ) -> Result<()> {
        let candidates: Vec<NodeId> = self
            .texts
            .iter()
            .filter_map(|(&id, txt)| (txt == expected).then_some(id))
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
                cur = self.parent.get(&node).copied();
            }
        }
        anyhow::bail!("no press handler on or above exact text '{expected}'")
    }

    pub(super) fn press_text_contains(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
        needle: &str,
    ) -> Result<()> {
        let candidates: Vec<NodeId> = self
            .texts
            .iter()
            .filter_map(|(&id, txt)| txt.contains(needle).then_some(id))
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
                cur = self.parent.get(&node).copied();
            }
        }
        anyhow::bail!("no press handler on or above text '{needle}'")
    }
}

pub(super) fn verify(world: &mut SimWorld, card_id: &str, project_id: &str) -> Result<()> {
    let cwd = world.project_dir("mob-a")?;
    let terminal = world.client_call(
        "terminal.create",
        json!({ "card_id": card_id, "name": "Mobile shell", "cwd": cwd }),
        Some(project_id),
    )?;
    let terminal_id = terminal["id"]
        .as_str()
        .context("mobile Terminal ID")?
        .to_owned();
    world.wait_until(10_000, |world| {
        Ok(world
            .client_merged_snapshot()?
            .terminals
            .iter()
            .any(|entry| {
                entry.id == terminal_id
                    && entry.runtime.as_ref().is_some_and(|r| r.terminal.is_some())
            }))
    })?;
    let initial = world.client_merged_snapshot()?;
    let card = initial
        .cards
        .iter()
        .find(|card| card.id == card_id)
        .context("mobile Card snapshot")?;
    world.client_call(
        "card.update",
        json!({ "card_id": card_id, "revision": card.revision, "title": "Updated mobile Card" }),
        Some(card_id),
    )?;
    world.client_call(
        "terminal.rename",
        json!({ "terminal_id": terminal_id, "name": "Renamed mobile shell" }),
        Some(&terminal_id),
    )?;
    world.wait_until(10_000, |world| {
        let snapshot = world.client_merged_snapshot()?;
        Ok(snapshot
            .cards
            .iter()
            .any(|card| card.id == card_id && card.title == "Updated mobile Card")
            && snapshot.terminals.iter().any(|entry| {
                entry.id == terminal_id && entry.name.as_deref() == Some("Renamed mobile shell")
            }))
    })?;
    let updated = world.client_merged_snapshot()?;
    world.partition(PRIMARY_CLIENT, "remote-a");
    world.client_reconnect(Some("remote-a"))?;
    world.wait_until(45_000, |world| {
        Ok(world.client_merged_snapshot()?.is_host_offline("remote-a"))
    })?;
    let offline = world.client_merged_snapshot()?;
    world.repair(PRIMARY_CLIENT, "remote-a");
    world.client_clear_retry_backoff("remote-a")?;
    world.wait_until(25_000, |world| {
        Ok(!world.client_merged_snapshot()?.is_host_offline("remote-a"))
    })?;
    let reconnected = world.client_merged_snapshot()?;

    let now_ms = world.now_ms();
    let frames = vec![initial, updated, offline, reconnected];
    verify_card(now_ms, &terminal_id, card_id, &frames)?;
    verify_comment(now_ms, card_id, &frames, &[Some(1), None, Some(2), None])?;
    world.hit("client_pages.comment_draft_survives_sync");
    verify_standalone(now_ms, &terminal_id, &frames)?;
    verify_mobile_chat_refresh_and_embeds(now_ms, card_id, project_id, &frames[0])?;
    verify_mobile_composer_queue_bar(now_ms, &frames[0])?;
    let stress_thread_id = frames[0]
        .chat_threads
        .iter()
        .find(|t| canban_types::unqualified_entity_id(&t.id) == MAIN_THREAD_ID)
        .map(|t| t.id.clone())
        .unwrap_or_else(|| MAIN_THREAD_ID.to_owned());
    verify_rapid_navigation_dom_bound(
        now_ms,
        &terminal_id,
        card_id,
        &stress_thread_id,
        &frames[0],
    )?;
    world.hit("mobile_ui.rapid_nav_dom_bounded");
    let template_project = frames[0]
        .projects
        .first()
        .context("simulated snapshot must contain at least one project")?;
    verify_chats_badge_and_machine_hierarchy(now_ms, template_project)?;
    verify_mobile_chats_hierarchy_layout(now_ms, template_project)?;
    verify_mobile_new_conversation_flow(now_ms, &frames[0])?;
    verify_mobile_settings_layout_and_push_status(now_ms, &frames[0])?;
    world.hit("client_pages.mobile_chat_embed_and_refresh_checked");
    verify_mobile_keyboard_sink()?;
    let mut output = super::terminal_reading::TerminalReading::new();
    output.output(true, 5)?;
    output.output(false, 3)?;
    world.hit("client_pages.mobile_terminal_ui_checked");
    world.hit("client_pages.mobile_terminal_keyboard_enter");
    Ok(())
}

fn mount(
    now_ms: u64,
    terminal_id: &str,
    frames: &[Snapshot],
    card_id: &str,
    open_conversation: bool,
) -> (Core<ApproxTextEngine>, Mounted, Clock) {
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(412.), px(915.)));
    core.set_components(nsh_base::registry());
    let frames = json!(frames);
    let terminal_id = terminal_id.to_owned();
    let card_id = card_id.to_owned();
    core.mount_root(&Root::new::<MobileProbe>(move || MobileProbeProps {
        frames: frames.clone().into(),
        now_ms: now_ms.into(),
        terminal_id: terminal_id.clone().into(),
        card_id: card_id.clone().into(),
        open_conversation: open_conversation.into(),
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock);
    (core, mounted, clock)
}

fn verify_card(now_ms: u64, terminal_id: &str, card_id: &str, frames: &[Snapshot]) -> Result<()> {
    let (mut core, mut mounted, clock) = mount(now_ms, terminal_id, frames, card_id, false);
    let _clock = clock.enter();
    mounted.press(&mut core, &clock, OPEN_CARD_SHELL)?;
    let terminal = mounted
        .terminal_input()
        .context("mounted Card Terminal input")?;
    for _ in 1..frames.len() {
        mounted.press(&mut core, &clock, APPLY)?;
        ensure!(
            mounted.terminal_input() == Some(terminal),
            "Card Terminal remounted across snapshot/connection change"
        );
    }
    mounted.press(&mut core, &clock, "Show Conversation")?;
    ensure!(
        mounted.terminal_input().is_none(),
        "Card did not change segment"
    );
    mounted.press(&mut core, &clock, "Show Shell")?;
    // Advance the headless Carousel scroll offset to slide 2 (Shell) so off-screen
    // accessory controls beyond 2x viewport width materialize, matching native paging.
    for (&id, &kind) in &mounted.kinds {
        if kind == ViewKind::Scroll {
            core.set_scroll_offset(id, point(px(824.), px(0.)), 0);
        }
    }
    mounted.pump(&mut core, &clock);
    let returned = mounted
        .terminal_input()
        .context("Card did not return to Shell")?;
    ensure!(
        mounted.focus_requests == 0,
        "Card Terminal requested keyboard focus"
    );
    ensure!(
        mounted.refresh_animations == 0,
        "background snapshot started a pull animation"
    );
    verify_mounted_terminal_sink(&mut core, &mut mounted, &clock, returned)?;
    Ok(())
}

/// Replay delivered snapshots against one conversation while a reply is being composed.
pub(super) fn verify_comment(
    now_ms: u64,
    card_id: &str,
    frames: &[Snapshot],
    typing: &[Option<u32>],
) -> Result<()> {
    ensure!(
        frames.len() == typing.len() && !frames.is_empty(),
        "missing conversation frames"
    );
    let (mut core, mut mounted, clock) = mount(now_ms, "", frames, card_id, true);
    let _clock = clock.enter();
    let send_id = mounted
        .node("Send")
        .context("missing Mobile Card Send button")?;
    let send_rect = mounted
        .abs_rect(send_id)
        .context("missing Mobile Card Send rect")?;
    ensure!(
        (send_rect.2 - 44.0).abs() < 0.5 && (send_rect.3 - 44.0).abs() < 0.5,
        "Mobile Card Send button must be 44x44 touch target, got {send_rect:?}"
    );
    ensure!(
        send_rect.0 >= -0.5 && send_rect.0 + send_rect.2 <= 412.0 + 0.5,
        "Mobile Card Send button escaped 412px mobile viewport: {send_rect:?}"
    );
    let input = mounted
        .input_configs
        .iter()
        .find_map(|(&id, cfg)| {
            (cfg.placeholder == "Message #Task, #file, or /command…").then_some(id)
        })
        .context("missing Card conversation composer input")?;
    if let Some(input_rect) = mounted.abs_rect(input) {
        ensure!(
            input_rect.0 + input_rect.2 <= send_rect.0 + 0.5,
            "Mobile Card composer input overlapped Send button: input={input_rect:?} send={send_rect:?}"
        );
    }
    let focus = mounted.focus_changes();
    let mut draft = String::new();
    for (index, piece) in typing.iter().enumerate() {
        if let Some(piece) = piece {
            draft.push_str(&format!(" reply {piece}"));
            // Native text precedes the ChangeText event. A later controlled value
            // overrides it just as it would on the host.
            mounted.input_values.insert(input, draft.clone());
            ensure!(
                core.component_event(
                    input,
                    EventKind::ChangeText,
                    &EventPayload::Text {
                        text: draft.clone(),
                        count: index as u32 + 1
                    }
                ),
                "reply input rejected typing"
            );
            mounted.pump(&mut core, &clock);
        }
        if index + 1 < frames.len() {
            mounted.press(&mut core, &clock, APPLY)?;
        }
        ensure!(
            mounted.input_configs.contains_key(&input)
                && mounted.input_values.get(&input) == Some(&draft),
            "snapshot reset the Card comment input or draft"
        );
        ensure!(
            mounted.focus_changes() == focus,
            "snapshot changed comment focus"
        );
    }
    Ok(())
}

fn verify_standalone(now_ms: u64, terminal_id: &str, frames: &[Snapshot]) -> Result<()> {
    let (mut core, mut mounted, clock) = mount(now_ms, terminal_id, frames, "", false);
    let _clock = clock.enter();
    mounted.press(&mut core, &clock, OPEN)?;
    let terminal = mounted
        .terminal_input()
        .context("mounted standalone Terminal input")?;
    for _ in 1..frames.len() {
        mounted.press(&mut core, &clock, APPLY)?;
        ensure!(
            mounted.terminal_input() == Some(terminal),
            "standalone Terminal remounted"
        );
    }
    ensure!(
        mounted.focus_requests == 0,
        "mobile Terminal requested keyboard focus"
    );
    verify_mounted_terminal_sink(&mut core, &mut mounted, &clock, terminal)?;
    Ok(())
}

fn verify_mounted_terminal_sink(
    core: &mut Core<ApproxTextEngine>,
    mounted: &mut Mounted,
    clock: &Clock,
    terminal: NodeId,
) -> Result<()> {
    let cfg = mounted
        .input_configs
        .get(&terminal)
        .context("mobile Terminal input config")?;
    ensure!(
        cfg.multiline && cfg.submit() == SubmitBehavior::Submit,
        "mobile Terminal input must use multiline + SubmitBehavior::Submit for Android/iOS soft Enter, got multiline={} submit={:?}",
        cfg.multiline,
        cfg.submit()
    );
    let mask = mounted
        .events
        .get(&terminal)
        .copied()
        .context("mobile Terminal event mask")?;
    ensure!(
        mask.contains(EventKind::SubmitEditing)
            && mask.contains(EventKind::KeyPress)
            && mask.contains(EventKind::ChangeText)
            && mask.contains(EventKind::CompositionChange),
        "mobile Terminal input missing soft-keyboard event listeners"
    );

    // Tapping the keyboard button focuses the mobile Terminal sink, and submitting Enter keeps focus without blurring.
    mounted.press(core, clock, "Show Keyboard")?;
    ensure!(
        mounted.focus_requests == 1 && mounted.last_focus_node == Some(terminal),
        "Show Keyboard must focus mobile Terminal sink"
    );
    ensure!(
        core.component_event(
            terminal,
            EventKind::SubmitEditing,
            &EventPayload::Text {
                text: "ls".into(),
                count: 1,
            },
        ),
        "mobile Terminal sink must accept SubmitEditing (Android/iOS soft Enter)"
    );
    mounted.pump(core, clock);
    ensure!(
        mounted.blur_requests == 0,
        "mobile Terminal Enter must not blur/dismiss soft keyboard"
    );
    mounted.press(core, clock, "Shift modifier")?;
    mounted.press(core, clock, "Left Arrow")?;
    mounted.press(core, clock, "Enter")?;

    // When the soft keyboard opens, the pinned left button toggles to "Hide Keyboard" and blurs on tap;
    // once collapsed again, "Show Keyboard" returns and reliably re-focuses the terminal sink.
    let viewport = size(px(412.), px(915.));
    core.set_environment(Environment {
        window: viewport,
        keyboard_height: px(300.0),
        ..Default::default()
    });
    mounted.pump(core, clock);
    mounted.press(core, clock, "Hide Keyboard")?;
    ensure!(
        mounted.blur_requests == 1,
        "Hide Keyboard must blur the mobile Terminal sink"
    );
    core.set_environment(Environment {
        window: viewport,
        ..Default::default()
    });
    mounted.pump(core, clock);
    mounted.press(core, clock, "Show Keyboard")?;
    ensure!(
        mounted.focus_requests == 2 && mounted.last_focus_node == Some(terminal),
        "Show Keyboard must re-focus mobile Terminal sink after keyboard collapses"
    );
    Ok(())
}

fn verify_mobile_chat_refresh_and_embeds(
    now_ms: u64,
    card_id: &str,
    project_id: &str,
    base_snapshot: &Snapshot,
) -> Result<()> {
    // 1. Verify `should_refresh_chat_on_events` predicate directly.
    ensure!(
        mobile::chats::should_refresh_chat_on_events(&[AppEvent::Changed {
            topic: "chat",
            card_id: None,
        }]),
        "should_refresh_chat_on_events must return true for topic='chat'"
    );
    ensure!(
        mobile::chats::should_refresh_chat_on_events(&[AppEvent::Changed {
            topic: "resync",
            card_id: None,
        }]),
        "should_refresh_chat_on_events must return true for topic='resync'"
    );
    ensure!(
        !mobile::chats::should_refresh_chat_on_events(&[AppEvent::Changed {
            topic: "terminals",
            card_id: None,
        }]),
        "should_refresh_chat_on_events must return false for unrelated topic='terminals'"
    );
    ensure!(
        !mobile::chats::should_refresh_chat_on_events(&[]),
        "should_refresh_chat_on_events must return false for empty event batch"
    );
    ensure!(
        mobile::chats::should_refresh_chat_on_events(&[
            AppEvent::Changed {
                topic: "terminals",
                card_id: None,
            },
            AppEvent::Changed {
                topic: "chat",
                card_id: None,
            },
        ]),
        "should_refresh_chat_on_events must return true when any event in batch is topic='chat'"
    );

    // 2. Mount Mobile Chat thread with:
    //    - a long-unbroken-text `ActionCard`,
    //    - a live `RichEmbed(kind: "card")` whose backing Card transitions stage across frames,
    //    - a non-streaming background message arriving after mount.
    let thread_id = base_snapshot
        .chat_threads
        .iter()
        .find(|t| canban_types::unqualified_entity_id(&t.id) == MAIN_THREAD_ID)
        .map(|t| t.id.clone())
        .unwrap_or_else(|| MAIN_THREAD_ID.to_owned());

    let mut frame_0 = base_snapshot.clone();
    if let Some(card) = frame_0.cards.iter_mut().find(|c| c.id == card_id) {
        card.stage = "develop".to_owned();
    }
    if let Some(t) = frame_0.chat_threads.iter_mut().find(|t| t.id == thread_id) {
        t.last_sequence = 1;
    }

    let mut frame_1 = frame_0.clone();
    if let Some(card) = frame_1.cards.iter_mut().find(|c| c.id == card_id) {
        card.stage = "review".to_owned();
    }
    if let Some(t) = frame_1.chat_threads.iter_mut().find(|t| t.id == thread_id) {
        t.last_sequence = 2;
    }

    let mut frame_2 = frame_1.clone();
    if let Some(card) = frame_2.cards.iter_mut().find(|c| c.id == card_id) {
        card.stage = "done".to_owned();
    }

    let initial_msg = ChatMessage {
        id: "mob-chat-msg-1".to_owned(),
        thread_id: thread_id.clone(),
        sequence: 1,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.to_owned(),
        profile_id: None,
        external_sender: None,
        parts: vec![
            ChatContentPart::ActionCard(ActionCard {
                action_id: "mob-action-long-1".to_owned(),
                kind: "permission".to_owned(),
                title: LONG_UNBROKEN_ACTION_TITLE.to_owned(),
                body: LONG_UNBROKEN_ACTION_BODY.to_owned(),
                status: "open".to_owned(),
                options: vec![
                    ActionCardOption {
                        id: "allow_once".to_owned(),
                        label: "Allow".to_owned(),
                        style: Some("primary".to_owned()),
                    },
                    ActionCardOption {
                        id: "reject_once".to_owned(),
                        label: "Reject".to_owned(),
                        style: Some("danger".to_owned()),
                    },
                ],
                resource_ref: None,
                payload: Value::Null,
            }),
            ChatContentPart::RichEmbed(RichEmbed {
                kind: "card".to_owned(),
                title: "Dispatched Mobile Card".to_owned(),
                subtitle: Some("Fallback".to_owned()),
                status: Some("develop".to_owned()),
                resource_ref: Some(ResourceRef::new(
                    "card",
                    card_id.to_owned(),
                    Some(project_id.to_owned()),
                )),
                fields: Vec::new(),
                payload: json!({
                    "card_id": card_id,
                    "title": "Dispatched Mobile Card",
                    "stage": "develop",
                }),
            }),
        ],
        status: ChatMessageStatus::Completed,
        created_at: now_ms,
        updated_at: now_ms,
    };

    let bg_msg = ChatMessage {
        id: "mob-chat-msg-2".to_owned(),
        thread_id: thread_id.clone(),
        sequence: 2,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.to_owned(),
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Text {
            text: BACKGROUND_NON_STREAMING_MSG.to_owned(),
        }],
        status: ChatMessageStatus::Completed,
        created_at: now_ms + 1_000,
        updated_at: now_ms + 1_000,
    };

    let frames = vec![frame_0, frame_1, frame_2];
    let message_frames = vec![
        vec![initial_msg.clone()],
        vec![initial_msg.clone(), bg_msg.clone()],
        vec![initial_msg, bg_msg],
    ];

    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(412.), px(915.)));
    core.set_components(nsh_base::registry());
    let frames_val = json!(frames);
    let msg_frames_val = json!(message_frames);
    let tid_prop = thread_id.clone();
    core.mount_root(&Root::new::<MobileChatProbe>(move || {
        MobileChatProbeProps {
            frames: frames_val.clone().into(),
            message_frames: msg_frames_val.clone().into(),
            now_ms: now_ms.into(),
            thread_id: tid_prop.clone().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock);

    ensure!(
        mounted.contains_text(LONG_UNBROKEN_ACTION_TITLE)
            && mounted.contains_text(LONG_UNBROKEN_ACTION_BODY),
        "mobile chat thread failed to render long-unbroken-text ActionCard"
    );
    ensure!(
        mounted.contains_text("Develop"),
        "mobile chat live RichEmbed(kind='card') did not render initial 'Develop' stage"
    );
    ensure!(
        !mounted.contains_text(BACKGROUND_NON_STREAMING_MSG),
        "background message should not appear before frame 1 arrives"
    );

    // Frame 1: Card transitions to `review` and non-streaming background Bot message arrives.
    mounted.press(&mut core, &clock, APPLY)?;
    ensure!(
        mounted.contains_text("Review"),
        "mobile chat live RichEmbed(kind='card') did not update to 'Review' stage on snapshot transition"
    );
    ensure!(
        mounted.contains_text(BACKGROUND_NON_STREAMING_MSG),
        "mobile chat did not render non-streaming background message arriving after mount"
    );

    // Frame 2: Card transitions to `done`.
    mounted.press(&mut core, &clock, APPLY)?;
    ensure!(
        mounted.contains_text("Done"),
        "mobile chat live RichEmbed(kind='card') did not update to 'Done' stage on snapshot transition"
    );

    // 3. Issue 4 regression: top-right `...` ("Chat actions") and sub-bar `Bot Settings` gear
    //    must be non-overlapping 44x44 touch targets inside the 412px viewport, and tapping `...`
    //    must open the mobile Actions sheet (not a Web no-op MenuButton).
    let actions_btn = mounted
        .node("Chat actions")
        .context("missing top-right 'Chat actions' (...) button on mobile chat page")?;
    let settings_btn = mounted
        .node("Bot Settings")
        .context("missing sub-bar 'Bot Settings' gear button on mobile chat page")?;
    let actions_rect = mounted
        .abs_rect(actions_btn)
        .context("missing rect for 'Chat actions'")?;
    let settings_rect = mounted
        .abs_rect(settings_btn)
        .context("missing rect for 'Bot Settings'")?;
    ensure!(
        (actions_rect.2 - 44.0).abs() < 0.5
            && (actions_rect.3 - 44.0).abs() < 0.5
            && actions_rect.0 >= -0.5
            && actions_rect.0 + actions_rect.2 <= 412.0 + 0.5,
        "'Chat actions' (...) must be 44x44 inside 412px viewport, got {actions_rect:?}"
    );
    ensure!(
        (settings_rect.2 - 44.0).abs() < 0.5
            && (settings_rect.3 - 44.0).abs() < 0.5
            && settings_rect.0 >= -0.5
            && settings_rect.0 + settings_rect.2 <= 412.0 + 0.5,
        "'Bot Settings' must be 44x44 inside 412px viewport, got {settings_rect:?}"
    );
    ensure!(
        settings_rect.1 >= actions_rect.1 + actions_rect.3 - 0.5,
        "'Chat actions' (...) and 'Bot Settings' must not overlap vertically: actions={actions_rect:?} settings={settings_rect:?}"
    );
    mounted.press(&mut core, &clock, "Chat actions")?;
    ensure!(
        mounted.contains_text("Switch Engine / Model") && mounted.contains_text("Board"),
        "tapping 'Chat actions' (...) must open the mobile Actions sheet"
    );

    Ok(())
}

fn verify_mobile_composer_queue_bar(now_ms: u64, base_snapshot: &Snapshot) -> Result<()> {
    const LONG_MOBILE_QUEUED: &str = "这是一条移动端超长中英文混合排队消息用于验证QueueBar尾部单行截断不遮挡闪电按钮_UnbrokenMobileEnglishSuffix0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let ascii_suffix_len = LONG_MOBILE_QUEUED
        .rsplit('_')
        .next()
        .map(str::len)
        .unwrap_or(0);
    ensure!(
        ascii_suffix_len >= 100,
        "LONG_MOBILE_QUEUED unbroken ASCII suffix must be >= 100 chars, got {ascii_suffix_len}"
    );
    let normalized_preview =
        canban_ui::components::composer::normalize_queue_preview(LONG_MOBILE_QUEUED);

    let thread_id = base_snapshot
        .chat_threads
        .iter()
        .find(|t| canban_types::unqualified_entity_id(&t.id) == MAIN_THREAD_ID)
        .map(|t| t.id.clone())
        .unwrap_or_else(|| MAIN_THREAD_ID.to_owned());

    let mut snap = base_snapshot.clone();
    if let Some(t) = snap.chat_threads.iter_mut().find(|t| t.id == thread_id) {
        t.active_acp_state = Some(AcpSessionState::Running);
        t.last_sequence = t.last_sequence.max(1);
    } else {
        snap.chat_threads.push(ChatThreadSummary {
            id: thread_id.clone(),
            owner: ThreadOwner::Bot {
                bot_id: MAIN_BOT_ID.to_owned(),
            },
            scope_id: None,
            bot_id: Some(MAIN_BOT_ID.to_owned()),
            title: "Chief".to_owned(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms,
            last_sequence: 1,
            last_read_sequence: 0,
            unread_count: 1,
            has_unread_error: false,
            last_error: None,
            last_preview: Some("Streaming reply".to_owned()),
            active_acp_state: Some(AcpSessionState::Running),
            active_orchestration: None,
            archived: false,
            external_channel: None,
            created_at: now_ms,
        });
    }

    let streaming_msg = ChatMessage {
        id: "mob-stream-msg-1".to_owned(),
        thread_id: thread_id.clone(),
        sequence: 1,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.to_owned(),
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Text {
            text: "Streaming mobile bot response".to_owned(),
        }],
        status: ChatMessageStatus::Streaming,
        created_at: now_ms,
        updated_at: now_ms,
    };

    for viewport_w in [375.0_f32, 320.0_f32] {
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
        let _clock = clock.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(viewport_w), px(812.)));
        core.set_components(nsh_base::registry());
        let frames_val = json!([snap.clone()]);
        let msg_frames_val = json!([[streaming_msg.clone()]]);
        let tid_prop = thread_id.clone();
        core.mount_root(&Root::new::<MobileChatProbe>(move || {
            MobileChatProbeProps {
                frames: frames_val.clone().into(),
                message_frames: msg_frames_val.clone().into(),
                now_ms: now_ms.into(),
                thread_id: tid_prop.clone().into(),
            }
        }));
        let mut mounted = Mounted::default();
        mounted.pump(&mut core, &clock);

        let input_id = mounted
            .input_configs
            .iter()
            .find_map(|(&id, cfg)| {
                (cfg.placeholder == "Message #Task, #file, or /command…").then_some(id)
            })
            .with_context(|| format!("[mobile width={viewport_w}] missing chat composer input"))?;
        mounted
            .input_values
            .insert(input_id, LONG_MOBILE_QUEUED.to_owned());
        ensure!(
            core.component_event(
                input_id,
                EventKind::ChangeText,
                &EventPayload::Text {
                    text: LONG_MOBILE_QUEUED.to_owned(),
                    count: 1,
                },
            ),
            "[mobile width={viewport_w}] chat composer input rejected ChangeText"
        );
        mounted.pump(&mut core, &clock);

        for forbidden in ["Queue", "Steer"] {
            ensure!(
                !mounted.has_text(forbidden),
                "[mobile width={viewport_w}] residual text button {forbidden:?} rendered before queueing"
            );
        }

        let assert_mobile_btn = |mounted: &Mounted,
                                 label: &str,
                                 side: f32|
         -> Result<(f32, f32, f32, f32)> {
            let id = mounted
                .node(label)
                .with_context(|| format!("[mobile width={viewport_w}] missing button {label:?}"))?;
            let rect = mounted.abs_rect(id).with_context(|| {
                format!("[mobile width={viewport_w}] missing rect for {label:?}")
            })?;
            ensure!(
                (rect.2 - side).abs() < 0.5 && (rect.3 - side).abs() < 0.5,
                "[mobile width={viewport_w}] button {label:?} must be {side}x{side}, got {rect:?}"
            );
            ensure!(
                rect.0 >= -0.5 && rect.0 + rect.2 <= viewport_w + 0.5,
                "[mobile width={viewport_w}] button {label:?} escaped viewport [0, {viewport_w}]: {rect:?}"
            );
            Ok(rect)
        };

        let queue_rect = assert_mobile_btn(&mounted, "Queue", 44.0)?;
        let stop_rect = assert_mobile_btn(
            &mounted,
            canban_ui::components::composer::STOP_TOOLTIP,
            44.0,
        )?;
        ensure!(
            queue_rect.0 + queue_rect.2 <= stop_rect.0 + 0.5,
            "[mobile width={viewport_w}] Queue and Stop buttons overlapped: queue={queue_rect:?} stop={stop_rect:?}"
        );

        mounted.press(&mut core, &clock, "Queue")?;

        for forbidden in ["Queue", "Steer"] {
            ensure!(
                !mounted.has_text(forbidden),
                "[mobile width={viewport_w}] residual text button {forbidden:?} rendered after queueing"
            );
        }

        let pill_text_id = mounted
            .text_node("Queued (1)")
            .with_context(|| format!("[mobile width={viewport_w}] missing Queued (1) pill text"))?;
        let preview_id = mounted.text_node(&normalized_preview).with_context(|| {
            format!("[mobile width={viewport_w}] missing mobile Queue Bar preview")
        })?;

        ensure!(
            mounted.text_lines.get(&preview_id) == Some(&(Some(1), EllipsizeMode::Tail)),
            "[mobile width={viewport_w}] mobile Queue Bar preview must have max_lines=Some(1) and ellipsize=Tail, got {:?}",
            mounted.text_lines.get(&preview_id)
        );
        let left_container_id = *mounted.parent.get(&preview_id).with_context(|| {
            format!("[mobile width={viewport_w}] preview missing left container parent")
        })?;
        ensure!(
            mounted.overflow_hidden.get(&left_container_id) == Some(&true),
            "[mobile width={viewport_w}] mobile Queue Bar left container must have overflow_hidden=true"
        );
        let outer_bar_id = *mounted.parent.get(&left_container_id).with_context(|| {
            format!("[mobile width={viewport_w}] left container missing outer Queue Bar parent")
        })?;
        ensure!(
            mounted.overflow_hidden.get(&outer_bar_id) == Some(&true),
            "[mobile width={viewport_w}] mobile outer Queue Bar must have overflow_hidden=true"
        );

        let pill_rect = mounted
            .abs_rect(pill_text_id)
            .with_context(|| format!("[mobile width={viewport_w}] missing Queued (1) pill rect"))?;
        let preview_rect = mounted
            .abs_rect(preview_id)
            .with_context(|| format!("[mobile width={viewport_w}] missing preview rect"))?;
        let steer_rect = assert_mobile_btn(&mounted, "Steer now", 36.0)?;
        let remove_rect = assert_mobile_btn(
            &mounted,
            canban_ui::components::composer::REMOVE_QUEUE_A11Y,
            36.0,
        )?;
        assert_mobile_btn(
            &mounted,
            canban_ui::components::composer::STOP_TOOLTIP,
            44.0,
        )?;

        ensure!(
            preview_rect.2 > 0.0 && preview_rect.3 > 0.0 && preview_rect.3 <= 24.0,
            "[mobile width={viewport_w}] mobile Queue Bar preview must be single-line (0 < h <= 24.0) with positive width: {preview_rect:?}"
        );
        ensure!(
            pill_rect.0 + pill_rect.2 <= preview_rect.0 + 0.5,
            "[mobile width={viewport_w}] mobile Queue Bar pill overlapped preview: pill={pill_rect:?} preview={preview_rect:?}"
        );
        ensure!(
            preview_rect.0 + preview_rect.2 <= steer_rect.0 + 0.5,
            "[mobile width={viewport_w}] mobile Queue Bar preview overlapped Steer now button: preview={preview_rect:?} steer={steer_rect:?}"
        );
        ensure!(
            steer_rect.0 + steer_rect.2 <= remove_rect.0 + 0.5
                && remove_rect.0 + remove_rect.2 <= viewport_w + 0.5,
            "[mobile width={viewport_w}] mobile Queue Bar action buttons overlapped or overflowed: steer={steer_rect:?} remove={remove_rect:?}"
        );
    }

    record_coverage_hit(MOBILE_COMPOSER_QUEUE_BAR_COVERAGE);
    Ok(())
}

fn verify_chats_badge_and_machine_hierarchy(now_ms: u64, template_project: &Project) -> Result<()> {
    let make_thread = |id: &str,
                       owner: ThreadOwner,
                       scope_id: Option<&str>,
                       bot_id: Option<&str>,
                       archived: bool,
                       unread_count: u64| ChatThreadSummary {
        id: id.to_owned(),
        owner,
        scope_id: scope_id.map(str::to_owned),
        bot_id: bot_id.map(str::to_owned),
        title: id.to_owned(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms,
        last_sequence: unread_count,
        last_read_sequence: 0,
        unread_count,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        active_acp_state: None,
        active_orchestration: None,
        archived,
        external_channel: None,
        created_at: now_ms,
    };

    let make_action = |id: &str, thread_id: &str| PendingAction {
        id: id.to_owned(),
        host_id: "local".to_owned(),
        kind: "permission".to_owned(),
        status: PendingActionStatus::Open,
        thread_id: thread_id.to_owned(),
        message_id: None,
        bot_id: None,
        scope_id: None,
        resource_ref: None,
        acp_session_id: None,
        source_trust: SourceTrust::default(),
        title: format!("Action {id}"),
        payload: Value::Null,
        expires_at: None,
        created_at: now_ms,
        resolved_at: None,
        resolved_by: None,
        resolution_request_key: None,
        resolution: None,
        host_offline: false,
    };

    // 1. Phantom badge regression: archived conversation and card thread must contribute 0
    //    to both `visible_chats_unread_count` and `needs_you_count`, while active custom Bots
    //    present in `snap.bots` are first-class visible threads and DO contribute their counts.
    let mut custom_bot = Bot::default_main(now_ms, "agy");
    custom_bot.id = "legacy-custom".to_owned();
    custom_bot.slug = "legacy-custom".to_owned();
    custom_bot.name = "Legacy Custom".to_owned();
    custom_bot.builtin = false;

    let mut snap = Snapshot {
        bots: vec![Bot::default_main(now_ms, "agy"), custom_bot],
        chat_threads: vec![
            make_thread(
                "thread:bot:legacy-custom",
                ThreadOwner::Bot {
                    bot_id: "legacy-custom".to_owned(),
                },
                None,
                Some("legacy-custom"),
                false,
                5,
            ),
            make_thread(
                "thread:conv:archived-1",
                ThreadOwner::Resource(ResourceRef::new(
                    "conversation",
                    "archived-1".to_owned(),
                    Some(GLOBAL_PROJECT_ID.to_owned()),
                )),
                Some(GLOBAL_PROJECT_ID),
                None,
                true,
                3,
            ),
            make_thread(
                "thread:card:card-1",
                ThreadOwner::Resource(ResourceRef::new(
                    "card",
                    "card-1".to_owned(),
                    Some("proj-local".to_owned()),
                )),
                Some("proj-local"),
                None,
                false,
                4,
            ),
        ],
        pending_actions: vec![
            make_action("act-legacy-bot", "thread:bot:legacy-custom"),
            make_action("act-archived-conv", "thread:conv:archived-1"),
            make_action("act-card-thread", "thread:card:card-1"),
        ],
        ..Default::default()
    };

    ensure!(
        canban_ui::chats::visible_chats_unread_count(&snap) == 5,
        "custom-bot thread contributes 5 unread while archived and card threads contribute 0 (got {})",
        canban_ui::chats::visible_chats_unread_count(&snap)
    );
    ensure!(
        canban_ui::chats::needs_you_count(&snap) == 1,
        "open action on custom-bot thread contributes 1 while archived/card actions contribute 0 (got {})",
        canban_ui::chats::needs_you_count(&snap)
    );

    // Adding visible MAIN_THREAD_ID and active General conversation must be counted accurately.
    snap.chat_threads.push(make_thread(
        MAIN_THREAD_ID,
        ThreadOwner::Bot {
            bot_id: MAIN_BOT_ID.to_owned(),
        },
        None,
        Some(MAIN_BOT_ID),
        false,
        2,
    ));
    snap.chat_threads.push(make_thread(
        "thread:conv:general-1",
        ThreadOwner::Resource(ResourceRef::new(
            "conversation",
            "general-1".to_owned(),
            Some(GLOBAL_PROJECT_ID.to_owned()),
        )),
        Some(GLOBAL_PROJECT_ID),
        None,
        false,
        1,
    ));
    snap.pending_actions
        .push(make_action("act-main", MAIN_THREAD_ID));
    snap.pending_actions
        .push(make_action("act-general", "thread:conv:general-1"));

    ensure!(
        canban_ui::chats::visible_chats_unread_count(&snap) == 8,
        "visible_chats_unread_count must sum only visible threads (expected 8, got {})",
        canban_ui::chats::visible_chats_unread_count(&snap)
    );
    ensure!(
        canban_ui::chats::needs_you_count(&snap) == 3,
        "needs_you_count must count only visible open actions (expected 3, got {})",
        canban_ui::chats::needs_you_count(&snap)
    );

    // Ghost badge exclusions: all 4 unrendered/orphan sources must contribute 0.
    // (a) Orphan ThreadOwner::Bot thread whose bot is absent from snap.bots.
    snap.chat_threads.push(make_thread(
        "thread:bot:deleted-bot",
        ThreadOwner::Bot {
            bot_id: "deleted-bot".to_owned(),
        },
        None,
        Some("deleted-bot"),
        false,
        7,
    ));
    snap.pending_actions
        .push(make_action("act-orphan-bot", "thread:bot:deleted-bot"));

    // (b) Secondary remote `<peer>::thread:bot:main` when local main bot is rendered.
    let remote_main_tid = qualify_host_id("remote-a", MAIN_THREAD_ID);
    snap.entity_hosts
        .insert(remote_main_tid.clone(), "remote-a".to_owned());
    snap.chat_threads.push(make_thread(
        &remote_main_tid,
        ThreadOwner::Bot {
            bot_id: qualify_host_id("remote-a", MAIN_BOT_ID),
        },
        None,
        Some(&qualify_host_id("remote-a", MAIN_BOT_ID)),
        false,
        9,
    ));

    // (c) Orphan external_channel thread whose bound_bot_id is absent from snap.bots.
    let mut orphan_ext = make_thread(
        "thread:channel:tg-orphan",
        ThreadOwner::Resource(ResourceRef::new(
            "channel",
            "thread:channel:tg-orphan".to_owned(),
            None,
        )),
        None,
        Some("deleted-bot"),
        false,
        6,
    );
    orphan_ext.external_channel = Some(ExternalChannelMeta {
        platform: "telegram".to_owned(),
        account_handle: Some("@orphan".to_owned()),
        chat_title: Some("Orphan Group".to_owned()),
        trigger_mode: "mention".to_owned(),
        bound_bot_id: "deleted-bot".to_owned(),
    });
    snap.chat_threads.push(orphan_ext);
    snap.pending_actions
        .push(make_action("act-orphan-ext", "thread:channel:tg-orphan"));

    // (d) Open PendingActions whose thread_id is an archived/absent conversation or merge_batch
    //     omitted from snap.chat_threads.
    snap.pending_actions.push(make_action(
        "act-absent-conv",
        "thread:conv-archived-absent",
    ));
    snap.pending_actions.push(make_action(
        "act-absent-merge-batch",
        "thread:merge_batch:batch-42",
    ));

    ensure!(
        canban_ui::chats::visible_chats_unread_count(&snap) == 8,
        "orphan bot, secondary remote main, and orphan external_channel threads must contribute 0 unread (expected 8, got {})",
        canban_ui::chats::visible_chats_unread_count(&snap)
    );
    ensure!(
        canban_ui::chats::needs_you_count(&snap) == 3,
        "orphan bot, orphan external_channel, and absent conv/merge_batch actions must contribute 0 needs_you (expected 3, got {})",
        canban_ui::chats::needs_you_count(&snap)
    );

    // 2. 2-level Machine -> Projects hierarchy grouping: local first, then remote alphabetically.
    let make_host = |id: &str, name: &str, is_local: bool, conn: HostConnectionState| HostSummary {
        id: id.to_owned(),
        name: name.to_owned(),
        is_local,
        transport_label: if is_local { "local" } else { "relay" }.to_owned(),
        endpoint_label: String::new(),
        ssh_target: None,
        server_id: None,
        server_pubkey_fingerprint: None,
        connection: conn,
        active_agents: 0,
        max_agents: 2,
        project_count: 1,
        reconnect_count: 0,
        last_synced_at: Some(now_ms),
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    };
    let connected = || HostConnectionState::Connected {
        rtt_ms: 12,
        api_version: 1,
        version: String::new(),
        platform: String::new(),
    };
    let hosts = vec![
        make_host(
            "z-box",
            "Zeta Box",
            false,
            HostConnectionState::Offline {
                error: "unreachable".to_owned(),
                cached_at: Some(now_ms),
            },
        ),
        make_host("devpc", "devpc", false, connected()),
        make_host("local", "Mac Studio", true, connected()),
    ];
    for h in &hosts {
        snap.host_summaries.insert(h.id.clone(), h.clone());
    }

    let make_project = |id: &str, name: &str| -> Project {
        let mut proj = template_project.clone();
        proj.id = id.to_owned();
        proj.name = name.to_owned();
        proj.directory = format!("/tmp/{name}");
        proj.created_at = now_ms;
        proj
    };
    let z_proj_id = qualify_host_id("z-box", "proj-z");
    let devpc_proj_a = qualify_host_id("devpc", "proj-a");
    let devpc_proj_b = qualify_host_id("devpc", "proj-b");
    snap.projects = vec![
        make_project(&z_proj_id, "zeta-app"),
        make_project(&devpc_proj_a, "canban-remote"),
        make_project("proj-local", "canban-local"),
        make_project(&devpc_proj_b, "infra"),
    ];

    let grouped =
        canban_ui::chats::group_projects_by_machine(&snap, &hosts, |p, _| Some(p.name.clone()));
    ensure!(
        grouped.len() == 3,
        "expected 3 machine sections, got {}",
        grouped.len()
    );
    ensure!(
        grouped[0].host_id == "local"
            && grouped[0].machine_name == "Mac Studio"
            && !grouped[0].offline
            && grouped[0].projects == vec!["canban-local".to_owned()],
        "local machine must be first with its projects, got {:?}",
        grouped[0]
    );
    ensure!(
        grouped[1].host_id == "devpc"
            && grouped[1].machine_name == "devpc"
            && !grouped[1].offline
            && grouped[1].projects == vec!["canban-remote".to_owned(), "infra".to_owned()],
        "devpc must appear second alphabetically with its projects, got {:?}",
        grouped[1]
    );
    ensure!(
        grouped[2].host_id == "z-box"
            && grouped[2].machine_name == "Zeta Box"
            && grouped[2].offline
            && grouped[2].projects == vec!["zeta-app".to_owned()],
        "offline remote machine must appear last alphabetically, got {:?}",
        grouped[2]
    );

    // Search filtering: machines with zero matching projects must be omitted.
    let filtered = canban_ui::chats::group_projects_by_machine(&snap, &hosts, |p, machine| {
        (p.name.contains("canban") || machine == "devpc").then(|| p.name.clone())
    });
    ensure!(
        filtered.len() == 2 && filtered.iter().all(|m| m.host_id != "z-box"),
        "machines with zero matching projects must be hidden, got {:?}",
        filtered
    );

    // `group_chat_machines` includes an empty remote machine (0 projects) with its General section,
    // preserves local-first + case-insensitive alphabetical ordering, and hides empty search misses.
    let mut hosts_with_empty = hosts.clone();
    hosts_with_empty.push(HostSummary {
        id: "empty-box".to_owned(),
        name: "Alpha Empty".to_owned(),
        is_local: false,
        transport_label: "tailscale".to_owned(),
        endpoint_label: String::new(),
        ssh_target: None,
        server_id: None,
        server_pubkey_fingerprint: None,
        connection: HostConnectionState::Connected {
            rtt_ms: 15,
            api_version: 1,
            version: String::new(),
            platform: String::new(),
        },
        active_agents: 0,
        max_agents: 2,
        project_count: 0,
        reconnect_count: 0,
        last_synced_at: Some(now_ms),
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    });
    hosts_with_empty.push(HostSummary {
        id: "disabled-box".to_owned(),
        name: "Disabled Box".to_owned(),
        is_local: false,
        transport_label: "tailscale".to_owned(),
        endpoint_label: String::new(),
        ssh_target: None,
        server_id: None,
        server_pubkey_fingerprint: None,
        connection: HostConnectionState::Offline {
            error: "Disabled".to_owned(),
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
    });
    let chat_machines = canban_ui::chats::group_chat_machines(
        &snap,
        &hosts_with_empty,
        std::iter::empty(),
        |hid, _| Some(canban_ui::chats::general_scope_for_host(hid)),
        |p, _| Some(p.name.clone()),
    );
    let ordered_ids: Vec<&str> = chat_machines.iter().map(|m| m.host_id.as_str()).collect();
    ensure!(
        ordered_ids == vec!["local", "empty-box", "devpc", "z-box"],
        "group_chat_machines must include empty remote machine sorted alphabetically after local and omit disabled hosts, got {ordered_ids:?}"
    );
    ensure!(
        chat_machines[1].projects.is_empty()
            && chat_machines[1].general.as_deref()
                == Some(canban_ui::chats::general_scope_for_host("empty-box").as_str()),
        "empty remote machine must still have its General section with host-qualified scope, got {:?}",
        chat_machines[1]
    );
    let search_filtered = canban_ui::chats::group_chat_machines(
        &snap,
        &hosts_with_empty,
        std::iter::empty(),
        |hid, _| (hid == "empty-box").then(|| hid.to_owned()),
        |_, _| Option::<String>::None,
    );
    ensure!(
        search_filtered.len() == 1 && search_filtered[0].host_id == "empty-box",
        "group_chat_machines must omit machines with neither General nor Project matches, got {:?}",
        search_filtered
    );

    Ok(())
}

#[derive(Clone, PartialEq, Props)]
struct MobileChatsListProbeProps {
    #[prop(default)]
    snapshot: Prop<Value>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    search_query: Prop<String>,
}

const MOBILE_CHATS_SEARCH_DEVPC: &str = "Mobile chats search devpc";
const MOBILE_CHATS_SEARCH_CLEAR: &str = "Mobile chats search clear";

#[component]
fn MobileChatsListProbe(props: MobileChatsListProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    let state = MobileState::new();
    let snapshot: Snapshot =
        serde_json::from_value(props.snapshot.get_untracked()).expect("simulated snapshot");
    let mut hosts: Vec<HostSummary> = snapshot.host_summaries.values().cloned().collect();
    // Inject a disabled host into `ui.hosts` (not in `snapshot.host_summaries`) to prove mounted
    // Mobile Chats filters disabled hosts out instead of showing a dead machine/Retry/General row.
    hosts.push(HostSummary {
        id: "disabled-box".to_owned(),
        name: "Disabled Box".to_owned(),
        is_local: false,
        transport_label: "tailscale".to_owned(),
        endpoint_label: String::new(),
        ssh_target: None,
        server_id: None,
        server_pubkey_fingerprint: None,
        connection: HostConnectionState::Offline {
            error: "Disabled".to_owned(),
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
    });
    let mut runtimes = AcpRuntimesState::fallback_preview();
    runtimes.loaded = true;
    let initial_query = props.search_query.get_untracked();
    batch(move || {
        ui.runtime_clock.set(now_ms);
        ui.apply_hosts(hosts);
        ui.snapshot.set(snapshot);
        ui.chats.acp_runtimes.set(runtimes);
        ui.chats.bot_search.set(initial_query);
        state.select_tab(MobileTab::Chats);
    });

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .label(MOBILE_CHATS_SEARCH_DEVPC)
                .on_press(move |_: &()| ui.chats.bot_search.set("devpc".to_owned())),
        )
        .child(
            view()
                .absolute()
                .label(MOBILE_CHATS_SEARCH_CLEAR)
                .on_press(move |_: &()| ui.chats.bot_search.set(String::new())),
        )
        .child(mobile::screen(ui, state))
}

fn verify_mobile_chats_hierarchy_layout(now_ms: u64, template_project: &Project) -> Result<()> {
    let mut snap = Snapshot::default();
    let connected = HostConnectionState::Connected {
        rtt_ms: 12,
        api_version: 1,
        version: String::new(),
        platform: String::new(),
    };
    snap.host_summaries.insert(
        "local".to_owned(),
        HostSummary {
            id: "local".to_owned(),
            name: "This Mac".to_owned(),
            is_local: true,
            transport_label: "local".to_owned(),
            endpoint_label: String::new(),
            ssh_target: None,
            server_id: None,
            server_pubkey_fingerprint: None,
            connection: connected.clone(),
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
    snap.host_summaries.insert(
        "devpc".to_owned(),
        HostSummary {
            id: "devpc".to_owned(),
            name: "devpc".to_owned(),
            is_local: false,
            transport_label: "relay".to_owned(),
            endpoint_label: String::new(),
            ssh_target: None,
            server_id: None,
            server_pubkey_fingerprint: None,
            connection: connected,
            active_agents: 0,
            max_agents: 2,
            project_count: 2,
            reconnect_count: 0,
            last_synced_at: Some(now_ms),
            pending_mutations: 0,
            sync_conflicts: 0,
            next_retry_at: None,
        },
    );

    let make_project = |id: &str, name: &str| -> Project {
        let mut proj = template_project.clone();
        proj.id = id.to_owned();
        proj.name = name.to_owned();
        proj.directory = format!("/tmp/{name}");
        proj.created_at = now_ms;
        proj
    };
    let devpc_proj_a = qualify_host_id("devpc", "proj-a");
    let devpc_proj_b = qualify_host_id("devpc", "proj-b");
    snap.projects = vec![
        make_project(&devpc_proj_a, "canban-remote"),
        make_project(&devpc_proj_b, "infra"),
    ];

    let make_conv = |tid: &str, conv_id: &str, scope: &str, title: &str, preview: &str, ts: u64| {
        ChatThreadSummary {
            id: tid.to_owned(),
            owner: ThreadOwner::conversation(conv_id, scope),
            scope_id: Some(scope.to_owned()),
            bot_id: Some(MAIN_BOT_ID.to_owned()),
            title: title.to_owned(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: ts,
            last_sequence: 1,
            last_read_sequence: 1,
            unread_count: 0,
            has_unread_error: false,
            last_error: None,
            last_preview: Some(preview.to_owned()),
            active_acp_state: None,
            active_orchestration: None,
            archived: false,
            external_channel: None,
            created_at: ts,
        }
    };

    // Use an UNQUALIFIED remote General thread ID so host routing relies strictly on `entity_hosts`
    // (mirroring real `merge_remote_snapshot` for non-colliding remote threads).
    let devpc_general_tid = "thread:conv-general-devpc".to_owned();
    snap.entity_hosts
        .insert("thread:conv-general-local".to_owned(), "local".to_owned());
    snap.entity_hosts
        .insert(devpc_general_tid.clone(), "devpc".to_owned());
    snap.entity_hosts
        .insert("thread:conv-proj-1".to_owned(), "devpc".to_owned());
    snap.entity_hosts
        .insert("thread:conv-proj-2".to_owned(), "devpc".to_owned());

    snap.chat_threads = vec![
        make_conv(
            "thread:conv-general-local",
            "conv-general-local",
            GLOBAL_PROJECT_ID,
            "Local General Check",
            "Checking local general thread",
            now_ms,
        ),
        make_conv(
            &devpc_general_tid,
            "conv-general-devpc",
            GLOBAL_PROJECT_ID,
            "General Sync Check",
            "Checking remote general thread inset",
            now_ms,
        ),
        make_conv(
            "thread:conv-proj-1",
            "conv-proj-1",
            &devpc_proj_a,
            "Refactor Mobile Chats Hierarchy",
            "Indenting project child rows cleanly",
            now_ms,
        ),
        make_conv(
            "thread:conv-proj-2",
            "conv-proj-2",
            &devpc_proj_a,
            "Verify Divider Inset",
            "Second child under same project",
            now_ms.saturating_sub(60_000),
        ),
    ];

    let viewport_w = 390.0_f32;
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(viewport_w), px(844.)));
    core.set_components(nsh_base::registry());
    let snap_val = json!(snap);
    core.mount_root(&Root::new::<MobileChatsListProbe>(move || {
        MobileChatsListProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            search_query: String::new().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock);

    // 1. Zero horizontal overflow across all rendered text nodes on 390px viewport.
    for (&id, text_val) in &mounted.texts {
        if let Some((x, _y, w, h)) = mounted.abs_rect(id)
            && w > 0.0
            && h > 0.0
        {
            ensure!(
                x >= -0.5 && x + w <= viewport_w + 0.5,
                "Mobile Chats text '{text_val}' overflowed 390px viewport: rect=({x}, {_y}, {w}, {h})"
            );
        }
    }

    // No legacy top-level "GENERAL" section heading, and disabled remote hosts must be hidden.
    ensure!(
        mounted.text_node("GENERAL").is_none(),
        "Mobile Chats must not render legacy top-level 'GENERAL' section"
    );
    ensure!(
        mounted.text_node("DISABLED BOX").is_none()
            && mounted
                .node(&canban_ui::chats::general_create_button_label(
                    "Disabled Box"
                ))
                .is_none(),
        "Mobile Chats must omit disabled remote hosts from machine list"
    );

    // 2. Machine header (`DEVPC`) and Project header (`canban-remote`) leading rows align at x ≈ 16px.
    let devpc_text_id = mounted
        .text_node("DEVPC")
        .context("missing DEVPC machine header text")?;
    let devpc_leading_id = mounted
        .parent
        .get(&devpc_text_id)
        .copied()
        .context("missing DEVPC machine header leading container")?;
    let devpc_leading_rect = mounted
        .abs_rect(devpc_leading_id)
        .context("missing DEVPC machine header rect")?;

    let proj_text_id = mounted
        .text_node("canban-remote")
        .context("missing canban-remote project header text")?;
    let proj_leading_id = mounted
        .parent
        .get(&proj_text_id)
        .copied()
        .context("missing canban-remote project header leading container")?;
    let proj_leading_rect = mounted
        .abs_rect(proj_leading_id)
        .context("missing canban-remote project header rect")?;

    ensure!(
        (devpc_leading_rect.0 - 16.0).abs() <= 0.5,
        "Machine header 'DEVPC' must start at x ≈ 16px, got {devpc_leading_rect:?}"
    );
    ensure!(
        (proj_leading_rect.0 - 16.0).abs() <= 0.5,
        "Project header 'canban-remote' must start at x ≈ 16px, got {proj_leading_rect:?}"
    );
    ensure!(
        (proj_leading_rect.0 - devpc_leading_rect.0).abs() <= 0.5,
        "Project header ({proj_leading_rect:?}) must left-align with machine header ({devpc_leading_rect:?})"
    );

    // 3. Child Conversation rows under both General and Projects are indented to x ≈ 32px.
    let proj_conv1_id = mounted
        .text_node("Refactor Mobile Chats Hierarchy")
        .context("missing project child conversation 1 text")?;
    let proj_conv1_rect = mounted
        .abs_rect(proj_conv1_id)
        .context("missing project child conversation 1 rect")?;
    let proj_conv2_id = mounted
        .text_node("Verify Divider Inset")
        .context("missing project child conversation 2 text")?;
    let proj_conv2_rect = mounted
        .abs_rect(proj_conv2_id)
        .context("missing project child conversation 2 rect")?;

    ensure!(
        (proj_conv1_rect.0 - 32.0).abs() <= 0.5 && proj_conv1_rect.0 > proj_leading_rect.0 + 10.0,
        "Project child conversation 1 must be indented to x ≈ 32px (strictly right of project header x={}), got {proj_conv1_rect:?}",
        proj_leading_rect.0
    );
    ensure!(
        (proj_conv2_rect.0 - 32.0).abs() <= 0.5,
        "Project child conversation 2 must be indented to x ≈ 32px, got {proj_conv2_rect:?}"
    );

    // 4. Per-machine General child conversations share the same 32px left inset as Project conversations.
    let gen_conv_id = mounted
        .text_node("General Sync Check")
        .context("missing remote General conversation text")?;
    let gen_conv_rect = mounted
        .abs_rect(gen_conv_id)
        .context("missing remote General conversation rect")?;
    ensure!(
        (gen_conv_rect.0 - 32.0).abs() <= 0.5,
        "Per-machine General conversation must be indented to x ≈ 32px, got {gen_conv_rect:?}"
    );

    // 5. Strict vertical ordering with zero vertical overlap across machines, General, and projects.
    let ordered_labels = [
        "THIS MAC",
        "Local General Check",
        "DEVPC",
        "General Sync Check",
        "canban-remote",
        "Refactor Mobile Chats Hierarchy",
        "Verify Divider Inset",
        "infra",
    ];
    let mut rects = Vec::with_capacity(ordered_labels.len());
    for label in ordered_labels {
        let id = mounted
            .text_node(label)
            .with_context(|| format!("missing Mobile Chats label '{label}'"))?;
        let rect = mounted
            .abs_rect(id)
            .with_context(|| format!("missing Mobile Chats rect '{label}'"))?;
        rects.push((label, rect));
    }
    for pair in rects.windows(2) {
        let (a_lbl, a) = pair[0];
        let (b_lbl, b) = pair[1];
        ensure!(
            a.1 + a.3 <= b.1 + 0.5,
            "Mobile Chats '{a_lbl}' ({a:?}) vertically overlapped '{b_lbl}' ({b:?})"
        );
    }

    // 5b. Exact per-machine "General" sub-heading Y-ordering (zero orphan "General" above first machine).
    let mut general_heading_ys: Vec<f32> = mounted
        .texts
        .iter()
        .filter(|(_, text)| text.as_str() == "General")
        .filter_map(|(&id, _)| mounted.abs_rect(id).map(|r| r.1))
        .collect();
    general_heading_ys.sort_by(f32::total_cmp);
    ensure!(
        general_heading_ys.len() == 2,
        "Mobile Chats must render exactly 2 'General' sub-headings (THIS MAC + DEVPC), got {general_heading_ys:?}"
    );
    let y_this_mac = rects[0].1.1;
    let y_local_gen = rects[1].1.1;
    let y_devpc = rects[2].1.1;
    let y_devpc_gen = rects[3].1.1;
    ensure!(
        general_heading_ys.iter().all(|&y| y > y_this_mac)
            && y_this_mac < general_heading_ys[0]
            && general_heading_ys[0] < y_local_gen
            && y_local_gen < y_devpc
            && y_devpc < general_heading_ys[1]
            && general_heading_ys[1] < y_devpc_gen,
        "Mobile 'General' sub-headings ({general_heading_ys:?}) must sit strictly below their owning machine headings (this_mac={y_this_mac}, local_gen={y_local_gen}, devpc={y_devpc}, devpc_gen={y_devpc_gen})"
    );

    // Both machines expose distinct General '+' buttons.
    ensure!(
        mounted
            .node(&canban_ui::chats::general_create_button_label("This Mac"))
            .is_some()
            && mounted
                .node(&canban_ui::chats::general_create_button_label("devpc"))
                .is_some(),
        "Mobile Chats must render distinct per-machine General (+) buttons"
    );

    // 6. Project `+` action button stays within 390px viewport and does not overlap project title.
    let proj_add_id = mounted
        .node("New canban-remote conversation")
        .context("missing New canban-remote conversation button")?;
    let proj_add_rect = mounted
        .abs_rect(proj_add_id)
        .context("missing New canban-remote conversation rect")?;
    let proj_title_rect = mounted
        .abs_rect(proj_text_id)
        .context("missing canban-remote title rect")?;
    ensure!(
        proj_add_rect.0 >= proj_title_rect.0 + proj_title_rect.2 - 0.5
            && proj_add_rect.0 + proj_add_rect.2 <= viewport_w + 0.5,
        "Project '+' button ({proj_add_rect:?}) overlapped title ({proj_title_rect:?}) or escaped 390px viewport"
    );

    // 7. Mobile tab bar spans full width and sits flush at the bottom of the 844px viewport (0px gap).
    let tab_bar_id = mounted
        .node("Mobile tab bar")
        .context("missing Mobile tab bar node")?;
    let tab_bar_rect = mounted
        .abs_rect(tab_bar_id)
        .context("missing Mobile tab bar rect")?;
    ensure!(
        tab_bar_rect.2 >= viewport_w - 1.0 && tab_bar_rect.3 >= 49.5,
        "Mobile tab bar ({tab_bar_rect:?}) must span full width ({viewport_w}) and >= 50px height"
    );
    ensure!(
        ((tab_bar_rect.1 + tab_bar_rect.3) - 844.0).abs() <= 1.0,
        "Mobile tab bar ({tab_bar_rect:?}) must sit flush at viewport bottom (844.0), leaving 0px gap"
    );

    // 8. Search by machine name (`devpc`) matches remote General conversation and omits This Mac.
    mounted.press(&mut core, &clock, MOBILE_CHATS_SEARCH_DEVPC)?;
    ensure!(
        mounted.text_node("DEVPC").is_some()
            && mounted.text_node("General Sync Check").is_some()
            && mounted.text_node("THIS MAC").is_none()
            && mounted.text_node("Local General Check").is_none(),
        "searching by machine name 'devpc' must match devpc General conversations and omit non-matching machines"
    );
    mounted.press(&mut core, &clock, MOBILE_CHATS_SEARCH_CLEAR)?;

    // 9. Non-RPC / Gallery mode remote General creation stamps entity_hosts="devpc" and opens with "General · devpc".
    let devpc_gen_btn = canban_ui::chats::general_create_button_label("devpc");
    mounted.press(&mut core, &clock, &devpc_gen_btn)?;
    ensure!(
        mounted.text_node("General · devpc").is_some(),
        "non-RPC/Gallery remote General create must stamp entity_hosts='devpc' and show 'General · devpc'"
    );

    Ok(())
}

struct PendingRpcCall {
    method: String,
    params: Value,
    response: oneshot::Sender<Result<Value>>,
}

#[derive(Default)]
struct NewConvDriverInner {
    requests: VecDeque<PendingRpcCall>,
    tab: MobileTab,
    stack: Vec<MobileRoute>,
    tab_stacks: [Vec<MobileRoute>; 3],
    operation_error: String,
    creating_global: bool,
    creating_op_general: bool,
}

#[derive(Clone, Default)]
struct NewConvDriver {
    inner: Arc<Mutex<NewConvDriverInner>>,
}

impl PartialEq for NewConvDriver {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl nsh_core::element::Local for NewConvDriver {}

impl nsh_core::element::JsValue for NewConvDriver {
    fn ts_type(_: &mut nsh_core::element::TsTypes) -> String {
        "never".into()
    }
    fn from_js(
        _: nsh_core::element::JsIn<'_>,
    ) -> std::result::Result<Self, nsh_core::element::PropError> {
        Err(nsh_core::element::PropError(
            "Rust-only mobile_ui probe".into(),
        ))
    }
    fn to_js<'a>(
        &self,
        _: &'a dyn nsh_core::element::JsHost,
    ) -> std::result::Result<nsh_core::element::JsOwned<'a>, nsh_core::element::PropError> {
        Err(nsh_core::element::PropError(
            "Rust-only mobile_ui probe".into(),
        ))
    }
}

#[derive(Clone, PartialEq, Props)]
struct MobileNewConvProbeProps {
    #[prop(default)]
    snapshot: Prop<Value>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    driver: Prop<NewConvDriver>,
}

const NEW_CONV_SWITCH_BOARD: &str = "New conv probe switch board";
const NEW_CONV_POP: &str = "New conv probe pop";
const NEW_CONV_CREATE_UNQUALIFIED_GLOBAL: &str = "New conv probe unqualified global";
const NEW_CONV_CREATE_EMPTY_SCOPE: &str = "New conv probe empty scope";

#[component]
fn MobileNewConvProbe(props: MobileNewConvProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let driver = props.driver.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    let rpc_driver = driver.inner.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(42),
        move |method, params, _project| {
            let (tx, rx) = oneshot::channel();
            rpc_driver
                .lock()
                .unwrap()
                .requests
                .push_back(PendingRpcCall {
                    method: method.to_owned(),
                    params,
                    response: tx,
                });
            async move { rx.await? }
        },
    );
    let state = MobileState::new();
    let snapshot: Snapshot =
        serde_json::from_value(props.snapshot.get_untracked()).expect("simulated snapshot");
    let op_host_for_effect = canban_ui::chats::state::operating_host_id_from_snapshot(&snapshot);
    let hosts = snapshot.host_summaries.values().cloned().collect();
    batch(move || {
        ui.runtime_clock.set(now_ms);
        ui.apply_hosts(hosts);
        ui.snapshot.set(snapshot);
    });

    let observe_driver = driver.inner.clone();
    effect(move || {
        let tab = state.tab.get();
        let stack = state.stack.get();
        let tab_stacks = state.tab_stacks.get();
        let operation_error = ui.operation_error.get();
        let creating_global = canban_ui::chats::is_creating_conversation(ui, GLOBAL_PROJECT_ID);
        let creating_op_general = canban_ui::chats::is_creating_conversation(
            ui,
            &canban_ui::chats::general_scope_for_host(&op_host_for_effect),
        );
        let mut guard = observe_driver.lock().unwrap();
        guard.tab = tab;
        guard.stack = stack;
        guard.tab_stacks = tab_stacks;
        guard.operation_error = operation_error;
        guard.creating_global = creating_global;
        guard.creating_op_general = creating_op_general;
    });

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .label(NEW_CONV_SWITCH_BOARD)
                .on_press(move |_: &()| state.select_tab(MobileTab::Board)),
        )
        .child(
            view()
                .absolute()
                .label(NEW_CONV_POP)
                .on_press(move |_: &()| state.pop()),
        )
        .child(
            view()
                .absolute()
                .label(NEW_CONV_CREATE_UNQUALIFIED_GLOBAL)
                .on_press(move |_: &()| {
                    canban_ui::chats::create_conversation(ui, GLOBAL_PROJECT_ID.to_owned());
                }),
        )
        .child(
            view()
                .absolute()
                .label(NEW_CONV_CREATE_EMPTY_SCOPE)
                .on_press(move |_: &()| {
                    canban_ui::chats::create_conversation(ui, String::new());
                }),
        )
        .child(mobile::screen(ui, state))
}

fn verify_mobile_new_conversation_flow(now_ms: u64, base_snapshot: &Snapshot) -> Result<()> {
    let mut snap = base_snapshot.clone();
    snap.host_summaries.insert(
        "z-empty-remote".to_owned(),
        HostSummary {
            id: "z-empty-remote".to_owned(),
            name: "Remote Box".to_owned(),
            is_local: false,
            transport_label: "tailscale".to_owned(),
            endpoint_label: String::new(),
            ssh_target: None,
            server_id: None,
            server_pubkey_fingerprint: None,
            connection: HostConnectionState::Connected {
                rtt_ms: 25,
                api_version: 1,
                version: String::new(),
                platform: String::new(),
            },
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
    snap.host_summaries.insert(
        "z-offline-b".to_owned(),
        HostSummary {
            id: "z-offline-b".to_owned(),
            name: "Offline Box".to_owned(),
            is_local: false,
            transport_label: "tailscale".to_owned(),
            endpoint_label: String::new(),
            ssh_target: None,
            server_id: None,
            server_pubkey_fingerprint: None,
            connection: HostConnectionState::Offline {
                error: "connection refused".to_owned(),
                cached_at: Some(now_ms),
            },
            active_agents: 0,
            max_agents: 2,
            project_count: 0,
            reconnect_count: 1,
            last_synced_at: Some(now_ms),
            pending_mutations: 0,
            sync_conflicts: 0,
            next_retry_at: None,
        },
    );
    let op_host = canban_ui::chats::state::operating_host_id_from_snapshot(&snap);
    let op_machine_name = snap
        .host_summaries
        .get(&op_host)
        .map(|h| h.name.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if op_host == "local" {
                "Local".to_owned()
            } else {
                op_host.clone()
            }
        });
    let primary_gen_btn = canban_ui::chats::general_create_button_label(&op_machine_name);
    let remote_online_btn = canban_ui::chats::general_create_button_label("Remote Box");
    let remote_offline_btn = canban_ui::chats::general_create_button_label("Offline Box");

    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(412.), px(915.)));
    core.set_components(nsh_base::registry());
    let driver = NewConvDriver::default();
    let snap_val = json!(snap);
    let probe_driver = driver.clone();
    core.mount_root(&Root::new::<MobileNewConvProbe>(move || {
        MobileNewConvProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            driver: probe_driver.clone().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock);

    // 1. Remote-only mobile client must have op_host != "local" and zero phantom "LOCAL" machine.
    ensure!(
        op_host != "local",
        "verify_mobile_new_conversation_flow expects remote-only mobile snapshot (op_host={op_host:?})"
    );
    ensure!(
        mounted.text_node("LOCAL").is_none()
            && mounted
                .node(&canban_ui::chats::general_create_button_label("Local"))
                .is_none(),
        "remote-only mobile client must NEVER render a phantom LOCAL machine or Local General button"
    );

    // Per-machine General `+` buttons must be rendered on MobileTab::Chats
    // (and no redundant top-bar "New conversation" button).
    ensure!(
        mounted.node("New conversation").is_none(),
        "MobileTab::Chats top bar must not render a redundant 'New conversation' button"
    );
    ensure!(
        mounted.node(&primary_gen_btn).is_some(),
        "MobileTab::Chats must render inline '{primary_gen_btn}' (+) button"
    );
    ensure!(
        mounted.node(&remote_online_btn).is_some() && mounted.node(&remote_offline_btn).is_some(),
        "MobileTab::Chats must render empty remote machines with their General (+) buttons"
    );

    // 1b. Unqualified GLOBAL_PROJECT_ID / "" creation on a remote-only client resolves to op_host
    //     without spawning a phantom LOCAL machine and deduplicates across both forms.
    mounted.press(&mut core, &clock, NEW_CONV_CREATE_UNQUALIFIED_GLOBAL)?;
    let call_unqual =
        driver.inner.lock().unwrap().requests.pop_front().context(
            "unqualified GLOBAL_PROJECT_ID create on remote-only client must dispatch RPC",
        )?;
    ensure!(
        call_unqual.method == "chat.thread.create"
            && call_unqual.params["project_id"] == json!(GLOBAL_PROJECT_ID)
            && call_unqual.params["host_id"] == json!(op_host),
        "unqualified GLOBAL_PROJECT_ID on remote-only client must route to op_host={op_host:?}, got {}",
        call_unqual.params
    );
    {
        let st = driver.inner.lock().unwrap();
        ensure!(
            st.creating_global && st.creating_op_general,
            "unqualified GLOBAL_PROJECT_ID on remote-only client must mark both GLOBAL_PROJECT_ID and general_scope_for_host(op_host) as creating (global={}, op={})",
            st.creating_global,
            st.creating_op_general
        );
    }
    ensure!(
        mounted.text_node("LOCAL").is_none(),
        "in-flight unqualified GLOBAL_PROJECT_ID on remote-only client must NOT spawn phantom LOCAL machine"
    );
    // Empty-string scope must dedup silently while in flight.
    mounted.press(&mut core, &clock, NEW_CONV_CREATE_EMPTY_SCOPE)?;
    ensure!(
        driver.inner.lock().unwrap().requests.is_empty(),
        "empty-string scope must dedup against in-flight unqualified GLOBAL_PROJECT_ID on remote-only client"
    );
    let unqual_tid = "thread:conv-remote-only-unqual-1".to_owned();
    let unqual_thread = ChatThread {
        id: unqual_tid.clone(),
        owner: ThreadOwner::conversation("conv-remote-only-unqual-1", GLOBAL_PROJECT_ID),
        scope_id: Some(GLOBAL_PROJECT_ID.to_owned()),
        bot_id: Some(MAIN_BOT_ID.to_owned()),
        title: "Remote Only Unqualified General".to_owned(),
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
    let _ = call_unqual
        .response
        .send(Ok(json!({ "thread": unqual_thread })));
    mounted.pump(&mut core, &clock);
    {
        let st = driver.inner.lock().unwrap();
        ensure!(
            !st.creating_global && !st.creating_op_general,
            "completing unqualified GLOBAL_PROJECT_ID must clear creating state"
        );
    }
    ensure!(
        mounted.text_node("LOCAL").is_none(),
        "completed unqualified GLOBAL_PROJECT_ID on remote-only client must NOT spawn phantom LOCAL machine"
    );

    // 2. Tap operating machine General `+`, switch to Board mid-RPC, then resolve `chat.thread.create`:
    //    must navigate to MobileRoute::Chat { thread_id } on MobileTab::Chats (not Board).
    mounted.press(&mut core, &clock, &primary_gen_btn)?;
    let call = driver
        .inner
        .lock()
        .unwrap()
        .requests
        .pop_front()
        .context("tapping New conversation must dispatch chat.thread.create RPC")?;
    ensure!(
        call.method == "chat.thread.create",
        "expected chat.thread.create RPC, got {}",
        call.method
    );
    ensure!(
        call.params["project_id"] == json!(GLOBAL_PROJECT_ID)
            && call.params["host_id"] == json!(op_host),
        "expected project_id={GLOBAL_PROJECT_ID} + host_id={op_host}, got {}",
        call.params
    );

    mounted.press(&mut core, &clock, NEW_CONV_SWITCH_BOARD)?;
    let created_tid = "thread:conv-mobile-new-1".to_owned();
    let created_thread = ChatThread {
        id: created_tid.clone(),
        owner: ThreadOwner::conversation("conv-mobile-new-1", GLOBAL_PROJECT_ID),
        scope_id: Some(GLOBAL_PROJECT_ID.to_owned()),
        bot_id: Some(MAIN_BOT_ID.to_owned()),
        title: "New conversation".to_owned(),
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
    let _ = call.response.send(Ok(json!({ "thread": created_thread })));
    mounted.pump(&mut core, &clock);

    {
        let st = driver.inner.lock().unwrap();
        ensure!(
            st.tab == MobileTab::Chats,
            "chat.thread.create completion must route to MobileTab::Chats even after mid-RPC tab switch, got {:?}",
            st.tab
        );
        ensure!(
            st.stack
                == vec![MobileRoute::Chat {
                    thread_id: created_tid.clone()
                }],
            "expected MobileRoute::Chat on Chats stack, got {:?}",
            st.stack
        );
        ensure!(
            st.tab_stacks[MobileTab::Board.index() as usize].is_empty(),
            "Board stack must remain empty when chat.thread.create resolves, got {:?}",
            st.tab_stacks[MobileTab::Board.index() as usize]
        );
        ensure!(
            st.operation_error.is_empty(),
            "unexpected operation_error on successful create: {}",
            st.operation_error
        );
    }

    // Pop back to Chats root before testing remote & error paths.
    mounted.press(&mut core, &clock, NEW_CONV_POP)?;

    // 2b. Remote online empty machine General `+` sends project_id="__global" + host_id="z-empty-remote"
    //     and opens chat detail with "General · Remote Box" attribution.
    mounted.press(&mut core, &clock, &remote_online_btn)?;
    let call_remote = driver
        .inner
        .lock()
        .unwrap()
        .requests
        .pop_front()
        .context("remote General (+) tap must dispatch chat.thread.create")?;
    ensure!(
        call_remote.method == "chat.thread.create"
            && call_remote.params["project_id"] == json!(GLOBAL_PROJECT_ID)
            && call_remote.params["host_id"] == json!("z-empty-remote"),
        "remote General (+) must send project_id={GLOBAL_PROJECT_ID} + host_id='z-empty-remote', got {}",
        call_remote.params
    );
    // Use an UNQUALIFIED thread ID (matching real non-colliding AppServer output) so the
    // "General · Remote Box" subtitle genuinely verifies `entity_hosts` stamping in Mobile.
    let remote_tid = "thread:conv-remote-general-1".to_owned();
    let remote_thread = ChatThread {
        id: remote_tid.clone(),
        owner: ThreadOwner::conversation("conv-remote-general-1", GLOBAL_PROJECT_ID),
        scope_id: Some(GLOBAL_PROJECT_ID.to_owned()),
        bot_id: Some(MAIN_BOT_ID.to_owned()),
        title: "Remote General Chat".to_owned(),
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
    let _ = call_remote
        .response
        .send(Ok(json!({ "thread": remote_thread })));
    mounted.pump(&mut core, &clock);
    ensure!(
        mounted.text_node("General · Remote Box").is_some(),
        "remote General chat detail header must show 'General · Remote Box'"
    );
    mounted.press(&mut core, &clock, NEW_CONV_POP)?;

    // 2c. Offline remote machine General `+` uses offline local-intent queuing: dispatches
    //     chat.thread.create with project_id="__global" + host_id="z-offline-b" and opens the
    //     synthetic offline thread with "General · Offline Box" attribution without error.
    mounted.press(&mut core, &clock, &remote_offline_btn)?;
    let call_offline_remote = driver
        .inner
        .lock()
        .unwrap()
        .requests
        .pop_front()
        .context("offline remote General (+) tap must dispatch chat.thread.create")?;
    ensure!(
        call_offline_remote.method == "chat.thread.create"
            && call_offline_remote.params["project_id"] == json!(GLOBAL_PROJECT_ID)
            && call_offline_remote.params["host_id"] == json!("z-offline-b"),
        "offline remote General (+) must send project_id={GLOBAL_PROJECT_ID} + host_id='z-offline-b', got {}",
        call_offline_remote.params
    );
    let offline_remote_tid = "thread:conv-offline-remote-general-1".to_owned();
    let offline_remote_thread = ChatThread {
        id: offline_remote_tid.clone(),
        owner: ThreadOwner::conversation("conv-offline-remote-general-1", GLOBAL_PROJECT_ID),
        scope_id: Some(GLOBAL_PROJECT_ID.to_owned()),
        bot_id: Some(MAIN_BOT_ID.to_owned()),
        title: "Offline Remote General Chat".to_owned(),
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
    let _ = call_offline_remote.response.send(Ok(json!({
        "offline_queued": true,
        "thread": offline_remote_thread,
    })));
    mounted.pump(&mut core, &clock);
    {
        let st = driver.inner.lock().unwrap();
        ensure!(
            st.operation_error.is_empty(),
            "offline-queued remote General (+) must not set operation_error, got {:?}",
            st.operation_error
        );
    }
    ensure!(
        mounted.text_node("General · Offline Box").is_some(),
        "offline-queued remote General chat detail header must show 'General · Offline Box'"
    );
    mounted.press(&mut core, &clock, NEW_CONV_POP)?;

    // 3. Missing `thread.id` in response must surface an error instead of failing silently.
    mounted.press(&mut core, &clock, &primary_gen_btn)?;
    let call_missing = driver
        .inner
        .lock()
        .unwrap()
        .requests
        .pop_front()
        .context("second New conversation tap must dispatch chat.thread.create")?;
    let _ = call_missing.response.send(Ok(json!({ "thread": {} })));
    mounted.pump(&mut core, &clock);
    {
        let st = driver.inner.lock().unwrap();
        ensure!(
            st.stack.is_empty(),
            "missing thread.id response must not navigate, got {:?}",
            st.stack
        );
        ensure!(
            st.operation_error.contains("missing thread ID"),
            "missing thread.id response must surface operation_error, got {:?}",
            st.operation_error
        );
    }

    // 4. RPC error must surface in operation_error without navigating.
    mounted.press(&mut core, &clock, &primary_gen_btn)?;
    let call_err = driver
        .inner
        .lock()
        .unwrap()
        .requests
        .pop_front()
        .context("third New conversation tap must dispatch chat.thread.create")?;
    let _ = call_err
        .response
        .send(Err(anyhow::anyhow!("simulated WAN timeout")));
    mounted.pump(&mut core, &clock);
    {
        let st = driver.inner.lock().unwrap();
        ensure!(
            st.stack.is_empty(),
            "failed chat.thread.create must not navigate, got {:?}",
            st.stack
        );
        ensure!(
            st.operation_error.contains("simulated WAN timeout"),
            "failed chat.thread.create must surface error, got {:?}",
            st.operation_error
        );
    }

    Ok(())
}

fn verify_mobile_keyboard_sink() -> Result<()> {
    ensure!(
        encode_accessory_key(AccessoryKey::Enter, TerminalModes::default()) == b"\r",
        "AccessoryKey::Enter must emit CR"
    );
    let mut model = canban_terminal::model::Model::new(80, 24);
    for seq in ["\x1b[D", "\x1bOD"] {
        ensure!(canban_terminal::mobile_bar::shifted_input(&mut model, seq, false) == b"\x1b[1;2D");
    }
    let mut sink = MobileTerminalSink::default();
    ensure!(sink.changed("echo hi") == "echo hi");
    // Android IMEs report key("Enter") alongside onEditorAction/submit: only submitted() emits CR.
    ensure!(sink.key_press("Enter").is_none());
    ensure!(sink.submitted() == "\r");

    // Soft Backspace via deleteSurroundingText(1, 0): key_press emits one DEL, on_change reconciles.
    ensure!(sink.key_press("Backspace") == Some("\x7f"));
    ensure!(sink.changed("echo h").is_empty());

    // Multi-char soft delete (word delete): key_press emits 1 DEL and on_change emits remaining 3 DELs.
    ensure!(sink.key_press("Backspace") == Some("\x7f"));
    ensure!(sink.changed("ec") == "\x7f\x7f\x7f");

    // Backspace inside IME preedit composition must NOT emit DEL to the PTY.
    ensure!(sink.composed(true).is_empty());
    ensure!(sink.changed("ecni").is_empty());
    ensure!(sink.key_press("Backspace").is_none());
    ensure!(sink.changed("ec你").is_empty());
    ensure!(sink.composed(false) == "你");

    // Enter while still composing flushes pending composition before CR.
    ensure!(sink.composed(true).is_empty());
    ensure!(sink.changed("ec你好").is_empty());
    ensure!(sink.submitted() == "好\r");

    // Embedded newlines in committed text normalize to CR.
    ensure!(sink.changed("ec你好\nab\r\n") == "\rab\r");

    // Empty-field Backspace still emits DEL.
    let mut empty = MobileTerminalSink::default();
    ensure!(empty.key_press("Backspace") == Some("\x7f"));
    ensure!(empty.changed("a") == "a");
    ensure!(empty.key_press("Backspace") == Some("\x7f"));
    ensure!(empty.changed("").is_empty());
    Ok(())
}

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
    let hosts = snapshot.host_summaries.values().cloned().collect();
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

fn verify_rapid_navigation_dom_bound(
    now_ms: u64,
    terminal_id: &str,
    card_id: &str,
    thread_id: &str,
    snapshot: &Snapshot,
) -> Result<()> {
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(412.), px(915.)));
    core.set_components(nsh_base::registry());
    let snap_val = json!(snapshot);
    let terminal_id = terminal_id.to_owned();
    let card_id = card_id.to_owned();
    let thread_id = thread_id.to_owned();
    core.mount_root(&Root::new::<MobileNavStressProbe>(move || {
        MobileNavStressProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            terminal_id: terminal_id.clone().into(),
            card_id: card_id.clone().into(),
            thread_id: thread_id.clone().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock);

    let mut baseline_settled: Option<usize> = None;
    let mut baseline_peak: Option<usize> = None;

    for cycle in 1..=10usize {
        let mut cycle_peak = mounted.kinds.len();

        mounted.press(&mut core, &clock, NAV_TAB_CHATS)?;
        mounted.press(&mut core, &clock, NAV_PUSH_CHAT)?;
        cycle_peak = cycle_peak.max(mounted.kinds.len());
        mounted.press(&mut core, &clock, NAV_POP)?;

        mounted.press(&mut core, &clock, NAV_TAB_BOARD)?;
        mounted.press(&mut core, &clock, NAV_PUSH_CARD)?;
        cycle_peak = cycle_peak.max(mounted.kinds.len());
        mounted.press(&mut core, &clock, NAV_POP)?;

        mounted.press(&mut core, &clock, NAV_TAB_SETTINGS)?;
        mounted.press(&mut core, &clock, NAV_PUSH_TERM)?;
        cycle_peak = cycle_peak.max(mounted.kinds.len());
        mounted.press(&mut core, &clock, NAV_POP)?;

        mounted.press(&mut core, &clock, NAV_TAB_CHATS)?;
        let settled = mounted.kinds.len();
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
    let hosts = snapshot.host_summaries.values().cloned().collect();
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

fn verify_mobile_settings_layout_and_push_status(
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
    if let Some(first_host) = snapshot.host_summaries.values_mut().next() {
        first_host.name =
            "production-build-workstation-with-a-very-long-hostname-for-390px-truncation".into();
    }

    let viewport_w = 390.0_f32;
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(viewport_w), px(844.)));
    core.set_components(nsh_base::registry());
    let snap_val = json!(snapshot);
    core.mount_root(&Root::new::<MobileSettingsProbe>(move || {
        MobileSettingsProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock);

    for required in [
        "HOSTS",
        "ACP RUNTIMES",
        "Antigravity (agy)",
        "Ready · 2 models · 2 modes · images",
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
    for (&id, text_val) in &mounted.texts {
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
    let section_rects: Vec<LabeledRect> = ["HOSTS", "ACP RUNTIMES", "PREFERENCES", "SYNC"]
        .into_iter()
        .map(|label| {
            let id = mounted
                .text_node(label)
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
                .text_node(label)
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
                .text_node(label)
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
