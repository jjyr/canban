//! Desktop Chat rendering, tool-call zero-flicker, composer queue-bar geometry, and WCAG theme
//! DST verifiers (extracted by domain ownership from `ui_hover_stability`).
use super::ui_harness::MountedProbeSession;
use super::ui_hover_stability::{APPLY, CARD, PROJECT, STREAM_MSG_ID, host, snapshot};
use crate::{
    trace::{EventTrace, record_coverage_hit},
    ui_probe::{SimMountedTree, SimPropHandle},
};
use anyhow::{Context, Result, ensure};
use canban_types::{
    AcpSessionState, ActionCard, ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind,
    ChatThreadSummary, MAIN_BOT_ID, MAIN_THREAD_ID, Snapshot, ThreadOwner,
};
use canban_ui::{chats, presenter::Ui};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, NodeId, element::Root, prelude::*, time::Clock,
};
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

type Mounted = SimMountedTree;

const CHAT_RUNNING_CMD_COVERAGE: &str = "desktop_ui.chat_running_command_bounded_verified";
const TOOL_CALL_COLLAPSED_EXPANDED_COVERAGE: &str =
    "ui_hover_stability.tool_call_collapsed_and_expanded_verified";
const TOOL_CALL_ZERO_FLICKER_COVERAGE: &str =
    "ui_hover_stability.tool_call_zero_flicker_50_burst_verified";

fn long_running_command_200() -> String {
    let mut s =
        "cargo test --workspace --manifest-path /workspace/canban/Cargo.toml -- --nocapture "
            .to_owned();
    while s.len() < 200 {
        s.push('x');
    }
    s.truncate(200);
    s
}

#[derive(Clone, PartialEq, Props)]
struct ChatRunningCommandProps {
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn ChatRunningCommandProbe(props: ChatRunningCommandProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let long_cmd = long_running_command_200();
    let ui = Ui::with_clock(move || now_ms);
    ui.page.set("chats".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.snapshot.set(snapshot(now_ms));
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);
    ui.chats.selected_thread.set(MAIN_THREAD_ID.into());
    ui.chats.threads.update(|map| {
        map.insert(
            MAIN_THREAD_ID.into(),
            chats::state::ThreadMessagesState {
                messages: vec![
                    ChatMessage {
                        id: "user-cmd-1".into(),
                        thread_id: MAIN_THREAD_ID.into(),
                        sequence: 1,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::User,
                        sender_id: "user".into(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::Text {
                            text: "Run full workspace verification".into(),
                        }],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms - 20_000,
                        updated_at: now_ms - 20_000,
                    },
                    ChatMessage {
                        id: "bot-short-tool-1".into(),
                        thread_id: MAIN_THREAD_ID.into(),
                        sequence: 2,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::Bot,
                        sender_id: MAIN_BOT_ID.into(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::ToolCall {
                            id: "short-tc-1".into(),
                            name: "git diff".into(),
                            arguments: json!({"path": "crates/ui/src/chats/view.rs", "flags": "--stat"}),
                            status: "completed".into(),
                            output: Some(json!("clean-diff-output")),
                            error: None,
                        }],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms - 15_000,
                        updated_at: now_ms - 15_000,
                    },
                    ChatMessage {
                        id: "bot-long-single-tool-1".into(),
                        thread_id: MAIN_THREAD_ID.into(),
                        sequence: 3,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::Bot,
                        sender_id: MAIN_BOT_ID.into(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::ToolCall {
                            id: "long-single-tc-1".into(),
                            name: long_cmd.clone(),
                            arguments: json!({"cmd": "long-single-arg"}),
                            status: "completed".into(),
                            output: Some(json!("long-single-output")),
                            error: None,
                        }],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms - 12_000,
                        updated_at: now_ms - 12_000,
                    },
                    ChatMessage {
                        id: "bot-running-cmd-2".into(),
                        thread_id: MAIN_THREAD_ID.into(),
                        sequence: 4,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::Bot,
                        sender_id: MAIN_BOT_ID.into(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![
                            ChatContentPart::ToolCall {
                                id: "tc-1".into(),
                                name: "git status".into(),
                                arguments: json!({"short": true}),
                                status: "completed".into(),
                                output: Some(json!("clean-status")),
                                error: None,
                            },
                            ChatContentPart::ToolCall {
                                id: "tc-2".into(),
                                name: "cargo check".into(),
                                arguments: json!({"workspace": true}),
                                status: "completed".into(),
                                output: Some(json!("check-ok-output")),
                                error: None,
                            },
                            ChatContentPart::ToolCall {
                                id: "tc-3".into(),
                                name: long_cmd,
                                arguments: json!({"cmd": "long-running-arg"}),
                                status: "running".into(),
                                output: None,
                                error: None,
                            },
                        ],
                        status: ChatMessageStatus::Streaming,
                        created_at: now_ms - 10_000,
                        updated_at: now_ms - 2_000,
                    },
                ],
                loading: false,
                initialized: true,
                highwater_sequence: 4,
                has_more_before: false,
                loading_older: false,
                history_expanded: false,
                error: String::new(),
            },
        );
    });

    view().w(px(640.)).h(px(900.)).child(chats::screen(ui))
}

pub(super) fn verify_chat_running_command_geometry(
    now_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    let long_cmd = long_running_command_200();
    ensure!(long_cmd.len() == 200);
    let expected_running_summary = "Running 3 tools";
    let expected_single_summary = "Ran 1 tool";

    let chat_width = 640.0_f32;
    let chat_left = 0.0_f32;
    let chat_right = chat_width;

    let (mut core, mut mounted, clock) = MountedProbeSession::mount(
        chat_width,
        900.,
        now_ms,
        &Root::new::<ChatRunningCommandProbe>(move || ChatRunningCommandProps {
            now_ms: now_ms.into(),
        }),
        "initial mount of ChatRunningCommandProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

    let interactive_ancestor = |m: &Mounted, node_id: NodeId| -> Option<NodeId> {
        let mut cur = m.nodes.get(&node_id).and_then(|n| n.parent);
        while let Some(pid) = cur {
            if let Some(pnode) = m.nodes.get(&pid) {
                if pnode.interactive_excluding(Some(APPLY)) {
                    return Some(pid);
                }
                cur = pnode.parent;
            } else {
                break;
            }
        }
        None
    };

    let is_descendant_of = |m: &Mounted, node_id: NodeId, ancestor: NodeId| -> bool {
        let mut c = m.nodes.get(&node_id).and_then(|n| n.parent);
        while let Some(pid) = c {
            if pid == ancestor {
                return true;
            }
            c = m.nodes.get(&pid).and_then(|n| n.parent);
        }
        false
    };

    let check_bounded = |m: &Mounted, id: NodeId, what: &str| -> Result<(f32, f32, f32, f32)> {
        let rect = m
            .abs_rect(id)
            .with_context(|| format!("missing frame for {what} ({id})"))?;
        ensure!(
            rect.2 > 0.0,
            "{what} ({id}) has non-positive width {}",
            rect.2
        );
        ensure!(
            rect.0 >= chat_left && rect.0 + rect.2 <= chat_right + 1.0,
            "{what} ({id}) rect x={}..{} escaped bounded chat column [{chat_left}, {chat_right}]",
            rect.0,
            rect.0 + rect.2
        );
        Ok(rect)
    };

    // 1. Collapsed state: Option A count-only summaries, ZERO <cmd>/tool-name leak!
    let collapsed_texts: Vec<String> = mounted
        .nodes
        .values()
        .map(|n| n.text.clone())
        .filter(|t| !t.is_empty())
        .collect();
    for forbidden in [
        long_cmd.as_str(),
        "cargo test",
        "git diff",
        "git status",
        "cargo check",
        "· 3 tools",
        "Running tools…",
        "Thinking…",
    ] {
        ensure!(
            !collapsed_texts.iter().any(|t| t.contains(forbidden)),
            "collapsed tool-group UI must NEVER leak raw command/tool name or stale footer {forbidden:?}; rendered={collapsed_texts:?}"
        );
    }

    let running_summary_text_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.text == expected_running_summary).then_some(id))
        .with_context(|| {
            format!(
                "missing collapsed summary {expected_running_summary:?}; rendered texts: {collapsed_texts:?}"
            )
        })?;
    let running_summary_btn_id = interactive_ancestor(&mounted, running_summary_text_id)
        .context("missing interactive summary_btn ancestor for 'Running 3 tools'")?;
    let elapsed_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.text == "10.0s" && is_descendant_of(&mounted, id, running_summary_btn_id))
                .then_some(id)
        })
        .context("missing elapsed timer '10.0s' inside 'Running 3 tools' summary_btn")?;
    let running_chevron_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| {
            (node.text == "▸" && is_descendant_of(&mounted, id, running_summary_btn_id))
                .then_some(id)
        })
        .context("missing collapsed chevron '▸' inside 'Running 3 tools' summary_btn")?;

    let btn_rect = check_bounded(
        &mounted,
        running_summary_btn_id,
        "running tool-group summary_btn",
    )?;
    let text_rect = check_bounded(
        &mounted,
        running_summary_text_id,
        "running tool-group summary text",
    )?;
    let elapsed_rect = check_bounded(&mounted, elapsed_id, "running tool-group elapsed timer")?;
    let chevron_rect = check_bounded(&mounted, running_chevron_id, "running tool-group chevron")?;
    ensure!(
        text_rect.3 <= 24.0 && btn_rect.3 <= 32.0,
        "running tool-group header must stay single-line (text_h={}, btn_h={})",
        text_rect.3,
        btn_rect.3
    );

    // Both 1-tool completed messages must render collapsed as count-only "Ran 1 tool" with "✓" + "▸".
    let mut single_summary_ids: Vec<(f32, NodeId, NodeId)> = mounted
        .nodes
        .iter()
        .filter_map(|(&id, node)| {
            if node.text == expected_single_summary {
                let btn = interactive_ancestor(&mounted, id)?;
                let y = mounted.abs_rect(btn).map(|r| r.1).unwrap_or(0.0);
                Some((y, id, btn))
            } else {
                None
            }
        })
        .collect();
    single_summary_ids.sort_by(|a, b| a.0.total_cmp(&b.0));
    ensure!(
        single_summary_ids.len() == 2,
        "expected exactly 2 collapsed 'Ran 1 tool' headers, found {}: texts={collapsed_texts:?}",
        single_summary_ids.len()
    );
    let (_, short_single_text_id, short_single_btn_id) = single_summary_ids[0];
    let (_, long_single_text_id, long_single_btn_id) = single_summary_ids[1];
    let short_rect = check_bounded(&mounted, short_single_text_id, "short 1-tool summary")?;
    let _long_single_rect = check_bounded(&mounted, long_single_text_id, "long 1-tool summary")?;
    ensure!(
        short_rect.2 > 20.0 && short_rect.3 <= 24.0,
        "1-tool collapsed summary geometry invalid: {short_rect:?}"
    );
    ensure!(
        mounted.nodes.iter().any(|(&id, n)| {
            n.text == "✓" && is_descendant_of(&mounted, id, short_single_btn_id)
        }),
        "1-tool completed summary must show '✓' glyph"
    );

    // 2. Expand 1-tool short view ("git diff") -> full tool name, unclipped status pill, args, output!
    ensure!(
        core.component_event(short_single_btn_id, EventKind::Press, &EventPayload::None),
        "failed to press short 1-tool summary button"
    );
    mounted.pump_with_layout(&mut core, &clock)?;
    let short_tool_name_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.text == "git diff").then_some(id))
        .context("expanded 1-tool view missing full tool name 'git diff'")?;
    let _ = check_bounded(&mounted, short_tool_name_id, "expanded 1-tool name")?;
    let completed_pill_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.text == "Completed").then_some(id))
        .context("expanded 1-tool view missing 'Completed' status pill")?;
    let pill_rect = check_bounded(&mounted, completed_pill_id, "expanded 1-tool status pill")?;
    ensure!(
        pill_rect.2 >= 40.0 && pill_rect.3 <= 28.0,
        "expanded 1-tool status pill clipped or wrapped: {pill_rect:?}"
    );
    ensure!(
        mounted.nodes.values().any(|n| n.text == "Arguments")
            && mounted.nodes.values().any(|n| n.text.contains("--stat"))
            && mounted.nodes.values().any(|n| n.text == "Output")
            && mounted
                .nodes
                .values()
                .any(|n| n.text.contains("clean-diff-output")),
        "expanded 1-tool view must render Arguments, args payload, Output, and output payload"
    );

    // 3. Expand 1-tool 200-char command view -> bounded header with unclipped 'Completed' pill + args + output!
    ensure!(
        core.component_event(long_single_btn_id, EventKind::Press, &EventPayload::None),
        "failed to press 200-char 1-tool summary button"
    );
    mounted.pump_with_layout(&mut core, &clock)?;
    let long_single_name_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.text == long_cmd).then_some(id))
        .context("expanded 200-char 1-tool view missing full command")?;
    let _ = check_bounded(
        &mounted,
        long_single_name_id,
        "expanded 200-char 1-tool name",
    )?;
    let completed_pills: Vec<NodeId> = mounted
        .nodes
        .iter()
        .filter_map(|(&id, n)| (n.text == "Completed").then_some(id))
        .collect();
    ensure!(
        completed_pills.len() == 2,
        "both expanded 1-tool views must render unclipped 'Completed' status pills, got {}",
        completed_pills.len()
    );
    for pid in completed_pills {
        let r = check_bounded(&mounted, pid, "expanded 1-tool Completed pill")?;
        ensure!(
            r.2 >= 40.0 && r.3 <= 28.0,
            "expanded 1-tool Completed pill clipped with 200-char command: {r:?}"
        );
    }
    ensure!(
        mounted
            .nodes
            .values()
            .any(|n| n.text.contains("long-single-arg"))
            && mounted
                .nodes
                .values()
                .any(|n| n.text.contains("long-single-output")),
        "expanded 200-char 1-tool view must render args and output"
    );

    // 4. Expand N-tool active view ("Running 3 tools") -> renders all 3 tool rows, bounded + expandable args/output!
    ensure!(
        core.component_event(
            running_summary_btn_id,
            EventKind::Press,
            &EventPayload::None
        ),
        "failed to press 'Running 3 tools' summary button"
    );
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        mounted.nodes.iter().any(|(&id, n)| {
            n.text == "▾" && is_descendant_of(&mounted, id, running_summary_btn_id)
        }),
        "expanding 'Running 3 tools' must flip chevron to '▾'"
    );
    for row_name in ["git status", "cargo check"] {
        let row_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, n)| (n.text == row_name).then_some(id))
            .with_context(|| format!("expanded N-tool view missing tool row {row_name:?}"))?;
        let _ = check_bounded(&mounted, row_id, row_name)?;
    }
    let long_row_ids: Vec<NodeId> = mounted
        .nodes
        .iter()
        .filter_map(|(&id, n)| (n.text == long_cmd).then_some(id))
        .collect();
    ensure!(
        long_row_ids.len() == 2,
        "expected long_cmd in both expanded 1-tool view and expanded N-tool row, found {}",
        long_row_ids.len()
    );
    for &lid in &long_row_ids {
        let _ = check_bounded(&mounted, lid, "expanded N-tool long_cmd row")?;
    }
    // Expand the cargo check row and long running row inside the N-tool group to verify args & output.
    let cargo_row_btn = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.text == "cargo check").then_some(id))
        .and_then(|id| interactive_ancestor(&mounted, id))
        .context("missing interactive row button for 'cargo check'")?;
    ensure!(
        core.component_event(cargo_row_btn, EventKind::Press, &EventPayload::None),
        "failed to expand 'cargo check' row"
    );
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        mounted
            .nodes
            .values()
            .any(|n| n.text.contains("check-ok-output")),
        "expanding 'cargo check' row inside N-tool view must render its output"
    );
    let long_running_row_btn = long_row_ids
        .iter()
        .filter_map(|&id| interactive_ancestor(&mounted, id))
        .next()
        .context("missing interactive row button for 200-char running row")?;
    ensure!(
        core.component_event(long_running_row_btn, EventKind::Press, &EventPayload::None),
        "failed to expand 200-char running row"
    );
    mounted.pump_with_layout(&mut core, &clock)?;
    ensure!(
        mounted
            .nodes
            .values()
            .any(|n| n.text.contains("long-running-arg")),
        "expanding 200-char running row inside N-tool view must render its arguments"
    );

    trace.record_actor(
        100,
        now_ms,
        "Chats",
        "running-command geometry",
        json!({
            "chat_right": chat_right,
            "summary_btn_right": btn_rect.0 + btn_rect.2,
            "summary_text_w": text_rect.2,
            "elapsed_right": elapsed_rect.0 + elapsed_rect.2,
            "chevron_right": chevron_rect.0 + chevron_rect.2,
            "short_tool_w": short_rect.2,
            "pill_w": pill_rect.2,
        })
        .to_string(),
    );
    record_coverage_hit(CHAT_RUNNING_CMD_COVERAGE);
    record_coverage_hit(TOOL_CALL_COLLAPSED_EXPANDED_COVERAGE);
    Ok(())
}

pub(super) fn verify_desktop_tool_call_zero_flicker(
    seed: u64,
    start_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    type FlickerAct = Box<dyn FnOnce(Ui) + Send>;

    #[derive(Default)]
    struct FlickerDriverState {
        next: Option<FlickerAct>,
    }
    type FlickerDriver = SimPropHandle<FlickerDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct FlickerProbeProps {
        #[prop(default)]
        start_ms: Prop<u64>,
        #[prop(default)]
        sim_clock: Prop<SimPropHandle<Arc<AtomicU64>>>,
        #[prop(default)]
        driver: Prop<FlickerDriver>,
    }

    #[component]
    fn DesktopToolFlickerProbe(props: FlickerProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let start_ms = props.start_ms.get_untracked();
        let sim_clock = Arc::clone(&*props.sim_clock.get_untracked().lock());
        let driver = props.driver.get_untracked();
        let ui = Ui::with_clock(move || sim_clock.load(Ordering::Relaxed));
        ui.page.set("chats".into());
        ui.project.set(PROJECT.into());
        ui.onboarded.set(true);
        ui.snapshot_ready.set(true);
        ui.snapshot.set(snapshot(start_ms));
        ui.hosts.set(vec![host("local", "Desktop", start_ms)]);
        ui.chats.selected_thread.set(MAIN_THREAD_ID.into());
        view()
            .w(px(640.))
            .h(px(900.))
            .relative()
            .child(
                view()
                    .absolute()
                    .label("__desktop_flicker_act")
                    .on_press(move |_: &()| {
                        let act = driver.lock().next.take();
                        if let Some(f) = act {
                            f(ui);
                        }
                    }),
            )
            .child(chats::screen(ui))
    }

    let long_cmd = long_running_command_200();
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

    let mut rng = StdRng::seed_from_u64(seed ^ 0xD35C_F11C_0001);
    let mut sim_now_ms = start_ms;
    let clock_atomic = Arc::new(AtomicU64::new(sim_now_ms));
    let clock_handle = SimPropHandle::new(Arc::clone(&clock_atomic));
    let driver = FlickerDriver::default();

    let probe_driver = driver.clone();
    let probe_clock = clock_handle.clone();
    let (mut core, mut mounted, clock) = MountedProbeSession::mount(
        640.,
        900.,
        sim_now_ms,
        &Root::new::<DesktopToolFlickerProbe>(move || FlickerProbeProps {
            start_ms: start_ms.into(),
            sim_clock: probe_clock.clone().into(),
            driver: probe_driver.clone().into(),
        }),
        "initial mount of DesktopToolFlickerProbe",
    )?
    .into_parts();
    let base_instant = clock.now();
    let _clock = clock.enter();

    let apply = |core: &mut Core<ApproxTextEngine>,
                 mounted: &mut Mounted,
                 clock: &Clock,
                 clock_atomic: &Arc<AtomicU64>,
                 now_ms: u64,
                 act: FlickerAct|
     -> Result<()> {
        clock_atomic.store(now_ms, Ordering::Relaxed);
        clock.advance_to(base_instant + Duration::from_millis(now_ms.saturating_sub(start_ms)));
        driver.lock().next = Some(act);
        mounted.press_label(core, clock, "__desktop_flicker_act")?;
        mounted.pump_with_layout(core, clock)?;
        Ok(())
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum GroupVisualPhase {
        None,
        Running,
        Completed,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum FooterVisualPhase {
        None,
        Thinking,
        RunningTools,
        AwaitingApproval,
        Writing,
    }

    let extract_ui_phases = |m: &Mounted| -> (Option<String>, GroupVisualPhase, FooterVisualPhase) {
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
            Some(l) if l.starts_with("Running ") => GroupVisualPhase::Running,
            Some(l) if l.starts_with("Ran ") => GroupVisualPhase::Completed,
            _ => GroupVisualPhase::None,
        };
        let footer_phase = if texts.contains(&"Awaiting approval") {
            FooterVisualPhase::AwaitingApproval
        } else if texts.contains(&"Thinking…") {
            FooterVisualPhase::Thinking
        } else if texts.contains(&"Running tools…") {
            FooterVisualPhase::RunningTools
        } else if texts.contains(&"Writing…") {
            FooterVisualPhase::Writing
        } else {
            FooterVisualPhase::None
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
                    "Desktop collapsed/footer leaked command token {leak:?} at {step_desc}: rendered text={:?}",
                    n.text
                );
            }
        }
        Ok(())
    };

    let user_msg = ChatMessage {
        id: "flicker-user-1".into(),
        thread_id: MAIN_THREAD_ID.into(),
        sequence: 1,
        client_request_key: None,
        sender_kind: ChatSenderKind::User,
        sender_id: "user".into(),
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Text {
            text: "Audit workspace across 50 steps".into(),
        }],
        status: ChatMessageStatus::Completed,
        created_at: start_ms - 1_000,
        updated_at: start_ms - 1_000,
    };

    let mut snap = snapshot(start_ms);
    if let Some(t) = snap
        .chat_threads
        .iter_mut()
        .find(|t| t.id == MAIN_THREAD_ID)
    {
        t.active_acp_state = Some(AcpSessionState::Running);
    }

    let mut burst_msg = ChatMessage {
        id: "flicker-bot-50".into(),
        thread_id: MAIN_THREAD_ID.into(),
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

    let mut group_timeline: Vec<(GroupVisualPhase, u64)> = Vec::new();
    let mut footer_timeline: Vec<(FooterVisualPhase, u64)> = Vec::new();
    let mut record_timeline = |gp: GroupVisualPhase, fp: FooterVisualPhase, ts: u64| {
        if group_timeline.last().map(|(p, _)| *p) != Some(gp) {
            group_timeline.push((gp, ts));
        }
        if footer_timeline.last().map(|(p, _)| *p) != Some(fp) {
            footer_timeline.push((fp, ts));
        }
    };

    let mut observed_labels: Vec<String> = Vec::new();
    let mut steps_sampled: u64 = 0;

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
        apply(
            core,
            mounted,
            clock,
            clock_atomic,
            now_ms,
            Box::new(move |ui| {
                batch(move || {
                    ui.runtime_clock.set(now_ms);
                    ui.snapshot.set(snap_clone);
                    ui.chats.threads.update(|map| {
                        let hw = msgs_clone.iter().map(|m| m.sequence).max().unwrap_or(0);
                        map.insert(
                            MAIN_THREAD_ID.into(),
                            chats::state::ThreadMessagesState {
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

    // Drive 50 back-to-back tool calls with seed-randomized <500ms run & gap timings.
    for tool_idx in 1..=50_usize {
        let cmd_name = sample_cmds[(tool_idx - 1 + (seed as usize)) % sample_cmds.len()].to_owned();
        let tool_id = format!("burst-tc-{tool_idx}");
        let expected_noun = if tool_idx == 1 { "tool" } else { "tools" };
        let expected_label = format!("Running {tool_idx} {expected_noun}");

        // (a) Tool starts (`status: "running"`)
        burst_msg.parts.push(ChatContentPart::ToolCall {
            id: tool_id,
            name: cmd_name,
            arguments: json!({"step": tool_idx, "cmd": "bash -c rg"}),
            status: "running".into(),
            output: None,
            error: None,
        });
        burst_msg.updated_at = sim_now_ms;
        let msgs = vec![user_msg.clone(), burst_msg.clone()];

        // Sample production projections on start
        let summary = chats::state::summarize_tool_call_group(&burst_msg.parts, true, true);
        ensure!(
            summary.tool_count == tool_idx
                && summary.is_active
                && summary.has_in_progress_tool
                && summary.label == expected_label,
            "Desktop start projection mismatch at tool {tool_idx}: {summary:?}"
        );
        ensure!(
            chats::state::is_trailing_tool_group_active(&burst_msg),
            "is_trailing_tool_group_active must be true on tool {tool_idx} start"
        );
        ensure!(
            chats::state::effective_tool_call_status("running", true) == "running",
            "effective_tool_call_status must preserve 'running' while streaming"
        );
        let phase = chats::state::streaming_phase_and_start(&snap, MAIN_THREAD_ID, &msgs);
        ensure!(
            phase.as_ref().map(|(p, _)| p.as_str()) == Some("Running tools…"),
            "streaming_phase_and_start mismatch at tool {tool_idx} start: {phase:?}"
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
        assert_no_cmd_leak(&mounted, &format!("tool {tool_idx} start"))?;
        let (lbl, gp, fp) = extract_ui_phases(&mounted);
        ensure!(
            lbl.as_deref() == Some(expected_label.as_str())
                && gp == GroupVisualPhase::Running
                && fp == FooterVisualPhase::None,
            "Desktop UI mismatch at tool {tool_idx} start: lbl={lbl:?} gp={gp:?} fp={fp:?}"
        );
        if observed_labels.last() != Some(&expected_label) {
            observed_labels.push(expected_label.clone());
        }
        record_timeline(gp, fp, sim_now_ms);
        steps_sampled += 1;

        // (b) Tool runs for 20ms..180ms (seed RNG) and completes (`status: "completed"`)
        let run_dur_ms: u64 = rng.random_range(20..=180);
        sim_now_ms += run_dur_ms;
        if let Some(ChatContentPart::ToolCall { status, output, .. }) = burst_msg.parts.last_mut() {
            *status = "completed".into();
            *output = Some(json!("ok"));
        }
        burst_msg.updated_at = sim_now_ms;
        let msgs = vec![user_msg.clone(), burst_msg.clone()];

        let summary_done = chats::state::summarize_tool_call_group(&burst_msg.parts, true, true);
        ensure!(
            summary_done.tool_count == tool_idx
                && summary_done.is_active
                && !summary_done.has_in_progress_tool
                && summary_done.label == expected_label,
            "Desktop tool-complete projection must hold active '{expected_label}' across inter-tool gap: {summary_done:?}"
        );
        ensure!(
            chats::state::is_trailing_tool_group_active(&burst_msg),
            "is_trailing_tool_group_active must stay true immediately after tool {tool_idx} completes"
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
        assert_no_cmd_leak(&mounted, &format!("tool {tool_idx} complete"))?;
        let (lbl, gp, fp) = extract_ui_phases(&mounted);
        ensure!(
            lbl.as_deref() == Some(expected_label.as_str())
                && gp == GroupVisualPhase::Running
                && fp == FooterVisualPhase::None,
            "Desktop <500ms flicker detected on tool {tool_idx} complete! lbl={lbl:?} gp={gp:?} fp={fp:?}"
        );
        record_timeline(gp, fp, sim_now_ms);
        steps_sampled += 1;

        // Mid-burst WaitingPermission parity check at tool 25 (must show "Awaiting approval", never "Thinking…")
        if tool_idx == 25 {
            sim_now_ms += 40;
            if let Some(t) = snap
                .chat_threads
                .iter_mut()
                .find(|t| t.id == MAIN_THREAD_ID)
            {
                t.active_acp_state = Some(AcpSessionState::WaitingPermission);
            }
            let phase_wp = chats::state::streaming_phase_and_start(&snap, MAIN_THREAD_ID, &msgs);
            ensure!(
                phase_wp.as_ref().map(|(p, _)| p.as_str()) == Some("Awaiting approval"),
                "Desktop WaitingPermission projection must be 'Awaiting approval', got {phase_wp:?}"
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
            assert_no_cmd_leak(&mounted, "tool 25 WaitingPermission")?;
            let (lbl_wp, gp_wp, fp_wp) = extract_ui_phases(&mounted);
            ensure!(
                lbl_wp.as_deref() == Some(expected_label.as_str())
                    && gp_wp == GroupVisualPhase::Running
                    && fp_wp == FooterVisualPhase::AwaitingApproval
                    && !mounted.nodes.values().any(|n| n.text == "Thinking…"),
                "Desktop WaitingPermission must show 'Awaiting approval' without flashing 'Thinking…': lbl={lbl_wp:?} gp={gp_wp:?} fp={fp_wp:?}"
            );
            record_timeline(gp_wp, fp_wp, sim_now_ms);
            steps_sampled += 1;

            // Resume running after permission granted
            sim_now_ms += 40;
            if let Some(t) = snap
                .chat_threads
                .iter_mut()
                .find(|t| t.id == MAIN_THREAD_ID)
            {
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
                    && gp_res == GroupVisualPhase::Running
                    && fp_res == FooterVisualPhase::None,
                "Desktop resume after WaitingPermission must suppress footer cleanly: lbl={lbl_res:?} gp={gp_res:?} fp={fp_res:?}"
            );
            record_timeline(gp_res, fp_res, sim_now_ms);
            steps_sampled += 1;
        }

        // (c) Inter-tool gap (30ms..150ms total, including empty/whitespace Text and Thinking frames!)
        if tool_idx < 50 {
            let total_gap_ms: u64 = rng.random_range(30..=150);
            let gap_part_1 = total_gap_ms / 3;
            let gap_part_2 = total_gap_ms / 3;
            let gap_part_3 = total_gap_ms - gap_part_1 - gap_part_2;

            // Empty/whitespace Text frame
            sim_now_ms += gap_part_1;
            burst_msg.parts.push(ChatContentPart::Text {
                text: "  \n\t ".into(),
            });
            burst_msg.updated_at = sim_now_ms;
            let msgs_ws = vec![user_msg.clone(), burst_msg.clone()];
            ensure!(
                chats::state::is_trailing_tool_group_active(&burst_msg),
                "whitespace Text frame must NOT break trailing tool group at tool {tool_idx}"
            );
            push_state(
                &mut core,
                &mut mounted,
                &clock,
                &clock_atomic,
                sim_now_ms,
                &snap,
                &msgs_ws,
            )?;
            assert_no_cmd_leak(&mounted, &format!("tool {tool_idx} empty Text gap"))?;
            let (lbl_ws, gp_ws, fp_ws) = extract_ui_phases(&mounted);
            ensure!(
                lbl_ws.as_deref() == Some(expected_label.as_str())
                    && gp_ws == GroupVisualPhase::Running
                    && fp_ws == FooterVisualPhase::None,
                "Desktop <500ms flicker on empty Text gap after tool {tool_idx}: lbl={lbl_ws:?} gp={gp_ws:?} fp={fp_ws:?}"
            );
            record_timeline(gp_ws, fp_ws, sim_now_ms);
            steps_sampled += 1;

            // Thinking frame
            sim_now_ms += gap_part_2;
            burst_msg.parts.push(ChatContentPart::Thinking {
                text: format!("Planning next tool call after step {tool_idx}"),
            });
            burst_msg.updated_at = sim_now_ms;
            let msgs_th = vec![user_msg.clone(), burst_msg.clone()];
            ensure!(
                chats::state::is_trailing_tool_group_active(&burst_msg),
                "Thinking frame must NOT break trailing tool group at tool {tool_idx}"
            );
            push_state(
                &mut core,
                &mut mounted,
                &clock,
                &clock_atomic,
                sim_now_ms,
                &snap,
                &msgs_th,
            )?;
            assert_no_cmd_leak(&mounted, &format!("tool {tool_idx} Thinking gap"))?;
            let (lbl_th, gp_th, fp_th) = extract_ui_phases(&mounted);
            ensure!(
                lbl_th.as_deref() == Some(expected_label.as_str())
                    && gp_th == GroupVisualPhase::Running
                    && fp_th == FooterVisualPhase::None,
                "Desktop <500ms Thinking flicker after tool {tool_idx}: lbl={lbl_th:?} gp={gp_th:?} fp={fp_th:?}"
            );
            record_timeline(gp_th, fp_th, sim_now_ms);
            steps_sampled += 1;

            sim_now_ms += gap_part_3;
        }
    }

    // (d) Final non-empty Text arrives while still Streaming -> single transition to "Ran 50 tools" + "Writing…"
    sim_now_ms += 60;
    burst_msg.parts.push(ChatContentPart::Text {
        text: "Completed all 50 deterministic verification checks.".into(),
    });
    burst_msg.updated_at = sim_now_ms;
    let msgs_final_stream = vec![user_msg.clone(), burst_msg.clone()];
    ensure!(
        !chats::state::is_trailing_tool_group_active(&burst_msg),
        "non-empty final Text must end trailing tool group active state"
    );
    let phase_writing =
        chats::state::streaming_phase_and_start(&snap, MAIN_THREAD_ID, &msgs_final_stream);
    ensure!(
        phase_writing.as_ref().map(|(p, _)| p.as_str()) == Some("Writing…"),
        "streaming_phase_and_start with final Text must be 'Writing…', got {phase_writing:?}"
    );
    push_state(
        &mut core,
        &mut mounted,
        &clock,
        &clock_atomic,
        sim_now_ms,
        &snap,
        &msgs_final_stream,
    )?;
    assert_no_cmd_leak(&mounted, "final streaming text")?;
    let (lbl_txt, gp_txt, fp_txt) = extract_ui_phases(&mounted);
    ensure!(
        lbl_txt.as_deref() == Some("Ran 50 tools")
            && gp_txt == GroupVisualPhase::Completed
            && fp_txt == FooterVisualPhase::Writing,
        "Desktop final streaming text transition mismatch: lbl={lbl_txt:?} gp={gp_txt:?} fp={fp_txt:?}"
    );
    observed_labels.push("Ran 50 tools".to_owned());
    record_timeline(gp_txt, fp_txt, sim_now_ms);
    steps_sampled += 1;

    // (e) Message transitions to Completed -> footer clears, group remains "Ran 50 tools"
    sim_now_ms += 50;
    burst_msg.status = ChatMessageStatus::Completed;
    burst_msg.updated_at = sim_now_ms;
    if let Some(t) = snap
        .chat_threads
        .iter_mut()
        .find(|t| t.id == MAIN_THREAD_ID)
    {
        t.active_acp_state = None;
    }
    let msgs_done = vec![user_msg.clone(), burst_msg.clone()];
    ensure!(
        chats::state::streaming_phase_and_start(&snap, MAIN_THREAD_ID, &msgs_done).is_none(),
        "completed thread must have no streaming phase"
    );
    push_state(
        &mut core,
        &mut mounted,
        &clock,
        &clock_atomic,
        sim_now_ms,
        &snap,
        &msgs_done,
    )?;
    assert_no_cmd_leak(&mounted, "message completed")?;
    let (lbl_done, gp_done, fp_done) = extract_ui_phases(&mounted);
    ensure!(
        lbl_done.as_deref() == Some("Ran 50 tools")
            && gp_done == GroupVisualPhase::Completed
            && fp_done == FooterVisualPhase::None,
        "Desktop completed message mismatch: lbl={lbl_done:?} gp={gp_done:?} fp={fp_done:?}"
    );
    record_timeline(gp_done, fp_done, sim_now_ms);
    steps_sampled += 1;

    // Verify monotonic label sequence: Running 1 tool -> Running 2 tools -> ... -> Running 50 tools -> Ran 50 tools
    let mut expected_sequence: Vec<String> = (1..=50_usize)
        .map(|i| {
            let noun = if i == 1 { "tool" } else { "tools" };
            format!("Running {i} {noun}")
        })
        .collect();
    expected_sequence.push("Ran 50 tools".to_owned());
    ensure!(
        observed_labels == expected_sequence,
        "Desktop collapsed label sequence was not strictly monotonic: observed_len={} expected_len={}",
        observed_labels.len(),
        expected_sequence.len()
    );

    // Hard <500ms flicker dwell timeline check across entire burst!
    ensure!(
        group_timeline.len() == 2
            && group_timeline[0].0 == GroupVisualPhase::Running
            && group_timeline[1].0 == GroupVisualPhase::Completed,
        "Desktop group visual timeline must have exactly one Running -> Completed transition (ZERO <500ms flickers): {group_timeline:?}"
    );
    for win in group_timeline.windows(2) {
        let dwell_ms = win[1].1.saturating_sub(win[0].1);
        ensure!(
            dwell_ms >= 500,
            "Desktop group phase {:?} dwelled only {dwell_ms}ms (<500ms flicker): {group_timeline:?}",
            win[0].0
        );
    }
    ensure!(
        !footer_timeline.iter().any(|(p, _)| matches!(
            p,
            FooterVisualPhase::Thinking | FooterVisualPhase::RunningTools
        )),
        "Desktop streaming footer must NEVER flash Thinking… or Running tools… during tool burst: {footer_timeline:?}"
    );

    // (f) Open ActionCard mid-stream WaitingPermission parity (without active_acp_state = WaitingPermission)
    sim_now_ms += 100;
    if let Some(t) = snap
        .chat_threads
        .iter_mut()
        .find(|t| t.id == MAIN_THREAD_ID)
    {
        t.active_acp_state = Some(AcpSessionState::Running);
    }
    let action_card_msg = ChatMessage {
        id: "flicker-action-card".into(),
        thread_id: MAIN_THREAD_ID.into(),
        sequence: 2,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.into(),
        profile_id: None,
        external_sender: None,
        parts: vec![
            ChatContentPart::ToolCall {
                id: "ac-tc-1".into(),
                name: "bash".into(),
                arguments: json!({"cmd": "rm -rf /tmp/demo"}),
                status: "completed".into(),
                output: Some(json!("ok")),
                error: None,
            },
            ChatContentPart::ActionCard(ActionCard {
                action_id: "act-perm-desktop-1".into(),
                kind: "acp_permission".into(),
                title: "Approve command execution".into(),
                body: "Allow shell step".into(),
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
    let msgs_ac = vec![user_msg.clone(), action_card_msg];
    let phase_ac = chats::state::streaming_phase_and_start(&snap, MAIN_THREAD_ID, &msgs_ac);
    ensure!(
        phase_ac.as_ref().map(|(p, _)| p.as_str()) == Some("Awaiting approval"),
        "Desktop open ActionCard projection must be 'Awaiting approval', got {phase_ac:?}"
    );
    push_state(
        &mut core,
        &mut mounted,
        &clock,
        &clock_atomic,
        sim_now_ms,
        &snap,
        &msgs_ac,
    )?;
    let (_, _, fp_ac) = extract_ui_phases(&mounted);
    ensure!(
        fp_ac == FooterVisualPhase::AwaitingApproval
            && !mounted.nodes.values().any(|n| n.text == "Thinking…"),
        "Desktop open ActionCard must render 'Awaiting approval' without flashing 'Thinking…', got {fp_ac:?}"
    );

    // (g) Failed tool counts: 1-tool failed & N-tool with K failed
    sim_now_ms += 100;
    if let Some(t) = snap
        .chat_threads
        .iter_mut()
        .find(|t| t.id == MAIN_THREAD_ID)
    {
        t.active_acp_state = None;
    }
    let failed_single_parts = vec![ChatContentPart::ToolCall {
        id: "fail-1".into(),
        name: "bash".into(),
        arguments: json!({}),
        status: "failed".into(),
        output: None,
        error: Some("exit 1".into()),
    }];
    let fail_1_sum = chats::state::summarize_tool_call_group(&failed_single_parts, false, false);
    ensure!(
        fail_1_sum.label == "Ran 1 tool (1 failed)"
            && fail_1_sum.failed_count == 1
            && fail_1_sum.last_tool_failed
            && !fail_1_sum.is_active,
        "1-tool failure summary mismatch: {fail_1_sum:?}"
    );
    let failed_multi_parts = vec![
        ChatContentPart::ToolCall {
            id: "fm-1".into(),
            name: "rg".into(),
            arguments: json!({}),
            status: "completed".into(),
            output: Some(json!("ok")),
            error: None,
        },
        ChatContentPart::ToolCall {
            id: "fm-2".into(),
            name: "git diff".into(),
            arguments: json!({}),
            status: "failed".into(),
            output: None,
            error: Some("err".into()),
        },
        ChatContentPart::ToolCall {
            id: "fm-3".into(),
            name: "bash".into(),
            arguments: json!({}),
            status: "error".into(),
            output: None,
            error: Some("err".into()),
        },
        ChatContentPart::ToolCall {
            id: "fm-4".into(),
            name: long_cmd.clone(),
            arguments: json!({}),
            status: "completed".into(),
            output: Some(json!("ok")),
            error: None,
        },
    ];
    let fail_multi_sum = chats::state::summarize_tool_call_group(&failed_multi_parts, false, false);
    ensure!(
        fail_multi_sum.label == "Ran 4 tools (2 failed)"
            && fail_multi_sum.failed_count == 2
            && !fail_multi_sum.last_tool_failed
            && !fail_multi_sum.is_active,
        "N-tool recovered failure summary mismatch (last tool succeeded -> success style + failed count): {fail_multi_sum:?}"
    );
    let failed_msg = ChatMessage {
        id: "flicker-failed-4".into(),
        thread_id: MAIN_THREAD_ID.into(),
        sequence: 2,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.into(),
        profile_id: None,
        external_sender: None,
        parts: failed_multi_parts,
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
        &[user_msg.clone(), failed_msg],
    )?;
    assert_no_cmd_leak(&mounted, "failed N-tool message")?;
    let (lbl_fail, gp_fail, _) = extract_ui_phases(&mounted);
    ensure!(
        lbl_fail.as_deref() == Some("Ran 4 tools (2 failed)")
            && gp_fail == GroupVisualPhase::Completed
            && mounted.nodes.values().any(|n| n.text == "✓")
            && !mounted.nodes.values().any(|n| n.text == "×"),
        "Desktop recovered N-tool failure must render success glyph '✓' (not '×') alongside 'Ran 4 tools (2 failed)': lbl={lbl_fail:?} gp={gp_fail:?}"
    );
    // When the LAST tool in the group fails -> render failure style '×' alongside failed count.
    let tail_failed_parts = vec![
        ChatContentPart::ToolCall {
            id: "tf-1".into(),
            name: "rg".into(),
            arguments: json!({}),
            status: "completed".into(),
            output: Some(json!("ok")),
            error: None,
        },
        ChatContentPart::ToolCall {
            id: "tf-2".into(),
            name: "bash".into(),
            arguments: json!({}),
            status: "failed".into(),
            output: None,
            error: Some("exit 1".into()),
        },
    ];
    let tail_failed_sum = chats::state::summarize_tool_call_group(&tail_failed_parts, false, false);
    ensure!(
        tail_failed_sum.label == "Ran 2 tools (1 failed)"
            && tail_failed_sum.failed_count == 1
            && tail_failed_sum.last_tool_failed
            && !tail_failed_sum.is_active,
        "N-tool tail-failure summary mismatch: {tail_failed_sum:?}"
    );
    let tail_failed_msg = ChatMessage {
        id: "flicker-tail-failed-2".into(),
        thread_id: MAIN_THREAD_ID.into(),
        sequence: 2,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: MAIN_BOT_ID.into(),
        profile_id: None,
        external_sender: None,
        parts: tail_failed_parts,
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
        &[user_msg.clone(), tail_failed_msg],
    )?;
    assert_no_cmd_leak(&mounted, "tail-failed N-tool message")?;
    let (lbl_tail_fail, gp_tail_fail, _) = extract_ui_phases(&mounted);
    ensure!(
        lbl_tail_fail.as_deref() == Some("Ran 2 tools (1 failed)")
            && gp_tail_fail == GroupVisualPhase::Completed
            && mounted.nodes.values().any(|n| n.text == "×")
            && !mounted.nodes.values().any(|n| n.text == "✓"),
        "Desktop tail-failed N-tool must render failure glyph '×' (not '✓') alongside 'Ran 2 tools (1 failed)': lbl={lbl_tail_fail:?} gp={gp_tail_fail:?}"
    );

    // (h) Terminal messages (Completed / Interrupted / Failed) with orphaned `status: "running"` tool
    for (idx, terminal_status) in [
        ChatMessageStatus::Completed,
        ChatMessageStatus::Interrupted,
        ChatMessageStatus::Failed,
    ]
    .into_iter()
    .enumerate()
    {
        sim_now_ms += 100;
        let orphan_parts = vec![ChatContentPart::ToolCall {
            id: format!("orphan-tc-{idx}"),
            name: "git diff".into(),
            arguments: json!({}),
            status: "running".into(),
            output: None,
            error: None,
        }];
        ensure!(
            chats::state::effective_tool_call_status("running", false) == "interrupted",
            "terminal orphaned 'running' tool must normalize to 'interrupted'"
        );
        let orphan_sum = chats::state::summarize_tool_call_group(&orphan_parts, false, false);
        ensure!(
            !orphan_sum.is_active
                && !orphan_sum.has_in_progress_tool
                && orphan_sum.label == "Ran 1 tool",
            "terminal {terminal_status:?} orphaned running tool must render completed/interrupted (not Running): {orphan_sum:?}"
        );
        let orphan_msg = ChatMessage {
            id: format!("flicker-orphan-{idx}"),
            thread_id: MAIN_THREAD_ID.into(),
            sequence: 2,
            client_request_key: None,
            sender_kind: ChatSenderKind::Bot,
            sender_id: MAIN_BOT_ID.into(),
            profile_id: None,
            external_sender: None,
            parts: orphan_parts,
            status: terminal_status,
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
            &[user_msg.clone(), orphan_msg],
        )?;
        assert_no_cmd_leak(&mounted, &format!("terminal orphan {terminal_status:?}"))?;
        let (lbl_orph, gp_orph, fp_orph) = extract_ui_phases(&mounted);
        ensure!(
            lbl_orph.as_deref() == Some("Ran 1 tool")
                && gp_orph == GroupVisualPhase::Completed
                && fp_orph == FooterVisualPhase::None,
            "Desktop terminal {terminal_status:?} orphaned tool must never render Running: lbl={lbl_orph:?} gp={gp_orph:?} fp={fp_orph:?}"
        );
        // Expand the orphaned 1-tool group on the first terminal case and verify status pill is "Interrupted" (not "Running")
        if idx == 0 {
            let ran_btn = mounted
                .nodes
                .iter()
                .find_map(|(&id, n)| (n.text == "Ran 1 tool").then_some(id))
                .and_then(|id| {
                    let mut c = mounted.nodes[&id].parent;
                    while let Some(pid) = c {
                        if mounted
                            .nodes
                            .get(&pid)
                            .is_some_and(|p| p.interactive_excluding(Some(APPLY)))
                        {
                            return Some(pid);
                        }
                        c = mounted.nodes.get(&pid).and_then(|p| p.parent);
                    }
                    None
                })
                .context("missing interactive button for terminal orphaned 'Ran 1 tool'")?;
            ensure!(
                core.component_event(ran_btn, EventKind::Press, &EventPayload::None),
                "failed to expand terminal orphaned 1-tool group"
            );
            mounted.pump_with_layout(&mut core, &clock)?;
            ensure!(
                mounted.nodes.values().any(|n| n.text == "Interrupted")
                    && !mounted.nodes.values().any(|n| n.text == "Running"),
                "expanded terminal orphaned running tool must render 'Interrupted' pill, never 'Running'"
            );
        }
    }

    trace.record_actor(
        101,
        sim_now_ms,
        "Chats",
        "desktop_tool_call_zero_flicker",
        json!({
            "seed": seed,
            "tools": 50,
            "steps_sampled": steps_sampled,
            "total_elapsed_ms": sim_now_ms - start_ms,
            "group_transitions": group_timeline.len(),
            "footer_transitions": footer_timeline.len(),
        })
        .to_string(),
    );
    trace.mix_u64(steps_sampled ^ (sim_now_ms - start_ms));
    record_coverage_hit(TOOL_CALL_ZERO_FLICKER_COVERAGE);
    Ok(())
}

const CHAT_COMPOSER_HEIGHT_COVERAGE: &str = "desktop_ui.chat_composer_height_verified";
const COMPOSER_STEP_APPLY: &str = "__sim_composer_step";

const COMPOSER_DRAFT_STEPS: [&str; 8] = [
    "",
    "hello",
    "hello\n",
    "hello\nworld",
    "hello\nworld\n",
    "1\n2\n3\n4\n5\n6\n7\n8\n9",
    "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11",
    "back to one",
];

#[derive(Clone, PartialEq, Props)]
struct ChatComposerHeightProps {
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn ChatComposerHeightProbe(props: ChatComposerHeightProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    ui.page.set("chats".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);
    ui.snapshot.set(snapshot(now_ms));
    ui.chats.selected_thread.set(MAIN_THREAD_ID.into());
    ui.chats.draft.set(COMPOSER_DRAFT_STEPS[0].into());

    let step = stored(0_usize);
    view()
        .w(px(800.))
        .h(px(900.))
        .child(
            view()
                .absolute()
                .label(COMPOSER_STEP_APPLY)
                .on_press(move |_: &()| {
                    let next = step.get() + 1;
                    step.replace(next);
                    if let Some(draft) = COMPOSER_DRAFT_STEPS.get(next) {
                        ui.chats.draft.set((*draft).to_owned());
                    }
                }),
        )
        .child(chats::screen(ui))
}

pub(super) fn verify_chat_composer_height_geometry(
    now_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    let (mut core, mut mounted, clock) = MountedProbeSession::mount(
        800.,
        900.,
        now_ms,
        &Root::new::<ChatComposerHeightProbe>(move || ChatComposerHeightProps {
            now_ms: now_ms.into(),
        }),
        "initial mount of ChatComposerHeightProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

    let apply_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.label.as_deref() == Some(COMPOSER_STEP_APPLY)).then_some(id))
        .context("missing composer step trigger")?;

    let expected_rows: [usize; 8] = [1, 1, 2, 2, 3, 9, 9, 1];
    let mut step_metrics = Vec::with_capacity(COMPOSER_DRAFT_STEPS.len());

    for (idx, (draft, rows)) in COMPOSER_DRAFT_STEPS
        .iter()
        .zip(expected_rows.iter().copied())
        .enumerate()
    {
        if idx > 0 {
            ensure!(
                core.component_event(apply_id, EventKind::Press, &EventPayload::None),
                "composer step trigger did not handle press"
            );
            mounted
                .pump_changes(&mut core, &clock)
                .with_context(|| format!("pump composer step {idx}"))?;
        }
        let msg_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, n)| (n.label.as_deref() == Some("Message")).then_some(id))
            .context("missing Message editor node in Chats composer")?;
        // Ancestor chain for two-zone floating desktop composer:
        // depth 0: Message sink
        // depth 1: Editor outer view (grow_height = rows * 20.0)
        // depth 2: MarkdownInput::render_embedded wrapper
        // depth 3: top editor zone (pt_2p5 + pb_1 -> rows * 20.0 + 14.0)
        // depth 4: composer outer rounded card (border_1 + editor zone + bottom action toolbar -> rows * 20.0 + 50.0)
        let mut ancestors = Vec::with_capacity(5);
        let mut cur = Some(msg_id);
        for _ in 0..5 {
            let cid = cur.context("composer ancestor chain shorter than expected")?;
            let frame = mounted.nodes[&cid]
                .frame
                .context("missing laid-out frame on composer ancestor")?;
            ancestors.push((cid, frame));
            cur = mounted.nodes[&cid].parent;
        }
        let editor_frame = ancestors[1].1;
        let editor_zone_frame = ancestors[3].1;
        let card_frame = ancestors[4].1;

        let expected_editor_h = (rows as f32) * 20.0;
        let expected_editor_zone_h = expected_editor_h + 14.0;
        let expected_card_h = expected_editor_h + 50.0;

        ensure!(
            (editor_frame.size.height.0 - expected_editor_h).abs() < 0.5,
            "step {idx} (draft={draft:?}): editor height {} != expected {expected_editor_h} ({rows} rows * 20px)",
            editor_frame.size.height.0
        );
        ensure!(
            (editor_zone_frame.size.height.0 - expected_editor_zone_h).abs() < 0.5,
            "step {idx} (draft={draft:?}): editor zone height {} != expected {expected_editor_zone_h}",
            editor_zone_frame.size.height.0
        );
        ensure!(
            (card_frame.size.height.0 - expected_card_h).abs() < 0.5,
            "step {idx} (draft={draft:?}): composer card height {} != expected {expected_card_h} (two-zone floating composer: editor + bottom action bar)",
            card_frame.size.height.0
        );

        let send_label = canban_ui::components::composer::send_tooltip(false);
        let action_btn_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, n)| {
                (n.label.as_deref() == Some(send_label.as_str())
                    || n.label.as_deref() == Some(canban_ui::components::composer::STOP_TOOLTIP))
                .then_some(id)
            })
            .context("missing Send/Stop action button in Chats composer")?;
        let action_btn_rect = mounted
            .abs_rect(action_btn_id)
            .context("missing absolute rect for Send/Stop action button")?;
        let editor_abs_rect = mounted
            .abs_rect(ancestors[1].0)
            .context("missing absolute rect for composer editor")?;
        ensure!(
            action_btn_rect.1 >= editor_abs_rect.1 + editor_abs_rect.3,
            "step {idx} (draft={draft:?}): Send/Stop button top ({}) must sit in the bottom action toolbar below the editor (bottom {})",
            action_btn_rect.1,
            editor_abs_rect.1 + editor_abs_rect.3,
        );

        step_metrics.push(json!({
            "step": idx,
            "rows": rows,
            "editor_h": editor_frame.size.height.0,
            "editor_zone_h": editor_zone_frame.size.height.0,
            "card_h": card_frame.size.height.0,
        }));
    }

    trace.record_actor(
        0,
        now_ms,
        "chats",
        "composer_height_verified",
        json!({ "steps": step_metrics }).to_string(),
    );
    record_coverage_hit(CHAT_COMPOSER_HEIGHT_COVERAGE);
    Ok(())
}

pub const COMPOSER_QUEUE_BAR_COVERAGE: &str = "desktop_ui.composer_queue_bar_non_overlap_verified";

// Unbroken ASCII suffix >= 120 chars so ApproxTextEngine min_content_width > 780px
// and removing `.min_w(0)` fails even at 1440px viewports.
const LONG_QUEUED_MESSAGE: &str = "这是一条超长中英文混合排队消息用于验证QueueBar尾部省略号严格截断在右侧闪电图标之前绝不遮挡_UnbrokenEnglishOverflowGuardSuffix0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

#[derive(Clone, PartialEq, Props)]
struct ComposerQueueProbeProps {
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    task_thread: Prop<bool>,
    #[prop(default)]
    streaming: Prop<bool>,
}

#[component]
fn ComposerQueueProbe(props: ComposerQueueProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let task_thread = props.task_thread.get_untracked();
    let is_streaming = props.streaming.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    ui.page.set("chats".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);

    let mut snap = snapshot(now_ms);
    let target_thread_id = if task_thread {
        let tid = canban_types::resource_thread_id("card", CARD);
        snap.chat_threads.push(ChatThreadSummary {
            id: tid.clone(),
            owner: ThreadOwner::Resource(canban_types::ResourceRef::new(
                "card",
                CARD,
                Some(PROJECT.into()),
            )),
            scope_id: Some(PROJECT.into()),
            bot_id: Some(MAIN_BOT_ID.into()),
            title: "Review worker changes".into(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms - 2_000,
            last_sequence: 1,
            last_read_sequence: 1,
            unread_count: 0,
            has_unread_error: false,
            last_error: None,
            last_preview: Some("Streaming task reply".into()),
            active_acp_state: is_streaming.then_some(canban_types::AcpSessionState::Running),
            active_orchestration: None,
            archived: false,
            external_channel: None,
            selected_worktree_path: None,
            created_at: now_ms - 60_000,
        });
        tid
    } else {
        if !is_streaming
            && let Some(t) = snap
                .chat_threads
                .iter_mut()
                .find(|t| t.id == MAIN_THREAD_ID)
        {
            t.active_acp_state = None;
        }
        MAIN_THREAD_ID.to_owned()
    };
    ui.snapshot.set(snap);

    let mut runtimes = chats::state::AcpRuntimesState::fallback_preview();
    runtimes.loaded = true;
    ui.chats.acp_runtimes.set(runtimes);
    ui.chats.selected_thread.set(target_thread_id.clone());
    ui.chats.draft.set(LONG_QUEUED_MESSAGE.into());
    ui.chats.threads.update(|map| {
        map.insert(
            target_thread_id.clone(),
            chats::state::ThreadMessagesState {
                messages: vec![ChatMessage {
                    id: STREAM_MSG_ID.into(),
                    thread_id: target_thread_id.clone(),
                    sequence: 2,
                    client_request_key: None,
                    sender_kind: ChatSenderKind::Bot,
                    sender_id: MAIN_BOT_ID.into(),
                    profile_id: None,
                    external_sender: None,
                    parts: vec![ChatContentPart::Text {
                        text: if is_streaming {
                            "Streaming reply".into()
                        } else {
                            "Completed reply".into()
                        },
                    }],
                    status: if is_streaming {
                        ChatMessageStatus::Streaming
                    } else {
                        ChatMessageStatus::Completed
                    },
                    created_at: now_ms - 5_000,
                    updated_at: now_ms - 1_000,
                }],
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
    if is_streaming && !task_thread {
        ui.chats.queued_messages.update(|map| {
            map.insert(
                target_thread_id,
                vec![chats::QueuedChatMessage {
                    id: "q-long-1".into(),
                    text: LONG_QUEUED_MESSAGE.into(),
                    images: Vec::new(),
                }],
            );
        });
    }

    view().size_full().child(chats::screen(ui))
}

fn assert_desktop_queue_bar_layers(
    mounted: &Mounted,
    surface_tag: &str,
    viewport_w: f32,
    quoted_preview: &str,
) -> Result<()> {
    let steer_label = canban_ui::components::composer::steer_tooltip();
    let prefix_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.text == "Queued (1):").then_some(id))
        .with_context(|| {
            format!("[{surface_tag} width={viewport_w}] missing Queued (1): prefix")
        })?;
    let preview_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.text == quoted_preview).then_some(id))
        .with_context(|| format!("[{surface_tag} width={viewport_w}] missing Queue Bar preview"))?;

    let preview_node = &mounted.nodes[&preview_id];
    ensure!(
        preview_node.max_lines == 1
            && preview_node.ellipsize == Some(nsh_core::EllipsizeMode::Tail),
        "[{surface_tag} width={viewport_w}] Queue Bar preview must enforce single-line Tail truncation, got max_lines={:?} ellipsize={:?}",
        preview_node.max_lines,
        preview_node.ellipsize
    );
    let left_container_id = preview_node.parent.with_context(|| {
        format!("[{surface_tag} width={viewport_w}] preview missing left container parent")
    })?;
    let left_container = &mounted.nodes[&left_container_id];
    ensure!(
        left_container.overflow_hidden && !left_container.hidden,
        "[{surface_tag} width={viewport_w}] Queue Bar left container must have overflow_hidden=true and hidden=false"
    );
    let outer_bar_id = left_container.parent.with_context(|| {
        format!("[{surface_tag} width={viewport_w}] left container missing outer Queue Bar parent")
    })?;
    let outer_bar = &mounted.nodes[&outer_bar_id];
    ensure!(
        outer_bar.overflow_hidden && !outer_bar.hidden,
        "[{surface_tag} width={viewport_w}] outer Queue Bar must have overflow_hidden=true and hidden=false"
    );

    let find_icon_btn = |lbl: &str, side: f32| -> Result<(f32, f32, f32, f32)> {
        let id = mounted
            .nodes
            .iter()
            .find_map(|(&id, n)| (n.label.as_deref() == Some(lbl)).then_some(id))
            .with_context(|| {
                format!("[{surface_tag} width={viewport_w}] missing button {lbl:?}")
            })?;
        let rect = mounted.abs_rect(id).with_context(|| {
            format!("[{surface_tag} width={viewport_w}] missing rect for {lbl:?}")
        })?;
        ensure!(
            (rect.2 - side).abs() < 0.5 && (rect.3 - side).abs() < 0.5,
            "[{surface_tag} width={viewport_w}] button {lbl:?} must be {side}x{side}, got {rect:?}"
        );
        Ok(rect)
    };

    let prefix_rect = mounted
        .abs_rect(prefix_id)
        .context("missing Queue Bar prefix rect")?;
    let preview_rect = mounted
        .abs_rect(preview_id)
        .context("missing Queue Bar preview rect")?;
    let steer_rect = find_icon_btn(&steer_label, 24.0)?;
    let edit_rect = find_icon_btn(canban_ui::components::composer::EDIT_QUEUE_TOOLTIP, 24.0)?;
    let remove_rect = find_icon_btn(canban_ui::components::composer::REMOVE_QUEUE_A11Y, 24.0)?;

    ensure!(
        preview_rect.2 > 0.0 && preview_rect.3 > 0.0 && preview_rect.3 <= 24.0,
        "[{surface_tag} width={viewport_w}] Queue Bar preview must stay single-line (0 < h <= 24.0) with positive width: {preview_rect:?}"
    );
    ensure!(
        prefix_rect.0 + prefix_rect.2 <= preview_rect.0 + 0.5,
        "[{surface_tag} width={viewport_w}] Queue Bar prefix overlapped preview: prefix={prefix_rect:?} preview={preview_rect:?}"
    );
    ensure!(
        preview_rect.0 + preview_rect.2 <= steer_rect.0 + 0.5,
        "[{surface_tag} width={viewport_w}] Queue Bar preview overlapped Steer icon: preview={preview_rect:?} steer={steer_rect:?}"
    );
    ensure!(
        steer_rect.0 + steer_rect.2 <= edit_rect.0 + 0.5
            && edit_rect.0 + edit_rect.2 <= remove_rect.0 + 0.5
            && remove_rect.0 + remove_rect.2 <= viewport_w + 0.5,
        "[{surface_tag} width={viewport_w}] Queue Bar icons overlapped or overflowed: steer={steer_rect:?} edit={edit_rect:?} remove={remove_rect:?}"
    );
    Ok(())
}

pub(super) fn verify_composer_queue_bar_geometry(
    now_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    let quoted_preview = format!(
        "\"{}\"",
        canban_ui::components::composer::normalize_queue_preview(LONG_QUEUED_MESSAGE)
    );
    let queue_label = canban_ui::components::composer::queue_tooltip();
    let send_label = canban_ui::components::composer::send_tooltip(false);

    // 1. Desktop Bot/Conversation streaming composer + Queue Bar across regular & narrow viewports.
    for viewport_w in [1440.0_f32, 480.0_f32] {
        let (_core, mounted, clock) = MountedProbeSession::mount(
            viewport_w,
            900.,
            now_ms,
            &Root::new::<ComposerQueueProbe>(move || ComposerQueueProbeProps {
                now_ms: now_ms.into(),
                task_thread: false.into(),
                streaming: true.into(),
            }),
            &format!("mount Chats composer at width={viewport_w}"),
        )?
        .into_parts();
        let _clock = clock.enter();

        for forbidden in ["Steer", "Queue"] {
            ensure!(
                !mounted.has_text(forbidden),
                "[chats width={viewport_w}] residual text button {forbidden:?} rendered in Chats composer"
            );
        }

        assert_desktop_queue_bar_layers(&mounted, "chats", viewport_w, &quoted_preview)?;
        for lbl in [
            queue_label.as_str(),
            canban_ui::components::composer::STOP_TOOLTIP,
        ] {
            let id = mounted
                .nodes
                .iter()
                .find_map(|(&id, n)| (n.label.as_deref() == Some(lbl)).then_some(id))
                .with_context(|| format!("[chats width={viewport_w}] missing {lbl:?} button"))?;
            let rect = mounted
                .abs_rect(id)
                .context("missing streaming action rect")?;
            ensure!(
                (rect.2 - 28.0).abs() < 0.5 && (rect.3 - 28.0).abs() < 0.5,
                "[chats width={viewport_w}] {lbl:?} must be 28x28, got {rect:?}"
            );
        }
    }

    // 2. Desktop Task Conversation thread (unified into chats::screen): idle Send + streaming Queue -> Queue Bar.
    {
        let (_core, mounted, clock) = MountedProbeSession::mount(
            1200.,
            900.,
            now_ms,
            &Root::new::<ComposerQueueProbe>(move || ComposerQueueProbeProps {
                now_ms: now_ms.into(),
                task_thread: true.into(),
                streaming: false.into(),
            }),
            "mount idle Task Conversation composer",
        )?
        .into_parts();
        let _clock = clock.enter();

        let send_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, n)| (n.label.as_deref() == Some(send_label.as_str())).then_some(id))
            .with_context(|| {
                format!("Task Conversation missing Send icon button {send_label:?}")
            })?;
        let send_rect = mounted
            .abs_rect(send_id)
            .context("missing Task Conversation Send rect")?;
        ensure!(
            (send_rect.2 - 28.0).abs() < 0.5 && (send_rect.3 - 28.0).abs() < 0.5,
            "Task Conversation Send button must be 28x28, got {send_rect:?}"
        );
    }

    for viewport_w in [1200.0_f32, 480.0_f32] {
        let (mut core, mut mounted, clock) = MountedProbeSession::mount(
            viewport_w,
            900.,
            now_ms,
            &Root::new::<ComposerQueueProbe>(move || ComposerQueueProbeProps {
                now_ms: now_ms.into(),
                task_thread: true.into(),
                streaming: true.into(),
            }),
            &format!("mount streaming Task Conversation at width={viewport_w}"),
        )?
        .into_parts();
        let _clock = clock.enter();

        for forbidden in ["Steer", "Queue"] {
            ensure!(
                !mounted.has_text(forbidden),
                "[task-streaming width={viewport_w}] residual text button {forbidden:?} rendered"
            );
        }

        let queue_btn_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, n)| (n.label.as_deref() == Some(queue_label.as_str())).then_some(id))
            .with_context(|| {
                format!(
                    "[task-streaming width={viewport_w}] missing Queue icon button {queue_label:?}"
                )
            })?;
        let queue_rect = mounted
            .abs_rect(queue_btn_id)
            .context("missing Task Queue rect")?;
        ensure!(
            (queue_rect.2 - 28.0).abs() < 0.5 && (queue_rect.3 - 28.0).abs() < 0.5,
            "[task-streaming width={viewport_w}] Queue button must be 28x28, got {queue_rect:?}"
        );
        let stop_btn_id = mounted
            .nodes
            .iter()
            .find_map(|(&id, n)| {
                (n.label.as_deref() == Some(canban_ui::components::composer::STOP_TOOLTIP))
                    .then_some(id)
            })
            .with_context(|| format!("[task-streaming width={viewport_w}] missing Stop button"))?;
        let stop_rect = mounted
            .abs_rect(stop_btn_id)
            .context("missing Task Stop rect")?;
        ensure!(
            (stop_rect.2 - 28.0).abs() < 0.5 && (stop_rect.3 - 28.0).abs() < 0.5,
            "[task-streaming width={viewport_w}] Stop button must be 28x28, got {stop_rect:?}"
        );

        // Press Queue icon button to populate the Queue Bar with the 200+ char draft.
        ensure!(
            core.component_event(queue_btn_id, EventKind::Press, &EventPayload::None),
            "[task-streaming width={viewport_w}] pressing Queue button was not handled"
        );
        mounted.pump_changes(&mut core, &clock).with_context(|| {
            format!("pump after enqueueing in Task Conversation at width={viewport_w}")
        })?;
        assert_desktop_queue_bar_layers(&mounted, "task-streaming", viewport_w, &quoted_preview)?;
    }

    trace.record_actor(
        100,
        now_ms,
        "Composer",
        "queue bar and icon action geometry",
        json!({
            "chat_viewports": [1440, 480],
            "task_viewports": [1200, 480],
            "send_label": send_label,
        })
        .to_string(),
    );
    record_coverage_hit(COMPOSER_QUEUE_BAR_COVERAGE);
    Ok(())
}

fn wcag_relative_luminance(rgb: u32) -> f64 {
    let channel = |shift: u32| -> f64 {
        let s = ((rgb >> shift) & 0xff) as f64 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
}

fn wcag_contrast_ratio(a: u32, b: u32) -> f64 {
    let la = wcag_relative_luminance(a);
    let lb = wcag_relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

const DESKTOP_CHAT_UX_STEP_ACT: &str = "__desktop_chat_ux_step_act";

type DesktopUiAct = Box<dyn FnOnce(Ui) + Send>;

#[derive(Default)]
struct DesktopChatUxDriverState {
    sent_rpcs: Vec<(&'static str, Value)>,
    messages: Vec<ChatMessage>,
    next_act: Option<DesktopUiAct>,
}

type DesktopChatUxDriver = SimPropHandle<DesktopChatUxDriverState>;

#[derive(Clone, PartialEq, Props)]
struct DesktopChatUxProps {
    #[prop(default)]
    seed: Prop<u64>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    driver: Prop<DesktopChatUxDriver>,
}

#[component]
fn DesktopChatUxProbe(props: DesktopChatUxProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let seed = props.seed.get_untracked();
    let now_ms = props.now_ms.get_untracked();
    let driver = props.driver.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    let rpc_driver = driver.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(seed ^ 0x471e),
        move |method, params, _project| {
            let resp = {
                let mut state = rpc_driver.lock();
                state.sent_rpcs.push((method, params));
                if method == "chat.messages.list" {
                    json!({ "messages": state.messages.clone(), "has_more": false })
                } else {
                    json!({ "ok": true })
                }
            };
            async move { Ok(resp) }
        },
    );
    ui.page.set("chats".into());
    ui.project.set(PROJECT.into());
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(vec![host("local", "Desktop", now_ms)]);
    ui.snapshot.set(snapshot(now_ms));
    ui.chats.selected_thread.set(MAIN_THREAD_ID.into());

    view()
        .w(px(900.))
        .h(px(900.))
        .child(
            view()
                .absolute()
                .label(DESKTOP_CHAT_UX_STEP_ACT)
                .on_press(move |_: &()| {
                    let act = driver.lock().next_act.take();
                    if let Some(f) = act {
                        f(ui);
                    }
                }),
        )
        .child(chats::screen(ui))
}

pub(super) fn verify_desktop_chat_ux_and_theme_invariants(
    seed: u64,
    now_ms: u64,
    trace: &mut EventTrace,
) -> Result<()> {
    // 1. Theme & Visual Craft WCAG AA contrast invariants across ALL built-in themes.
    for theme in canban_themes::THEMES {
        let code_bg = theme.code_bg();
        for slot in 2..=5 {
            let fg = theme.syntax_color(slot);
            let ratio = wcag_contrast_ratio(fg, code_bg);
            ensure!(
                ratio >= 4.5,
                "theme {:?} syntax_color({slot}) (#{fg:06x}) vs code_bg (#{code_bg:06x}) has WCAG contrast {ratio:.2} < 4.5",
                theme.id
            );
        }
    }
    let paper = canban_themes::resolve("paper");
    ensure!(paper.id == "paper", "expected Paper Light theme id 'paper'");
    let paper_chrome = paper.chrome();
    let paper_muted_vs_bg = wcag_contrast_ratio(paper_chrome[4], paper_chrome[0]);
    let paper_muted_vs_inset = wcag_contrast_ratio(paper_chrome[4], paper_chrome[2]);
    ensure!(
        paper_muted_vs_bg >= 4.5 && paper_muted_vs_inset >= 4.5,
        "Paper Light MUTED contrast must be >= 4.5 against BACKGROUND ({paper_muted_vs_bg:.2}) and INSET ({paper_muted_vs_inset:.2})"
    );

    let mut web_prefs = canban_ui::web_engine::WebPreferences::default();
    web_prefs.device.theme = "paper".to_owned();
    let light_payload = web_prefs.theme_sync_payload();
    ensure!(
        light_payload["dark"] == json!(false)
            && light_payload["surface"]
                .as_str()
                .is_some_and(|s| s.starts_with('#'))
            && light_payload["text"]
                .as_str()
                .is_some_and(|s| s.starts_with('#'))
            && light_payload["accent"]
                .as_str()
                .is_some_and(|s| s.starts_with('#')),
        "WebPreferences::theme_sync_payload() for Paper Light must emit dark=false + surface/text/accent, got {light_payload}"
    );
    web_prefs.device.theme = canban_themes::DEFAULT.to_owned();
    let dark_payload = web_prefs.theme_sync_payload();
    ensure!(
        dark_payload["dark"] == json!(true)
            && dark_payload["surface"]
                .as_str()
                .is_some_and(|s| s.starts_with('#'))
            && dark_payload["text"]
                .as_str()
                .is_some_and(|s| s.starts_with('#'))
            && dark_payload["accent"]
                .as_str()
                .is_some_and(|s| s.starts_with('#')),
        "WebPreferences::theme_sync_payload() for Canban Dark must emit dark=true + surface/text/accent, got {dark_payload}"
    );

    // 2. Desktop mounted-UI 4-Tier Steer/Stop/Interrupted/Failed + ActionCard terminal states + system briefs.
    let driver = DesktopChatUxDriver::default();
    let driver_prop = driver.clone();
    let (mut core, mut mounted, clock) = MountedProbeSession::mount(
        900.,
        900.,
        now_ms,
        &Root::new::<DesktopChatUxProbe>(move || DesktopChatUxProps {
            seed: seed.into(),
            now_ms: now_ms.into(),
            driver: driver_prop.clone().into(),
        }),
        "initial mount of DesktopChatUxProbe",
    )?
    .into_parts();
    let _clock = clock.enter();

    let act_id = mounted
        .nodes
        .iter()
        .find_map(|(&id, n)| (n.label.as_deref() == Some(DESKTOP_CHAT_UX_STEP_ACT)).then_some(id))
        .context("missing DesktopChatUxProbe step act node")?;

    let apply_ui = |core: &mut Core<ApproxTextEngine>,
                    mounted: &mut Mounted,
                    f: Box<dyn FnOnce(Ui) + Send>|
     -> Result<()> {
        driver.lock().next_act.replace(f);
        ensure!(
            core.component_event(act_id, EventKind::Press, &EventPayload::None),
            "DesktopChatUxProbe act node rejected press"
        );
        mounted.pump_changes(core, &clock)?;
        Ok(())
    };

    let is_visible_text_node = |mounted: &Mounted, id: NodeId| -> bool {
        let mut cur = Some(id);
        while let Some(nid) = cur {
            if let Some(n) = mounted.nodes.get(&nid) {
                if n.hidden || n.opacity_zero {
                    return false;
                }
                cur = n.parent;
            } else {
                break;
            }
        }
        true
    };
    let count_visible_text = |mounted: &Mounted, needle: &str| -> usize {
        mounted
            .nodes
            .iter()
            .filter(|&(&id, n)| n.text.trim() == needle && is_visible_text_node(mounted, id))
            .count()
    };
    let has_any_text = |mounted: &Mounted, needle: &str| -> bool {
        mounted.nodes.values().any(|n| n.text.trim() == needle)
    };
    let contains_any_text = |mounted: &Mounted, needle: &str| -> bool {
        mounted.nodes.values().any(|n| n.text.contains(needle))
    };
    let find_button_by_text = |mounted: &Mounted, needle: &str| -> Option<NodeId> {
        for (&id, n) in &mounted.nodes {
            if n.text.trim() == needle && is_visible_text_node(mounted, id) {
                let mut cur = Some(id);
                while let Some(cid) = cur {
                    if mounted
                        .nodes
                        .get(&cid)
                        .is_some_and(|node| node.events.contains(EventKind::Press))
                    {
                        return Some(cid);
                    }
                    cur = mounted.nodes.get(&cid).and_then(|node| node.parent);
                }
            }
        }
        None
    };

    let make_msg = |seq: u64,
                    sender: &str,
                    sender_kind: ChatSenderKind,
                    status: ChatMessageStatus,
                    parts: Vec<ChatContentPart>|
     -> ChatMessage {
        ChatMessage {
            id: format!("ux-msg-{seq}"),
            thread_id: MAIN_THREAD_ID.to_owned(),
            sequence: seq,
            client_request_key: None,
            sender_kind,
            sender_id: sender.to_owned(),
            profile_id: None,
            external_sender: None,
            parts,
            status,
            created_at: now_ms - (20 - seq) * 1_000,
            updated_at: now_ms - (20 - seq) * 1_000,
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

    // Step A: Case 1 (empty steered Interrupted omitted) + Case 2 (partial steered Interrupted -> Stopped only)
    //         + ActionCard terminal states + collapsible schedule:/merge_batch: briefs + Case 3a (tail partial Interrupted -> Stopped + Continue).
    let step_a_msgs = vec![
        make_msg(
            1,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Initial prompt".to_owned(),
            }],
        ),
        // Case 1: Superseded Interrupted with whitespace-only output -> MUST be omitted completely.
        make_msg(
            2,
            "main",
            ChatSenderKind::Bot,
            ChatMessageStatus::Interrupted,
            vec![ChatContentPart::Text {
                text: "   \n\t  ".to_owned(),
            }],
        ),
        make_msg(
            3,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Steer during empty thinking".to_owned(),
            }],
        ),
        // Case 2: Superseded Interrupted with partial output -> partial content + quiet "Stopped", ZERO Retry/Continue.
        make_msg(
            4,
            "main",
            ChatSenderKind::Bot,
            ChatMessageStatus::Interrupted,
            vec![ChatContentPart::Text {
                text: "Desktop partial before steer".to_owned(),
            }],
        ),
        make_msg(
            5,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Steer after partial output".to_owned(),
            }],
        ),
        // ActionCard terminal states: Approved, Denied, Superseded, Expired (ZERO "Resolved").
        make_msg(
            6,
            "main",
            ChatSenderKind::Bot,
            ChatMessageStatus::Completed,
            vec![
                make_action_card("act-approved", "Run build", "approved"),
                make_action_card("act-denied", "Delete prod", "denied"),
                make_action_card("act-superseded", "Old check", "superseded"),
                make_action_card("act-expired", "Timed out", "expired"),
            ],
        ),
        // Collapsible schedule: and merge_batch: system briefs.
        make_msg(
            7,
            "schedule:daily-audit",
            ChatSenderKind::System,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Daily audit summary\nRAW_SCHEDULE_BODY_HIDDEN_BY_DEFAULT".to_owned(),
            }],
        ),
        make_msg(
            8,
            "merge_batch:mb-42",
            ChatSenderKind::System,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Merge batch #42\nRAW_MERGE_BATCH_BODY_HIDDEN_BY_DEFAULT".to_owned(),
            }],
        ),
        // Case 3a: Tail Interrupted with partial content -> "Stopped" + "Continue", NO "Retry".
        make_msg(
            9,
            "main",
            ChatSenderKind::Bot,
            ChatMessageStatus::Interrupted,
            vec![ChatContentPart::Text {
                text: "Desktop tail partial output".to_owned(),
            }],
        ),
    ];
    driver.lock().messages = step_a_msgs.clone();
    apply_ui(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            ui.chats.draft.set("Keep desktop draft safe".to_owned());
            ui.chats.threads.update(|map| {
                map.insert(
                    MAIN_THREAD_ID.to_owned(),
                    chats::state::ThreadMessagesState {
                        messages: step_a_msgs,
                        loading: false,
                        initialized: true,
                        highwater_sequence: 9,
                        has_more_before: false,
                        loading_older: false,
                        history_expanded: false,
                        error: String::new(),
                    },
                );
            });
        }),
    )?;

    ensure!(
        !has_any_text(&mounted, "Interrupted"),
        "Desktop MUST NEVER render legacy 'Interrupted' badge"
    );
    // Exactly 2 "Stopped" badges (Case 2 + Case 3a; Case 1 ghost row is omitted!).
    let visible_texts: Vec<&str> = mounted
        .nodes
        .iter()
        .filter(|&(&id, n)| !n.text.trim().is_empty() && is_visible_text_node(&mounted, id))
        .map(|(_, n)| n.text.trim())
        .collect();
    ensure!(
        count_visible_text(&mounted, "Stopped") == 2,
        "Desktop Case 1+2+3a must render exactly 2 'Stopped' badges (Case 1 ghost omitted), got {} (visible_texts={visible_texts:?})",
        count_visible_text(&mounted, "Stopped")
    );
    ensure!(
        has_any_text(&mounted, "Desktop partial before steer")
            && has_any_text(&mounted, "Desktop tail partial output"),
        "Desktop Case 2 & 3a partial assistant text must be preserved"
    );
    ensure!(
        count_visible_text(&mounted, "Continue") == 1 && count_visible_text(&mounted, "Retry") == 0,
        "Desktop Case 3a must render exactly 1 visible 'Continue' and 0 'Retry' (continue={}, retry={})",
        count_visible_text(&mounted, "Continue"),
        count_visible_text(&mounted, "Retry")
    );
    for terminal_label in ["Approved", "Denied", "Superseded", "Expired"] {
        ensure!(
            count_visible_text(&mounted, terminal_label) >= 1,
            "Desktop ActionCard missing accurate terminal state label {terminal_label:?}"
        );
    }
    ensure!(
        !has_any_text(&mounted, "Resolved"),
        "Desktop ActionCard must NOT render generic 'Resolved' label for approved/denied/superseded/expired"
    );
    ensure!(
        contains_any_text(&mounted, "Schedule · daily-audit")
            && contains_any_text(&mounted, "Daily audit summary")
            && contains_any_text(&mounted, "Merge Batch · mb-42")
            && contains_any_text(&mounted, "Merge batch #42"),
        "Desktop schedule:/merge_batch: collapsed system brief headers/summaries must render"
    );
    ensure!(
        !contains_any_text(&mounted, "RAW_SCHEDULE_BODY_HIDDEN_BY_DEFAULT")
            && !contains_any_text(&mounted, "RAW_MERGE_BATCH_BODY_HIDDEN_BY_DEFAULT"),
        "Desktop schedule:/merge_batch: system briefs must render collapsed by default"
    );

    // Click "Continue" -> verify "Continue." dispatched without clobbering composer draft!
    let continue_btn = find_button_by_text(&mounted, "Continue")
        .context("missing clickable Desktop 'Continue' button")?;
    driver.lock().sent_rpcs.clear();
    ensure!(
        core.component_event(continue_btn, EventKind::Press, &EventPayload::None),
        "Desktop 'Continue' button rejected press"
    );
    mounted.pump_changes(&mut core, &clock)?;
    let sent_continue = driver.lock().sent_rpcs.iter().any(|(m, p)| {
        *m == "chat.send" && p.get("text").and_then(Value::as_str) == Some("Continue.")
    });
    ensure!(
        sent_continue,
        "Clicking Desktop 'Continue' must dispatch chat.send with text='Continue.', got {:?}",
        driver.lock().sent_rpcs
    );
    let draft_preserved = Arc::new(Mutex::new(String::new()));
    let draft_out = draft_preserved.clone();
    apply_ui(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            *draft_out.lock().unwrap() = ui.chats.draft.get_untracked();
        }),
    )?;
    ensure!(
        *draft_preserved.lock().unwrap() == "Keep desktop draft safe",
        "Clicking Desktop 'Continue' must NOT clobber composer draft, got {:?}",
        *draft_preserved.lock().unwrap()
    );

    // Step B: Case 3b (tail Interrupted with ZERO content -> Stopped + Retry) -> then superseded by External turn.
    let step_b_msgs = vec![
        make_msg(
            1,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Run diagnostic".to_owned(),
            }],
        ),
        make_msg(
            2,
            "main",
            ChatSenderKind::Bot,
            ChatMessageStatus::Interrupted,
            Vec::new(),
        ),
    ];
    apply_ui(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            ui.chats.threads.update(|map| {
                if let Some(t) = map.get_mut(MAIN_THREAD_ID) {
                    t.messages = step_b_msgs;
                    t.highwater_sequence = 2;
                }
            });
        }),
    )?;
    ensure!(
        count_visible_text(&mounted, "Stopped") == 1
            && count_visible_text(&mounted, "Retry") == 1
            && count_visible_text(&mounted, "Continue") == 0,
        "Desktop Case 3b (empty tail Interrupted) must show Stopped + Retry (no Continue)"
    );

    // Append External turn -> ghost empty Interrupted row omitted & Retry disappears!
    let ext_msg = make_msg(
        3,
        "telegram:alice",
        ChatSenderKind::External,
        ChatMessageStatus::Completed,
        vec![ChatContentPart::Text {
            text: "Follow up from Telegram".to_owned(),
        }],
    );
    apply_ui(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            ui.chats.threads.update(|map| {
                if let Some(t) = map.get_mut(MAIN_THREAD_ID) {
                    t.messages.push(ext_msg);
                    t.highwater_sequence = 3;
                }
            });
        }),
    )?;
    ensure!(
        count_visible_text(&mounted, "Stopped") == 0
            && count_visible_text(&mounted, "Retry") == 0
            && count_visible_text(&mounted, "Continue") == 0,
        "Desktop External follow-up turn must supersede empty Interrupted row and remove Retry/Continue"
    );

    // Step C: Case 4 (Failed tail -> pinned Retry visible; once superseded by User turn -> Retry hidden/hover-only).
    let step_c_msgs = vec![
        make_msg(
            1,
            "user",
            ChatSenderKind::User,
            ChatMessageStatus::Completed,
            vec![ChatContentPart::Text {
                text: "Trigger failing turn".to_owned(),
            }],
        ),
        make_msg(
            2,
            "main",
            ChatSenderKind::Bot,
            ChatMessageStatus::Failed,
            vec![ChatContentPart::Text {
                text: "Upstream 502 error".to_owned(),
            }],
        ),
    ];
    apply_ui(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            ui.chats.threads.update(|map| {
                if let Some(t) = map.get_mut(MAIN_THREAD_ID) {
                    t.messages = step_c_msgs;
                    t.highwater_sequence = 2;
                }
            });
        }),
    )?;
    ensure!(
        count_visible_text(&mounted, "Failed") == 1 && count_visible_text(&mounted, "Retry") == 1,
        "Desktop Case 4 tail Failed turn must render 'Failed' + pinned visible 'Retry'"
    );
    let follow_user = make_msg(
        3,
        "user",
        ChatSenderKind::User,
        ChatMessageStatus::Completed,
        vec![ChatContentPart::Text {
            text: "Trying again myself".to_owned(),
        }],
    );
    apply_ui(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            ui.chats.threads.update(|map| {
                if let Some(t) = map.get_mut(MAIN_THREAD_ID) {
                    t.messages.push(follow_user);
                    t.highwater_sequence = 3;
                }
            });
        }),
    )?;
    ensure!(
        count_visible_text(&mounted, "Failed") == 1 && count_visible_text(&mounted, "Retry") == 0,
        "Desktop Case 4 superseded Failed turn must unpin 'Retry' (hover-only, opacity=0 when not hovered)"
    );

    trace.record_actor(
        108,
        now_ms,
        "DesktopUI",
        "chat_ux_4tier_and_themes_verified",
        json!({
            "themes_checked": canban_themes::THEMES.len(),
            "paper_muted_vs_bg": paper_muted_vs_bg,
            "paper_muted_vs_inset": paper_muted_vs_inset,
            "four_tier_cases": ["case1_omit", "case2_partial_stopped", "case3a_continue_preserves_draft", "case3b_external_supersede", "case4_failed_unpin"],
            "action_card_terminal_states": ["Approved", "Denied", "Superseded", "Expired"],
            "collapsible_briefs": ["schedule:", "merge_batch:"],
        })
        .to_string(),
    );
    Ok(())
}
