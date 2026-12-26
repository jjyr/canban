use crate::trace::record_coverage_hit;
use crate::ui_probe::{SimMountedTree, SimPropHandle};
use crate::world::{PRIMARY_CLIENT, SimWorld};
use anyhow::{Context, Result, ensure};
use canban_terminal::{AccessoryKey, MobileTerminalSink, mobile_bar::encode_accessory_key};
use canban_types::{
    AcpSessionState, ActionCard, ActionCardOption, AppEvent, Bot, ChannelAccountStatus,
    ChannelAccountSummary, ChannelBinding, ChannelBindingKind, ChannelPlatform,
    ChannelPolicyConfig, ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind,
    ChatThread, ChatThreadSummary, ExternalChannelMeta, GLOBAL_PROJECT_ID, HostConnectionState,
    HostSummary, MAIN_BOT_ID, MAIN_THREAD_ID, PendingAction, PendingActionStatus, Project,
    ResourceRef, RichEmbed, Snapshot, SourceTrust, ThreadOwner, bot_thread_id, qualify_host_id,
};
use canban_ui::{
    chats::state::{AcpRuntimesState, ThreadMessagesState},
    mobile::{self, MobileRoute, MobileState, MobileTab},
    presenter::Ui,
};
use nsh_base::TerminalModes;
use nsh_core::{
    ApproxTextEngine, Core, EllipsizeMode, EventKind, EventPayload, NodeId, SubmitBehavior,
    ViewKind,
    element::{Environment, Root},
    geometry::{point, size},
    prelude::*,
    time::Clock,
};
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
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
        let hosts = snapshot.client.host_summaries.values().cloned().collect();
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
        let hosts = snapshot.client.host_summaries.values().cloned().collect();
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
                        has_more_before: false,
                        loading_older: false,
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

pub(super) type Mounted = SimMountedTree;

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
    verify_mobile_multihost_bots_parity(now_ms)?;
    world.hit("mobile_ui.multihost_bots_parity_verified");
    verify_mobile_chats_hierarchy_layout(now_ms, template_project)?;
    verify_mobile_new_conversation_flow(now_ms, &frames[0])?;
    verify_mobile_create_card_flow(now_ms, &frames[0])?;
    verify_mobile_offline_empty_acp_runtimes_composer(now_ms, &frames[0])?;
    verify_mobile_settings_layout_and_push_status(now_ms, &frames[0])?;
    verify_mobile_web_layout_and_safe_areas(now_ms, card_id, &frames[0])?;
    verify_mobile_chat_ux_regressions(now_ms, card_id, &frames[0])?;
    verify_mobile_tool_call_zero_flicker(world.config.seed, now_ms, &frames[0])?;
    world.hit("mobile_ui.tool_call_zero_flicker_50_burst_verified");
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
    for (&id, node) in &mounted.nodes {
        if node.kind == Some(ViewKind::Scroll) {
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
        .input_configs()
        .find_map(|(id, cfg)| {
            (cfg.placeholder == "Message, #Task, @agent, /command…"
                || cfg.placeholder == "Queue follow-up…"
                || cfg.placeholder == "Message (queues offline)…"
                || cfg.placeholder.starts_with("Reply as @"))
            .then_some(id)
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
            mounted.set_input_value(input, draft.clone());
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
            mounted.input_config(input).is_some()
                && mounted.input_value(input) == Some(draft.as_str()),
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
        .input_config(terminal)
        .context("mobile Terminal input config")?;
    ensure!(
        cfg.multiline && cfg.submit() == SubmitBehavior::Submit,
        "mobile Terminal input must use multiline + SubmitBehavior::Submit for Android/iOS soft Enter, got multiline={} submit={:?}",
        cfg.multiline,
        cfg.submit()
    );
    let mask = mounted
        .nodes
        .get(&terminal)
        .map(|n| n.events)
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

    // 3. Round 2 collapsed single-header regression: no duplicate sub-bar `Bot Settings` gear;
    //    center `"Switch Engine or Model"` (>= 44px touch target) and trailing `"Chat actions"`
    //    (`...`, 44x44) must be non-overlapping inside the 412px viewport, and tapping `...`
    //    must open the mobile Actions sheet containing `"Bot Settings"` and `"Switch Engine / Model"`.
    ensure!(
        mounted.node("Bot Settings").is_none(),
        "mobile chat page must not render a duplicate sub-bar 'Bot Settings' gear button"
    );
    let switch_btn = mounted
        .node("Switch Engine or Model")
        .context("missing collapsed header 'Switch Engine or Model' button on mobile chat page")?;
    let actions_btn = mounted
        .node("Chat actions")
        .context("missing top-right 'Chat actions' (...) button on mobile chat page")?;
    let switch_rect = mounted
        .abs_rect(switch_btn)
        .context("missing rect for 'Switch Engine or Model'")?;
    let actions_rect = mounted
        .abs_rect(actions_btn)
        .context("missing rect for 'Chat actions'")?;
    ensure!(
        switch_rect.2 >= 43.5
            && switch_rect.3 >= 43.5
            && switch_rect.0 >= -0.5
            && switch_rect.0 + switch_rect.2 <= 412.0 + 0.5,
        "'Switch Engine or Model' header target must be >= 44px inside 412px viewport, got {switch_rect:?}"
    );
    ensure!(
        (actions_rect.2 - 44.0).abs() < 0.5
            && (actions_rect.3 - 44.0).abs() < 0.5
            && actions_rect.0 >= -0.5
            && actions_rect.0 + actions_rect.2 <= 412.0 + 0.5,
        "'Chat actions' (...) must be 44x44 inside 412px viewport, got {actions_rect:?}"
    );
    ensure!(
        switch_rect.0 + switch_rect.2 <= actions_rect.0 + 0.5,
        "'Switch Engine or Model' and 'Chat actions' (...) must not overlap horizontally: switch={switch_rect:?} actions={actions_rect:?}"
    );
    ensure!(
        (switch_rect.1 - actions_rect.1).abs() <= 16.0,
        "'Switch Engine or Model' and 'Chat actions' (...) must share the collapsed single header row: switch={switch_rect:?} actions={actions_rect:?}"
    );
    mounted.press(&mut core, &clock, "Chat actions")?;
    ensure!(
        mounted.contains_text("Bot Settings")
            && mounted.contains_text("Board")
            && !mounted.contains_text("Switch Engine / Model")
            && !mounted.contains_text("Promote to Card")
            && !mounted.contains_text("New Context"),
        "tapping 'Chat actions' (...) must open the mobile Actions sheet with 'Bot Settings' and 'Board', omitting redundant 'Switch Engine / Model', 'Promote to Card', and 'New Context'"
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
            .input_configs()
            .find_map(|(id, cfg)| (cfg.placeholder == "Queue follow-up…").then_some(id))
            .with_context(|| {
                format!(
                    "[mobile width={viewport_w}] missing streaming chat composer input ('Queue follow-up…')"
                )
            })?;
        mounted.set_input_value(input_id, LONG_MOBILE_QUEUED);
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
            .exact_text_node("Queued")
            .with_context(|| format!("[mobile width={viewport_w}] missing Queued pill text"))?;
        let preview_id = mounted
            .exact_text_node(&normalized_preview)
            .with_context(|| {
                format!("[mobile width={viewport_w}] missing mobile Queue Bar preview")
            })?;

        ensure!(
            mounted.nodes.get(&preview_id).and_then(|n| n.text_lines())
                == Some((Some(1), EllipsizeMode::Tail)),
            "[mobile width={viewport_w}] mobile Queue Bar preview must have max_lines=Some(1) and ellipsize=Tail, got {:?}",
            mounted.nodes.get(&preview_id).and_then(|n| n.text_lines())
        );
        let left_container_id = mounted.parent_of(preview_id).with_context(|| {
            format!("[mobile width={viewport_w}] preview missing left container parent")
        })?;
        ensure!(
            mounted
                .nodes
                .get(&left_container_id)
                .is_some_and(|n| n.overflow_hidden),
            "[mobile width={viewport_w}] mobile Queue Bar left container must have overflow_hidden=true"
        );
        let outer_bar_id = mounted.parent_of(left_container_id).with_context(|| {
            format!("[mobile width={viewport_w}] left container missing outer Queue Bar parent")
        })?;
        ensure!(
            mounted
                .nodes
                .get(&outer_bar_id)
                .is_some_and(|n| n.overflow_hidden),
            "[mobile width={viewport_w}] mobile outer Queue Bar must have overflow_hidden=true"
        );

        let pill_rect = mounted
            .abs_rect(pill_text_id)
            .with_context(|| format!("[mobile width={viewport_w}] missing Queued pill rect"))?;
        let preview_rect = mounted
            .abs_rect(preview_id)
            .with_context(|| format!("[mobile width={viewport_w}] missing preview rect"))?;
        let steer_rect = assert_mobile_btn(&mounted, "Steer now", 44.0)?;
        let remove_rect = assert_mobile_btn(
            &mounted,
            canban_ui::components::composer::REMOVE_QUEUE_A11Y,
            44.0,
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
    snap.client
        .entity_hosts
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

    // Once `remote-a`'s main bot IS present in `snap.bots`, its unread messages and open action
    // are included in multi-host totals without double-counting.
    let mut with_remote_bot = snap.clone();
    let mut remote_main_bot = Bot::default_main(now_ms, "codex");
    remote_main_bot.id = qualify_host_id("remote-a", MAIN_BOT_ID);
    with_remote_bot
        .client
        .entity_hosts
        .insert(remote_main_bot.id.clone(), "remote-a".to_owned());
    with_remote_bot.bots.push(remote_main_bot);
    let mut remote_act = make_action("act-remote-main", &remote_main_tid);
    remote_act.host_id = "remote-a".to_owned();
    with_remote_bot
        .client
        .entity_hosts
        .insert(remote_act.id.clone(), "remote-a".to_owned());
    with_remote_bot.pending_actions.push(remote_act);
    ensure!(
        canban_ui::chats::state::visible_chats_unread_count_all_hosts(&with_remote_bot) == 17,
        "multi-host unread count must include active remote bot (8+9=17, got {})",
        canban_ui::chats::state::visible_chats_unread_count_all_hosts(&with_remote_bot)
    );
    ensure!(
        canban_ui::chats::state::needs_you_count_all_hosts(&with_remote_bot) == 4,
        "multi-host needs_you count must include open remote bot action (3+1=4, got {})",
        canban_ui::chats::state::needs_you_count_all_hosts(&with_remote_bot)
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
        snap.client.host_summaries.insert(h.id.clone(), h.clone());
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

/// Verifies Option A Mobile `build_bots_list` parity against `collect_multihost_bots`:
/// single-host vs multi-host folding, promotion triggers, strict per-host badge/group/action
/// isolation, offline cached bots, search surfacing collapsed bots, and mounted Mobile Chats UI.
fn verify_mobile_multihost_bots_parity(now_ms: u64) -> Result<()> {
    let connected = || HostConnectionState::Connected {
        rtt_ms: 14,
        api_version: 1,
        version: String::new(),
        platform: String::new(),
    };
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
        project_count: 0,
        reconnect_count: 0,
        last_synced_at: Some(now_ms),
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    };
    let make_bot_thread =
        |id: &str, bot_id: &str, last_message_at: u64, unread: u64| ChatThreadSummary {
            id: id.to_owned(),
            owner: ThreadOwner::Bot {
                bot_id: bot_id.to_owned(),
            },
            scope_id: None,
            bot_id: Some(bot_id.to_owned()),
            title: bot_id.to_owned(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at,
            last_sequence: unread,
            last_read_sequence: 0,
            unread_count: unread,
            has_unread_error: false,
            last_error: None,
            last_preview: None,
            active_acp_state: None,
            active_orchestration: None,
            archived: false,
            external_channel: None,
            created_at: now_ms,
        };

    let mut runtimes = AcpRuntimesState::fallback_preview();
    runtimes.loaded = true;

    // 1. Single-host parity: `is_multi_host == false`, all bots in `primary`, zero `other_host_bots`.
    let local_host = make_host("local", "This Mac", true, connected());
    let mut single_custom = Bot::default_main(now_ms, "codex");
    single_custom.id = "bot-mobile-local-custom".to_owned();
    single_custom.slug = "mobile-local-custom".to_owned();
    single_custom.name = "Local Specialist".to_owned();
    single_custom.builtin = false;
    let mut single_snap = Snapshot {
        bots: vec![Bot::default_main(now_ms, "agy"), single_custom],
        ..Default::default()
    };
    single_snap
        .client
        .host_summaries
        .insert("local".to_owned(), local_host.clone());
    let single_list = mobile::chats::build_bots_list(
        &single_snap,
        std::slice::from_ref(&local_host),
        &runtimes,
        "",
        "",
    );
    ensure!(
        !single_list.is_multi_host
            && single_list.primary.len() == 2
            && single_list.other_host_bots.is_empty()
            && single_list.primary[0].is_main
            && single_list.primary[1].bot_id == "bot-mobile-local-custom",
        "single-host build_bots_list mismatch: {single_list:?}"
    );

    // 2. Multi-host fixture: `local` ("This Mac") + online `remote-a` ("devpc") + offline `remote-b` ("gpu-box").
    let hosts = vec![
        make_host(
            "remote-b",
            "gpu-box",
            false,
            HostConnectionState::Offline {
                error: "unreachable".to_owned(),
                cached_at: Some(now_ms),
            },
        ),
        local_host,
        make_host("remote-a", "devpc", false, connected()),
    ];
    let ra_main_id = qualify_host_id("remote-a", MAIN_BOT_ID);
    let rb_main_id = qualify_host_id("remote-b", MAIN_BOT_ID);
    let ra_main_tid = qualify_host_id("remote-a", MAIN_THREAD_ID);
    let rb_main_tid = qualify_host_id("remote-b", MAIN_THREAD_ID);

    let mut ra_main = Bot::default_main(now_ms, "codex");
    ra_main.id = ra_main_id.clone();
    ra_main.name = "Mentat".to_owned();

    let mut rb_main = Bot::default_main(now_ms, "pi");
    rb_main.id = rb_main_id.clone();
    rb_main.name = "Chief".to_owned();

    let mut ra_custom = Bot::default_main(now_ms, "codex");
    ra_custom.id = "bot-mobile-ra-spec".to_owned();
    ra_custom.slug = "mobile-ra-spec".to_owned();
    ra_custom.name = "Remote Reviewer".to_owned();
    ra_custom.builtin = false;
    let ra_custom_tid = bot_thread_id(&ra_custom.id);

    let mut snap = Snapshot {
        bots: vec![
            Bot::default_main(now_ms, "agy"),
            ra_main,
            rb_main,
            ra_custom.clone(),
        ],
        chat_threads: vec![
            make_bot_thread(MAIN_THREAD_ID, MAIN_BOT_ID, 0, 0),
            make_bot_thread(&ra_main_tid, &ra_main_id, 0, 0),
            make_bot_thread(&rb_main_tid, &rb_main_id, 0, 0),
            make_bot_thread(&ra_custom_tid, &ra_custom.id, now_ms, 0),
        ],
        ..Default::default()
    };
    for h in &hosts {
        snap.client.host_summaries.insert(h.id.clone(), h.clone());
    }
    snap.client
        .entity_hosts
        .insert(MAIN_BOT_ID.to_owned(), "local".to_owned());
    snap.client
        .entity_hosts
        .insert(MAIN_THREAD_ID.to_owned(), "local".to_owned());
    snap.client
        .entity_hosts
        .insert(ra_main_id.clone(), "remote-a".to_owned());
    snap.client
        .entity_hosts
        .insert(ra_main_tid.clone(), "remote-a".to_owned());
    snap.client
        .entity_hosts
        .insert(rb_main_id.clone(), "remote-b".to_owned());
    snap.client
        .entity_hosts
        .insert(rb_main_tid.clone(), "remote-b".to_owned());
    snap.client
        .entity_hosts
        .insert(ra_custom.id.clone(), "remote-a".to_owned());
    snap.client
        .entity_hosts
        .insert(ra_custom_tid.clone(), "remote-a".to_owned());

    // Exact parity between `build_bots_list` and shared `collect_multihost_bots`.
    let shared = canban_ui::chats::state::collect_multihost_bots(&snap, &hosts, "");
    let mobile_list = mobile::chats::build_bots_list(&snap, &hosts, &runtimes, "", "");
    let shared_prim: Vec<&str> = shared.primary.iter().map(|b| b.bot_id.as_str()).collect();
    let mobile_prim: Vec<&str> = mobile_list
        .primary
        .iter()
        .map(|b| b.bot_id.as_str())
        .collect();
    let shared_other: Vec<&str> = shared
        .other_host_bots
        .iter()
        .map(|b| b.bot_id.as_str())
        .collect();
    let mobile_other: Vec<&str> = mobile_list
        .other_host_bots
        .iter()
        .map(|b| b.bot_id.as_str())
        .collect();
    ensure!(
        mobile_list.is_multi_host == shared.is_multi_host
            && mobile_prim == shared_prim
            && mobile_other == shared_other
            && mobile_prim == vec![MAIN_BOT_ID, "bot-mobile-ra-spec"]
            && mobile_other == vec![ra_main_id.as_str(), rb_main_id.as_str()],
        "mobile build_bots_list diverged from collect_multihost_bots: mobile=({mobile_prim:?}, {mobile_other:?}) shared=({shared_prim:?}, {shared_other:?})"
    );
    ensure!(
        !mobile_list.other_host_bots[0].host_offline
            && mobile_list.other_host_bots[1].host_offline
            && mobile_list.other_host_bots[1].host_name == "gpu-box",
        "offline host flag mismatch in mobile other_host_bots: {:?}",
        mobile_list.other_host_bots
    );

    // 3. Search surfaces matching collapsed idle remote Main bot directly into `primary`.
    let searched = mobile::chats::build_bots_list(&snap, &hosts, &runtimes, "", "gpu-box");
    ensure!(
        searched.primary.len() == 1
            && searched.primary[0].bot_id == rb_main_id
            && searched.primary[0].host_offline
            && searched.other_host_bots.is_empty(),
        "searching 'gpu-box' must surface collapsed idle remote-b main bot in primary: {searched:?}"
    );

    // 4. Promotion + strict per-host isolation of badges, nested groups, and pending actions.
    let mut active_snap = snap.clone();
    let ra_acc = ChannelAccountSummary {
        id: "acc-mob-ra".to_owned(),
        platform: ChannelPlatform::Telegram,
        name: "DevPC TG".to_owned(),
        bot_username: Some("devpc_bot".to_owned()),
        bot_user_id: None,
        token_hint: None,
        app_id: None,
        app_token_hint: None,
        app_secret_hint: None,
        default_bot_id: MAIN_BOT_ID.to_owned(),
        policy: ChannelPolicyConfig::default(),
        status: ChannelAccountStatus::Connected,
        last_error: None,
        enabled: true,
        created_at: now_ms,
        updated_at: now_ms,
    };
    let ra_bind = ChannelBinding {
        id: "bind-mob-ra".to_owned(),
        account_id: ra_acc.id.clone(),
        bot_id: MAIN_BOT_ID.to_owned(),
        kind: ChannelBindingKind::Group,
        chat_id: Some("-9001".to_owned()),
        topic_id: None,
        chat_title: Some("DevPC Ops Group".to_owned()),
        policy_override: None,
        enabled: true,
        created_at: now_ms,
        updated_at: now_ms,
    };
    let mut ra_ext = make_bot_thread("thread:channel:tg-mob-ra", MAIN_BOT_ID, now_ms, 2);
    ra_ext.owner = ThreadOwner::Resource(ResourceRef::new(
        "channel",
        "thread:channel:tg-mob-ra".to_owned(),
        None,
    ));
    ra_ext.external_channel = Some(ExternalChannelMeta {
        platform: "telegram".to_owned(),
        account_handle: Some("@devpc_bot".to_owned()),
        chat_title: Some("DevPC Ops Group".to_owned()),
        trigger_mode: "mention".to_owned(),
        bound_bot_id: MAIN_BOT_ID.to_owned(),
    });
    let ra_act = PendingAction {
        id: "act-mob-ra".to_owned(),
        host_id: "remote-a".to_owned(),
        kind: "bot_ask".to_owned(),
        status: PendingActionStatus::Open,
        thread_id: ra_main_tid.clone(),
        message_id: None,
        bot_id: Some(ra_main_id.clone()),
        scope_id: None,
        resource_ref: None,
        acp_session_id: None,
        source_trust: SourceTrust::default(),
        title: "Remote A Approval".to_owned(),
        payload: Value::Null,
        expires_at: None,
        created_at: now_ms,
        resolved_at: None,
        resolved_by: None,
        resolution_request_key: None,
        resolution: None,
        host_offline: false,
    };
    active_snap
        .client
        .entity_hosts
        .insert(ra_acc.id.clone(), "remote-a".to_owned());
    active_snap
        .client
        .entity_hosts
        .insert(ra_bind.id.clone(), "remote-a".to_owned());
    active_snap
        .client
        .entity_hosts
        .insert(ra_ext.id.clone(), "remote-a".to_owned());
    active_snap
        .client
        .entity_hosts
        .insert(ra_act.id.clone(), "remote-a".to_owned());
    active_snap.channel_accounts.push(ra_acc);
    active_snap.channel_bindings.push(ra_bind);
    active_snap.chat_threads.push(ra_ext);
    active_snap.pending_actions.push(ra_act);

    let active_list = mobile::chats::build_bots_list(&active_snap, &hosts, &runtimes, "", "");
    let local_row = active_list
        .primary
        .iter()
        .find(|r| r.host_id == "local" && r.is_main)
        .context("local main row missing")?;
    let ra_row = active_list
        .primary
        .iter()
        .find(|r| r.host_id == "remote-a" && r.is_main)
        .context("promoted remote-a main row missing")?;
    ensure!(
        local_row.badges.is_empty()
            && local_row.nested_threads.is_empty()
            && local_row.needs_you == 0,
        "remote-a channel/group/action leaked onto local main bot row: {local_row:?}"
    );
    ensure!(
        ra_row.badges.len() == 1
            && ra_row.badges[0].platform == ChannelPlatform::Telegram
            && ra_row.nested_threads.len() == 1
            && ra_row.nested_threads[0].title == "DevPC Ops Group"
            && ra_row.needs_you == 1,
        "remote-a main bot row missing its host-scoped badge/group/action: {ra_row:?}"
    );
    ensure!(
        active_list.other_host_bots.len() == 1
            && active_list.other_host_bots[0].bot_id == rb_main_id,
        "only idle remote-b main bot should remain collapsed: {:?}",
        active_list.other_host_bots
    );

    // 5. Mounted Mobile Chats UI verification: renders primary remote custom bot with host suffix,
    //    collapsible `▸ 1 other host bot` toggle, expands on tap, and has zero horizontal overflow.
    let viewport_w = 390.0_f32;
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(viewport_w), px(844.)));
    core.set_components(nsh_base::registry());
    let snap_val = json!(active_snap);
    core.mount_root(&Root::new::<MobileChatsListProbe>(move || {
        MobileChatsListProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            search_query: String::new().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock);

    ensure!(
        mounted.contains_text("Remote Reviewer")
            && mounted.contains_text("DevPC Ops Group")
            && mounted.has_text("1 other host bot"),
        "mounted Mobile Chats missing expected Option A bot rows or collapsed toggle: {:?}",
        mounted.all_texts()
    );
    mounted.press(&mut core, &clock, "1 other host bot")?;
    ensure!(
        mounted.has_text("1 other host bot") && mounted.contains_text("gpu-box"),
        "tapping '1 other host bot' must expand and reveal collapsed gpu-box bot: {:?}",
        mounted.all_texts()
    );
    for (id, text_val) in mounted.text_nodes() {
        if let Some((x, _y, w, h)) = mounted.abs_rect(id)
            && w > 0.0
            && h > 0.0
        {
            ensure!(
                x >= -0.5 && x + w <= viewport_w + 0.5,
                "Mobile Chats multi-host bot text '{text_val}' overflowed 390px viewport: ({x}, {_y}, {w}, {h})"
            );
        }
    }

    // 6. Long-hostname + long-bot-name 390px mobile overflow check (Red-Team MINOR #1).
    let mut long_host_snap = active_snap;
    let long_host_name = "very-long-production-workstation-hostname-01.tailnet.ts.net";
    long_host_snap.client.host_summaries.insert(
        "remote-long".to_owned(),
        make_host("remote-long", long_host_name, false, connected()),
    );
    let mut long_bot = Bot::default_main(now_ms, "codex");
    long_bot.id = "bot-mobile-long-host".to_owned();
    long_bot.slug = "mobile-long-host".to_owned();
    long_bot.name = "Very Long Named Remote Specialist Bot".to_owned();
    long_bot.builtin = false;
    let long_bot_tid = bot_thread_id(&long_bot.id);
    long_host_snap
        .client
        .entity_hosts
        .insert(long_bot.id.clone(), "remote-long".to_owned());
    long_host_snap
        .client
        .entity_hosts
        .insert(long_bot_tid.clone(), "remote-long".to_owned());
    long_host_snap.bots.push(long_bot.clone());
    long_host_snap
        .chat_threads
        .push(make_bot_thread(&long_bot_tid, &long_bot.id, now_ms, 0));
    let mut core_long = Core::new(ApproxTextEngine, size(px(viewport_w), px(844.)));
    core_long.set_components(nsh_base::registry());
    let long_snap_val = json!(long_host_snap);
    core_long.mount_root(&Root::new::<MobileChatsListProbe>(move || {
        MobileChatsListProbeProps {
            snapshot: long_snap_val.clone().into(),
            now_ms: now_ms.into(),
            search_query: String::new().into(),
        }
    }));
    let mut mounted_long = Mounted::default();
    mounted_long.pump(&mut core_long, &clock);
    ensure!(
        mounted_long.contains_text("Very Long Named Remote Specialist Bot"),
        "mounted long-hostname Mobile Chats missing remote specialist bot"
    );
    for (id, text_val) in mounted_long.text_nodes() {
        if let Some((x, _y, w, h)) = mounted_long.abs_rect(id)
            && w > 0.0
            && h > 0.0
        {
            ensure!(
                x >= -0.5 && x + w <= viewport_w + 0.5,
                "Mobile Chats long-hostname text '{text_val}' overflowed 390px viewport: ({x}, {_y}, {w}, {h})"
            );
        }
    }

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
    let mut hosts: Vec<HostSummary> = snapshot.client.host_summaries.values().cloned().collect();
    // Inject a disabled host into `ui.hosts` (not in `snapshot.client.host_summaries`) to prove mounted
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
    snap.client.host_summaries.insert(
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
    snap.client.host_summaries.insert(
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
    snap.client
        .entity_hosts
        .insert("thread:conv-general-local".to_owned(), "local".to_owned());
    snap.client
        .entity_hosts
        .insert(devpc_general_tid.clone(), "devpc".to_owned());
    snap.client
        .entity_hosts
        .insert("thread:conv-proj-1".to_owned(), "devpc".to_owned());
    snap.client
        .entity_hosts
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
    for (id, text_val) in mounted.text_nodes() {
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
        mounted.exact_text_node("GENERAL").is_none(),
        "Mobile Chats must not render legacy top-level 'GENERAL' section"
    );
    ensure!(
        mounted.exact_text_node("DISABLED BOX").is_none()
            && mounted
                .node(&canban_ui::chats::general_create_button_label(
                    "Disabled Box"
                ))
                .is_none(),
        "Mobile Chats must omit disabled remote hosts from machine list"
    );

    // 2. Machine header (`DEVPC`) and Project header (`canban-remote`) leading rows align at x ≈ 16px.
    let devpc_text_id = mounted
        .exact_text_node("DEVPC")
        .context("missing DEVPC machine header text")?;
    let devpc_leading_id = mounted
        .parent_of(devpc_text_id)
        .context("missing DEVPC machine header leading container")?;
    let devpc_leading_rect = mounted
        .abs_rect(devpc_leading_id)
        .context("missing DEVPC machine header rect")?;

    let proj_text_id = mounted
        .exact_text_node("canban-remote")
        .context("missing canban-remote project header text")?;
    let proj_leading_id = mounted
        .parent_of(proj_text_id)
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
        .exact_text_node("Refactor Mobile Chats Hierarchy")
        .context("missing project child conversation 1 text")?;
    let proj_conv1_rect = mounted
        .abs_rect(proj_conv1_id)
        .context("missing project child conversation 1 rect")?;
    let proj_conv2_id = mounted
        .exact_text_node("Verify Divider Inset")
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
        .exact_text_node("General Sync Check")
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
            .exact_text_node(label)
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
        .text_nodes()
        .filter(|(_, text)| *text == "General")
        .filter_map(|(id, _)| mounted.abs_rect(id).map(|r| r.1))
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

    // 8. Search by machine name (`devpc`) matches remote General conversation and omits This Mac
    //    (after the 120ms debounce window elapses; clearing flushes immediately at 0ms).
    mounted.press(&mut core, &clock, MOBILE_CHATS_SEARCH_DEVPC)?;
    clock.advance_to(clock.now() + Duration::from_millis(150));
    mounted.pump(&mut core, &clock);
    ensure!(
        mounted.exact_text_node("DEVPC").is_some()
            && mounted.exact_text_node("General Sync Check").is_some()
            && mounted.exact_text_node("THIS MAC").is_none()
            && mounted.exact_text_node("Local General Check").is_none(),
        "searching by machine name 'devpc' must match devpc General conversations and omit non-matching machines"
    );
    mounted.press(&mut core, &clock, MOBILE_CHATS_SEARCH_CLEAR)?;

    // 9. Non-RPC / Gallery mode remote General creation stamps entity_hosts="devpc" and opens with "General · devpc".
    let devpc_gen_btn = canban_ui::chats::general_create_button_label("devpc");
    mounted.press(&mut core, &clock, &devpc_gen_btn)?;
    ensure!(
        mounted.contains_text("General · devpc"),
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
    acp_runtime_hosts: Vec<String>,
    tab: MobileTab,
    stack: Vec<MobileRoute>,
    tab_stacks: [Vec<MobileRoute>; 3],
    operation_error: String,
    creating_global: bool,
    creating_op_general: bool,
}

type NewConvDriver = SimPropHandle<NewConvDriverInner>;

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
const NEW_CONV_SWITCH_CHATS: &str = "New conv probe switch chats";
const NEW_CONV_POP: &str = "New conv probe pop";
const NEW_CONV_CREATE_UNQUALIFIED_GLOBAL: &str = "New conv probe unqualified global";
const NEW_CONV_CREATE_EMPTY_SCOPE: &str = "New conv probe empty scope";

#[component]
fn MobileNewConvProbe(props: MobileNewConvProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let driver = props.driver.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    let rpc_driver = driver.0.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(42),
        move |method, params, _project| {
            let (tx, rx) = oneshot::channel();
            if method == "acp.runtimes.list" {
                let host = params["host_id"].as_str().unwrap_or("").to_owned();
                rpc_driver.lock().unwrap().acp_runtime_hosts.push(host);
                let _ = tx.send(Ok(json!({
                    "default_acp_agent": "agy",
                    "runtimes": [],
                })));
            } else {
                rpc_driver
                    .lock()
                    .unwrap()
                    .requests
                    .push_back(PendingRpcCall {
                        method: method.to_owned(),
                        params,
                        response: tx,
                    });
            }
            async move { rx.await? }
        },
    );
    let state = MobileState::new();
    let snapshot: Snapshot =
        serde_json::from_value(props.snapshot.get_untracked()).expect("simulated snapshot");
    let op_host_for_effect = canban_ui::chats::state::operating_host_id_from_snapshot(&snapshot);
    let hosts = snapshot.client.host_summaries.values().cloned().collect();
    batch(move || {
        ui.runtime_clock.set(now_ms);
        ui.apply_hosts(hosts);
        ui.snapshot.set(snapshot);
    });

    let observe_driver = driver.0.clone();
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
                .label(NEW_CONV_SWITCH_CHATS)
                .on_press(move |_: &()| state.select_tab(MobileTab::Chats)),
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
    snap.client.host_summaries.insert(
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
    snap.client.host_summaries.insert(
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
        .client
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
        mounted.exact_text_node("LOCAL").is_none()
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
        driver.0.lock().unwrap().requests.pop_front().context(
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
        let st = driver.0.lock().unwrap();
        ensure!(
            st.creating_global && st.creating_op_general,
            "unqualified GLOBAL_PROJECT_ID on remote-only client must mark both GLOBAL_PROJECT_ID and general_scope_for_host(op_host) as creating (global={}, op={})",
            st.creating_global,
            st.creating_op_general
        );
    }
    ensure!(
        mounted.exact_text_node("LOCAL").is_none(),
        "in-flight unqualified GLOBAL_PROJECT_ID on remote-only client must NOT spawn phantom LOCAL machine"
    );
    // Empty-string scope must dedup silently while in flight.
    mounted.press(&mut core, &clock, NEW_CONV_CREATE_EMPTY_SCOPE)?;
    ensure!(
        driver.0.lock().unwrap().requests.is_empty(),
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
        let st = driver.0.lock().unwrap();
        ensure!(
            !st.creating_global && !st.creating_op_general,
            "completing unqualified GLOBAL_PROJECT_ID must clear creating state"
        );
    }
    ensure!(
        mounted.exact_text_node("LOCAL").is_none(),
        "completed unqualified GLOBAL_PROJECT_ID on remote-only client must NOT spawn phantom LOCAL machine"
    );

    // 2. Tap operating machine General `+`: opens optimistic Chat immediately at t=0ms on
    //    MobileTab::Chats (passing client-chosen `thread_id`), and switching to Board mid-RPC
    //    must NOT yank the user back off Board or pollute Board's stack when the RPC resolves.
    mounted.press(&mut core, &clock, &primary_gen_btn)?;
    let call = driver
        .0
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
    let client_bare_tid = call.params["thread_id"]
        .as_str()
        .context("tapping New conversation must pass client-chosen 'thread_id'")?
        .to_owned();
    ensure!(
        call.params["project_id"] == json!(GLOBAL_PROJECT_ID)
            && call.params["host_id"] == json!(op_host)
            && client_bare_tid.starts_with("thread:conv-"),
        "expected project_id={GLOBAL_PROJECT_ID} + host_id={op_host} + thread_id='thread:conv-...', got {}",
        call.params
    );
    let expected_opt_tid = qualify_host_id(&op_host, &client_bare_tid);
    {
        let st = driver.0.lock().unwrap();
        ensure!(
            st.tab == MobileTab::Chats
                && st.stack
                    == vec![MobileRoute::Chat {
                        thread_id: expected_opt_tid.clone()
                    }],
            "tapping General (+) must immediately navigate to optimistic Chat on MobileTab::Chats, got tab={:?} stack={:?}",
            st.tab,
            st.stack
        );
    }

    mounted.press(&mut core, &clock, NEW_CONV_SWITCH_BOARD)?;
    let conv_id = client_bare_tid
        .strip_prefix("thread:")
        .unwrap_or("conv-mobile-new-1");
    let created_thread = ChatThread {
        id: expected_opt_tid.clone(),
        owner: ThreadOwner::conversation(conv_id, GLOBAL_PROJECT_ID),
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
        let st = driver.0.lock().unwrap();
        ensure!(
            st.tab == MobileTab::Board,
            "chat.thread.create completion must NOT yank user away from MobileTab::Board after mid-RPC tab switch, got {:?}",
            st.tab
        );
        ensure!(
            st.tab_stacks[MobileTab::Chats.index() as usize]
                == vec![MobileRoute::Chat {
                    thread_id: expected_opt_tid.clone()
                }],
            "expected MobileRoute::Chat preserved on Chats tab stack, got {:?}",
            st.tab_stacks[MobileTab::Chats.index() as usize]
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

    // Switch back to Chats and pop to Chats root before testing remote & error paths.
    mounted.press(&mut core, &clock, NEW_CONV_SWITCH_CHATS)?;
    mounted.press(&mut core, &clock, NEW_CONV_POP)?;

    // 2b. Remote online empty machine General `+` sends project_id="__global" + host_id="z-empty-remote"
    //     and opens chat detail with "General · Remote Box" attribution.
    mounted.press(&mut core, &clock, &remote_online_btn)?;
    let call_remote = driver
        .0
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
        mounted.contains_text("General · Remote Box"),
        "remote General chat detail header must show 'General · Remote Box'"
    );
    ensure!(
        driver
            .0
            .lock()
            .unwrap()
            .acp_runtime_hosts
            .iter()
            .any(|h| h == "z-empty-remote"),
        "opening remote General chat must trigger host-scoped acp.runtimes.list for 'z-empty-remote'"
    );
    mounted.press(&mut core, &clock, NEW_CONV_POP)?;

    // 2c. Offline remote machine General `+` uses offline local-intent queuing: dispatches
    //     chat.thread.create with project_id="__global" + host_id="z-offline-b" and opens the
    //     synthetic offline thread with "General · Offline Box" attribution without error.
    mounted.press(&mut core, &clock, &remote_offline_btn)?;
    let call_offline_remote = driver
        .0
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
        let st = driver.0.lock().unwrap();
        ensure!(
            st.operation_error.is_empty(),
            "offline-queued remote General (+) must not set operation_error, got {:?}",
            st.operation_error
        );
    }
    ensure!(
        mounted.contains_text("General · Offline Box"),
        "offline-queued remote General chat detail header must show 'General · Offline Box'"
    );
    mounted.press(&mut core, &clock, NEW_CONV_POP)?;

    // 3. Offline/minimal `Ok` response without replacement `thread.id` preserves the optimistic
    //    client-ID Chat route cleanly without clobbering navigation or setting an error.
    mounted.press(&mut core, &clock, &primary_gen_btn)?;
    let call_minimal = driver
        .0
        .lock()
        .unwrap()
        .requests
        .pop_front()
        .context("second New conversation tap must dispatch chat.thread.create")?;
    let minimal_opt_tid = qualify_host_id(
        &op_host,
        call_minimal.params["thread_id"]
            .as_str()
            .context("second tap missing thread_id")?,
    );
    let _ = call_minimal.response.send(Ok(json!({ "thread": {} })));
    mounted.pump(&mut core, &clock);
    {
        let st = driver.0.lock().unwrap();
        ensure!(
            st.stack
                == vec![MobileRoute::Chat {
                    thread_id: minimal_opt_tid
                }],
            "minimal Ok response without replacement thread.id must keep optimistic Chat open, got {:?}",
            st.stack
        );
        ensure!(
            st.operation_error.is_empty(),
            "minimal Ok response must not set operation_error, got {:?}",
            st.operation_error
        );
    }
    mounted.press(&mut core, &clock, NEW_CONV_POP)?;

    // 4. Genuine RPC error rolls back the empty optimistic thread, pops Chat route, and surfaces error.
    mounted.press(&mut core, &clock, &primary_gen_btn)?;
    let call_err = driver
        .0
        .lock()
        .unwrap()
        .requests
        .pop_front()
        .context("third New conversation tap must dispatch chat.thread.create")?;
    {
        let st = driver.0.lock().unwrap();
        ensure!(
            matches!(st.stack.last(), Some(MobileRoute::Chat { .. })),
            "tapping General (+) must optimistically open Chat before RPC settles, got {:?}",
            st.stack
        );
    }
    let _ = call_err
        .response
        .send(Err(anyhow::anyhow!("simulated WAN timeout")));
    mounted.pump(&mut core, &clock);
    {
        let st = driver.0.lock().unwrap();
        ensure!(
            st.stack.is_empty(),
            "failed chat.thread.create must roll back empty optimistic thread and pop Chat route, got {:?}",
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
    if let Some(first_host) = snapshot.client.host_summaries.values_mut().next() {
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

fn verify_mobile_create_card_flow(now_ms: u64, base_snapshot: &Snapshot) -> Result<()> {
    use canban_ui::mobile::{DeepLinkTarget, MobileSheet};
    type CreateRpcReq = (&'static str, Value, String, oneshot::Sender<Result<Value>>);
    type BoardAction = Box<dyn FnOnce(Ui, MobileState) + Send>;

    #[derive(Default)]
    struct BoardCreateDriverState {
        next: Option<BoardAction>,
        requests: VecDeque<CreateRpcReq>,
    }
    type BoardCreateDriver = SimPropHandle<BoardCreateDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct MobileBoardCreateProbeProps {
        #[prop(default)]
        snapshot: Prop<Value>,
        #[prop(default)]
        now_ms: Prop<u64>,
        #[prop(default)]
        project_id: Prop<String>,
        #[prop(default)]
        driver: Prop<BoardCreateDriver>,
    }

    #[component]
    fn MobileBoardCreateProbe(props: MobileBoardCreateProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let now_ms = props.now_ms.get_untracked();
        let driver = props.driver.get_untracked();
        let ui = Ui::with_clock(move || now_ms);
        let state = MobileState::new();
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
            serde_json::from_value(props.snapshot.get_untracked()).expect("board create snapshot");
        let hosts = snapshot.client.host_summaries.values().cloned().collect();
        let pid = props.project_id.get_untracked();
        batch(move || {
            ui.runtime_clock.set(now_ms);
            ui.apply_hosts(hosts);
            ui.project.set(pid);
            ui.snapshot.set(snapshot);
            ui.snapshot_ready.set(true);
            state.board_stage.set("develop".into());
            state.select_tab(MobileTab::Board);
        });

        view()
            .size_full()
            .child(
                view()
                    .absolute()
                    .label("__board_create_act")
                    .on_press(move |_: &()| {
                        let action = driver
                            .lock()
                            .next
                            .take()
                            .expect("queued mobile board action");
                        action(ui, state);
                    }),
            )
            .child(mobile::screen(ui, state))
    }

    // Build a deterministic 2-project snapshot with standard stages including "develop" and "review".
    let mut snap = base_snapshot.clone();
    let base_proj = snap
        .projects
        .first()
        .context("mobile create card flow requires a project")?
        .clone();
    let mut proj_a = base_proj.clone();
    proj_a.id = "mob-create-proj-a".into();
    proj_a.name = "Mobile Alpha".into();
    proj_a.workflow = canban_types::Workflow::default();
    let mut proj_b = base_proj;
    proj_b.id = "mob-create-proj-b".into();
    proj_b.name = "Mobile Beta".into();
    proj_b.workflow = canban_types::Workflow::default();
    snap.projects = vec![proj_a.clone(), proj_b.clone()];
    snap.cards.clear();
    let host_id = snap
        .client
        .host_summaries
        .keys()
        .next()
        .cloned()
        .unwrap_or_else(|| "local".into());
    snap.client
        .entity_hosts
        .insert(proj_a.id.clone(), host_id.clone());
    snap.client
        .entity_hosts
        .insert(proj_b.id.clone(), host_id.clone());

    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _time = clock.enter();
    let _rt = runtime.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(412.), px(915.)));
    core.set_components(nsh_base::registry());
    let driver = BoardCreateDriver::default();
    let cap = driver.clone();
    let snap_val = json!(snap);
    let pid_a = proj_a.id.clone();
    let pid_a_prop = pid_a.clone();
    core.mount_root(&Root::new::<MobileBoardCreateProbe>(move || {
        MobileBoardCreateProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            project_id: pid_a_prop.clone().into(),
            driver: cap.clone().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock);

    let act =
        |core: &mut Core<ApproxTextEngine>, mounted: &mut Mounted, f: BoardAction| -> Result<()> {
            driver.lock().next.replace(f);
            mounted.press(core, &clock, "__board_create_act")
        };
    type ObservedBoardState = (
        bool,
        Option<MobileSheet>,
        Vec<MobileRoute>,
        MobileTab,
        String,
        String,
        String,
        String,
    );
    let read_state =
        |core: &mut Core<ApproxTextEngine>, mounted: &mut Mounted| -> Result<ObservedBoardState> {
            let out = Arc::new(Mutex::new(None));
            let slot = out.clone();
            act(
                core,
                mounted,
                Box::new(move |ui, st| {
                    slot.lock().unwrap().replace((
                        ui.is_mobile_shell(),
                        st.sheet.get_untracked(),
                        st.stack.get_untracked(),
                        st.tab.get_untracked(),
                        st.board_stage.get_untracked(),
                        ui.project.get_untracked(),
                        ui.card.get_untracked(),
                        ui.toast.get_untracked(),
                    ));
                }),
            )?;
            let res = out
                .lock()
                .unwrap()
                .take()
                .context("missing observed state")?;
            Ok(res)
        };
    let press_text_ancestor =
        |core: &mut Core<ApproxTextEngine>, mounted: &mut Mounted, label: &str| -> Result<()> {
            let text_id = mounted
                .exact_text_node(label)
                .with_context(|| format!("missing text node {label:?}"))?;
            let mut cur = Some(text_id);
            let mut target = None;
            while let Some(id) = cur {
                if mounted
                    .nodes
                    .get(&id)
                    .is_some_and(|n| n.events.contains(EventKind::Press))
                {
                    target = Some(id);
                    break;
                }
                cur = mounted.parent_of(id);
            }
            let press_id =
                target.with_context(|| format!("no press ancestor for text {label:?}"))?;
            ensure!(
                core.component_event(press_id, EventKind::Press, &EventPayload::None),
                "press failed on {label:?}"
            );
            mounted.pump(core, &clock);
            Ok(())
        };

    // 1. Viewing "develop" stage -> tap "New Card" -> initial stage defaults to "develop".
    mounted.press(&mut core, &clock, "New Card")?;
    let title_input = mounted
        .input_configs()
        .find_map(|(id, cfg)| (cfg.placeholder == "Card title").then_some(id))
        .context("missing Card title input in CreateCard sheet")?;
    ensure!(
        core.component_event(
            title_input,
            EventKind::ChangeText,
            &EventPayload::Text {
                text: "Ship Mobile Board Fix".into(),
                count: 1,
            },
        ),
        "Card title input rejected text"
    );
    mounted.pump(&mut core, &clock);

    // 2. Submit -> closes sheet immediately at t=0ms without blocking on "Creating…",
    //    shows optimistic card immediately on Board, and dispatches `card.create` concurrently.
    press_text_ancestor(&mut core, &mut mounted, "Create Card")?;
    ensure!(
        !mounted.has_text("Creating…"),
        "Create Card must NOT block on 'Creating…'; sheet must close immediately with optimistic card"
    );
    let (_, sheet_t0, stack_t0, tab_t0, board_stage_t0, _, _, _) =
        read_state(&mut core, &mut mounted)?;
    ensure!(
        sheet_t0.is_none()
            && stack_t0.is_empty()
            && tab_t0 == MobileTab::Board
            && board_stage_t0 == "develop",
        "CreateCard sheet must close immediately at t=0ms on Board: sheet={sheet_t0:?} stack={stack_t0:?} tab={tab_t0:?} stage={board_stage_t0:?}"
    );
    ensure!(
        mounted.has_text("Ship Mobile Board Fix"),
        "optimistic card 'Ship Mobile Board Fix' must be immediately visible on Board at t=0ms before RPC completes"
    );
    let create_req = {
        let mut st = driver.lock();
        let q = &mut st.requests;
        ensure!(
            q.len() == 1,
            "expected exactly 1 RPC on Create Card submit, got {}",
            q.len()
        );
        q.pop_front().unwrap()
    };
    ensure!(
        create_req.0 == "card.create"
            && create_req.1["stage"] == "develop"
            && create_req.1["title"] == "Ship Mobile Board Fix"
            && create_req.1["project_id"] == pid_a,
        "unexpected card.create payload: {} {}",
        create_req.0,
        create_req.1
    );

    // 3. Resolve with Card JSON -> stays on Board, no desktop leak, zero timeline.list RPCs,
    //    card #42 visible on Board, toast "Created Card #42".
    let created_card_id = "card-mobile-created-42".to_owned();
    let created_card_json = json!({
        "id": created_card_id,
        "project_id": pid_a,
        "number": 42,
        "title": "Ship Mobile Board Fix",
        "body": "Stay on board after create",
        "stage": "develop",
        "revision": 1,
        "created_at": now_ms,
    });
    let _ = create_req.3.send(Ok(created_card_json));
    mounted.pump(&mut core, &clock);

    let stray_rpcs: Vec<&'static str> = driver.lock().requests.drain(..).map(|r| r.0).collect();
    ensure!(
        !stray_rpcs.contains(&"timeline.list"),
        "Mobile card.create leaked desktop open_card and dispatched timeline.list: {stray_rpcs:?}"
    );
    let (is_mobile, sheet, stack, tab, board_stage, project, ui_card, toast) =
        read_state(&mut core, &mut mounted)?;
    ensure!(
        is_mobile
            && sheet.is_none()
            && stack.is_empty()
            && tab == MobileTab::Board
            && board_stage == "develop"
            && ui_card.is_empty()
            && toast == "Created Card #42",
        "unexpected post-create state: mobile={is_mobile} sheet={sheet:?} stack={stack:?} tab={tab:?} stage={board_stage:?} proj={project:?} ui_card={ui_card:?} toast={toast:?}"
    );
    ensure!(
        mounted.has_text("#42") && mounted.has_text("Ship Mobile Board Fix"),
        "created Card #42 must render immediately on the Board"
    );

    // 4. Mid-RPC sheet dismiss + tab switch -> must not close unrelated sheet or push onto wrong tab.
    mounted.press(&mut core, &clock, "New Card")?;
    let title_input_2 = mounted
        .input_configs()
        .find_map(|(id, cfg)| (cfg.placeholder == "Card title").then_some(id))
        .context("missing Card title input on second CreateCard sheet")?;
    ensure!(
        core.component_event(
            title_input_2,
            EventKind::ChangeText,
            &EventPayload::Text {
                text: "Mid-RPC Race Card".into(),
                count: 1,
            },
        ),
        "second Card title input rejected text"
    );
    mounted.pump(&mut core, &clock);
    press_text_ancestor(&mut core, &mut mounted, "Create Card")?;
    let create_req_2 = driver
        .lock()
        .requests
        .pop_front()
        .context("expected second card.create RPC")?;
    ensure!(create_req_2.0 == "card.create");

    // Dismiss CreateCard, switch to Settings, and open unrelated ThemePicker sheet while RPC is in flight.
    act(
        &mut core,
        &mut mounted,
        Box::new(|_, st| {
            st.close_sheet();
            st.select_tab(MobileTab::Settings);
            st.open_sheet(MobileSheet::ThemePicker);
        }),
    )?;
    let _ = create_req_2.3.send(Ok(json!({
        "id": "card-mobile-created-43",
        "project_id": pid_a,
        "number": 43,
        "title": "Mid-RPC Race Card",
        "body": "",
        "stage": "develop",
        "revision": 1,
        "created_at": now_ms,
    })));
    mounted.pump(&mut core, &clock);
    let (_, sheet_race, stack_race, tab_race, _, _, ui_card_race, _) =
        read_state(&mut core, &mut mounted)?;
    ensure!(
        sheet_race == Some(MobileSheet::ThemePicker)
            && tab_race == MobileTab::Settings
            && stack_race.is_empty()
            && ui_card_race.is_empty(),
        "mid-RPC completion must not clobber unrelated sheet/tab/stack: sheet={sheet_race:?} tab={tab_race:?} stack={stack_race:?} ui_card={ui_card_race:?}"
    );

    // 5. Long-press on Board card row opens `MobileSheet::MoveCard` directly on the press_target node,
    //    and moving keeps `board_stage` unchanged with toast "Moved #42 to Review".
    act(
        &mut core,
        &mut mounted,
        Box::new(|_, st| {
            st.close_sheet();
            st.select_tab(MobileTab::Board);
            st.board_stage.set("develop".into());
        }),
    )?;
    let card_title_node = mounted
        .exact_text_node("Ship Mobile Board Fix")
        .context("missing Card #42 title node on Board")?;
    let mut cur = Some(card_title_node);
    let mut card_press_node = None;
    while let Some(id) = cur {
        if mounted
            .nodes
            .get(&id)
            .is_some_and(|n| n.events.contains(EventKind::Press))
        {
            card_press_node = Some(id);
            break;
        }
        cur = mounted.parent_of(id);
    }
    let card_surface_id =
        card_press_node.context("missing press_target ancestor for Board card row")?;
    ensure!(
        mounted
            .nodes
            .get(&card_surface_id)
            .is_some_and(|n| n.events.contains(EventKind::LongPress)),
        "Board card row must attach on_long_press directly onto card_surface (same node as on_press)"
    );
    ensure!(
        core.component_event(card_surface_id, EventKind::LongPress, &EventPayload::None),
        "LongPress event failed on Board card row"
    );
    mounted.pump(&mut core, &clock);
    let (_, sheet_lp, _, _, _, _, _, _) = read_state(&mut core, &mut mounted)?;
    ensure!(
        sheet_lp == Some(MobileSheet::MoveCard(created_card_id.clone())),
        "LongPress on Board card row must open MobileSheet::MoveCard, got {sheet_lp:?}"
    );

    // Move card #42 to "Review" from MoveCard sheet -> stays on "develop" stage + toast "Moved #42 to Review".
    let _ = driver.lock().requests.drain(..);
    let review_text_id = mounted
        .text_nodes()
        .filter_map(|(id, t)| (t == "Review").then_some(id))
        .max()
        .context("missing Review option in MoveCard sheet")?;
    let mut cur = Some(review_text_id);
    let mut review_press_id = None;
    while let Some(id) = cur {
        if mounted
            .nodes
            .get(&id)
            .is_some_and(|n| n.events.contains(EventKind::Press))
        {
            review_press_id = Some(id);
            break;
        }
        cur = mounted.parent_of(id);
    }
    let review_btn = review_press_id.context("missing press target for Review stage row")?;
    ensure!(
        core.component_event(review_btn, EventKind::Press, &EventPayload::None),
        "failed to press Review stage in MoveCard sheet"
    );
    mounted.pump(&mut core, &clock);
    let move_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected card.move RPC from MoveCard sheet")?;
    ensure!(
        move_req.0 == "card.move" && move_req.1["stage"] == "review",
        "unexpected card.move RPC: {} {}",
        move_req.0,
        move_req.1
    );
    let _ = move_req.3.send(Ok(json!({
        "id": created_card_id,
        "project_id": pid_a,
        "number": 42,
        "title": "Ship Mobile Board Fix",
        "body": "Stay on board after create",
        "stage": "review",
        "revision": 2,
        "created_at": now_ms,
    })));
    mounted.pump(&mut core, &clock);
    let (_, sheet_after_move, _, _, stage_after_move, _, _, toast_after_move) =
        read_state(&mut core, &mut mounted)?;
    ensure!(
        sheet_after_move.is_none()
            && stage_after_move == "develop"
            && toast_after_move == "Moved #42 to Review",
        "Board move must keep current board_stage and show toast: sheet={sheet_after_move:?} stage={stage_after_move:?} toast={toast_after_move:?}"
    );

    // 6. Cold-launch `?card=` deep link selects card.project_id + card.stage properly.
    let target = DeepLinkTarget::parse_url("/?card=card-mobile-created-42")
        .context("valid ?card= deep link")?;
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, st| {
            ui.project.set("mob-create-proj-b".into());
            st.board_stage.set("backlog".into());
            st.select_tab(MobileTab::Chats);
            st.navigate_deep_link(ui, target);
        }),
    )?;
    let (_, _, stack_dl, tab_dl, stage_dl, proj_dl, _, _) = read_state(&mut core, &mut mounted)?;
    ensure!(
        proj_dl == pid_a
            && stage_dl == "review"
            && tab_dl == MobileTab::Board
            && matches!(
                stack_dl.last(),
                Some(MobileRoute::Card { card_id, .. }) if card_id == &created_card_id
            ),
        "cold-launch ?card= deep link must select card project_id & stage: proj={proj_dl:?} stage={stage_dl:?} tab={tab_dl:?} stack={stack_dl:?}"
    );

    // 7. Round 2 client-chosen ID on CreateCard: tapping the optimistic card BEFORE the
    //    `card.create` RPC resolves opens `MobileRoute::Card` immediately and stays valid
    //    in place across server commit (same ID, zero duplicates, live server fields).
    let pid_a_for_cid = pid_a.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, st| {
            st.pop();
            st.close_sheet();
            ui.project.set(pid_a_for_cid);
            st.board_stage.set("develop".into());
            st.select_tab(MobileTab::Board);
        }),
    )?;
    let _ = driver.lock().requests.drain(..);

    mounted.press(&mut core, &clock, "New Card")?;
    let title_input_cid = mounted
        .input_configs()
        .find_map(|(id, cfg)| (cfg.placeholder == "Card title").then_some(id))
        .context("missing Card title input for client-chosen ID create check")?;
    ensure!(
        core.component_event(
            title_input_cid,
            EventKind::ChangeText,
            &EventPayload::Text {
                text: "Client ID Instant Open Card".into(),
                count: 1,
            },
        ),
        "client-ID Card title input rejected text"
    );
    mounted.pump(&mut core, &clock);
    press_text_ancestor(&mut core, &mut mounted, "Create Card")?;

    let cid_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected card.create RPC for client-chosen ID check")?;
    ensure!(
        cid_req.0 == "card.create",
        "expected card.create RPC, got {}",
        cid_req.0
    );
    let raw_client_id = cid_req.1["id"]
        .as_str()
        .context("card.create must include client-chosen 'id' param")?
        .to_owned();
    ensure!(
        !raw_client_id.is_empty() && !raw_client_id.starts_with("optimistic-card-"),
        "card.create client-chosen id must be a real card ID (not optimistic-card-*), got {raw_client_id:?}"
    );
    let expected_card_id = if !host_id.is_empty() && host_id != "local" {
        qualify_host_id(&host_id, &raw_client_id)
    } else {
        raw_client_id.clone()
    };

    // Tap the optimistic card immediately BEFORE `card.create` resolves.
    ensure!(
        mounted.has_text("Client ID Instant Open Card"),
        "optimistic client-ID card must render on Board immediately at t=0ms"
    );
    press_text_ancestor(&mut core, &mut mounted, "Client ID Instant Open Card")?;
    let (_, _, stack_pre_commit, _, _, _, _, _) = read_state(&mut core, &mut mounted)?;
    ensure!(
        matches!(
            stack_pre_commit.last(),
            Some(MobileRoute::Card { card_id, .. }) if card_id == &expected_card_id
        ),
        "tapping optimistic card before RPC commit must immediately open MobileRoute::Card {{ card_id: {expected_card_id:?} }}, got {stack_pre_commit:?}"
    );
    ensure!(
        mounted.contains_text("Client ID Instant Open Card")
            && !mounted.contains_text("Card not found"),
        "optimistic MobileRoute::Card must render card title cleanly before server commit"
    );

    // Resolve `card.create` with the same client-chosen ID + server-assigned number/body.
    let _ = cid_req.3.send(Ok(json!({
        "id": expected_card_id,
        "project_id": pid_a,
        "number": 44,
        "title": "Client ID Instant Open Card",
        "body": "Server committed card body",
        "stage": "develop",
        "revision": 1,
        "created_at": now_ms,
    })));
    mounted.pump(&mut core, &clock);

    let (_, _, stack_post_commit, _, _, _, _, _) = read_state(&mut core, &mut mounted)?;
    ensure!(
        matches!(
            stack_post_commit.last(),
            Some(MobileRoute::Card { card_id, .. }) if card_id == &expected_card_id
        ),
        "open MobileRoute::Card must stay valid on the same card_id across server commit, got {stack_post_commit:?}"
    );
    ensure!(
        mounted.contains_text("Client ID Instant Open Card")
            && mounted.contains_text("#44")
            && mounted.contains_text("Server committed card body")
            && !mounted.contains_text("Card not found"),
        "open MobileRoute::Card must seamlessly reflect server-committed #44 and body"
    );
    let matching_card_count = Arc::new(Mutex::new(0usize));
    let count_slot = matching_card_count.clone();
    let expected_card_id_check = expected_card_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            let count = ui.snapshot.with_untracked(|s| {
                s.cards
                    .iter()
                    .filter(|c| c.id == expected_card_id_check && c.number == 44)
                    .count()
            });
            *count_slot.lock().unwrap() = count;
        }),
    )?;
    ensure!(
        *matching_card_count.lock().unwrap() == 1,
        "expected exactly 1 committed card with id={expected_card_id:?} and number=44 (zero duplicates)"
    );

    record_coverage_hit("mobile_ui.create_card_client_id_open_and_commit");
    record_coverage_hit("mobile_ui.create_card_stays_on_board_verified");
    Ok(())
}

fn verify_mobile_offline_empty_acp_runtimes_composer(
    now_ms: u64,
    base_snapshot: &Snapshot,
) -> Result<()> {
    use canban_types::{SyncAction, SyncItemView};
    use canban_ui::backend::{BackendEvent, UiBackend};
    use std::path::PathBuf;
    use tokio::sync::mpsc;

    struct OfflineComposerBackend;
    impl UiBackend for OfflineComposerBackend {
        fn call_routed(&self, method: &str, _params: Value, _proj: Option<&str>) -> Result<Value> {
            Err(anyhow::anyhow!("host offline ({method})"))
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
            Vec::new()
        }
        fn sync_action(
            &self,
            _host_id: &str,
            _mutation_id: &str,
            _action: SyncAction,
        ) -> Result<()> {
            Ok(())
        }
        fn capabilities(&self) -> canban_client::ClientCapabilities {
            canban_client::ClientCapabilities::mobile()
        }
        fn on_foreground(&self) {}
        fn remote_client(&self) -> Option<Arc<canban_client::RemoteClient>> {
            None
        }
    }

    type OfflineRpcReq = (&'static str, Value, String, oneshot::Sender<Result<Value>>);
    type OfflineAction = Box<dyn FnOnce(Ui, MobileState) + Send>;

    #[derive(Default)]
    struct OfflineComposerDriverState {
        next: Option<OfflineAction>,
        requests: VecDeque<OfflineRpcReq>,
    }
    type OfflineComposerDriver = SimPropHandle<OfflineComposerDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct MobileOfflineComposerProbeProps {
        #[prop(default)]
        snapshot: Prop<Value>,
        #[prop(default)]
        now_ms: Prop<u64>,
        #[prop(default)]
        driver: Prop<OfflineComposerDriver>,
    }

    #[component]
    fn MobileOfflineComposerProbe(props: MobileOfflineComposerProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let now_ms = props.now_ms.get_untracked();
        let driver = props.driver.get_untracked();
        let ui = Ui::with_clock(move || now_ms);
        ui.set_backend(Arc::new(OfflineComposerBackend));
        let state = MobileState::new();
        let req_driver = driver.clone();
        ui.set_rpc_dispatcher(
            canban_types::deterministic_id_gen(2026),
            move |method, params, project| {
                let (tx, rx) = oneshot::channel();
                if method == "acp.runtimes.list" {
                    let _ = tx.send(Err(anyhow::anyhow!("host offline")));
                } else {
                    req_driver
                        .lock()
                        .requests
                        .push_back((method, params, project, tx));
                }
                async move { rx.await? }
            },
        );
        let snapshot: Snapshot =
            serde_json::from_value(props.snapshot.get_untracked()).expect("offline composer snap");
        let hosts = snapshot.client.host_summaries.values().cloned().collect();
        batch(move || {
            ui.runtime_clock.set(now_ms);
            ui.runtimes.set(Vec::new());
            ui.chats.acp_runtimes.set(AcpRuntimesState {
                default_acp_agent: String::new(),
                runtimes: Vec::new(),
                loading: false,
                loaded: true,
                error: String::new(),
            });
            ui.chats.acp_runtimes_by_host.set(BTreeMap::new());
            ui.apply_hosts(hosts);
            ui.snapshot.set(snapshot);
            ui.snapshot_ready.set(true);
            ui.chats.threads.update(|map| {
                map.insert(
                    MAIN_THREAD_ID.to_owned(),
                    ThreadMessagesState {
                        messages: Vec::new(),
                        loading: false,
                        initialized: true,
                        highwater_sequence: 0,
                        has_more_before: false,
                        loading_older: false,
                        error: String::new(),
                    },
                );
            });
            state.push_chat(MAIN_THREAD_ID.to_owned());
        });

        view()
            .size_full()
            .child(
                view()
                    .absolute()
                    .label("__offline_composer_act")
                    .on_press(move |_: &()| {
                        let action = driver
                            .lock()
                            .next
                            .take()
                            .expect("queued offline composer action");
                        action(ui, state);
                    }),
            )
            .child(mobile::screen(ui, state))
    }

    let mut snap = base_snapshot.clone();
    snap.client.host_summaries.clear();
    let offline_local_host = HostSummary {
        id: "local".into(),
        name: "Local".into(),
        is_local: true,
        transport_label: "local".into(),
        endpoint_label: "local".into(),
        ssh_target: None,
        server_id: None,
        server_pubkey_fingerprint: None,
        connection: HostConnectionState::Offline {
            error: "network offline".into(),
            cached_at: Some(now_ms),
        },
        active_agents: 0,
        max_agents: 4,
        project_count: snap.projects.len(),
        reconnect_count: 1,
        last_synced_at: Some(now_ms),
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    };
    snap.client
        .host_summaries
        .insert("local".into(), offline_local_host.clone());
    snap.client
        .entity_hosts
        .insert(MAIN_THREAD_ID.to_owned(), "local".into());
    snap.client
        .entity_hosts
        .insert(MAIN_BOT_ID.to_owned(), "local".into());
    if !snap.chat_threads.iter().any(|t| t.id == MAIN_THREAD_ID) {
        snap.chat_threads.push(ChatThreadSummary {
            id: MAIN_THREAD_ID.to_owned(),
            owner: ThreadOwner::Bot {
                bot_id: MAIN_BOT_ID.to_owned(),
            },
            scope_id: None,
            bot_id: Some(MAIN_BOT_ID.to_owned()),
            title: "Canban".to_owned(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: true,
            last_message_at: now_ms,
            last_sequence: 0,
            last_read_sequence: 0,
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
    }
    if let Some(main_bot) = snap.bots.iter_mut().find(|b| b.id == MAIN_BOT_ID) {
        main_bot.enabled = true;
    } else {
        let main_bot: Bot = serde_json::from_value(json!({
            "id": MAIN_BOT_ID,
            "slug": "main",
            "name": "Canban",
            "scope": "global",
            "enabled": true,
            "created_at": now_ms,
            "updated_at": now_ms,
        }))?;
        snap.bots.push(main_bot);
    }

    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _time = clock.enter();
    let _rt = runtime.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(412.), px(915.)));
    core.set_components(nsh_base::registry());
    let driver = OfflineComposerDriver::default();
    let cap = driver.clone();
    let snap_val = json!(snap);
    core.mount_root(&Root::new::<MobileOfflineComposerProbe>(move || {
        MobileOfflineComposerProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            driver: cap.clone().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock);

    let act = |core: &mut Core<ApproxTextEngine>,
               mounted: &mut Mounted,
               f: OfflineAction|
     -> Result<()> {
        driver.lock().next.replace(f);
        mounted.press(core, &clock, "__offline_composer_act")
    };

    // Case 1: Host is Offline with empty `acp_runtimes` (loaded=true, runtimes=[]) ->
    //         Chat composer MUST remain mounted and usable (NO "No ACP Runtime detected" block!).
    let composer_root = mounted
        .node("Chat composer")
        .context("offline empty acp_runtimes must keep 'Chat composer' mounted")?;
    ensure!(
        !mounted.contains_text("No Agent Runtime detected"),
        "offline empty acp_runtimes must keep Chat composer usable instead of showing 'No Agent Runtime detected'"
    );
    let composer_input = mounted
        .input_configs()
        .map(|(id, _)| id)
        .find(|&id| mounted.ancestors(id).any(|n| n == composer_root))
        .context(
            "missing composer text input under 'Chat composer' when offline with empty acp_runtimes",
        )?;
    ensure!(
        core.component_event(
            composer_input,
            EventKind::ChangeText,
            &EventPayload::Text {
                text: "Offline draft with empty runtimes".into(),
                count: 1,
            },
        ),
        "offline composer input rejected text"
    );
    mounted.pump(&mut core, &clock);
    let _ = driver.lock().requests.drain(..);
    mounted.press(&mut core, &clock, "Send")?;
    let sent_chat_rpc = driver.lock().requests.iter().any(|(m, params, _, _)| {
        *m == "chat.send" && params["text"] == "Offline draft with empty runtimes"
    });
    ensure!(
        sent_chat_rpc,
        "pressing Send in offline empty-acp_runtimes composer must dispatch chat.send"
    );

    // Case 2: Online host with `loaded: false` (cold boot before acp.runtimes.list completes) ->
    //         Chat composer MUST ALSO remain usable!
    let mut online_local_host = offline_local_host;
    online_local_host.connection = HostConnectionState::Connected {
        rtt_ms: 15,
        api_version: 1,
        version: "0.1.0".into(),
        platform: "linux".into(),
    };
    let online_host_for_case2 = online_local_host.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            ui.apply_hosts(vec![online_host_for_case2.clone()]);
            ui.snapshot.update(|s| {
                s.client
                    .host_summaries
                    .insert("local".into(), online_host_for_case2);
            });
            ui.chats.acp_runtimes.set(AcpRuntimesState {
                default_acp_agent: String::new(),
                runtimes: Vec::new(),
                loading: false,
                loaded: false,
                error: String::new(),
            });
            ui.chats.acp_runtimes_by_host.set(BTreeMap::new());
        }),
    )?;
    ensure!(
        mounted.node("Chat composer").is_some()
            && !mounted.contains_text("No Agent Runtime detected"),
        "cold-boot unloaded acp_runtimes (loaded=false) must keep Chat composer usable"
    );

    // Case 3 (anti-vacuity contrast): Online host + `loaded: true` + genuinely empty runtimes ->
    //         shows "No ACP Runtime detected" and hides composer, proving Case 1/2 are non-vacuous.
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            ui.chats.acp_runtimes.set(AcpRuntimesState {
                default_acp_agent: String::new(),
                runtimes: Vec::new(),
                loading: false,
                loaded: true,
                error: String::new(),
            });
            ui.chats.acp_runtimes_by_host.set(BTreeMap::new());
        }),
    )?;
    ensure!(
        mounted.contains_text("No Agent Runtime detected")
            && mounted.node("Chat composer").is_none(),
        "online host with loaded=true and genuinely empty acp_runtimes must show 'No Agent Runtime detected'"
    );

    record_coverage_hit("mobile_ui.offline_empty_acp_runtimes_composer_usable");
    Ok(())
}

fn verify_mobile_web_layout_and_safe_areas(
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
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
        let _time = clock.enter();
        let _rt = runtime.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(w), px(h)));
        core.set_header_heights(nsh_core::NO_NATIVE_HEADER.0, nsh_core::NO_NATIVE_HEADER.1);
        core.set_components(nsh_base::registry());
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
        core.set_environment(env_closed);
        let driver = MobileWebDriver::default();
        let cap = driver.clone();
        let snap_val = json!(snap);
        let pid_prop = pid.clone();
        core.mount_root(&Root::new::<MobileWebProbe>(move || MobileWebProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            project_id: pid_prop.clone().into(),
            driver: cap.clone().into(),
        }));
        let mut mounted = Mounted::default();
        mounted.pump(&mut core, &clock);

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
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
        let _time = clock.enter();
        let _rt = runtime.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(390.), px(844.)));
        core.set_header_heights(nsh_core::NO_NATIVE_HEADER.0, nsh_core::NO_NATIVE_HEADER.1);
        core.set_components(nsh_base::registry());
        let driver = MobileWebDriver::default();
        let cap = driver.clone();
        let snap_val = json!(snap);
        let pid_prop = pid.clone();
        core.mount_root(&Root::new::<MobileWebProbe>(move || MobileWebProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            project_id: pid_prop.clone().into(),
            driver: cap.clone().into(),
        }));
        let mut mounted = Mounted::default();
        mounted.pump(&mut core, &clock);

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

fn verify_mobile_chat_ux_regressions(
    now_ms: u64,
    card_id: &str,
    base_snapshot: &Snapshot,
) -> Result<()> {
    use canban_ui::mobile::CardSegment;
    type MobUxRpcReq = (&'static str, Value, oneshot::Sender<Result<Value>>);
    type MobUxAct = Box<dyn FnOnce(Ui, MobileState) + Send>;

    #[derive(Default)]
    struct MobUxDriverState {
        requests: VecDeque<MobUxRpcReq>,
        sent_log: Vec<(&'static str, Value)>,
        next: Option<MobUxAct>,
    }
    type MobUxDriver = SimPropHandle<MobUxDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct MobUxProps {
        #[prop(default)]
        snapshot: Prop<Value>,
        #[prop(default)]
        now_ms: Prop<u64>,
        #[prop(default)]
        driver: Prop<MobUxDriver>,
    }

    struct MobUxBackend;
    impl canban_ui::backend::UiBackend for MobUxBackend {
        fn call_routed(&self, _method: &str, _params: Value, _proj: Option<&str>) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        fn call_local(&self, _method: &str, _params: Value) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        fn call_all_hosts(&self, _method: &str, _params: Value) -> Vec<(String, Result<Value>)> {
            Vec::new()
        }
        fn merged_snapshot(&self) -> Result<Snapshot> {
            Ok(Snapshot::default())
        }
        fn host_summaries(&self) -> Vec<HostSummary> {
            Vec::new()
        }
        fn config_for_host(&self, _host_id: &str) -> canban_types::Config {
            canban_types::Config::default()
        }
        fn resolve_target_host(&self, _m: &str, _p: &Value, _proj: Option<&str>) -> String {
            "local".to_owned()
        }
        fn subscribe(
            &self,
        ) -> tokio::sync::mpsc::UnboundedReceiver<canban_ui::backend::BackendEvent> {
            tokio::sync::mpsc::unbounded_channel().1
        }
    }

    #[component]
    fn MobUxProbe(props: MobUxProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let snap: Snapshot = serde_json::from_value(props.snapshot.get_untracked()).unwrap();
        let now_ms = props.now_ms.get_untracked();
        let driver = props.driver.get_untracked();
        let ui = Ui::with_clock(move || now_ms);
        ui.set_backend(Arc::new(MobUxBackend));
        let rpc_driver = driver.clone();
        ui.set_rpc_dispatcher(
            canban_types::deterministic_id_gen(0x60b1_0001),
            move |method, params, _project| {
                let (tx, rx) = oneshot::channel();
                {
                    let mut st = rpc_driver.lock();
                    st.sent_log.push((method, params.clone()));
                    st.requests.push_back((method, params, tx));
                }
                async move { rx.await? }
            },
        );
        ui.onboarded.set(true);
        ui.snapshot_ready.set(true);
        let hosts: Vec<HostSummary> = snap.client.host_summaries.values().cloned().collect();
        ui.apply_hosts(hosts);
        ui.snapshot.set(snap);
        let state = MobileState::new();
        state.set_web_layout_preview(true);
        let mut runtimes = AcpRuntimesState::fallback_preview();
        runtimes.loaded = true;
        ui.chats.acp_runtimes.set(runtimes);
        view()
            .size_full()
            .relative()
            .child(
                view()
                    .absolute()
                    .label("__mob_ux_act")
                    .on_press(move |_: &()| {
                        let act = driver.lock().next.take();
                        if let Some(f) = act {
                            f(ui, state);
                        }
                    }),
            )
            .child(mobile::screen(ui, state))
    }

    let thread_id = base_snapshot
        .chat_threads
        .iter()
        .find(|t| canban_types::unqualified_entity_id(&t.id) == MAIN_THREAD_ID)
        .map(|t| t.id.clone())
        .unwrap_or_else(|| MAIN_THREAD_ID.to_owned());

    let mut snap = base_snapshot.clone();
    if let Some(t) = snap.chat_threads.iter_mut().find(|t| t.id == thread_id) {
        t.active_acp_state = None;
        t.last_sequence = t.last_sequence.max(1);
    }
    for h in snap.client.host_summaries.values_mut() {
        h.connection = HostConnectionState::Connected {
            rtt_ms: 20,
            api_version: 123,
            version: "sim".to_owned(),
            platform: "linux".to_owned(),
        };
    }
    let (host_id, online_host) = snap
        .client
        .host_summaries
        .iter()
        .next()
        .map(|(k, v)| (k.clone(), v.clone()))
        .context("mobile chat ux fixture missing host_summary")?;

    let make_msg = |seq: u64,
                    sender: &str,
                    sender_kind: ChatSenderKind,
                    status: ChatMessageStatus,
                    parts: Vec<ChatContentPart>,
                    req_key: Option<&str>|
     -> ChatMessage {
        ChatMessage {
            id: format!("mob-ux-msg-{seq}"),
            thread_id: thread_id.clone(),
            sequence: seq,
            client_request_key: req_key.map(str::to_owned),
            sender_kind,
            sender_id: sender.to_owned(),
            profile_id: None,
            external_sender: None,
            parts,
            status,
            created_at: now_ms - (30 - seq) * 1_000,
            updated_at: now_ms - (30 - seq) * 1_000,
        }
    };
    let make_action_card = |id: &str, title: &str, status: &str| -> ChatContentPart {
        ChatContentPart::ActionCard(canban_bots::ActionCard {
            action_id: id.to_owned(),
            kind: "permission".to_owned(),
            title: title.to_owned(),
            body: String::new(),
            status: status.to_owned(),
            options: Vec::new(),
            resource_ref: None,
            payload: json!({}),
        })
    };

    let current_msgs: Arc<Mutex<Vec<ChatMessage>>> = Arc::new(Mutex::new(vec![
        make_msg(
            1,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Mobile initial prompt".to_owned(),
            }],
            None,
        ),
        // Case 1: Superseded empty/whitespace Interrupted -> MUST be omitted.
        make_msg(
            2,
            MAIN_BOT_ID,
            ChatSenderKind::Bot,
            ChatMessageStatus::Interrupted,
            vec![ChatContentPart::Text {
                text: "   \n ".to_owned(),
            }],
            None,
        ),
        make_msg(
            3,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Mobile steer empty".to_owned(),
            }],
            None,
        ),
        // Case 2: Superseded partial Interrupted -> partial text + "Stopped", ZERO Retry/Continue.
        make_msg(
            4,
            MAIN_BOT_ID,
            ChatSenderKind::Bot,
            ChatMessageStatus::Interrupted,
            vec![ChatContentPart::Text {
                text: "Mobile partial before steer".to_owned(),
            }],
            None,
        ),
        make_msg(
            5,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Mobile steer partial".to_owned(),
            }],
            None,
        ),
        // ActionCard terminal states: Approved, Denied, Superseded, Expired (ZERO "Resolved").
        make_msg(
            6,
            MAIN_BOT_ID,
            ChatSenderKind::Bot,
            ChatMessageStatus::Completed,
            vec![
                make_action_card("mob-act-1", "Run tests", "approved"),
                make_action_card("mob-act-2", "Drop DB", "denied"),
                make_action_card("mob-act-3", "Old action", "superseded"),
                make_action_card("mob-act-4", "Stale action", "expired"),
            ],
            None,
        ),
        // Collapsible schedule: and merge_batch: system briefs.
        make_msg(
            7,
            "schedule:nightly-check",
            ChatSenderKind::System,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Nightly check summary\nMOBILE_RAW_SCHEDULE_HIDDEN".to_owned(),
            }],
            None,
        ),
        make_msg(
            8,
            "merge_batch:mb-7",
            ChatSenderKind::System,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Merge batch #7 summary\nMOBILE_RAW_MERGE_HIDDEN".to_owned(),
            }],
            None,
        ),
        // Offline-queued optimistic user message -> renders "Queued" badge.
        {
            let mut q_msg = make_msg(
                9,
                "user",
                ChatSenderKind::User,
                ChatMessageStatus::Completed,
                vec![ChatContentPart::Text {
                    text: "Queued user message".to_owned(),
                }],
                Some("offline-q-key-1"),
            );
            q_msg.id = "optimistic:offline-q-key-1".to_owned();
            q_msg
        },
        // Case 3a: Tail Interrupted with partial content -> "Stopped" + "Continue", NO "Retry".
        make_msg(
            10,
            MAIN_BOT_ID,
            ChatSenderKind::Bot,
            ChatMessageStatus::Interrupted,
            vec![ChatContentPart::Text {
                text: "Mobile tail partial output".to_owned(),
            }],
            None,
        ),
    ]));

    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(390.), px(844.)));
    core.set_components(nsh_base::registry());
    let driver = MobUxDriver::default();
    let snap_val = serde_json::to_value(&snap)?;
    let driver_prop = driver.clone();
    core.mount_root(&Root::new::<MobUxProbe>(move || MobUxProps {
        snapshot: snap_val.clone().into(),
        now_ms: now_ms.into(),
        driver: driver_prop.clone().into(),
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock);

    let drain_rpcs = |driver: &MobUxDriver, msgs_ref: &Arc<Mutex<Vec<ChatMessage>>>| {
        let mut st = driver.lock();
        let q = &mut st.requests;
        while let Some((method, _params, tx)) = q.pop_front() {
            let resp = match method {
                "chat.messages.list" => {
                    let list = msgs_ref.lock().unwrap().clone();
                    json!({ "messages": list, "has_more": false })
                }
                "acp.runtimes.list" => json!({
                    "default_acp_agent": "codex",
                    "runtimes": [{
                        "id": "codex",
                        "name": "Codex",
                        "installed": true,
                        "capabilities": {
                            "models": [{"id": "gpt-5", "name": "GPT-5"}]
                        }
                    }]
                }),
                _ => json!({ "ok": true }),
            };
            let _ = tx.send(Ok(resp));
        }
    };
    let act =
        |core: &mut Core<ApproxTextEngine>, mounted: &mut Mounted, f: MobUxAct| -> Result<()> {
            driver.lock().next.replace(f);
            mounted.press(core, &clock, "__mob_ux_act")
        };

    let tid_push = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |_, st| {
            st.push_chat(tid_push);
        }),
    )?;
    drain_rpcs(&driver, &current_msgs);
    mounted.pump(&mut core, &clock);
    // Mark message 9's client_request_key as offline-queued after initial list hydration
    // (simulating an optimistic offline-queued user bubble).
    let tid_q = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            ui.chats.offline_queued_messages.update(|m| {
                m.entry(tid_q)
                    .or_default()
                    .insert("offline-q-key-1".to_owned());
            });
        }),
    )?;

    let count_text = |mounted: &Mounted, needle: &str| -> usize {
        mounted
            .text_nodes()
            .filter(|(_, t)| t.trim() == needle)
            .count()
    };

    ensure!(
        !mounted.has_text("Interrupted"),
        "Mobile MUST NEVER render legacy 'Interrupted' badge"
    );
    ensure!(
        count_text(&mounted, "Stopped") == 2,
        "Mobile Case 1+2+3a must render exactly 2 'Stopped' badges (Case 1 ghost omitted), got {}",
        count_text(&mounted, "Stopped")
    );
    ensure!(
        mounted.has_text("Mobile partial before steer")
            && mounted.has_text("Mobile tail partial output"),
        "Mobile Case 2 & 3a partial assistant text must be preserved"
    );
    ensure!(
        mounted.node("Continue").is_some() && mounted.node("Retry").is_none(),
        "Mobile Case 3a must render 'Continue' and omit 'Retry'"
    );
    for terminal_label in ["Approved", "Denied", "Superseded", "Expired"] {
        ensure!(
            mounted.has_text(terminal_label),
            "Mobile ActionCard missing accurate terminal state label {terminal_label:?}"
        );
    }
    ensure!(
        !mounted.has_text("Resolved"),
        "Mobile ActionCard must NOT render generic 'Resolved' label"
    );
    ensure!(
        mounted.contains_text("Schedule")
            && mounted.contains_text("Nightly check summary")
            && mounted.contains_text("Merge Batch")
            && mounted.contains_text("Merge batch #7 summary"),
        "Mobile schedule:/merge_batch: collapsed system brief headers/summaries must render"
    );
    ensure!(
        !mounted.contains_text("MOBILE_RAW_SCHEDULE_HIDDEN")
            && !mounted.contains_text("MOBILE_RAW_MERGE_HIDDEN"),
        "Mobile schedule:/merge_batch: system briefs must render collapsed by default"
    );
    ensure!(
        mounted.has_text("Queued"),
        "Mobile offline-queued user message must render 'Queued' badge"
    );

    // State-aware composer placeholder (Idle online) + Continue click preserves draft!
    let composer_id = mounted
        .input_configs()
        .find_map(|(id, cfg)| {
            (cfg.placeholder == "Message, #Task, @agent, /command…").then_some(id)
        })
        .with_context(|| {
            let placeholders: Vec<&str> = mounted
                .input_configs()
                .map(|(_, c)| c.placeholder.as_str())
                .collect();
            format!(
                "Mobile idle online composer must show 'Message, #Task, @agent, /command…' (got placeholders={placeholders:?})"
            )
        })?;
    mounted.set_input_value(composer_id, "Mobile unsent draft");
    ensure!(
        core.component_event(
            composer_id,
            EventKind::ChangeText,
            &EventPayload::Text {
                text: "Mobile unsent draft".to_owned(),
                count: 1,
            },
        ),
        "Mobile composer rejected draft text"
    );
    mounted.pump(&mut core, &clock);
    driver.lock().sent_log.clear();
    mounted.press(&mut core, &clock, "Continue")?;
    drain_rpcs(&driver, &current_msgs);
    mounted.pump(&mut core, &clock);
    let mob_sent_continue = driver.lock().sent_log.iter().any(|(m, p)| {
        *m == "chat.send" && p.get("text").and_then(Value::as_str) == Some("Continue.")
    });
    ensure!(
        mob_sent_continue,
        "Clicking Mobile 'Continue' must dispatch chat.send with text='Continue.', got {:?}",
        driver.lock().sent_log
    );
    ensure!(
        mounted.input_value(composer_id) == Some("Mobile unsent draft"),
        "Clicking Mobile 'Continue' must NOT clobber composer draft, got {:?}",
        mounted.input_value(composer_id)
    );

    // State-aware composer placeholder transitions: Streaming -> "Queue follow-up…", Offline -> "Message (queues offline)…".
    let tid_stream = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            ui.snapshot.update(|s| {
                if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid_stream) {
                    t.active_acp_state = Some(AcpSessionState::Running);
                }
            });
        }),
    )?;
    ensure!(
        mounted
            .input_configs()
            .any(|(_, cfg)| cfg.placeholder == "Queue follow-up…"),
        "Mobile streaming composer must show 'Queue follow-up…' placeholder"
    );
    let mut offline_host = online_host.clone();
    offline_host.connection = HostConnectionState::Offline {
        error: "sim offline".to_owned(),
        cached_at: Some(now_ms),
    };
    let hid_off = host_id.clone();
    let tid_idle = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            ui.apply_hosts(vec![offline_host.clone()]);
            ui.snapshot.update(|s| {
                s.client.host_summaries.insert(hid_off, offline_host);
                if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid_idle) {
                    t.active_acp_state = None;
                }
            });
        }),
    )?;
    ensure!(
        mounted
            .input_configs()
            .any(|(_, cfg)| cfg.placeholder == "Message (queues offline)…"),
        "Mobile offline composer must show 'Message (queues offline)…' placeholder"
    );
    // Restore online host.
    let hid_on = host_id.clone();
    let on_host_restore = online_host.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            ui.apply_hosts(vec![on_host_restore.clone()]);
            ui.snapshot.update(|s| {
                s.client.host_summaries.insert(hid_on, on_host_restore);
            });
        }),
    )?;

    // Case 3b (empty tail Interrupted -> Stopped + Retry) -> then superseded by External turn.
    *current_msgs.lock().unwrap() = vec![
        make_msg(
            1,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Mobile empty stop prompt".to_owned(),
            }],
            None,
        ),
        make_msg(
            2,
            MAIN_BOT_ID,
            ChatSenderKind::Bot,
            ChatMessageStatus::Interrupted,
            Vec::new(),
            None,
        ),
    ];
    let reopen_chat = |core: &mut Core<ApproxTextEngine>,
                       mounted: &mut Mounted,
                       clear_pending: bool|
     -> Result<()> {
        let tid_pop = thread_id.clone();
        act(
            core,
            mounted,
            Box::new(move |ui, st| {
                ui.chats.threads.update(|m| {
                    m.remove(&tid_pop);
                });
                if clear_pending {
                    ui.chats.pending_turns.update(|m| {
                        m.remove(&tid_pop);
                    });
                }
                st.pop();
            }),
        )?;
        let tid_push = thread_id.clone();
        act(
            core,
            mounted,
            Box::new(move |_, st| {
                st.push_chat(tid_push);
            }),
        )
    };
    reopen_chat(&mut core, &mut mounted, true)?;
    drain_rpcs(&driver, &current_msgs);
    mounted.pump(&mut core, &clock);
    ensure!(
        count_text(&mounted, "Stopped") == 1
            && mounted.node("Retry").is_some()
            && mounted.node("Continue").is_none(),
        "Mobile Case 3b (empty tail Interrupted) must show Stopped + Retry (no Continue)"
    );
    current_msgs.lock().unwrap().push(make_msg(
        3,
        "telegram:bob",
        ChatSenderKind::External,
        ChatMessageStatus::Completed,
        vec![ChatContentPart::Text {
            text: "External follow-up".to_owned(),
        }],
        None,
    ));
    reopen_chat(&mut core, &mut mounted, false)?;
    drain_rpcs(&driver, &current_msgs);
    mounted.pump(&mut core, &clock);
    ensure!(
        count_text(&mounted, "Stopped") == 0
            && mounted.node("Retry").is_none()
            && mounted.node("Continue").is_none(),
        "Mobile External follow-up must supersede empty Interrupted row and remove Retry/Continue"
    );

    // Case 4: Failed tail renders "Failed" + "Retry"; once superseded by User turn -> Mobile omits Retry!
    *current_msgs.lock().unwrap() = vec![
        make_msg(
            1,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Mobile failing turn".to_owned(),
            }],
            None,
        ),
        make_msg(
            2,
            MAIN_BOT_ID,
            ChatSenderKind::Bot,
            ChatMessageStatus::Failed,
            vec![ChatContentPart::Text {
                text: "Backend timeout".to_owned(),
            }],
            None,
        ),
    ];
    reopen_chat(&mut core, &mut mounted, false)?;
    drain_rpcs(&driver, &current_msgs);
    mounted.pump(&mut core, &clock);
    ensure!(
        count_text(&mounted, "Failed") >= 1 && mounted.node("Retry").is_some(),
        "Mobile Case 4 tail Failed turn must render 'Failed' + 'Retry'"
    );
    current_msgs.lock().unwrap().push(make_msg(
        3,
        "user",
        ChatSenderKind::User,
        ChatMessageStatus::Completed,
        vec![ChatContentPart::Text {
            text: "User retry manually".to_owned(),
        }],
        None,
    ));
    reopen_chat(&mut core, &mut mounted, false)?;
    drain_rpcs(&driver, &current_msgs);
    mounted.pump(&mut core, &clock);
    ensure!(
        mounted.node("Retry").is_none(),
        "Mobile Case 4 superseded Failed turn must omit 'Retry' button"
    );

    // Mobile Task Card ACP switcher: visible ONLY on CardSegment::Conversation, hidden on CardSegment::Diff.
    let cid_conv = card_id.to_owned();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |_, st| {
            st.pop();
            st.push_card(cid_conv, CardSegment::Conversation);
        }),
    )?;
    drain_rpcs(&driver, &current_msgs);
    mounted.pump(&mut core, &clock);
    ensure!(
        mounted.node("Switch Engine or Model").is_some(),
        "Mobile Task Card on CardSegment::Conversation must render 'Switch Engine or Model' ACP switcher"
    );
    let cid_diff = card_id.to_owned();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |_, st| {
            st.pop();
        }),
    )?;
    act(
        &mut core,
        &mut mounted,
        Box::new(move |_, st| {
            st.push_card(cid_diff, CardSegment::Diff);
        }),
    )?;
    drain_rpcs(&driver, &current_msgs);
    mounted.pump(&mut core, &clock);
    ensure!(
        mounted.node("Switch Engine or Model").is_none(),
        "Mobile Task Card on CardSegment::Diff must NOT render 'Switch Engine or Model' ACP switcher"
    );

    Ok(())
}

fn verify_mobile_tool_call_zero_flicker(
    seed: u64,
    start_ms: u64,
    base_snapshot: &Snapshot,
) -> Result<()> {
    type MobFlickerAct = Box<dyn FnOnce(Ui, MobileState) + Send>;

    #[derive(Default)]
    struct MobFlickerDriverState {
        next: Option<MobFlickerAct>,
    }
    type MobFlickerDriver = SimPropHandle<MobFlickerDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct MobFlickerProbeProps {
        #[prop(default)]
        snapshot: Prop<Value>,
        #[prop(default)]
        thread_id: Prop<String>,
        #[prop(default)]
        sim_clock: Prop<SimPropHandle<Arc<AtomicU64>>>,
        #[prop(default)]
        driver: Prop<MobFlickerDriver>,
    }

    #[component]
    fn MobileToolFlickerProbe(props: MobFlickerProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let snap: Snapshot = serde_json::from_value(props.snapshot.get_untracked()).unwrap();
        let thread_id = props.thread_id.get_untracked();
        let sim_clock = Arc::clone(&*props.sim_clock.get_untracked().lock());
        let driver = props.driver.get_untracked();
        let ui = Ui::with_clock(move || sim_clock.load(Ordering::Relaxed));
        ui.onboarded.set(true);
        ui.snapshot_ready.set(true);
        let hosts: Vec<HostSummary> = snap.client.host_summaries.values().cloned().collect();
        ui.apply_hosts(hosts);
        ui.snapshot.set(snap);
        let mut runtimes = AcpRuntimesState::fallback_preview();
        runtimes.loaded = true;
        ui.chats.acp_runtimes.set(runtimes);
        let state = MobileState::new();
        state.push_chat(thread_id);
        view()
            .size_full()
            .relative()
            .child(
                view()
                    .absolute()
                    .label("__mob_flicker_act")
                    .on_press(move |_: &()| {
                        let act = driver.lock().next.take();
                        if let Some(f) = act {
                            f(ui, state);
                        }
                    }),
            )
            .child(mobile::screen(ui, state))
    }

    let thread_id = base_snapshot
        .chat_threads
        .iter()
        .find(|t| canban_types::unqualified_entity_id(&t.id) == MAIN_THREAD_ID)
        .map(|t| t.id.clone())
        .unwrap_or_else(|| MAIN_THREAD_ID.to_owned());

    let mut snap = base_snapshot.clone();
    if let Some(t) = snap.chat_threads.iter_mut().find(|t| t.id == thread_id) {
        t.active_acp_state = Some(AcpSessionState::Running);
        t.last_sequence = t.last_sequence.max(2);
    }

    let mut long_cmd =
        "cargo test --workspace --manifest-path /workspace/canban/Cargo.toml -- --nocapture "
            .to_owned();
    while long_cmd.len() < 200 {
        long_cmd.push('x');
    }
    long_cmd.truncate(200);
    let sample_cmds: [&str; 6] = [
        "rg",
        "git diff",
        "bash",
        "cargo test --workspace",
        "rg -n summarize_tool_call_group crates/",
        long_cmd.as_str(),
    ];
    let forbidden_leaks: [&str; 6] = [
        "rg",
        "git diff",
        "bash",
        "cargo test",
        "summarize_tool_call_group",
        &long_cmd[..32],
    ];

    let mut rng = StdRng::seed_from_u64(seed ^ 0x60B1_F11C_0001);
    let mut sim_now_ms = start_ms;
    let clock_atomic = Arc::new(AtomicU64::new(sim_now_ms));
    let clock_handle = SimPropHandle::new(Arc::clone(&clock_atomic));
    let driver = MobFlickerDriver::default();

    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(sim_now_ms));
    let base_instant = clock.now();
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(412.), px(915.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    let snap_val = json!(snap);
    let tid_prop = thread_id.clone();
    let probe_clock = clock_handle.clone();
    let probe_driver = driver.clone();
    core.mount_root(&Root::new::<MobileToolFlickerProbe>(move || {
        MobFlickerProbeProps {
            snapshot: snap_val.clone().into(),
            thread_id: tid_prop.clone().into(),
            sim_clock: probe_clock.clone().into(),
            driver: probe_driver.clone().into(),
        }
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock);

    let apply = |core: &mut Core<ApproxTextEngine>,
                 mounted: &mut Mounted,
                 clock: &Clock,
                 clock_atomic: &Arc<AtomicU64>,
                 now_ms: u64,
                 act: MobFlickerAct|
     -> Result<()> {
        clock_atomic.store(now_ms, Ordering::Relaxed);
        clock.advance_to(base_instant + Duration::from_millis(now_ms.saturating_sub(start_ms)));
        driver.lock().next = Some(act);
        mounted.press_label(core, clock, "__mob_flicker_act")?;
        mounted.pump_with_layout(core, clock)?;
        Ok(())
    };

    let push_state = |core: &mut Core<ApproxTextEngine>,
                      mounted: &mut Mounted,
                      clock: &Clock,
                      clock_atomic: &Arc<AtomicU64>,
                      now_ms: u64,
                      snap: &Snapshot,
                      msgs: &[ChatMessage]|
     -> Result<()> {
        let snap_clone = snap.clone();
        let msgs_clone = msgs.to_vec();
        let tid = thread_id.clone();
        apply(
            core,
            mounted,
            clock,
            clock_atomic,
            now_ms,
            Box::new(move |ui, _| {
                batch(move || {
                    ui.runtime_clock.set(now_ms);
                    ui.snapshot.set(snap_clone);
                    ui.chats.threads.update(|map| {
                        let hw = msgs_clone.iter().map(|m| m.sequence).max().unwrap_or(0);
                        map.insert(
                            tid,
                            ThreadMessagesState {
                                messages: msgs_clone,
                                loading: false,
                                initialized: true,
                                highwater_sequence: hw,
                                has_more_before: false,
                                loading_older: false,
                                error: String::new(),
                            },
                        );
                    });
                });
            }),
        )
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum MobGroupPhase {
        None,
        Running,
        Completed,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum MobFooterPhase {
        None,
        Thinking,
        RunningTools,
        AwaitingApproval,
        Writing,
    }

    let extract_ui_phases = |m: &Mounted| -> (Option<String>, MobGroupPhase, MobFooterPhase) {
        let texts: Vec<&str> = m
            .nodes
            .values()
            .map(|n| n.text.as_str())
            .filter(|t| !t.is_empty())
            .collect();
        let group_label = texts
            .iter()
            .find(|t| t.starts_with("Running ") && (t.ends_with(" tool") || t.ends_with(" tools")))
            .or_else(|| {
                texts.iter().find(|t| {
                    t.starts_with("Ran ")
                        && (t.ends_with(" tool")
                            || t.ends_with(" tools")
                            || t.ends_with(" failed)"))
                })
            })
            .map(|s| (*s).to_owned());
        let group_phase = match group_label.as_deref() {
            Some(l) if l.starts_with("Running ") => MobGroupPhase::Running,
            Some(l) if l.starts_with("Ran ") => MobGroupPhase::Completed,
            _ => MobGroupPhase::None,
        };
        let footer_phase = if texts.contains(&"Awaiting approval") {
            MobFooterPhase::AwaitingApproval
        } else if texts.contains(&"Thinking…") {
            MobFooterPhase::Thinking
        } else if texts.contains(&"Running tools…") {
            MobFooterPhase::RunningTools
        } else if texts.contains(&"Writing…") {
            MobFooterPhase::Writing
        } else {
            MobFooterPhase::None
        };
        (group_label, group_phase, footer_phase)
    };

    let assert_no_cmd_leak = |m: &Mounted, step_desc: &str| -> Result<()> {
        for n in m.nodes.values() {
            if n.text.is_empty() {
                continue;
            }
            for leak in forbidden_leaks {
                ensure!(
                    !n.text.contains(leak),
                    "Mobile collapsed/footer leaked command token {leak:?} at {step_desc}: rendered text={:?}",
                    n.text
                );
            }
        }
        Ok(())
    };

    let user_msg = ChatMessage {
        id: "mob-flicker-user-1".into(),
        thread_id: thread_id.clone(),
        sequence: 1,
        client_request_key: None,
        sender_kind: ChatSenderKind::User,
        sender_id: "user".into(),
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Text {
            text: "Audit mobile 50 tool burst".into(),
        }],
        status: ChatMessageStatus::Completed,
        created_at: start_ms - 1_000,
        updated_at: start_ms - 1_000,
    };

    let mut burst_msg = ChatMessage {
        id: "mob-flicker-bot-50".into(),
        thread_id: thread_id.clone(),
        sequence: 2,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.into(),
        profile_id: None,
        external_sender: None,
        parts: Vec::new(),
        status: ChatMessageStatus::Streaming,
        created_at: start_ms,
        updated_at: start_ms,
    };

    let mut group_timeline: Vec<(MobGroupPhase, u64)> = Vec::new();
    let mut footer_timeline: Vec<(MobFooterPhase, u64)> = Vec::new();
    let mut record_timeline = |gp: MobGroupPhase, fp: MobFooterPhase, ts: u64| {
        if group_timeline.last().map(|(p, _)| *p) != Some(gp) {
            group_timeline.push((gp, ts));
        }
        if footer_timeline.last().map(|(p, _)| *p) != Some(fp) {
            footer_timeline.push((fp, ts));
        }
    };
    let mut observed_labels: Vec<String> = Vec::new();

    for tool_idx in 1..=50_usize {
        let cmd_name = sample_cmds[(tool_idx - 1 + (seed as usize)) % sample_cmds.len()].to_owned();
        let expected_noun = if tool_idx == 1 { "tool" } else { "tools" };
        let expected_label = format!("Running {tool_idx} {expected_noun}");

        // (a) Tool starts
        burst_msg.parts.push(ChatContentPart::ToolCall {
            id: format!("mob-burst-tc-{tool_idx}"),
            name: cmd_name,
            arguments: json!({"step": tool_idx, "cmd": "bash -c rg"}),
            status: "running".into(),
            output: None,
            error: None,
        });
        burst_msg.updated_at = sim_now_ms;
        let msgs = vec![user_msg.clone(), burst_msg.clone()];

        let summary =
            canban_ui::chats::state::summarize_tool_call_group(&burst_msg.parts, true, true);
        ensure!(
            summary.tool_count == tool_idx
                && summary.is_active
                && summary.has_in_progress_tool
                && summary.label == expected_label,
            "Mobile start projection mismatch at tool {tool_idx}: {summary:?}"
        );
        ensure!(
            canban_ui::chats::state::is_trailing_tool_group_active(&burst_msg),
            "Mobile is_trailing_tool_group_active must be true on tool {tool_idx} start"
        );
        ensure!(
            canban_ui::chats::state::effective_tool_call_status("running", true) == "running",
            "Mobile effective_tool_call_status must keep 'running' while streaming"
        );
        let phase = canban_ui::chats::state::streaming_phase_and_start(&snap, &thread_id, &msgs);
        ensure!(
            phase.as_ref().map(|(p, _)| p.as_str()) == Some("Running tools…"),
            "Mobile streaming_phase_and_start mismatch at tool {tool_idx} start: {phase:?}"
        );

        push_state(
            &mut core,
            &mut mounted,
            &clock,
            &clock_atomic,
            sim_now_ms,
            &snap,
            &msgs,
        )?;
        assert_no_cmd_leak(&mounted, &format!("mobile tool {tool_idx} start"))?;
        let (lbl, gp, fp) = extract_ui_phases(&mounted);
        ensure!(
            lbl.as_deref() == Some(expected_label.as_str())
                && gp == MobGroupPhase::Running
                && fp == MobFooterPhase::None,
            "Mobile UI mismatch at tool {tool_idx} start: lbl={lbl:?} gp={gp:?} fp={fp:?}"
        );
        if observed_labels.last() != Some(&expected_label) {
            observed_labels.push(expected_label.clone());
        }
        record_timeline(gp, fp, sim_now_ms);

        // (b) Tool completes after 20ms..180ms
        let run_dur_ms: u64 = rng.random_range(20..=180);
        sim_now_ms += run_dur_ms;
        if let Some(ChatContentPart::ToolCall { status, output, .. }) = burst_msg.parts.last_mut() {
            *status = "completed".into();
            *output = Some(json!("ok"));
        }
        burst_msg.updated_at = sim_now_ms;
        let msgs = vec![user_msg.clone(), burst_msg.clone()];

        let summary_done =
            canban_ui::chats::state::summarize_tool_call_group(&burst_msg.parts, true, true);
        ensure!(
            summary_done.is_active && summary_done.label == expected_label,
            "Mobile tool-complete projection must hold '{expected_label}': {summary_done:?}"
        );
        push_state(
            &mut core,
            &mut mounted,
            &clock,
            &clock_atomic,
            sim_now_ms,
            &snap,
            &msgs,
        )?;
        assert_no_cmd_leak(&mounted, &format!("mobile tool {tool_idx} complete"))?;
        let (lbl, gp, fp) = extract_ui_phases(&mounted);
        ensure!(
            lbl.as_deref() == Some(expected_label.as_str())
                && gp == MobGroupPhase::Running
                && fp == MobFooterPhase::None,
            "Mobile <500ms flicker detected on tool {tool_idx} complete! lbl={lbl:?} gp={gp:?} fp={fp:?}"
        );
        record_timeline(gp, fp, sim_now_ms);

        // Mid-stream WaitingPermission parity at tool 25
        if tool_idx == 25 {
            sim_now_ms += 40;
            if let Some(t) = snap.chat_threads.iter_mut().find(|t| t.id == thread_id) {
                t.active_acp_state = Some(AcpSessionState::WaitingPermission);
            }
            let phase_wp =
                canban_ui::chats::state::streaming_phase_and_start(&snap, &thread_id, &msgs);
            ensure!(
                phase_wp.as_ref().map(|(p, _)| p.as_str()) == Some("Awaiting approval"),
                "Mobile WaitingPermission projection must be 'Awaiting approval', got {phase_wp:?}"
            );
            push_state(
                &mut core,
                &mut mounted,
                &clock,
                &clock_atomic,
                sim_now_ms,
                &snap,
                &msgs,
            )?;
            assert_no_cmd_leak(&mounted, "mobile tool 25 WaitingPermission")?;
            let (lbl_wp, gp_wp, fp_wp) = extract_ui_phases(&mounted);
            ensure!(
                lbl_wp.as_deref() == Some(expected_label.as_str())
                    && gp_wp == MobGroupPhase::Running
                    && fp_wp == MobFooterPhase::AwaitingApproval
                    && !mounted.nodes.values().any(|n| n.text == "Thinking…"),
                "Mobile WaitingPermission must show 'Awaiting approval' without flashing 'Thinking…': lbl={lbl_wp:?} gp={gp_wp:?} fp={fp_wp:?}"
            );
            record_timeline(gp_wp, fp_wp, sim_now_ms);

            sim_now_ms += 40;
            if let Some(t) = snap.chat_threads.iter_mut().find(|t| t.id == thread_id) {
                t.active_acp_state = Some(AcpSessionState::Running);
            }
            push_state(
                &mut core,
                &mut mounted,
                &clock,
                &clock_atomic,
                sim_now_ms,
                &snap,
                &msgs,
            )?;
            let (lbl_res, gp_res, fp_res) = extract_ui_phases(&mounted);
            ensure!(
                lbl_res.as_deref() == Some(expected_label.as_str())
                    && gp_res == MobGroupPhase::Running
                    && fp_res == MobFooterPhase::None,
                "Mobile resume after WaitingPermission must suppress footer cleanly: lbl={lbl_res:?} gp={gp_res:?} fp={fp_res:?}"
            );
            record_timeline(gp_res, fp_res, sim_now_ms);
        }

        // (c) Inter-tool gap 30ms..150ms with empty Text & Thinking frames
        if tool_idx < 50 {
            let total_gap_ms: u64 = rng.random_range(30..=150);
            let gap_part_1 = total_gap_ms / 3;
            let gap_part_2 = total_gap_ms / 3;
            let gap_part_3 = total_gap_ms - gap_part_1 - gap_part_2;

            sim_now_ms += gap_part_1;
            burst_msg.parts.push(ChatContentPart::Text {
                text: "  \n ".into(),
            });
            burst_msg.updated_at = sim_now_ms;
            let msgs_ws = vec![user_msg.clone(), burst_msg.clone()];
            push_state(
                &mut core,
                &mut mounted,
                &clock,
                &clock_atomic,
                sim_now_ms,
                &snap,
                &msgs_ws,
            )?;
            assert_no_cmd_leak(&mounted, &format!("mobile tool {tool_idx} empty Text gap"))?;
            let (lbl_ws, gp_ws, fp_ws) = extract_ui_phases(&mounted);
            ensure!(
                lbl_ws.as_deref() == Some(expected_label.as_str())
                    && gp_ws == MobGroupPhase::Running
                    && fp_ws == MobFooterPhase::None,
                "Mobile <500ms flicker on empty Text gap after tool {tool_idx}: lbl={lbl_ws:?} gp={gp_ws:?} fp={fp_ws:?}"
            );
            record_timeline(gp_ws, fp_ws, sim_now_ms);

            sim_now_ms += gap_part_2;
            burst_msg.parts.push(ChatContentPart::Thinking {
                text: format!("Mobile planning step {tool_idx}"),
            });
            burst_msg.updated_at = sim_now_ms;
            let msgs_th = vec![user_msg.clone(), burst_msg.clone()];
            push_state(
                &mut core,
                &mut mounted,
                &clock,
                &clock_atomic,
                sim_now_ms,
                &snap,
                &msgs_th,
            )?;
            assert_no_cmd_leak(&mounted, &format!("mobile tool {tool_idx} Thinking gap"))?;
            let (lbl_th, gp_th, fp_th) = extract_ui_phases(&mounted);
            ensure!(
                lbl_th.as_deref() == Some(expected_label.as_str())
                    && gp_th == MobGroupPhase::Running
                    && fp_th == MobFooterPhase::None,
                "Mobile <500ms Thinking flicker after tool {tool_idx}: lbl={lbl_th:?} gp={gp_th:?} fp={fp_th:?}"
            );
            record_timeline(gp_th, fp_th, sim_now_ms);

            sim_now_ms += gap_part_3;
        }
    }

    // (d) Final non-empty Text arrives while Streaming -> single transition to "Ran 50 tools" + "Writing…"
    sim_now_ms += 60;
    burst_msg.parts.push(ChatContentPart::Text {
        text: "Mobile 50-tool burst completed cleanly.".into(),
    });
    burst_msg.updated_at = sim_now_ms;
    let msgs_final_stream = vec![user_msg.clone(), burst_msg.clone()];
    push_state(
        &mut core,
        &mut mounted,
        &clock,
        &clock_atomic,
        sim_now_ms,
        &snap,
        &msgs_final_stream,
    )?;
    assert_no_cmd_leak(&mounted, "mobile final streaming text")?;
    let (lbl_txt, gp_txt, fp_txt) = extract_ui_phases(&mounted);
    ensure!(
        lbl_txt.as_deref() == Some("Ran 50 tools")
            && gp_txt == MobGroupPhase::Completed
            && fp_txt == MobFooterPhase::Writing,
        "Mobile final streaming text transition mismatch: lbl={lbl_txt:?} gp={gp_txt:?} fp={fp_txt:?}"
    );
    observed_labels.push("Ran 50 tools".to_owned());
    record_timeline(gp_txt, fp_txt, sim_now_ms);

    // (e) Message Completed -> footer clears, group stays "Ran 50 tools"
    sim_now_ms += 50;
    burst_msg.status = ChatMessageStatus::Completed;
    burst_msg.updated_at = sim_now_ms;
    if let Some(t) = snap.chat_threads.iter_mut().find(|t| t.id == thread_id) {
        t.active_acp_state = None;
    }
    let msgs_done = vec![user_msg.clone(), burst_msg.clone()];
    push_state(
        &mut core,
        &mut mounted,
        &clock,
        &clock_atomic,
        sim_now_ms,
        &snap,
        &msgs_done,
    )?;
    assert_no_cmd_leak(&mounted, "mobile message completed")?;
    let (lbl_done, gp_done, fp_done) = extract_ui_phases(&mounted);
    ensure!(
        lbl_done.as_deref() == Some("Ran 50 tools")
            && gp_done == MobGroupPhase::Completed
            && fp_done == MobFooterPhase::None,
        "Mobile completed message mismatch: lbl={lbl_done:?} gp={gp_done:?} fp={fp_done:?}"
    );
    record_timeline(gp_done, fp_done, sim_now_ms);

    let mut expected_sequence: Vec<String> = (1..=50_usize)
        .map(|i| {
            let noun = if i == 1 { "tool" } else { "tools" };
            format!("Running {i} {noun}")
        })
        .collect();
    expected_sequence.push("Ran 50 tools".to_owned());
    ensure!(
        observed_labels == expected_sequence,
        "Mobile collapsed label sequence was not strictly monotonic: observed_len={} expected_len={}",
        observed_labels.len(),
        expected_sequence.len()
    );
    ensure!(
        group_timeline.len() == 2
            && group_timeline[0].0 == MobGroupPhase::Running
            && group_timeline[1].0 == MobGroupPhase::Completed,
        "Mobile group visual timeline must have exactly one Running -> Completed transition (ZERO <500ms flickers): {group_timeline:?}"
    );
    for win in group_timeline.windows(2) {
        let dwell_ms = win[1].1.saturating_sub(win[0].1);
        ensure!(
            dwell_ms >= 500,
            "Mobile group phase {:?} dwelled only {dwell_ms}ms (<500ms flicker): {group_timeline:?}",
            win[0].0
        );
    }
    ensure!(
        !footer_timeline
            .iter()
            .any(|(p, _)| matches!(p, MobFooterPhase::Thinking | MobFooterPhase::RunningTools)),
        "Mobile streaming footer must NEVER flash Thinking… or Running tools… during tool burst: {footer_timeline:?}"
    );

    // (f) Open ActionCard mid-stream WaitingPermission parity on Mobile
    sim_now_ms += 100;
    if let Some(t) = snap.chat_threads.iter_mut().find(|t| t.id == thread_id) {
        t.active_acp_state = Some(AcpSessionState::Running);
    }
    let ac_msg = ChatMessage {
        id: "mob-flicker-ac".into(),
        thread_id: thread_id.clone(),
        sequence: 2,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.into(),
        profile_id: None,
        external_sender: None,
        parts: vec![
            ChatContentPart::ToolCall {
                id: "mob-ac-tc-1".into(),
                name: "bash".into(),
                arguments: json!({"cmd": "ls"}),
                status: "completed".into(),
                output: Some(json!("ok")),
                error: None,
            },
            ChatContentPart::ActionCard(ActionCard {
                action_id: "mob-perm-1".into(),
                kind: "acp_permission".into(),
                title: "Approve mobile action".into(),
                body: "Allow step".into(),
                status: "open".into(),
                options: Vec::new(),
                resource_ref: None,
                payload: json!({}),
            }),
        ],
        status: ChatMessageStatus::Streaming,
        created_at: sim_now_ms - 500,
        updated_at: sim_now_ms,
    };
    push_state(
        &mut core,
        &mut mounted,
        &clock,
        &clock_atomic,
        sim_now_ms,
        &snap,
        &[user_msg.clone(), ac_msg],
    )?;
    let (_, _, fp_ac) = extract_ui_phases(&mounted);
    ensure!(
        fp_ac == MobFooterPhase::AwaitingApproval
            && !mounted.nodes.values().any(|n| n.text == "Thinking…"),
        "Mobile open ActionCard must render 'Awaiting approval' without flashing 'Thinking…', got {fp_ac:?}"
    );

    // (g) Failed tools summary on Mobile
    sim_now_ms += 100;
    if let Some(t) = snap.chat_threads.iter_mut().find(|t| t.id == thread_id) {
        t.active_acp_state = None;
    }
    let fail_msg = ChatMessage {
        id: "mob-flicker-fail".into(),
        thread_id: thread_id.clone(),
        sequence: 2,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.into(),
        profile_id: None,
        external_sender: None,
        parts: vec![
            ChatContentPart::ToolCall {
                id: "mob-f-1".into(),
                name: "rg".into(),
                arguments: json!({}),
                status: "completed".into(),
                output: Some(json!("ok")),
                error: None,
            },
            ChatContentPart::ToolCall {
                id: "mob-f-2".into(),
                name: "git diff".into(),
                arguments: json!({}),
                status: "failed".into(),
                output: None,
                error: Some("exit 2".into()),
            },
            ChatContentPart::ToolCall {
                id: "mob-f-3".into(),
                name: "bash".into(),
                arguments: json!({}),
                status: "error".into(),
                output: None,
                error: Some("err".into()),
            },
        ],
        status: ChatMessageStatus::Completed,
        created_at: sim_now_ms - 500,
        updated_at: sim_now_ms,
    };
    push_state(
        &mut core,
        &mut mounted,
        &clock,
        &clock_atomic,
        sim_now_ms,
        &snap,
        &[user_msg.clone(), fail_msg],
    )?;
    assert_no_cmd_leak(&mounted, "mobile failed tools")?;
    let (lbl_fail, gp_fail, _) = extract_ui_phases(&mounted);
    ensure!(
        lbl_fail.as_deref() == Some("Ran 3 tools (2 failed)")
            && gp_fail == MobGroupPhase::Completed,
        "Mobile failed N-tool UI mismatch: lbl={lbl_fail:?} gp={gp_fail:?}"
    );
    // Recovered failure (earlier tool failed, last tool succeeded): success style (`last_tool_failed == false`)
    // while still reporting `(1 failed)` in the collapsed label.
    let recovered_parts = vec![
        ChatContentPart::ToolCall {
            id: "mob-r-1".into(),
            name: "rg".into(),
            arguments: json!({}),
            status: "completed".into(),
            output: Some(json!("ok")),
            error: None,
        },
        ChatContentPart::ToolCall {
            id: "mob-r-2".into(),
            name: "bash".into(),
            arguments: json!({}),
            status: "failed".into(),
            output: None,
            error: Some("exit 1".into()),
        },
        ChatContentPart::ToolCall {
            id: "mob-r-3".into(),
            name: "git diff".into(),
            arguments: json!({}),
            status: "completed".into(),
            output: Some(json!("ok")),
            error: None,
        },
    ];
    let rec_sum =
        canban_ui::chats::state::summarize_tool_call_group(&recovered_parts, false, false);
    ensure!(
        rec_sum.label == "Ran 3 tools (1 failed)"
            && rec_sum.failed_count == 1
            && !rec_sum.last_tool_failed
            && !rec_sum.is_active,
        "Mobile recovered N-tool failure summary must keep success style with failed count: {rec_sum:?}"
    );
    let rec_msg = ChatMessage {
        id: "mob-flicker-recovered".into(),
        thread_id: thread_id.clone(),
        sequence: 2,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.into(),
        profile_id: None,
        external_sender: None,
        parts: recovered_parts,
        status: ChatMessageStatus::Completed,
        created_at: sim_now_ms - 500,
        updated_at: sim_now_ms,
    };
    push_state(
        &mut core,
        &mut mounted,
        &clock,
        &clock_atomic,
        sim_now_ms,
        &snap,
        &[user_msg.clone(), rec_msg],
    )?;
    assert_no_cmd_leak(&mounted, "mobile recovered failed tools")?;
    let (lbl_rec, gp_rec, _) = extract_ui_phases(&mounted);
    ensure!(
        lbl_rec.as_deref() == Some("Ran 3 tools (1 failed)") && gp_rec == MobGroupPhase::Completed,
        "Mobile recovered N-tool UI mismatch: lbl={lbl_rec:?} gp={gp_rec:?}"
    );

    // (h) Terminal orphaned `status: "running"` tool on Mobile across Completed / Interrupted / Failed
    for (idx, terminal_status) in [
        ChatMessageStatus::Completed,
        ChatMessageStatus::Interrupted,
        ChatMessageStatus::Failed,
    ]
    .into_iter()
    .enumerate()
    {
        sim_now_ms += 100;
        let orphan_msg = ChatMessage {
            id: format!("mob-flicker-orphan-{idx}"),
            thread_id: thread_id.clone(),
            sequence: 2,
            client_request_key: None,
            sender_kind: ChatSenderKind::Bot,
            sender_id: MAIN_BOT_ID.into(),
            profile_id: None,
            external_sender: None,
            parts: vec![ChatContentPart::ToolCall {
                id: format!("mob-orphan-tc-{idx}"),
                name: "git diff".into(),
                arguments: json!({"flags": "--stat"}),
                status: "running".into(),
                output: Some(json!("partial-out")),
                error: None,
            }],
            status: terminal_status,
            created_at: sim_now_ms - 500,
            updated_at: sim_now_ms,
        };
        ensure!(
            canban_ui::chats::state::effective_tool_call_status("running", false) == "interrupted",
            "Mobile terminal orphaned 'running' tool must normalize to 'interrupted'"
        );
        push_state(
            &mut core,
            &mut mounted,
            &clock,
            &clock_atomic,
            sim_now_ms,
            &snap,
            &[user_msg.clone(), orphan_msg],
        )?;
        assert_no_cmd_leak(
            &mounted,
            &format!("mobile terminal orphan {terminal_status:?}"),
        )?;
        let (lbl_orph, gp_orph, fp_orph) = extract_ui_phases(&mounted);
        ensure!(
            lbl_orph.as_deref() == Some("Ran 1 tool")
                && gp_orph == MobGroupPhase::Completed
                && fp_orph == MobFooterPhase::None,
            "Mobile terminal {terminal_status:?} orphaned tool must never render Running: lbl={lbl_orph:?} gp={gp_orph:?} fp={fp_orph:?}"
        );
        if idx == 0 {
            mounted.press_text_exact(&mut core, &clock, "Ran 1 tool")?;
            mounted.pump_with_layout(&mut core, &clock)?;
            ensure!(
                mounted.contains_text("git diff")
                    && mounted.contains_text("—")
                    && mounted.contains_text("partial-out"),
                "Mobile expanded terminal orphaned 1-tool view must show tool name, '—' interrupted glyph, and output"
            );
        }
    }

    Ok(())
}
