//! Mobile Chat thread surface, composer queue bar, offline empty-runtime composer,
//! chat UX regressions, and tool-call zero-flicker DST verifiers.

use super::{APPLY, MOBILE_COMPOSER_QUEUE_BAR_COVERAGE, Mounted};
use crate::scenarios::ui_harness::MountedProbeSession;
use crate::trace::record_coverage_hit;
use crate::ui_probe::SimPropHandle;
use anyhow::{Context, Result, ensure};
use canban_types::{
    AcpSessionState, ActionCard, ActionCardOption, AppEvent, Bot, ChatContentPart, ChatMessage,
    ChatMessageStatus, ChatSenderKind, ChatThreadSummary, HostConnectionState, HostSummary,
    MAIN_BOT_ID, MAIN_THREAD_ID, ResourceRef, RichEmbed, Snapshot, ThreadOwner,
};
use canban_ui::{
    chats::state::{AcpRuntimesState, ThreadMessagesState},
    mobile::{self, MobileState},
    presenter::Ui,
};
use nsh_core::{
    ApproxTextEngine, Core, EllipsizeMode, EventKind, EventPayload, element::Root, prelude::*,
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
    time::Duration,
};
use tokio::sync::oneshot;

const LONG_UNBROKEN_ACTION_TITLE: &str = "ApproveVeryLongUnbrokenActionCardTitleWithoutSpacesToVerifyMobileWrappingAndNoOverflow1234567890";
const LONG_UNBROKEN_ACTION_BODY: &str = "https://example.invalid/very/long/unbroken/path/segment/without/spaces/that/must/wrap/cleanly/on/mobile/viewport/width_412px_without_overflow_0123456789abcdef";
const BACKGROUND_NON_STREAMING_MSG: &str =
    "Background non-streaming bot reply delivered after mount";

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
                        history_expanded: false,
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

pub(super) fn verify_mobile_chat_refresh_and_embeds(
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

    let frames_val = json!(frames);
    let msg_frames_val = json!(message_frames);
    let tid_prop = thread_id.clone();
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
        412.,
        915.,
        now_ms,
        &Root::new::<MobileChatProbe>(move || MobileChatProbeProps {
            frames: frames_val.clone().into(),
            message_frames: msg_frames_val.clone().into(),
            now_ms: now_ms.into(),
            thread_id: tid_prop.clone().into(),
        }),
    )
    .into_parts();
    let _clock = clock.enter();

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

pub(super) fn verify_mobile_composer_queue_bar(
    now_ms: u64,
    base_snapshot: &Snapshot,
) -> Result<()> {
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
            selected_worktree_path: None,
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
        let frames_val = json!([snap.clone()]);
        let msg_frames_val = json!([[streaming_msg.clone()]]);
        let tid_prop = thread_id.clone();
        let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
            viewport_w,
            812.,
            now_ms,
            &Root::new::<MobileChatProbe>(move || MobileChatProbeProps {
                frames: frames_val.clone().into(),
                message_frames: msg_frames_val.clone().into(),
                now_ms: now_ms.into(),
                thread_id: tid_prop.clone().into(),
            }),
        )
        .into_parts();
        let _clock = clock.enter();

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

pub(super) fn verify_mobile_offline_empty_acp_runtimes_composer(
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
                        history_expanded: false,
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
            selected_worktree_path: None,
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
    let _rt = runtime.enter();
    let driver = OfflineComposerDriver::default();
    let cap = driver.clone();
    let snap_val = json!(snap);
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
        412.,
        915.,
        now_ms,
        &Root::new::<MobileOfflineComposerProbe>(move || MobileOfflineComposerProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            driver: cap.clone().into(),
        }),
    )
    .into_parts();
    let _time = clock.enter();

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

pub(super) fn verify_mobile_chat_ux_regressions(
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

    let driver = MobUxDriver::default();
    let snap_val = serde_json::to_value(&snap)?;
    let driver_prop = driver.clone();
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
        390.,
        844.,
        now_ms,
        &Root::new::<MobUxProbe>(move || MobUxProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            driver: driver_prop.clone().into(),
        }),
    )
    .into_parts();
    let _clock = clock.enter();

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

    // Regression: Mobile WebUI optimistic `chat.send` (`pending_turns` armed at baseline=10)
    // where user msg (seq=11) landed locally and WS missed the completed assistant reply (seq=12).
    // When snapshot refreshes with `last_sequence = 12` and `active_acp_state = None`, Mobile
    // must NOT skip `chat.messages.list` (`SkipCaughtUpDuringPendingTurn`) and must render both
    // the sent message and the completed reply, while keeping `ui.chats.selected_thread` synced.
    *current_msgs.lock().unwrap() = vec![
        make_msg(
            10,
            MAIN_BOT_ID,
            ChatSenderKind::Bot,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Previous reply seq 10".to_owned(),
            }],
            None,
        ),
        make_msg(
            11,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Mobile sent message seq 11".to_owned(),
            }],
            Some("mob-sync-req-11"),
        ),
    ];
    reopen_chat(&mut core, &mut mounted, true)?;
    drain_rpcs(&driver, &current_msgs);
    mounted.pump(&mut core, &clock);

    let tid_sync = thread_id.clone();
    let sel_cell = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let sel_cell_cb = std::sync::Arc::clone(&sel_cell);
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            *sel_cell_cb.lock().unwrap() = ui.chats.selected_thread.get_untracked();
            ui.chats.pending_turns.update(|m| {
                m.insert(
                    tid_sync.clone(),
                    canban_ui::chats::state::PendingTurnState {
                        started_at_ms: now_ms,
                        request_key: "mob-sync-req-11".to_owned(),
                        assistant_message_id: None,
                        baseline_sequence: 10,
                        is_native_steer: false,
                    },
                );
            });
        }),
    )?;
    let selected_after_open = sel_cell.lock().unwrap().clone();
    ensure!(
        selected_after_open == thread_id,
        "Mobile thread view must track ui.chats.selected_thread (expected {thread_id}, got {selected_after_open})"
    );

    // Server now has the completed assistant reply at seq=12, while WS missed the delta.
    current_msgs.lock().unwrap().push(make_msg(
        12,
        MAIN_BOT_ID,
        ChatSenderKind::Bot,
        ChatMessageStatus::Completed,
        vec![ChatContentPart::Text {
            text: "Completed reply seq 12 after missed delta".to_owned(),
        }],
        None,
    ));
    driver.lock().sent_log.clear();
    let tid_snap = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            ui.snapshot.update(|s| {
                if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid_snap) {
                    t.last_sequence = 12;
                    t.active_acp_state = None;
                }
            });
        }),
    )?;
    drain_rpcs(&driver, &current_msgs);
    mounted.pump(&mut core, &clock);
    ensure!(
        driver
            .lock()
            .sent_log
            .iter()
            .any(|(m, _)| *m == "chat.messages.list"),
        "Mobile chat must fetch chat.messages.list when summary_last_sequence=12 exceeds local_highwater=11 during pending turn"
    );
    ensure!(
        mounted.contains_text("Mobile sent message seq 11")
            && mounted.contains_text("Completed reply seq 12 after missed delta"),
        "Mobile chat must display both the sent message (seq 11) and completed reply (seq 12) after snapshot refresh"
    );

    // Regression: Mobile zero-output native-steer cleanup & FIFO queue auto-drain.
    // Arm a confirmed native-steer (`is_native_steer: true, assistant_message_id: None`,
    // confirmed user message present in thread cache, no streaming message) with a queued
    // follow-up message -> verify it stays armed during `Interrupted` fallback -> transition
    // ACP session to `Idle` -> assert Mobile automatically clears `pending_turns` AND drains/
    // dispatches the queued follow-up message. Also verify background mobile thread cleanup.
    current_msgs.lock().unwrap().push(make_msg(
        13,
        "user",
        ChatSenderKind::User,
        ChatMessageStatus::Completed,
        vec![ChatContentPart::Text {
            text: "Mobile native steer seq 13".to_owned(),
        }],
        Some("mob-native-steer-13"),
    ));
    let tid_ns = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            let mut next = ui.snapshot.get_untracked();
            let t = next
                .chat_threads
                .iter_mut()
                .find(|t| t.id == tid_ns)
                .expect("mobile thread in snapshot");
            t.last_sequence = 13;
            t.active_acp_state = Some(AcpSessionState::Running);
            ui.accept_snapshot(next);
        }),
    )?;
    drain_rpcs(&driver, &current_msgs);
    mounted.pump(&mut core, &clock);
    // Drain any follow-up `chat.mark_read` spawned after seq 13 reconciliation.
    drain_rpcs(&driver, &current_msgs);
    mounted.pump(&mut core, &clock);

    // Arm confirmed native-steer pending turn + enqueue a follow-up message in Mobile's FIFO queue.
    let tid_arm = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            ui.chats.cancelled_threads.update(|s| {
                s.remove(&tid_arm);
            });
            ui.chats.pending_turns.update(|m| {
                m.insert(
                    tid_arm.clone(),
                    canban_ui::chats::state::PendingTurnState {
                        started_at_ms: now_ms,
                        request_key: "mob-native-steer-13".to_owned(),
                        assistant_message_id: None,
                        baseline_sequence: 13,
                        is_native_steer: true,
                    },
                );
            });
            ui.chats.queued_messages.update(|q| {
                q.insert(
                    tid_arm.clone(),
                    vec![canban_ui::chats::state::QueuedChatMessage {
                        id: "mob-queued-after-steer".to_owned(),
                        text: "Follow-up after zero-output native steer".to_owned(),
                        images: Vec::new(),
                    }],
                );
            });
        }),
    )?;
    mounted.pump(&mut core, &clock);

    // Step 1: Transition to `Interrupted` (without cancel) -> must stay armed & NOT drain queue.
    let armed_check = Arc::new(Mutex::new((false, None::<AcpSessionState>)));
    let armed_check_cb = Arc::clone(&armed_check);
    let tid_arm_chk = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            let is_armed = ui
                .chats
                .pending_turns
                .with_untracked(|m| m.contains_key(&tid_arm_chk));
            let acp = ui.snapshot.with_untracked(|s| {
                s.chat_threads
                    .iter()
                    .find(|t| t.id == tid_arm_chk)
                    .and_then(|t| t.active_acp_state)
            });
            *armed_check_cb.lock().unwrap() = (is_armed, acp);
        }),
    )?;
    ensure!(
        armed_check.lock().unwrap().0,
        "Mobile native-steer pending_turns must be armed while Running (state={:?})",
        *armed_check.lock().unwrap()
    );
    driver.lock().sent_log.clear();
    let tid_int = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            let mut next = ui.snapshot.get_untracked();
            let t = next
                .chat_threads
                .iter_mut()
                .find(|t| t.id == tid_int)
                .expect("mobile thread in snapshot");
            t.active_acp_state = Some(AcpSessionState::Interrupted);
            ui.accept_snapshot(next);
        }),
    )?;
    drain_rpcs(&driver, &current_msgs);
    mounted.pump(&mut core, &clock);
    let intr_state = Arc::new(Mutex::new((false, 0usize, None::<AcpSessionState>, false)));
    let intr_state_cb = Arc::clone(&intr_state);
    let tid_int_chk = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            let still_pending = ui
                .chats
                .pending_turns
                .with_untracked(|m| m.contains_key(&tid_int_chk));
            let queued_len = ui
                .chats
                .queued_messages
                .with_untracked(|q| q.get(&tid_int_chk).map_or(0, Vec::len));
            let acp = ui.snapshot.with_untracked(|s| {
                s.chat_threads
                    .iter()
                    .find(|t| t.id == tid_int_chk)
                    .and_then(|t| t.active_acp_state)
            });
            let cancelled = ui
                .chats
                .cancelled_threads
                .with_untracked(|s| s.contains(&tid_int_chk));
            *intr_state_cb.lock().unwrap() = (still_pending, queued_len, acp, cancelled);
        }),
    )?;
    let (still_pending_on_interrupted, queued_len_on_interrupted, intr_acp, intr_cancelled) =
        *intr_state.lock().unwrap();
    ensure!(
        still_pending_on_interrupted && queued_len_on_interrupted == 1,
        "Mobile native-steer pending_turns must stay armed and keep queued message during Interrupted fallback (pending={still_pending_on_interrupted}, queued={queued_len_on_interrupted}, acp={intr_acp:?}, cancelled={intr_cancelled})"
    );
    ensure!(
        !driver
            .lock()
            .sent_log
            .iter()
            .any(|(m, _)| *m == "chat.send"),
        "Mobile must NOT drain queued follow-up during Interrupted fallback"
    );

    // Step 2: Transition ACP session to `Idle` -> must clear native-steer pending_turns AND
    // auto-drain/dispatch the queued follow-up via `chat.send`.
    driver.lock().sent_log.clear();
    let tid_idle = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            let mut next = ui.snapshot.get_untracked();
            let t = next
                .chat_threads
                .iter_mut()
                .find(|t| t.id == tid_idle)
                .expect("mobile thread in snapshot");
            t.active_acp_state = Some(AcpSessionState::Idle);
            ui.accept_snapshot(next);
        }),
    )?;
    mounted.pump(&mut core, &clock);
    let dispatched_follow_up = driver.lock().sent_log.iter().any(|(m, p)| {
        *m == "chat.send"
            && p.get("text").and_then(Value::as_str)
                == Some("Follow-up after zero-output native steer")
    });
    ensure!(
        dispatched_follow_up,
        "Mobile must automatically clear zero-output native-steer pending_turns on Idle and dispatch queued follow-up via chat.send (sent_log={:?})",
        driver.lock().sent_log
    );
    drain_rpcs(&driver, &current_msgs);
    mounted.pump(&mut core, &clock);
    let queue_after_drain = Arc::new(Mutex::new(usize::MAX));
    let queue_after_drain_cb = Arc::clone(&queue_after_drain);
    let tid_q_chk = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            *queue_after_drain_cb.lock().unwrap() = ui
                .chats
                .queued_messages
                .with_untracked(|q| q.get(&tid_q_chk).map_or(0, Vec::len));
        }),
    )?;
    ensure!(
        *queue_after_drain.lock().unwrap() == 0,
        "Mobile FIFO queue must be empty after auto-draining follow-up on native-steer Idle settle"
    );

    // Step 3: Background mobile thread cleanup (pop back to Chats root so thread_screen is
    // unmounted, arm confirmed native-steer while Running, transition to Idle -> pending_turns
    // must still clear via the top-level mobile::screen reconciliation effect).
    let tid_bg = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, st| {
            st.pop();
            let mut next = ui.snapshot.get_untracked();
            let t = next
                .chat_threads
                .iter_mut()
                .find(|t| t.id == tid_bg)
                .expect("mobile thread in snapshot");
            t.active_acp_state = Some(AcpSessionState::Running);
            ui.accept_snapshot(next);
            ui.chats.pending_turns.update(|m| {
                m.insert(
                    tid_bg.clone(),
                    canban_ui::chats::state::PendingTurnState {
                        started_at_ms: now_ms,
                        request_key: "mob-native-steer-13".to_owned(),
                        assistant_message_id: None,
                        baseline_sequence: 13,
                        is_native_steer: true,
                    },
                );
            });
        }),
    )?;
    mounted.pump(&mut core, &clock);
    let tid_bg_idle = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            let mut next = ui.snapshot.get_untracked();
            let t = next
                .chat_threads
                .iter_mut()
                .find(|t| t.id == tid_bg_idle)
                .expect("mobile thread in snapshot");
            t.active_acp_state = Some(AcpSessionState::Idle);
            ui.accept_snapshot(next);
        }),
    )?;
    mounted.pump(&mut core, &clock);
    let bg_pending = Arc::new(Mutex::new(true));
    let bg_pending_cb = Arc::clone(&bg_pending);
    let tid_bg_chk = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui, _| {
            *bg_pending_cb.lock().unwrap() = ui
                .chats
                .pending_turns
                .with_untracked(|m| m.contains_key(&tid_bg_chk));
        }),
    )?;
    ensure!(
        !*bg_pending.lock().unwrap(),
        "Mobile top-level native-steer reconciliation effect must clear pending_turns on background threads too"
    );

    // -----------------------------------------------------------------------
    // Regression (Batch 3): WebUI `optimistic_online` + `flush_outbox` full closure:
    // (a) ServerError rollback (`PermanentFailed`) vs Transport/503 retry isolation +
    //     stale `request_key` mismatch protection;
    // (b) Replay-success metadata sync (`ChatOutboxApplied` for `chat.send` with
    //     `assistant_message_id` and `chat.steer` with `native_steer: true`) + missed
    //     assistant reply `ChatDelta` convergence.
    // -----------------------------------------------------------------------
    {
        use canban_ui::{
            backend::BackendEvent,
            web_sync::{ReplayOutcome, WebSyncEngine, build_outbox_replay_events},
        };

        let mut web_sync = WebSyncEngine::new();
        web_sync.host_id = host_id.clone();
        let mut t_sim = now_ms + 50_000;

        // Reopen thread cleanly with idle state at seq=20.
        *current_msgs.lock().unwrap() = vec![make_msg(
            20,
            MAIN_BOT_ID,
            ChatSenderKind::Bot,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Baseline seq 20 for optimistic_online".to_owned(),
            }],
            None,
        )];
        let tid_reset = thread_id.clone();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |ui, _| {
                ui.chats.pending_turns.update(|m| {
                    m.remove(&tid_reset);
                });
                ui.chats.queued_messages.update(|q| {
                    q.remove(&tid_reset);
                });
                ui.clear_operation_error();
                ui.snapshot.update(|s| {
                    if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid_reset) {
                        t.last_sequence = 20;
                        t.active_acp_state = None;
                    }
                });
            }),
        )?;
        reopen_chat(&mut core, &mut mounted, true)?;
        drain_rpcs(&driver, &current_msgs);
        mounted.pump(&mut core, &clock);

        // Helper: type text into the mounted Mobile composer, press Send, and intercept the
        // dispatched `chat.send` RPC by enqueuing into `WebSyncEngine` and returning an
        // `optimistic_online: true` receipt (exact mirror of `backend_web::call_routed`).
        let submit_optimistic_online_send = |core: &mut Core<ApproxTextEngine>,
                                             mounted: &mut Mounted,
                                             web_sync: &mut WebSyncEngine,
                                             text: &str,
                                             at_ms: u64,
                                             seq_count: u32|
         -> Result<String> {
            let comp = mounted
                .input_configs()
                .find_map(|(id, cfg)| {
                    (cfg.placeholder == "Message, #Task, @agent, /command…"
                        || cfg.placeholder == "Queue follow-up…"
                        || cfg.placeholder == "Message (queues offline)…")
                        .then_some(id)
                })
                .context("missing Mobile composer for optimistic_online send")?;
            mounted.set_input_value(comp, text.to_owned());
            ensure!(
                core.component_event(
                    comp,
                    EventKind::ChangeText,
                    &EventPayload::Text {
                        text: text.to_owned(),
                        count: seq_count,
                    },
                ),
                "Mobile composer rejected ChangeText for optimistic_online send"
            );
            mounted.pump(core, &clock);
            driver.lock().requests.clear();
            mounted.press(core, &clock, "Send")?;
            let (method, params, tx) = driver
                .lock()
                .requests
                .pop_front()
                .context("pressing Send must dispatch chat.send RPC")?;
            ensure!(
                method == "chat.send",
                "expected chat.send RPC, got {method}"
            );
            let req_key = params["client_request_key"]
                .as_str()
                .context("chat.send params missing client_request_key")?
                .to_owned();
            let mut receipt = web_sync
                .try_enqueue_offline(method, &params, at_ms)
                .context("WebSyncEngine::try_enqueue_offline must accept chat.send")?
                .context("WebSyncEngine::try_enqueue_offline returned Err")?;
            receipt
                .as_object_mut()
                .context("outbox receipt must be JSON object")?
                .insert("optimistic_online".into(), json!(true));
            let _ = tx.send(Ok(receipt));
            mounted.pump(core, &clock);
            Ok(req_key)
        };

        let inspect_thread = |core: &mut Core<ApproxTextEngine>,
                              mounted: &mut Mounted|
         -> Result<(
            Option<canban_ui::chats::state::PendingTurnState>,
            Vec<ChatMessage>,
            String,
        )> {
            let cell = Arc::new(Mutex::new((None, Vec::new(), String::new())));
            let cell_cb = Arc::clone(&cell);
            let tid_q = thread_id.clone();
            act(
                core,
                mounted,
                Box::new(move |ui, _| {
                    let p = ui
                        .chats
                        .pending_turns
                        .with_untracked(|m| m.get(&tid_q).cloned());
                    let msgs = ui.chats.threads.with_untracked(|m| {
                        m.get(&tid_q)
                            .map(|st| st.messages.clone())
                            .unwrap_or_default()
                    });
                    let err = ui.operation_error.get_untracked();
                    *cell_cb.lock().unwrap() = (p, msgs, err);
                }),
            )?;
            let out = cell.lock().unwrap().clone();
            Ok(out)
        };

        // --- (a) ServerError rollback vs Transport/503 retry isolation ---
        let req_key_fail = submit_optimistic_online_send(
            &mut core,
            &mut mounted,
            &mut web_sync,
            "Optimistic online send that will fail on server",
            t_sim,
            10,
        )?;
        let (p0, msgs0, err0) = inspect_thread(&mut core, &mut mounted)?;
        ensure!(
            p0.as_ref().map(|p| p.request_key.as_str()) == Some(req_key_fail.as_str())
                && p0
                    .as_ref()
                    .and_then(|p| p.assistant_message_id.as_ref())
                    .is_none(),
            "optimistic_online chat.send must arm pending_turns with request_key={req_key_fail}, got {p0:?}"
        );
        ensure!(
            msgs0
                .iter()
                .any(|m| m.id == format!("optimistic:{req_key_fail}")),
            "optimistic_online chat.send must insert optimistic:<key> placeholder"
        );
        ensure!(
            err0.is_empty(),
            "unexpected initial operation_error before replay failure: {err0:?}"
        );

        // Step (a.1): Transport error (`StoppedConnection`) -> MUST NOT roll back.
        let step_t = web_sync
            .next_ready_replays(t_sim, 4)
            .into_iter()
            .next()
            .context("expected queued chat.send replay step for transport error")?;
        t_sim += 100;
        let out_transport =
            web_sync.record_replay_err(&step_t.mutation_id, "connection reset", true, t_sim);
        ensure!(
            out_transport == ReplayOutcome::StoppedConnection,
            "transport error must yield StoppedConnection, got {out_transport:?}"
        );
        let evs_transport = build_outbox_replay_events(
            &out_transport,
            step_t.method,
            &step_t.params,
            Err("connection reset"),
            &host_id,
        );
        ensure!(
            evs_transport.is_empty(),
            "StoppedConnection must emit zero rollback events, got {evs_transport:?}"
        );
        act(
            &mut core,
            &mut mounted,
            Box::new(move |ui, _| {
                canban_ui::handle_backend_events(ui, evs_transport);
            }),
        )?;
        let (p_tr, msgs_tr, err_tr) = inspect_thread(&mut core, &mut mounted)?;
        ensure!(
            p_tr.as_ref().map(|p| p.request_key.as_str()) == Some(req_key_fail.as_str())
                && msgs_tr
                    .iter()
                    .any(|m| m.id == format!("optimistic:{req_key_fail}"))
                && err_tr.is_empty(),
            "transport error must preserve pending_turns and optimistic placeholder: p={p_tr:?} err={err_tr:?}"
        );

        // Step (a.2): Retryable 503 (`RetryBackoff`) -> MUST NOT roll back.
        t_sim += 5_000;
        let step_503 = web_sync
            .next_ready_replays(t_sim, 4)
            .into_iter()
            .next()
            .context("expected queued chat.send replay step for 503 retry")?;
        let out_503 = web_sync.record_replay_err_with_snapshot(
            &step_503.mutation_id,
            "503 Service Unavailable",
            false,
            None,
            t_sim,
        );
        ensure!(
            matches!(out_503, ReplayOutcome::RetryBackoff { .. }),
            "503 error must yield RetryBackoff, got {out_503:?}"
        );
        let evs_503 = build_outbox_replay_events(
            &out_503,
            step_503.method,
            &step_503.params,
            Err("503 Service Unavailable"),
            &host_id,
        );
        ensure!(
            evs_503.is_empty(),
            "RetryBackoff must emit zero rollback events, got {evs_503:?}"
        );
        act(
            &mut core,
            &mut mounted,
            Box::new(move |ui, _| {
                canban_ui::handle_backend_events(ui, evs_503);
            }),
        )?;
        let (p_503, msgs_503, err_503) = inspect_thread(&mut core, &mut mounted)?;
        ensure!(
            p_503.as_ref().map(|p| p.request_key.as_str()) == Some(req_key_fail.as_str())
                && msgs_503
                    .iter()
                    .any(|m| m.id == format!("optimistic:{req_key_fail}"))
                && err_503.is_empty(),
            "503 RetryBackoff must preserve pending_turns and optimistic placeholder: p={p_503:?} err={err_503:?}"
        );

        // Step (a.3): Terminal `RpcCallError::Server` -> `PermanentFailed` -> MUST roll back
        // `pending_turns`, remove `optimistic:<key>`, and surface the error.
        t_sim += 10_000;
        let step_perm = web_sync
            .next_ready_replays(t_sim, 4)
            .into_iter()
            .next()
            .context("expected queued chat.send replay step for PermanentFailed")?;
        let perm_err = "409 Conflict: Chat thread is archived";
        let out_perm = web_sync.record_replay_err_with_snapshot(
            &step_perm.mutation_id,
            perm_err,
            false,
            None,
            t_sim,
        );
        ensure!(
            matches!(out_perm, ReplayOutcome::PermanentFailed { .. }),
            "archived thread server error must yield PermanentFailed, got {out_perm:?}"
        );
        let evs_perm = build_outbox_replay_events(
            &out_perm,
            step_perm.method,
            &step_perm.params,
            Err(perm_err),
            &host_id,
        );
        ensure!(
            evs_perm.iter().any(|ev| matches!(
                ev,
                BackendEvent::ChatOutboxFailed { request_key, error, .. }
                    if request_key == &req_key_fail && error.contains("archived")
            )),
            "PermanentFailed must emit BackendEvent::ChatOutboxFailed for {req_key_fail}, got {evs_perm:?}"
        );
        act(
            &mut core,
            &mut mounted,
            Box::new(move |ui, _| {
                canban_ui::handle_backend_events(ui, evs_perm);
            }),
        )?;
        mounted.pump(&mut core, &clock);
        let (p_perm, msgs_perm, err_perm) = inspect_thread(&mut core, &mut mounted)?;
        ensure!(
            p_perm.is_none(),
            "PermanentFailed must clear pending_turns[tid], got {p_perm:?}"
        );
        ensure!(
            !msgs_perm.iter().any(|m| {
                m.id == format!("optimistic:{req_key_fail}")
                    || m.client_request_key.as_deref() == Some(req_key_fail.as_str())
            }),
            "PermanentFailed must remove orphaned optimistic:<key> placeholder from ui.chats.threads[tid]"
        );
        ensure!(
            err_perm.contains("Failed to send message:") && err_perm.contains("archived"),
            "PermanentFailed must surface error to user via operation_error, got {err_perm:?}"
        );
        // Discard the permanently failed outbox item so subsequent sends on the same thread replay.
        web_sync.sync_action(
            &step_perm.mutation_id,
            canban_types::SyncAction::Discard,
            t_sim,
        )?;

        // Step (a.4): Stale `request_key` mismatch protection + (b.1) `chat.send` replay success
        // metadata sync (`assistant_message_id`) + missed assistant reply `ChatDelta` convergence.
        t_sim += 1_000;
        let req_key_ok = submit_optimistic_online_send(
            &mut core,
            &mut mounted,
            &mut web_sync,
            "Optimistic online send that succeeds on replay",
            t_sim,
            11,
        )?;
        ensure!(
            req_key_ok != req_key_fail,
            "new chat.send must mint a distinct request_key"
        );
        // Inject a stale `ChatOutboxFailed` for the OLD `req_key_fail` -> MUST NOT clobber `req_key_ok`!
        let stale_fail_ev = BackendEvent::ChatOutboxFailed {
            host_id: host_id.clone(),
            thread_id: thread_id.clone(),
            request_key: req_key_fail.clone(),
            error: "stale failure from older turn".to_owned(),
        };
        act(
            &mut core,
            &mut mounted,
            Box::new(move |ui, _| {
                canban_ui::handle_backend_events(ui, vec![stale_fail_ev]);
            }),
        )?;
        let (p_stale, msgs_stale, _) = inspect_thread(&mut core, &mut mounted)?;
        ensure!(
            p_stale.as_ref().map(|p| p.request_key.as_str()) == Some(req_key_ok.as_str())
                && msgs_stale
                    .iter()
                    .any(|m| m.id == format!("optimistic:{req_key_ok}")),
            "stale ChatOutboxFailed for older request_key must NOT clobber newer pending_turns/placeholder: p={p_stale:?}"
        );

        // Now replay `req_key_ok` with server `Ok(reply)` containing `assistant_message_id`.
        let step_ok = web_sync
            .next_ready_replays(t_sim, 4)
            .into_iter()
            .find(|s| s.params["client_request_key"].as_str() == Some(req_key_ok.as_str()))
            .context("expected queued chat.send replay step for req_key_ok")?;
        let confirmed_user_21 = make_msg(
            21,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Optimistic online send that succeeds on replay".to_owned(),
            }],
            Some(&req_key_ok),
        );
        let reply_ok = json!({
            "message": confirmed_user_21,
            "created": true,
            "idempotent": false,
            "assistant_message_id": "mob-ux-msg-22",
        });
        let out_ok = web_sync.record_replay_ok(&step_ok.mutation_id, &reply_ok, t_sim + 50);
        ensure!(
            out_ok
                == ReplayOutcome::Applied {
                    method: "chat.send",
                    emitted_chat_delta: true,
                },
            "record_replay_ok must return Applied with emitted_chat_delta=true, got {out_ok:?}"
        );
        let evs_ok = build_outbox_replay_events(
            &out_ok,
            step_ok.method,
            &step_ok.params,
            Ok(&reply_ok),
            &host_id,
        );
        ensure!(
            evs_ok.iter().any(|ev| matches!(
                ev,
                BackendEvent::ChatDelta { host_id: h, .. } if h == &host_id
            )) && evs_ok.iter().any(|ev| matches!(
                ev,
                BackendEvent::ChatOutboxApplied {
                    request_key,
                    assistant_message_id: Some(aid),
                    native_steer: false,
                    user_message_sequence: Some(21),
                    ..
                } if request_key == &req_key_ok && aid == "mob-ux-msg-22"
            )),
            "replay success must emit ChatDelta + ChatOutboxApplied with assistant_message_id, got {evs_ok:?}"
        );
        // Feed only the non-Host events (`ChatDelta` + `ChatOutboxApplied`) first to verify direct
        // metadata synchronization without needing an `app.state` refresh.
        let direct_evs_ok: Vec<BackendEvent> = evs_ok
            .into_iter()
            .filter(|ev| !matches!(ev, BackendEvent::Host { .. }))
            .collect();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |ui, _| {
                canban_ui::handle_backend_events(ui, direct_evs_ok);
            }),
        )?;
        mounted.pump(&mut core, &clock);
        let (p_applied, msgs_applied, _) = inspect_thread(&mut core, &mut mounted)?;
        ensure!(
            p_applied.as_ref().map(|p| p.request_key.as_str()) == Some(req_key_ok.as_str())
                && p_applied
                    .as_ref()
                    .and_then(|p| p.assistant_message_id.as_deref())
                    == Some("mob-ux-msg-22")
                && p_applied
                    .as_ref()
                    .is_some_and(|p| !p.is_native_steer && p.baseline_sequence == 20),
            "ChatOutboxApplied must sync assistant_message_id onto pending_turns[tid] while keeping pre-turn baseline_sequence=20, got {p_applied:?}"
        );
        ensure!(
            msgs_applied
                .iter()
                .any(|m| m.id == "mob-ux-msg-21" && m.sequence == 21)
                && !msgs_applied
                    .iter()
                    .any(|m| m.id == format!("optimistic:{req_key_ok}")),
            "ChatDelta from replay must replace optimistic:<key> with confirmed user message seq=21"
        );

        // Drop the assistant reply `ChatDelta`, advance snapshot `last_sequence = 22` with
        // `active_acp_state = None`, and assert Mobile fetches `chat.messages.list`, renders the
        // reply, and clears `pending_turns`.
        current_msgs.lock().unwrap().push(confirmed_user_21);
        current_msgs.lock().unwrap().push(make_msg(
            22,
            MAIN_BOT_ID,
            ChatSenderKind::Bot,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Assistant reply seq 22 after optimistic_online replay".to_owned(),
            }],
            None,
        ));
        driver.lock().sent_log.clear();
        let tid_conv = thread_id.clone();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |ui, _| {
                ui.snapshot.update(|s| {
                    if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid_conv) {
                        t.last_sequence = 22;
                        t.active_acp_state = None;
                    }
                });
            }),
        )?;
        drain_rpcs(&driver, &current_msgs);
        mounted.pump(&mut core, &clock);
        ensure!(
            driver
                .lock()
                .sent_log
                .iter()
                .any(|(m, _)| *m == "chat.messages.list"),
            "Mobile must fetch chat.messages.list when assistant ChatDelta is dropped after optimistic_online replay"
        );
        ensure!(
            mounted.contains_text("Assistant reply seq 22 after optimistic_online replay"),
            "Mobile must render the fetched assistant reply seq 22"
        );
        let (p_settled, _, _) = inspect_thread(&mut core, &mut mounted)?;
        ensure!(
            p_settled.is_none(),
            "pending_turns must clear once assistant reply seq 22 is fetched, got {p_settled:?}"
        );

        // --- (b.2) `chat.steer` with `native_steer: true` (`optimistic_online: true`) ---
        // Advance `last_sequence` past the settled turn (seq 22 -> 23) when a new active turn
        // starts so `settled_turns` clears naturally and the composer enters "Queue follow-up…".
        t_sim += 1_000;
        let tid_run = thread_id.clone();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |ui, _| {
                let mut next = ui.snapshot.get_untracked();
                if let Some(t) = next.chat_threads.iter_mut().find(|t| t.id == tid_run) {
                    t.last_sequence = 23;
                    t.active_acp_state = Some(AcpSessionState::Running);
                }
                for sess in next
                    .acp_sessions
                    .iter_mut()
                    .filter(|sess| sess.thread_id == tid_run)
                {
                    sess.state = AcpSessionState::Running;
                }
                ui.accept_snapshot(next);
            }),
        )?;
        mounted.pump(&mut core, &clock);
        let comp_steer = mounted
            .input_configs()
            .find_map(|(id, cfg)| (cfg.placeholder == "Queue follow-up…").then_some(id))
            .context("missing Mobile composer in Running state for native_steer test")?;
        mounted.set_input_value(comp_steer, "Steer via optimistic_online");
        ensure!(
            core.component_event(
                comp_steer,
                EventKind::ChangeText,
                &EventPayload::Text {
                    text: "Steer via optimistic_online".to_owned(),
                    count: 12,
                },
            ),
            "Mobile composer rejected ChangeText for steer"
        );
        mounted.pump(&mut core, &clock);
        // Queue the message first, then press "Steer now" to dispatch `chat.steer`.
        mounted.press(&mut core, &clock, "Queue")?;
        mounted.pump(&mut core, &clock);
        driver.lock().requests.clear();
        mounted.press(&mut core, &clock, "Steer now")?;
        let (steer_method, steer_params, steer_tx) = driver
            .lock()
            .requests
            .pop_front()
            .context("pressing 'Steer now' must dispatch chat.steer RPC")?;
        ensure!(
            steer_method == "chat.steer",
            "expected chat.steer RPC, got {steer_method}"
        );
        let req_key_steer = steer_params["client_request_key"]
            .as_str()
            .context("chat.steer params missing client_request_key")?
            .to_owned();
        let mut steer_receipt = web_sync
            .try_enqueue_offline(steer_method, &steer_params, t_sim)
            .context("WebSyncEngine::try_enqueue_offline must accept chat.steer")?
            .context("WebSyncEngine::try_enqueue_offline returned Err for chat.steer")?;
        steer_receipt
            .as_object_mut()
            .context("steer outbox receipt must be JSON object")?
            .insert("optimistic_online".into(), json!(true));
        let _ = steer_tx.send(Ok(steer_receipt));
        mounted.pump(&mut core, &clock);
        let (p_before_steer_ev, _, _) = inspect_thread(&mut core, &mut mounted)?;
        ensure!(
            p_before_steer_ev.as_ref().map(|p| p.request_key.as_str())
                == Some(req_key_steer.as_str()),
            "pending_turns must be armed for req_key_steer={req_key_steer} before ChatOutboxApplied, got {p_before_steer_ev:?}"
        );

        let step_steer = web_sync
            .next_ready_replays(t_sim, 4)
            .into_iter()
            .find(|s| s.params["client_request_key"].as_str() == Some(req_key_steer.as_str()))
            .context("expected queued chat.steer replay step")?;
        let confirmed_steer_24 = make_msg(
            24,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Steer via optimistic_online".to_owned(),
            }],
            Some(&req_key_steer),
        );
        let reply_steer = json!({
            "message": confirmed_steer_24,
            "created": true,
            "idempotent": false,
            "steered": true,
            "native_steer": true,
            "cancelled_previous": false,
            "assistant_message_id": Value::Null,
        });
        let out_steer =
            web_sync.record_replay_ok(&step_steer.mutation_id, &reply_steer, t_sim + 50);
        ensure!(
            out_steer
                == ReplayOutcome::Applied {
                    method: "chat.steer",
                    emitted_chat_delta: true,
                },
            "chat.steer replay must return Applied, got {out_steer:?}"
        );
        let evs_steer = build_outbox_replay_events(
            &out_steer,
            step_steer.method,
            &step_steer.params,
            Ok(&reply_steer),
            &host_id,
        );
        ensure!(
            evs_steer.iter().any(|ev| matches!(
                ev,
                BackendEvent::ChatOutboxApplied {
                    request_key,
                    assistant_message_id: None,
                    native_steer: true,
                    user_message_sequence: Some(24),
                    ..
                } if request_key == &req_key_steer
            )),
            "native_steer replay must emit ChatOutboxApplied with native_steer=true, got {evs_steer:?}"
        );
        let direct_evs_steer: Vec<BackendEvent> = evs_steer
            .into_iter()
            .filter(|ev| !matches!(ev, BackendEvent::Host { .. }))
            .collect();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |ui, _| {
                canban_ui::handle_backend_events(ui, direct_evs_steer);
            }),
        )?;
        mounted.pump(&mut core, &clock);
        let (p_steer, _, _) = inspect_thread(&mut core, &mut mounted)?;
        ensure!(
            p_steer.as_ref().map(|p| p.request_key.as_str()) == Some(req_key_steer.as_str())
                && p_steer.as_ref().is_some_and(|p| {
                    p.is_native_steer
                        && p.assistant_message_id.is_none()
                        && p.baseline_sequence >= 24
                }),
            "ChatOutboxApplied(native_steer=true) must arm pending_turns.is_native_steer and baseline_sequence>=24, got {p_steer:?}"
        );

        // Drop the post-steer assistant reply `ChatDelta`, advance snapshot to seq=25 / None,
        // and verify Mobile fetches `chat.messages.list`, renders the reply, and clears `pending_turns`.
        current_msgs.lock().unwrap().push(confirmed_steer_24);
        current_msgs.lock().unwrap().push(make_msg(
            25,
            MAIN_BOT_ID,
            ChatSenderKind::Bot,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Post-steer assistant reply seq 25".to_owned(),
            }],
            None,
        ));
        driver.lock().sent_log.clear();
        let tid_steer_conv = thread_id.clone();
        act(
            &mut core,
            &mut mounted,
            Box::new(move |ui, _| {
                let mut next = ui.snapshot.get_untracked();
                if let Some(t) = next
                    .chat_threads
                    .iter_mut()
                    .find(|t| t.id == tid_steer_conv)
                {
                    t.last_sequence = 25;
                    t.active_acp_state = None;
                }
                for sess in next
                    .acp_sessions
                    .iter_mut()
                    .filter(|sess| sess.thread_id == tid_steer_conv)
                {
                    sess.state = AcpSessionState::Idle;
                }
                ui.accept_snapshot(next);
            }),
        )?;
        drain_rpcs(&driver, &current_msgs);
        mounted.pump(&mut core, &clock);
        ensure!(
            driver
                .lock()
                .sent_log
                .iter()
                .any(|(m, _)| *m == "chat.messages.list"),
            "Mobile must fetch chat.messages.list after dropped post-steer assistant ChatDelta"
        );
        ensure!(
            mounted.contains_text("Post-steer assistant reply seq 25"),
            "Mobile must render post-steer assistant reply seq 25"
        );
        let (p_steer_done, _, _) = inspect_thread(&mut core, &mut mounted)?;
        ensure!(
            p_steer_done.is_none(),
            "pending_turns must clear after post-steer reply seq 25 lands, got {p_steer_done:?}"
        );
    }

    verify_mobile_reopen_truncated_incremental_catchup(now_ms, base_snapshot)?;
    verify_mobile_reopen_wake_transport_fault_no_stale_poison(now_ms, base_snapshot)?;
    verify_mobile_foreground_cooldown_resync_and_gap_backfill(now_ms, base_snapshot)?;

    Ok(())
}

/// Regression A (`mobile_ui.reopen_truncated_incremental_catchup`):
/// Previous turn `seq = 2` is `> 200 KiB` (terminal), server has `seq = 3, 4`; mount Mobile
/// thread with cached `[1, 2]` and `256 KiB` byte-bounded `chat.messages.list` -> assert Mobile
/// catches up to `seq = 4` without `chat.send`.
fn verify_mobile_reopen_truncated_incremental_catchup(
    now_ms: u64,
    base_snapshot: &Snapshot,
) -> Result<()> {
    type TruncRpcReq = (&'static str, Value, oneshot::Sender<Result<Value>>);
    type TruncAct = Box<dyn FnOnce(Ui, MobileState) + Send>;

    #[derive(Default)]
    struct TruncDriverState {
        next: Option<TruncAct>,
        requests: VecDeque<TruncRpcReq>,
        sent_methods: Vec<&'static str>,
    }
    type TruncDriver = SimPropHandle<TruncDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct TruncProbeProps {
        #[prop(default)]
        snapshot: Prop<Value>,
        #[prop(default)]
        cached: Prop<Value>,
        #[prop(default)]
        now_ms: Prop<u64>,
        #[prop(default)]
        thread_id: Prop<String>,
        #[prop(default)]
        driver: Prop<TruncDriver>,
    }

    #[component]
    fn TruncProbe(props: TruncProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let now_ms = props.now_ms.get_untracked();
        let driver = props.driver.get_untracked();
        let tid = props.thread_id.get_untracked();
        let ui = Ui::with_clock(move || now_ms);
        let state = MobileState::new();
        let req_driver = driver.clone();
        ui.set_rpc_dispatcher(
            canban_types::deterministic_id_gen(2026),
            move |method, params, _project| {
                let (tx, rx) = oneshot::channel();
                let mut st = req_driver.lock();
                st.sent_methods.push(method);
                st.requests.push_back((method, params, tx));
                async move { rx.await? }
            },
        );
        let snapshot: Snapshot =
            serde_json::from_value(props.snapshot.get_untracked()).expect("trunc snap");
        let cached_msgs: Vec<ChatMessage> =
            serde_json::from_value(props.cached.get_untracked()).expect("trunc cached");
        let hw = cached_msgs.iter().map(|m| m.sequence).max().unwrap_or(0);
        let hosts = snapshot.client.host_summaries.values().cloned().collect();
        batch(move || {
            ui.narrow.set(true);
            ui.runtime_clock.set(now_ms);
            ui.apply_hosts(hosts);
            ui.snapshot.set(snapshot);
            ui.snapshot_ready.set(true);
            let mut runtimes = AcpRuntimesState::fallback_preview();
            runtimes.loaded = true;
            ui.chats.acp_runtimes.set(runtimes);
            ui.chats.threads.update(|map| {
                map.insert(
                    tid,
                    ThreadMessagesState {
                        messages: cached_msgs,
                        loading: false,
                        initialized: true,
                        highwater_sequence: hw,
                        has_more_before: false,
                        loading_older: false,
                        history_expanded: false,
                        error: String::new(),
                    },
                );
            });
        });
        view()
            .size_full()
            .child(
                view()
                    .absolute()
                    .label("__trunc_act")
                    .on_press(move |_: &()| {
                        let action = driver.lock().next.take().expect("queued trunc action");
                        action(ui, state);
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
        t.last_sequence = 4;
        t.active_acp_state = None;
    }

    let make_msg = |seq: u64, sender_kind: ChatSenderKind, text: String| ChatMessage {
        id: format!("mob-trunc-msg-{seq}"),
        thread_id: thread_id.clone(),
        sequence: seq,
        client_request_key: None,
        sender_kind,
        sender_id: if sender_kind == ChatSenderKind::User {
            "user".to_owned()
        } else {
            MAIN_BOT_ID.to_owned()
        },
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Text { text }],
        status: ChatMessageStatus::Completed,
        created_at: now_ms + seq * 100,
        updated_at: now_ms + seq * 100,
    };

    // seq=2 is > 200 KiB (terminal assistant turn with large tool output); seq=3 is > 256 KiB
    // so BOTH terminal `after_sequence` and `truncated_by_bytes` continuation are exercised
    // while keeping rendered rows compact inside the 844px mobile viewport!
    let msg1 = make_msg(1, ChatSenderKind::User, "Turn 1 prompt".to_owned());
    let mut msg2 = make_msg(2, ChatSenderKind::Bot, "Turn 1 reply".to_owned());
    msg2.parts.insert(
        0,
        ChatContentPart::ToolCall {
            id: "mob-trunc-tc-2".to_owned(),
            name: "git diff".to_owned(),
            arguments: json!({}),
            status: "completed".to_owned(),
            output: Some(json!("A".repeat(220_000))),
            error: None,
        },
    );
    let mut msg3 = make_msg(
        3,
        ChatSenderKind::Bot,
        "Turn 2 intermediate update".to_owned(),
    );
    msg3.parts.insert(
        0,
        ChatContentPart::ToolCall {
            id: "mob-trunc-tc-3".to_owned(),
            name: "cargo test".to_owned(),
            arguments: json!({}),
            status: "completed".to_owned(),
            output: Some(json!("B".repeat(262_000))),
            error: None,
        },
    );
    let msg4 = make_msg(
        4,
        ChatSenderKind::Bot,
        "Turn 2 reply after background".to_owned(),
    );
    let server_msgs = [msg1.clone(), msg2.clone(), msg3, msg4];
    let cached_msgs = vec![msg1, msg2];

    let driver = TruncDriver::default();
    let snap_val = serde_json::to_value(&snap)?;
    let cached_val = serde_json::to_value(&cached_msgs)?;
    let driver_prop = driver.clone();
    let tid_prop = thread_id.clone();
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
        390.,
        844.,
        now_ms,
        &Root::new::<TruncProbe>(move || TruncProbeProps {
            snapshot: snap_val.clone().into(),
            cached: cached_val.clone().into(),
            now_ms: now_ms.into(),
            thread_id: tid_prop.clone().into(),
            driver: driver_prop.clone().into(),
        }),
    )
    .into_parts();
    let _clock = clock.enter();

    let tid_push = thread_id.clone();
    driver.lock().next.replace(Box::new(move |_, st| {
        st.push_chat(tid_push);
    }));
    mounted.press(&mut core, &clock, "__trunc_act")?;

    // Byte-bounded `chat.messages.list` server mirroring `storage::list_chat_messages_page_bounded`.
    for _ in 0..8 {
        let mut progressed = false;
        loop {
            let req = driver.lock().requests.pop_front();
            let Some((method, params, tx)) = req else {
                break;
            };
            progressed = true;
            ensure!(
                method != "chat.send",
                "reopen_truncated_incremental_catchup must not call chat.send"
            );
            let resp = match method {
                "chat.messages.list" => {
                    let after_seq = params.get("after_sequence").and_then(Value::as_u64);
                    let limit = params
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(canban_ui::web_sync::WEB_CHAT_INITIAL_PAGE_LIMIT)
                        as usize;
                    let max_bytes = params
                        .get("max_bytes")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize);
                    let candidates: Vec<&ChatMessage> = if let Some(after) = after_seq {
                        server_msgs
                            .iter()
                            .filter(|m| m.sequence > after)
                            .take(limit)
                            .collect()
                    } else {
                        let start = server_msgs.len().saturating_sub(limit);
                        server_msgs[start..].iter().collect()
                    };
                    let mut page = Vec::new();
                    let mut acc_bytes = 0usize;
                    let mut truncated = false;
                    for m in candidates {
                        let sz = serde_json::to_vec(m).map(|b| b.len()).unwrap_or(0);
                        if let Some(cap) = max_bytes
                            && !page.is_empty()
                            && acc_bytes.saturating_add(sz) > cap
                        {
                            truncated = true;
                            break;
                        }
                        acc_bytes = acc_bytes.saturating_add(sz);
                        page.push(m.clone());
                    }
                    json!({
                        "thread": { "id": thread_id, "last_sequence": 4 },
                        "messages": page,
                        "has_more_before": false,
                        "truncated_by_bytes": truncated,
                    })
                }
                "acp.runtimes.list" => json!({ "default_acp_agent": "codex", "runtimes": [] }),
                _ => json!({ "ok": true }),
            };
            let _ = tx.send(Ok(resp));
        }
        mounted.pump(&mut core, &clock);
        if !progressed {
            break;
        }
    }

    let hw_cell = Arc::new(Mutex::new((0u64, Vec::<u64>::new())));
    let hw_cell_cb = Arc::clone(&hw_cell);
    let tid_chk = thread_id.clone();
    driver.lock().next.replace(Box::new(move |ui, _| {
        ui.chats.threads.with_untracked(|map| {
            if let Some(st) = map.get(&tid_chk) {
                let seqs: Vec<u64> = st.messages.iter().map(|m| m.sequence).collect();
                *hw_cell_cb.lock().unwrap() = (st.highwater_sequence, seqs);
            }
        });
    }));
    mounted.press(&mut core, &clock, "__trunc_act")?;
    let (final_hw, final_seqs) = hw_cell.lock().unwrap().clone();
    ensure!(
        final_hw == 4 && final_seqs == vec![1, 2, 3, 4],
        "mobile_ui.reopen_truncated_incremental_catchup failed: expected highwater=4 and seqs=[1,2,3,4], got highwater={final_hw} seqs={final_seqs:?}"
    );
    ensure!(
        mounted.contains_text("Turn 2 reply after background"),
        "mobile_ui.reopen_truncated_incremental_catchup must render seq=4 reply without chat.send (visible_texts={:?})",
        mounted
            .text_nodes()
            .map(|(_, t)| t.chars().take(48).collect::<String>())
            .collect::<Vec<_>>()
    );
    record_coverage_hit("mobile_ui.reopen_truncated_incremental_catchup");
    Ok(())
}

/// Regression B (`mobile_ui.reopen_wake_transport_fault_no_stale_poison`):
/// First `chat.messages.list` hits a transient transport fault (or empty cached page) while
/// `ReadCache` has Turn 1 -> assert `highwater_sequence` is NOT poisoned to `summary.last_sequence`
/// and recovery fetches Turn 2 without `chat.send`.
fn verify_mobile_reopen_wake_transport_fault_no_stale_poison(
    now_ms: u64,
    base_snapshot: &Snapshot,
) -> Result<()> {
    type WakeRpcReq = (&'static str, Value, oneshot::Sender<Result<Value>>);
    type WakeAct = Box<dyn FnOnce(Ui, MobileState) + Send>;

    #[derive(Default)]
    struct WakeDriverState {
        next: Option<WakeAct>,
        requests: VecDeque<WakeRpcReq>,
    }
    type WakeDriver = SimPropHandle<WakeDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct WakeProbeProps {
        #[prop(default)]
        snapshot: Prop<Value>,
        #[prop(default)]
        now_ms: Prop<u64>,
        #[prop(default)]
        driver: Prop<WakeDriver>,
    }

    #[component]
    fn WakeProbe(props: WakeProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let now_ms = props.now_ms.get_untracked();
        let driver = props.driver.get_untracked();
        let ui = Ui::with_clock(move || now_ms);
        let state = MobileState::new();
        let req_driver = driver.clone();
        ui.set_rpc_dispatcher(
            canban_types::deterministic_id_gen(2026),
            move |method, params, _project| {
                let (tx, rx) = oneshot::channel();
                req_driver.lock().requests.push_back((method, params, tx));
                async move { rx.await? }
            },
        );
        let snapshot: Snapshot =
            serde_json::from_value(props.snapshot.get_untracked()).expect("wake snap");
        let hosts = snapshot.client.host_summaries.values().cloned().collect();
        batch(move || {
            ui.narrow.set(true);
            ui.runtime_clock.set(now_ms);
            ui.apply_hosts(hosts);
            ui.snapshot.set(snapshot);
            ui.snapshot_ready.set(true);
            let mut runtimes = AcpRuntimesState::fallback_preview();
            runtimes.loaded = true;
            ui.chats.acp_runtimes.set(runtimes);
        });
        view()
            .size_full()
            .child(
                view()
                    .absolute()
                    .label("__wake_act")
                    .on_press(move |_: &()| {
                        let action = driver.lock().next.take().expect("queued wake action");
                        action(ui, state);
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
        t.last_sequence = 4;
        t.active_acp_state = None;
    }

    let make_msg = |seq: u64, sender_kind: ChatSenderKind, text: &str| ChatMessage {
        id: format!("mob-wake-msg-{seq}"),
        thread_id: thread_id.clone(),
        sequence: seq,
        client_request_key: None,
        sender_kind,
        sender_id: if sender_kind == ChatSenderKind::User {
            "user".to_owned()
        } else {
            MAIN_BOT_ID.to_owned()
        },
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Text {
            text: text.to_owned(),
        }],
        status: ChatMessageStatus::Completed,
        created_at: now_ms + seq * 100,
        updated_at: now_ms + seq * 100,
    };

    let t1_msgs = vec![
        make_msg(1, ChatSenderKind::User, "Wake test Turn 1 prompt"),
        make_msg(2, ChatSenderKind::Bot, "Wake test Turn 1 reply"),
    ];
    let all_msgs = vec![
        t1_msgs[0].clone(),
        t1_msgs[1].clone(),
        make_msg(3, ChatSenderKind::User, "Wake test Turn 2 prompt"),
        make_msg(4, ChatSenderKind::Bot, "Wake test Turn 2 reply recovered"),
    ];

    let driver = WakeDriver::default();
    let snap_val = serde_json::to_value(&snap)?;
    let driver_prop = driver.clone();
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
        390.,
        844.,
        now_ms,
        &Root::new::<WakeProbe>(move || WakeProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            driver: driver_prop.clone().into(),
        }),
    )
    .into_parts();
    let _clock = clock.enter();

    let inspect_hw =
        |core: &mut Core<ApproxTextEngine>, mounted: &mut Mounted| -> Result<(u64, Vec<u64>)> {
            let cell = Arc::new(Mutex::new((0u64, Vec::<u64>::new())));
            let cell_cb = Arc::clone(&cell);
            let tid_q = thread_id.clone();
            driver.lock().next.replace(Box::new(move |ui, _| {
                ui.chats.threads.with_untracked(|map| {
                    if let Some(st) = map.get(&tid_q) {
                        *cell_cb.lock().unwrap() = (
                            st.highwater_sequence,
                            st.messages.iter().map(|m| m.sequence).collect(),
                        );
                    }
                });
            }));
            mounted.press(core, &clock, "__wake_act")?;
            let out = cell.lock().unwrap().clone();
            Ok(out)
        };

    // Sub-case 1: Empty cached page response on first open must NOT poison `highwater_sequence` to 4.
    let tid_push1 = thread_id.clone();
    driver.lock().next.replace(Box::new(move |_, st| {
        st.push_chat(tid_push1);
    }));
    mounted.press(&mut core, &clock, "__wake_act")?;
    while let Some((method, _params, tx)) = driver.lock().requests.pop_front() {
        let resp = match method {
            "chat.messages.list" => Ok(json!({
                "messages": [],
                "has_more_before": false,
                "truncated_by_bytes": false,
            })),
            "acp.runtimes.list" => Ok(json!({ "default_acp_agent": "codex", "runtimes": [] })),
            _ => Ok(json!({ "ok": true })),
        };
        let _ = tx.send(resp);
    }
    mounted.pump(&mut core, &clock);
    let (hw_after_empty, seqs_after_empty) = inspect_hw(&mut core, &mut mounted)?;
    ensure!(
        hw_after_empty == 0 && seqs_after_empty.is_empty(),
        "empty chat.messages.list response poisoned highwater_sequence to {hw_after_empty} (expected 0)"
    );

    // Pop and reopen WITHOUT `chat.send` (two separate ticks so `thread_view_inner`
    // genuinely unmounts and remounts) -> must fetch Turn 1 + Turn 2 cleanly.
    driver.lock().next.replace(Box::new(|_, st| {
        st.pop();
    }));
    mounted.press(&mut core, &clock, "__wake_act")?;
    let tid_reopen1 = thread_id.clone();
    driver.lock().next.replace(Box::new(move |_, st| {
        st.push_chat(tid_reopen1);
    }));
    mounted.press(&mut core, &clock, "__wake_act")?;
    let mut fetched_after_empty = false;
    while let Some((method, _params, tx)) = driver.lock().requests.pop_front() {
        ensure!(
            method != "chat.send",
            "wake recovery must not require chat.send"
        );
        let resp = match method {
            "chat.messages.list" => {
                fetched_after_empty = true;
                Ok(json!({
                    "thread": { "id": thread_id, "last_sequence": 4 },
                    "messages": all_msgs,
                    "has_more_before": false,
                    "truncated_by_bytes": false,
                }))
            }
            "acp.runtimes.list" => Ok(json!({ "default_acp_agent": "codex", "runtimes": [] })),
            _ => Ok(json!({ "ok": true })),
        };
        let _ = tx.send(resp);
    }
    mounted.pump(&mut core, &clock);
    let (hw_recovered1, seqs_recovered1) = inspect_hw(&mut core, &mut mounted)?;
    ensure!(
        fetched_after_empty && hw_recovered1 == 4 && seqs_recovered1 == vec![1, 2, 3, 4],
        "reopening after empty page failed to recover Turn 2: fetched={fetched_after_empty} hw={hw_recovered1} seqs={seqs_recovered1:?}"
    );

    // Sub-case 2: Transient transport fault while `ReadCache` has Turn 1 (`[1, 2]`, `highwater = 2`)
    // -> must preserve Turn 1 without poisoning `highwater_sequence`, then recover Turn 2 on reconnect
    // WITHOUT calling `chat.send`.
    let tid_seed = thread_id.clone();
    let t1_seed = t1_msgs.clone();
    driver.lock().next.replace(Box::new(move |ui, st| {
        st.pop();
        ui.chats.threads.update(|map| {
            map.insert(
                tid_seed,
                ThreadMessagesState {
                    messages: t1_seed,
                    loading: false,
                    initialized: true,
                    highwater_sequence: 2,
                    has_more_before: false,
                    loading_older: false,
                    history_expanded: false,
                    error: String::new(),
                },
            );
        });
    }));
    mounted.press(&mut core, &clock, "__wake_act")?;
    let tid_push2 = thread_id.clone();
    driver.lock().next.replace(Box::new(move |_, st| {
        st.push_chat(tid_push2);
    }));
    mounted.press(&mut core, &clock, "__wake_act")?;
    while let Some((method, _params, tx)) = driver.lock().requests.pop_front() {
        let resp = match method {
            "chat.messages.list" => Err(anyhow::anyhow!("TypeError: Load failed")),
            "acp.runtimes.list" => Ok(json!({ "default_acp_agent": "codex", "runtimes": [] })),
            _ => Ok(json!({ "ok": true })),
        };
        let _ = tx.send(resp);
    }
    mounted.pump(&mut core, &clock);
    let (hw_after_fault, seqs_after_fault) = inspect_hw(&mut core, &mut mounted)?;
    ensure!(
        hw_after_fault == 2 && seqs_after_fault == vec![1, 2],
        "wake transport fault corrupted cached Turn 1 state: hw={hw_after_fault} seqs={seqs_after_fault:?}"
    );
    ensure!(
        mounted.contains_text("Wake test Turn 1 reply"),
        "cached Turn 1 must remain visible during wake transport fault"
    );

    // Trigger reconnect recovery WITHOUT `chat.send`.
    driver.lock().next.replace(Box::new(|ui, _| {
        ui.reconnect_epoch.update(|e| *e = e.wrapping_add(1));
    }));
    mounted.press(&mut core, &clock, "__wake_act")?;
    let mut fetched_on_recovery = false;
    while let Some((method, _params, tx)) = driver.lock().requests.pop_front() {
        ensure!(
            method != "chat.send",
            "wake transport fault recovery must not require chat.send"
        );
        let resp = match method {
            "chat.messages.list" => {
                fetched_on_recovery = true;
                Ok(json!({
                    "thread": { "id": thread_id, "last_sequence": 4 },
                    "messages": all_msgs,
                    "has_more_before": false,
                    "truncated_by_bytes": false,
                }))
            }
            "acp.runtimes.list" => Ok(json!({ "default_acp_agent": "codex", "runtimes": [] })),
            _ => Ok(json!({ "ok": true })),
        };
        let _ = tx.send(resp);
    }
    mounted.pump(&mut core, &clock);
    let (hw_final, seqs_final) = inspect_hw(&mut core, &mut mounted)?;
    ensure!(
        fetched_on_recovery
            && hw_final == 4
            && seqs_final == vec![1, 2, 3, 4]
            && mounted.contains_text("Wake test Turn 2 reply recovered"),
        "wake transport fault recovery failed to hydrate Turn 2: fetched={fetched_on_recovery} hw={hw_final} seqs={seqs_final:?}"
    );
    record_coverage_hit("mobile_ui.reopen_wake_transport_fault_no_stale_poison");
    record_coverage_hit("mobile_ui.wake_transport_fault_recovers_without_send");
    Ok(())
}

/// Regression C (`mobile_ui.foreground_cooldown_resync_and_gap_backfill`):
/// 1. `WsConnectionMachine::on_foreground()` within 2s cooldown still triggers `WsAction::Resync`
///    upon `on_ws_frame_activity`.
/// 2. A gapped `FullMessage` `ChatDelta` (`seq = 5` after `highwater = 2`) on an open mobile
///    thread triggers `force_reload_tick` and backfills `seq = 3, 4` without `chat.send`.
fn verify_mobile_foreground_cooldown_resync_and_gap_backfill(
    now_ms: u64,
    base_snapshot: &Snapshot,
) -> Result<()> {
    use canban_types::ChatDeltaPatch;
    use canban_ui::{
        backend::BackendEvent,
        web_engine::{WsAction, WsConnectionMachine},
    };

    // Part 1: `on_foreground()` within 2s cooldown still triggers `WsAction::Resync`.
    let mut ws = WsConnectionMachine::new();
    ws.set_authenticated(true);
    let _ = ws.connect();
    let sock_gen = ws.active_socket_gen();
    let _ = ws.on_ws_open(sock_gen, now_ms);
    ws.mark_resynced(now_ms);
    let fg_acts = ws.on_foreground(now_ms + 500);
    ensure!(
        fg_acts
            .iter()
            .any(|a| matches!(a, WsAction::SendPing { socket_gen } if *socket_gen == sock_gen)),
        "on_foreground while connected must arm ping probe: {fg_acts:?}"
    );
    let pong_acts = ws.on_ws_frame_activity(sock_gen, now_ms + 550);
    ensure!(
        pong_acts.contains(&WsAction::Resync),
        "on_foreground() within 2s cooldown must still emit WsAction::Resync on pong/frame activity, got {pong_acts:?}"
    );

    // Part 2: Gapped `FullMessage` `ChatDelta` (`seq = 5` after `highwater = 2`) on an open
    // mobile thread triggers `force_reload_tick` and backfills `seq = 3, 4` without `chat.send`.
    type GapRpcReq = (&'static str, Value, oneshot::Sender<Result<Value>>);
    type GapAct = Box<dyn FnOnce(Ui, MobileState) + Send>;

    #[derive(Default)]
    struct GapDriverState {
        next: Option<GapAct>,
        requests: VecDeque<GapRpcReq>,
    }
    type GapDriver = SimPropHandle<GapDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct GapProbeProps {
        #[prop(default)]
        snapshot: Prop<Value>,
        #[prop(default)]
        initial_msgs: Prop<Value>,
        #[prop(default)]
        now_ms: Prop<u64>,
        #[prop(default)]
        thread_id: Prop<String>,
        #[prop(default)]
        driver: Prop<GapDriver>,
    }

    #[component]
    fn GapProbe(props: GapProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let now_ms = props.now_ms.get_untracked();
        let driver = props.driver.get_untracked();
        let tid = props.thread_id.get_untracked();
        let ui = Ui::with_clock(move || now_ms);
        let state = MobileState::new();
        let req_driver = driver.clone();
        ui.set_rpc_dispatcher(
            canban_types::deterministic_id_gen(2026),
            move |method, params, _project| {
                let (tx, rx) = oneshot::channel();
                req_driver.lock().requests.push_back((method, params, tx));
                async move { rx.await? }
            },
        );
        let snapshot: Snapshot =
            serde_json::from_value(props.snapshot.get_untracked()).expect("gap snap");
        let initial_msgs: Vec<ChatMessage> =
            serde_json::from_value(props.initial_msgs.get_untracked()).expect("gap initial");
        let hw = initial_msgs.iter().map(|m| m.sequence).max().unwrap_or(0);
        let hosts = snapshot.client.host_summaries.values().cloned().collect();
        batch(move || {
            ui.narrow.set(true);
            ui.runtime_clock.set(now_ms);
            ui.apply_hosts(hosts);
            ui.snapshot.set(snapshot);
            ui.snapshot_ready.set(true);
            let mut runtimes = AcpRuntimesState::fallback_preview();
            runtimes.loaded = true;
            ui.chats.acp_runtimes.set(runtimes);
            ui.chats.threads.update(|map| {
                map.insert(
                    tid.clone(),
                    ThreadMessagesState {
                        messages: initial_msgs,
                        loading: false,
                        initialized: true,
                        highwater_sequence: hw,
                        has_more_before: false,
                        loading_older: false,
                        history_expanded: false,
                        error: String::new(),
                    },
                );
            });
            state.push_chat(tid);
        });
        view()
            .size_full()
            .child(
                view()
                    .absolute()
                    .label("__gap_act")
                    .on_press(move |_: &()| {
                        let action = driver.lock().next.take().expect("queued gap action");
                        action(ui, state);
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
    let host_id = base_snapshot
        .client
        .host_summaries
        .keys()
        .next()
        .cloned()
        .unwrap_or_else(|| "local".to_owned());

    let mut snap = base_snapshot.clone();
    if let Some(t) = snap.chat_threads.iter_mut().find(|t| t.id == thread_id) {
        t.last_sequence = 2;
        t.active_acp_state = None;
    }

    let make_msg = |seq: u64, sender_kind: ChatSenderKind, text: &str| ChatMessage {
        id: format!("mob-gap-msg-{seq}"),
        thread_id: thread_id.clone(),
        sequence: seq,
        client_request_key: None,
        sender_kind,
        sender_id: if sender_kind == ChatSenderKind::User {
            "user".to_owned()
        } else {
            MAIN_BOT_ID.to_owned()
        },
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Text {
            text: text.to_owned(),
        }],
        status: ChatMessageStatus::Completed,
        created_at: now_ms + seq * 100,
        updated_at: now_ms + seq * 100,
    };

    let m1 = make_msg(1, ChatSenderKind::User, "Gap baseline user seq 1");
    let m2 = make_msg(2, ChatSenderKind::Bot, "Gap baseline bot seq 2");
    let m3 = make_msg(3, ChatSenderKind::User, "Backfilled gap user seq 3");
    let m4 = make_msg(4, ChatSenderKind::Bot, "Backfilled gap bot seq 4");
    let m5 = make_msg(5, ChatSenderKind::Bot, "Gapped delta msg seq 5");
    let server_all = vec![m1.clone(), m2.clone(), m3, m4, m5.clone()];

    let driver = GapDriver::default();
    let snap_val = serde_json::to_value(&snap)?;
    let init_val = serde_json::to_value(vec![m1, m2])?;
    let driver_prop = driver.clone();
    let tid_prop = thread_id.clone();
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
        390.,
        844.,
        now_ms,
        &Root::new::<GapProbe>(move || GapProbeProps {
            snapshot: snap_val.clone().into(),
            initial_msgs: init_val.clone().into(),
            now_ms: now_ms.into(),
            thread_id: tid_prop.clone().into(),
            driver: driver_prop.clone().into(),
        }),
    )
    .into_parts();
    let _clock = clock.enter();

    // Drain any initial mount RPCs (`acp.runtimes.list` / `chat.mark_read`).
    while let Some((method, _params, tx)) = driver.lock().requests.pop_front() {
        let resp = match method {
            "acp.runtimes.list" => json!({ "default_acp_agent": "codex", "runtimes": [] }),
            _ => json!({ "ok": true }),
        };
        let _ = tx.send(Ok(resp));
    }
    mounted.pump(&mut core, &clock);

    // Deliver gapped `FullMessage` `ChatDelta` (`seq = 5` after `highwater = 2`) WITHOUT
    // calling `chat.send` and WITHOUT bumping `summary.last_sequence`.
    let gap_ev = BackendEvent::ChatDelta {
        host_id,
        thread_id: thread_id.clone(),
        patch: Some(serde_json::to_value(ChatDeltaPatch::FullMessage {
            message: m5,
        })?),
        message: None,
    };
    driver.lock().next.replace(Box::new(move |ui, _| {
        canban_ui::handle_backend_events(ui, vec![gap_ev]);
    }));
    mounted.press(&mut core, &clock, "__gap_act")?;

    let mut backfilled_via_list = false;
    for _ in 0..4 {
        let mut progressed = false;
        while let Some((method, _params, tx)) = driver.lock().requests.pop_front() {
            progressed = true;
            ensure!(
                method != "chat.send",
                "gapped ChatDelta backfill must not require chat.send"
            );
            let resp = match method {
                "chat.messages.list" => {
                    backfilled_via_list = true;
                    json!({
                        "thread": { "id": thread_id, "last_sequence": 5 },
                        "messages": server_all,
                        "has_more_before": false,
                        "truncated_by_bytes": false,
                    })
                }
                "acp.runtimes.list" => json!({ "default_acp_agent": "codex", "runtimes": [] }),
                _ => json!({ "ok": true }),
            };
            let _ = tx.send(Ok(resp));
        }
        mounted.pump(&mut core, &clock);
        if !progressed {
            break;
        }
    }

    ensure!(
        backfilled_via_list
            && mounted.contains_text("Backfilled gap user seq 3")
            && mounted.contains_text("Backfilled gap bot seq 4")
            && mounted.contains_text("Gapped delta msg seq 5"),
        "gapped FullMessage ChatDelta (seq=5 after highwater=2) failed to trigger force_reload_tick and backfill seq=3,4 (backfilled_via_list={backfilled_via_list})"
    );
    record_coverage_hit("mobile_ui.foreground_cooldown_resync_and_gap_backfill");
    record_coverage_hit("mobile_ui.full_message_gap_backfill");
    Ok(())
}

pub(super) fn verify_mobile_tool_call_zero_flicker(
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

    let snap_val = json!(snap);
    let tid_prop = thread_id.clone();
    let probe_clock = clock_handle.clone();
    let probe_driver = driver.clone();
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
        412.,
        915.,
        sim_now_ms,
        &Root::new::<MobileToolFlickerProbe>(move || MobFlickerProbeProps {
            snapshot: snap_val.clone().into(),
            thread_id: tid_prop.clone().into(),
            sim_clock: probe_clock.clone().into(),
            driver: probe_driver.clone().into(),
        }),
    )
    .into_parts();
    let base_instant = clock.now();
    let _clock = clock.enter();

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
                                history_expanded: false,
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
