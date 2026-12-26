//! Mobile UI Deterministic Simulation Testing suite.
//!
//! Partitioned by independent mobile-surface domain ownership:
//! - [`mod.rs`](self): top-level orchestrator (`verify`, `verify_comment`) and mobile card/terminal
//!   shell + accessory keyboard sink probes.
//! - [`chat_flows`]: mobile chat thread rendering, composer queue bar, offline empty-runtime
//!   composer, chat UX regressions, and tool-call zero-flicker bursts.
//! - [`board_bots`]: mobile chats list machine/bot hierarchy, multi-host bots parity, new
//!   conversation creation flow, and board card creation flow.
//! - [`chrome_layout`]: mobile rapid navigation DOM bounds, settings layout & push status, and
//!   mobile WebUI safe-area / keyboard / ambient-status / reconnect recovery.

mod board_bots;
mod chat_flows;
mod chrome_layout;

use super::ui_harness::MountedProbeSession;
use crate::ui_probe::SimMountedTree;
use crate::world::{PRIMARY_CLIENT, SimWorld};
use anyhow::{Context, Result, ensure};
use canban_terminal::{AccessoryKey, MobileTerminalSink, mobile_bar::encode_accessory_key};
use canban_types::{MAIN_THREAD_ID, Snapshot};
use canban_ui::{
    mobile::{self, MobileState},
    presenter::Ui,
};
use nsh_base::TerminalModes;
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, NodeId, SubmitBehavior, ViewKind,
    element::Root, prelude::*, time::Clock,
};
use serde_json::{Value, json};

pub const MOBILE_COMPOSER_QUEUE_BAR_COVERAGE: &str =
    "mobile_ui.composer_queue_bar_non_overlap_verified";
pub(super) const APPLY: &str = "Apply simulated snapshot";
const OPEN: &str = "Open standalone terminal";
const OPEN_CARD_SHELL: &str = "Open card shell";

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
    chat_flows::verify_mobile_chat_refresh_and_embeds(now_ms, card_id, project_id, &frames[0])?;
    chat_flows::verify_mobile_composer_queue_bar(now_ms, &frames[0])?;
    let stress_thread_id = frames[0]
        .chat_threads
        .iter()
        .find(|t| canban_types::unqualified_entity_id(&t.id) == MAIN_THREAD_ID)
        .map(|t| t.id.clone())
        .unwrap_or_else(|| MAIN_THREAD_ID.to_owned());
    chrome_layout::verify_rapid_navigation_dom_bound(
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
    board_bots::verify_chats_badge_and_machine_hierarchy(now_ms, template_project)?;
    board_bots::verify_mobile_multihost_bots_parity(now_ms)?;
    world.hit("mobile_ui.multihost_bots_parity_verified");
    board_bots::verify_mobile_chats_hierarchy_layout(now_ms, template_project)?;
    board_bots::verify_mobile_new_conversation_flow(now_ms, &frames[0])?;
    board_bots::verify_mobile_create_card_flow(now_ms, &frames[0])?;
    chat_flows::verify_mobile_offline_empty_acp_runtimes_composer(now_ms, &frames[0])?;
    chrome_layout::verify_mobile_settings_layout_and_push_status(now_ms, &frames[0])?;
    chrome_layout::verify_mobile_web_layout_and_safe_areas(now_ms, card_id, &frames[0])?;
    chat_flows::verify_mobile_chat_ux_regressions(now_ms, card_id, &frames[0])?;
    chat_flows::verify_mobile_tool_call_zero_flicker(world.config.seed, now_ms, &frames[0])?;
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
    let frames = json!(frames);
    let terminal_id = terminal_id.to_owned();
    let card_id = card_id.to_owned();
    MountedProbeSession::mount_standard(
        412.,
        915.,
        now_ms,
        &Root::new::<MobileProbe>(move || MobileProbeProps {
            frames: frames.clone().into(),
            now_ms: now_ms.into(),
            terminal_id: terminal_id.clone().into(),
            card_id: card_id.clone().into(),
            open_conversation: open_conversation.into(),
        }),
    )
    .into_parts()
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
