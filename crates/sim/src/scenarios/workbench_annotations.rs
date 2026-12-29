//! Scenario — Unified Right Workbench Diff & Files Annotations (#208):
//! Exercises both pure invariants and real mounted `canban-ui` (`files::sidebar::workbench_panel`)
//! connected end-to-end to a live simulated `AppServer` (`SimWorld` + `SimGitRepo` +
//! `SimAcpTransport`, ZERO OS child processes spawned):
//!
//! (1) Pure formatting (`format_agent_annotations`): empty pool, single line, line range, reversed
//!     range normalization, Diff `LEFT` (`old`) + section tags, file-level comments (`line == 0`),
//!     `AnnotationSource::File` ranges, backtick & multi-line fence escaping, and optional summary.
//! (2) Pure smart-default ranking & guards (`rank_conversation_targets`, `thread_send_guard_error`):
//!     exact 4-tier priority order (focused `chats` thread -> active checkout Card/worktree Task
//!     thread -> most recent active project conversation -> Main Bot + enabled custom bots),
//!     plus filtering of offline hosts, disabled bots, archived threads, external channels, and
//!     other projects.
//! (3) Pure checkout scope isolation (`resolve_checkout_annotation_scope`, `ReviewDraftStore`,
//!     `switch_draft_scope_pure`): canonical main-checkout normalization and strict bucket
//!     isolation across worktrees, projects, and hosts.
//! (4) Mounted 380px Right Workbench (`SimMountedTree` + live `SimWorld` / `AppServer`):
//!     - Bottom Annotation Bar hidden at 0 notes on both `Diff` and `Files` tabs.
//!     - Diff tab: single-line gutter comment, `Shift+click` multi-line range comment, and
//!       file-header `+ File comment`.
//!     - Files tab: multi-line selection via breadcrumb `+ Comment` AND caret-only line via
//!       `mod+shift+m` keybinding; flat inline composer strip; all notes accumulate in ONE shared
//!       per-checkout annotation pool.
//!     - Bottom Annotation Bar visible & bounded at 380px on BOTH `Diff` and `Files` tabs;
//!       Notes Drawer lists all `Diff` & `File` notes and supports inline `Edit`, single-note `×`
//!       discard, optional `Summary`, and click-to-jump across `Diff` <-> `Files`.
//!     - Switching worktree / project checkout isolates annotations cleanly without leaking;
//!       `Clear` only empties the active checkout.
//!     - `Copy` produces exact Agent-ready Markdown and does NOT clear annotations.
//!     - Direct `Send` dispatches `chat.send` to the smart-default Conversation, persists the exact
//!       Agent Markdown in live `AppServer` (`chat.messages`), and clears annotations.
//!     - `Send ▾` Conversation Picker renders grouped targets (with NO `"Insert into draft"`),
//!       sends directly to the picked Conversation on live `AppServer`, and clears annotations.
//!     - Guards & streaming edge cases: offline host and disabled bot guards block send and do NOT
//!       falsely clear annotations; active streaming thread queues cleanly into `queued_messages`
//!       without touching active composer draft and clears annotations.

use crate::{
    exec::SimGitRepo,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    ui_probe::{SimMountedTree, SimPropHandle, new_headless_core},
    world::{SimWorld, SimWorldConfig, run_with_world},
};
use anyhow::{Context, Result, bail, ensure};
use canban_types::{
    AcpSessionState, Bot, BotScope, Card, ChatContentPart, ChatMessage, ChatMessageStatus,
    ChatSenderKind, ChatThreadSummary, HostConnectionState, HostSummary, MAIN_BOT_ID,
    MAIN_THREAD_ID, PermissionPolicy, Project, ResourceRef, Snapshot, ThreadOwner,
};
use canban_ui::{
    chats::state::ThreadMessagesState,
    files::{
        self, WorkbenchWorktreeTarget, sidebar::WorkbenchTab,
        workbench_annotations::resolve_checkout_annotation_scope,
    },
    presenter::Ui,
    review::{
        format_agent_annotations,
        model::{
            AnnotationSource, ConversationRankInput, ConversationTargetGroup, PendingInlineComment,
            ReviewDraftScope, ReviewDraftSnapshot, ReviewDraftStore, normalize_checkout_path,
            switch_draft_scope_pure,
        },
        rank_conversation_targets, thread_send_guard_error,
    },
};
use nsh_base::editor::{EditorPosition, EditorSelection};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, NodeId, PressEvent, ROOT_ID, element::Root,
    prelude::*, time::Clock,
};
use rand::Rng;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;

pub const WORKBENCH_ANNOTATIONS_REQUIRED_COVERAGE: &[&str] = &[
    "workbench_annotations.pure_format_markdown",
    "workbench_annotations.pure_ranking_and_guards",
    "workbench_annotations.pure_checkout_scope_isolation",
    "workbench_annotations.mounted_diff_and_files_shared_pool",
    "workbench_annotations.mounted_notes_drawer_edit_discard_jump",
    "workbench_annotations.mounted_checkout_isolation",
    "workbench_annotations.mounted_copy_preserves_notes",
    "workbench_annotations.mounted_direct_send_and_picker_to_server",
    "workbench_annotations.mounted_offline_disabled_and_streaming_guards",
    "workbench_annotations.mounted_send_error_rollback",
    "workbench_annotations.card_review_draft_zero_line_clamped",
    "workbench_annotations.mounted_streaming_auto_drain_non_selected",
    "workbench_annotations.mounted_ui_disabled_bot_guard",
    "workbench_annotations.mounted_dispatch_to_card_terminal",
    "workbench_annotations.mounted_narrow_280px_layout",
    "workbench_annotations.remote_bot_first_message_routing_and_guard",
    "workbench_annotations.mounted_last_note_discard_preserves_summary",
];

const ACT_CONTROL: &str = "__sim_workbench_annotations_act";
const WB_WIDTH: f32 = 380.0;
const WB_NARROW_WIDTH: f32 = 280.0;
const WB_HEIGHT: f32 = 900.0;

struct RpcRequest {
    method: &'static str,
    params: Value,
    project: String,
    response: oneshot::Sender<Result<Value>>,
}

type UiAction = Box<dyn FnOnce(Ui) + Send>;

#[derive(Default)]
struct ProbeState {
    requests: VecDeque<RpcRequest>,
    actions: VecDeque<UiAction>,
    rpc_history: Vec<(String, Value)>,
    fail_next_chat_send: Option<String>,
}

type ProbeDriver = SimPropHandle<ProbeState>;

#[derive(Clone, PartialEq, Props)]
struct WorkbenchAnnotationsProps {
    #[prop(default)]
    snapshot_json: Prop<Value>,
    #[prop(default)]
    hosts_json: Prop<Value>,
    #[prop(default)]
    project_id: Prop<String>,
    #[prop(default)]
    selected_thread: Prop<String>,
    #[prop(default)]
    initial_tab: Prop<String>,
    #[prop(default)]
    width: Prop<f32>,
    #[prop(default)]
    seed: Prop<u64>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    driver: Prop<ProbeDriver>,
}

#[component]
fn WorkbenchAnnotationsProbe(props: WorkbenchAnnotationsProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let driver = props.driver.get_untracked();
    let width = {
        let w = props.width.get_untracked();
        if w > 0.0 { w } else { WB_WIDTH }
    };
    let initial_tab = match props.initial_tab.get_untracked().as_str() {
        "files" => WorkbenchTab::Files,
        _ => WorkbenchTab::Diff,
    };
    let ui = Ui::with_clock(move || now_ms);

    let snap: Snapshot =
        serde_json::from_value(props.snapshot_json.get_untracked()).expect("snapshot fixture");
    let hosts: Vec<HostSummary> =
        serde_json::from_value(props.hosts_json.get_untracked()).expect("hosts fixture");
    let project_id = props.project_id.get_untracked();
    let selected_thread = props.selected_thread.get_untracked();

    let rpc_driver = driver.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(props.seed.get_untracked() ^ 0x208),
        move |method, params, project| {
            let (response, receive) = oneshot::channel();
            {
                let mut st = rpc_driver.lock();
                st.rpc_history.push((method.to_owned(), params.clone()));
                st.requests.push_back(RpcRequest {
                    method,
                    params,
                    project,
                    response,
                });
            }
            async move { receive.await? }
        },
    );

    ui.page.set("chats".into());
    ui.project.set(project_id.clone());
    ui.chats.selected_thread.set(selected_thread);
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.hosts.set(hosts);
    ui.snapshot.set(snap);
    canban_ui::chats::state::init(ui);
    files::sidebar::open_worktree_tab(
        ui,
        WorkbenchWorktreeTarget {
            project_id,
            worktree_path: String::new(),
            branch: String::new(),
        },
        initial_tab,
    );

    let act_driver = driver.clone();
    view()
        .w_full()
        .h(px(WB_HEIGHT))
        .overflow_hidden()
        .child(
            view()
                .absolute()
                .label(ACT_CONTROL)
                .on_press(move |_: &()| {
                    while let Some(action) = { act_driver.lock().actions.pop_front() } {
                        action(ui);
                    }
                }),
        )
        .child(files::sidebar::workbench_panel(ui))
}

struct WorkbenchSession {
    core: Core<ApproxTextEngine>,
    mounted: SimMountedTree,
    clock: Clock,
    runtime: tokio::runtime::Runtime,
    driver: ProbeDriver,
    text_seq: u32,
    width: f32,
}

impl WorkbenchSession {
    fn new(
        world: &SimWorld,
        seed: u64,
        now_ms: u64,
        project_id: String,
        selected_thread: String,
    ) -> Result<Self> {
        Self::new_with_options(
            world,
            seed,
            now_ms,
            project_id,
            selected_thread,
            "diff",
            WB_WIDTH,
        )
    }

    fn new_with_options(
        world: &SimWorld,
        seed: u64,
        now_ms: u64,
        project_id: String,
        selected_thread: String,
        initial_tab: &str,
        width: f32,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let snapshot = world.client_merged_snapshot()?;
        let hosts = world.client().host_summaries();
        let driver = ProbeDriver::default();
        let (mut core, clock) = new_headless_core(width, WB_HEIGHT, now_ms);
        core.set_tree_order_tracking(true);
        let snap_val = serde_json::to_value(&snapshot)?;
        let hosts_val = serde_json::to_value(&hosts)?;
        let probe_driver = driver.clone();
        let tab_str = initial_tab.to_owned();
        {
            let _time = clock.enter();
            let _rt = runtime.enter();
            core.mount_root(&Root::new::<WorkbenchAnnotationsProbe>(move || {
                WorkbenchAnnotationsProps {
                    snapshot_json: snap_val.clone().into(),
                    hosts_json: hosts_val.clone().into(),
                    project_id: project_id.clone().into(),
                    selected_thread: selected_thread.clone().into(),
                    initial_tab: tab_str.clone().into(),
                    width: width.into(),
                    seed: seed.into(),
                    now_ms: now_ms.into(),
                    driver: probe_driver.clone().into(),
                }
            }));
        }
        let mut session = Self {
            core,
            mounted: SimMountedTree::default(),
            clock,
            runtime,
            driver,
            text_seq: 0,
            width,
        };
        session.pump()?;
        Ok(session)
    }

    fn pump(&mut self) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted
            .pump_with_layout(&mut self.core, &self.clock)
            .context("WorkbenchSession pump_with_layout")?;
        Ok(())
    }

    fn drain_rpcs(&mut self, world: &mut SimWorld) -> Result<Vec<String>> {
        let mut handled = Vec::new();
        for _ in 0..32 {
            let mut progressed = false;
            while let Some(req) = { self.driver.lock().requests.pop_front() } {
                progressed = true;
                handled.push(req.method.to_owned());
                let injected_err = if req.method == "chat.send" {
                    self.driver.lock().fail_next_chat_send.take()
                } else {
                    None
                };
                let res = if let Some(msg) = injected_err {
                    Err(anyhow::anyhow!(msg))
                } else {
                    world.client_call(
                        req.method,
                        req.params,
                        (!req.project.is_empty()).then_some(req.project.as_str()),
                    )
                };
                let _ = req.response.send(res);
            }
            if !progressed {
                break;
            }
            self.pump()?;
        }
        Ok(handled)
    }

    fn arm_fail_next_chat_send(&self, reason: impl Into<String>) {
        self.driver.lock().fail_next_chat_send = Some(reason.into());
    }

    fn act(&mut self, f: impl FnOnce(Ui) + Send + 'static) -> Result<()> {
        self.driver.lock().actions.push_back(Box::new(f));
        let act_node = self
            .mounted
            .node(ACT_CONTROL)
            .context("missing ACT_CONTROL node")?;
        {
            let _time = self.clock.enter();
            let _rt = self.runtime.enter();
            ensure!(
                self.core
                    .component_event(act_node, EventKind::Press, &EventPayload::None),
                "ACT_CONTROL did not handle Press"
            );
        }
        self.pump()
    }

    fn read<T: Send + 'static>(&mut self, f: impl FnOnce(Ui) -> T + Send + 'static) -> Result<T> {
        let slot = Arc::new(Mutex::new(None));
        let out = slot.clone();
        self.act(move |ui| {
            *out.lock().unwrap() = Some(f(ui));
        })?;
        slot.lock()
            .unwrap()
            .take()
            .context("WorkbenchSession read returned None")
    }

    fn press_label(&mut self, label: &str) -> Result<()> {
        let node = self
            .mounted
            .node(label)
            .with_context(|| format!("missing labeled node '{label}'"))?;
        {
            let _time = self.clock.enter();
            let _rt = self.runtime.enter();
            ensure!(
                self.core
                    .component_event(node, EventKind::Press, &EventPayload::None),
                "node '{label}' did not handle Press"
            );
        }
        self.pump()
    }

    fn press_label_with_shift(&mut self, label: &str) -> Result<()> {
        let node = self
            .mounted
            .node(label)
            .with_context(|| format!("missing labeled node '{label}' for Shift+click"))?;
        let mut ev = PressEvent {
            clicks: 1,
            ..Default::default()
        };
        ev.modifiers.shift = true;
        let payload = EventPayload::Press(ev);
        {
            let _time = self.clock.enter();
            let _rt = self.runtime.enter();
            ensure!(
                self.core.component_event(node, EventKind::Press, &payload),
                "node '{label}' did not handle Shift+Press"
            );
        }
        self.pump()
    }

    fn mouse_move_on_node(&mut self, node: NodeId, local_x: f32, local_y: f32) -> Result<()> {
        let mut ev = nsh_core::MouseEvent::default();
        ev.position = nsh_core::Point::new(px(local_x), px(local_y));
        let payload = EventPayload::Mouse(ev);
        {
            let _time = self.clock.enter();
            let _rt = self.runtime.enter();
            ensure!(
                self.core
                    .component_event(node, EventKind::MouseMove, &payload),
                "node {node:?} did not handle MouseMove"
            );
        }
        self.pump()
    }

    fn press_tab(&mut self, tab_label: &str) -> Result<()> {
        let btn = self
            .mounted
            .find_button(tab_label)
            .with_context(|| format!("missing workbench tab button '{tab_label}'"))?;
        {
            let _time = self.clock.enter();
            let _rt = self.runtime.enter();
            ensure!(
                self.core
                    .component_event(btn, EventKind::Press, &EventPayload::None),
                "workbench tab '{tab_label}' did not handle Press"
            );
        }
        self.pump()
    }

    fn find_change_text_target(&self, label: &str) -> Result<NodeId> {
        let root = self
            .mounted
            .node(label)
            .with_context(|| format!("missing editor node '{label}'"))?;
        if self
            .mounted
            .nodes
            .get(&root)
            .is_some_and(|n| n.events.contains(EventKind::ChangeText))
        {
            return Ok(root);
        }
        for &id in &self.mounted.order {
            if self.mounted.visible(id)
                && self
                    .mounted
                    .nodes
                    .get(&id)
                    .is_some_and(|n| n.events.contains(EventKind::ChangeText))
                && self.mounted.ancestors(id).any(|anc| anc == root)
            {
                return Ok(id);
            }
        }
        bail!("no ChangeText target found for editor '{label}'")
    }

    fn set_editor_text(&mut self, label: &str, text: &str) -> Result<()> {
        let target = self.find_change_text_target(label)?;
        self.text_seq = self.text_seq.wrapping_add(1);
        let seq = self.text_seq;
        self.mounted.set_input_value(target, text);
        {
            let _time = self.clock.enter();
            let _rt = self.runtime.enter();
            ensure!(
                self.core.component_event(
                    target,
                    EventKind::ChangeText,
                    &EventPayload::Text {
                        text: text.to_owned(),
                        count: seq,
                    },
                ),
                "ChangeText not handled on editor '{label}'"
            );
        }
        self.pump()
    }

    fn dispatch_key(&mut self, chord: &str) -> Result<()> {
        let stroke = nsh_core::keymap::Keystroke::parse_with(chord, true)
            .with_context(|| format!("invalid keystroke {chord:?}"))?;
        let nsh_core::keymap::KeyMatch::Fire(id) = self.mounted.keymap.find(stroke, true, false)
        else {
            bail!("shortcut {chord:?} did not match any active workbench keymap binding");
        };
        {
            let _time = self.clock.enter();
            let _rt = self.runtime.enter();
            ensure!(
                self.core.component_event(
                    ROOT_ID,
                    EventKind::KeyCommand,
                    &EventPayload::Value(nsh_core::PayloadValue::Number(id as f64)),
                ),
                "KeyCommand for {chord:?} was not handled"
            );
        }
        self.pump()
    }

    fn assert_bounded_node(&self, label: &str) -> Result<(f32, f32, f32, f32)> {
        let id = self
            .mounted
            .node(label)
            .with_context(|| format!("missing visible bounded node '{label}'"))?;
        let rect = self
            .mounted
            .abs_rect(id)
            .with_context(|| format!("missing layout rect for '{label}'"))?;
        ensure!(
            rect.2 > 0.0 && rect.3 > 0.0,
            "node '{label}' collapsed to {}x{}",
            rect.2,
            rect.3
        );
        ensure!(
            rect.0 >= -1.0 && rect.0 + rect.2 <= self.width + 1.0,
            "node '{label}' x={}..{} escaped {}px Right Workbench",
            rect.0,
            rect.0 + rect.2,
            self.width
        );
        Ok(rect)
    }

    fn press_button(&mut self, button_label: &str) -> Result<()> {
        let btn = self
            .mounted
            .find_button(button_label)
            .with_context(|| format!("missing button '{button_label}'"))?;
        {
            let _time = self.clock.enter();
            let _rt = self.runtime.enter();
            ensure!(
                self.core
                    .component_event(btn, EventKind::Press, &EventPayload::None),
                "button '{button_label}' did not handle Press"
            );
        }
        self.pump()
    }

    fn assert_bar_hidden(&self, context: &str) -> Result<()> {
        for lbl in [
            "Toggle notes drawer",
            "Copy notes for Agent",
            "Send notes to conversation",
            "Clear notes",
        ] {
            ensure!(
                self.mounted.node(lbl).is_none(),
                "{context}: Bottom Annotation Bar control '{lbl}' must be hidden at 0 notes"
            );
        }
        Ok(())
    }

    fn clear_rpc_history(&self) {
        self.driver.lock().rpc_history.clear();
    }

    fn rpc_history(&self) -> Vec<(String, Value)> {
        self.driver.lock().rpc_history.clone()
    }
}

fn verify_pure_format_markdown(seed: u64) -> Result<()> {
    // Empty inputs yield empty string.
    ensure!(
        format_agent_annotations("Repo · main", "   ", &[]).is_empty(),
        "empty summary + empty comments must produce empty string"
    );

    // Summary-only output.
    let summary_only = format_agent_annotations("", "Focus on lock ordering", &[]);
    ensure!(
        summary_only == "### Review Notes\n\nFocus on lock ordering\n",
        "unexpected summary-only markdown:\n{summary_only}"
    );

    let comments = vec![
        PendingInlineComment {
            id: format!("c1-{seed}"),
            path: "src/lib.rs".into(),
            section: "unstaged".into(),
            line: 12,
            end_line: None,
            side: "RIGHT".into(),
            source: AnnotationSource::Diff,
            snippet: "let val = compute(`x`);".into(),
            body: "Check single-line edge case".into(),
            author: None,
            edited_by_user: false,
            ..Default::default()
        },
        PendingInlineComment {
            id: format!("c2-{seed}"),
            path: "src/lib.rs".into(),
            section: "staged".into(),
            line: 20,
            end_line: Some(25),
            side: "LEFT".into(),
            source: AnnotationSource::Diff,
            snippet: "fn old_a() {}\nfn old_b() {}".into(),
            body: "Preserve old fallback\nAdd regression check".into(),
            author: None,
            edited_by_user: false,
            ..Default::default()
        },
        PendingInlineComment {
            id: format!("c3-{seed}"),
            path: "src/lib.rs".into(),
            section: String::new(),
            line: 0,
            end_line: None,
            side: "RIGHT".into(),
            source: AnnotationSource::Diff,
            snippet: String::new(),
            body: "File-level note on module boundary".into(),
            author: None,
            edited_by_user: false,
            ..Default::default()
        },
        PendingInlineComment {
            id: format!("c4-{seed}"),
            path: "docs/spec.md".into(),
            section: String::new(),
            line: 4,
            end_line: Some(7),
            side: "RIGHT".into(),
            source: AnnotationSource::File,
            snippet: "```rust\nlet k = 1;\n```".into(),
            body: "Update code fence snippet".into(),
            author: None,
            edited_by_user: false,
            ..Default::default()
        },
    ];

    ensure!(
        comments[1].normalized_range() == Some((20, 25))
            && comments[1].location_display() == "src/lib.rs:L20-L25",
        "range did not format properly"
    );
    let clamped = PendingInlineComment {
        line: 25,
        end_line: Some(20),
        ..comments[1].clone()
    };
    ensure!(
        clamped.normalized_range() == Some((25, 25))
            && clamped.location_display() == "src/lib.rs:L25",
        "end_line < line must clamp to single line"
    );
    ensure!(
        comments[2].location_display() == "src/lib.rs",
        "file-level comment location_display must omit :L0"
    );

    let md = format_agent_annotations("Desktop · feat/208", "Tighten review checks", &comments);
    let expected = concat!(
        "### Review Notes (Desktop · feat/208)\n",
        "\nTighten review checks\n",
        "\n1. **`src/lib.rs:L12`** (unstaged)\n",
        "   > `` let val = compute(`x`); ``\n",
        "   Check single-line edge case\n",
        "\n2. **`src/lib.rs:L20-L25`** (old) (staged)\n",
        "   ```\n",
        "   fn old_a() {}\n",
        "   fn old_b() {}\n",
        "   ```\n",
        "   Preserve old fallback\n",
        "   Add regression check\n",
        "\n3. **`src/lib.rs`** (file)\n",
        "   File-level note on module boundary\n",
        "\n4. **`docs/spec.md:L4-L7`**\n",
        "   ````\n",
        "   ```rust\n",
        "   let k = 1;\n",
        "   ```\n",
        "   ````\n",
        "   Update code fence snippet\n",
    );
    ensure!(
        md == expected,
        "format_agent_annotations mismatch.\nExpected:\n{expected}\nGot:\n{md}"
    );
    Ok(())
}

fn fixture_host(id: &str, name: &str, online: bool, now_ms: u64) -> HostSummary {
    let connection = if online {
        HostConnectionState::Connected {
            rtt_ms: 8,
            api_version: 0,
            version: String::new(),
            platform: String::new(),
        }
    } else {
        HostConnectionState::Offline {
            error: "simulated offline".into(),
            cached_at: None,
        }
    };
    crate::ui_probe::sim_host_summary(id, name, id == "local", connection, now_ms)
}

fn fixture_bot(id: &str, name: &str, enabled: bool, builtin: bool, now_ms: u64) -> Bot {
    Bot {
        id: id.into(),
        slug: id.into(),
        name: name.into(),
        scope: BotScope::Global,
        scope_id: None,
        profile_id: "codex".into(),
        acp_agent: "codex".into(),
        model: None,
        mode: None,
        reasoning_effort: None,
        orchestrator: None,
        role_instruction: String::new(),
        enabled_toolsets: vec!["core".into()],
        permission_policy: PermissionPolicy::default(),
        external_bindings: Default::default(),
        enabled,
        builtin,
        created_at: now_ms - 100_000,
        updated_at: now_ms - 1_000,
    }
}

/// Builder for `ChatThreadSummary` test fixtures in workbench annotation scenarios.
struct ThreadFixture<'a> {
    id: &'a str,
    owner: ThreadOwner,
    scope_id: Option<&'a str>,
    bot_id: Option<&'a str>,
    title: &'a str,
    last_message_at: u64,
    archived: bool,
    external_channel: Option<&'a str>,
}

impl<'a> ThreadFixture<'a> {
    fn new(id: &'a str, owner: ThreadOwner, title: &'a str, last_message_at: u64) -> Self {
        Self {
            id,
            owner,
            scope_id: None,
            bot_id: None,
            title,
            last_message_at,
            archived: false,
            external_channel: None,
        }
    }

    fn scope(mut self, scope_id: &'a str) -> Self {
        self.scope_id = Some(scope_id);
        self
    }

    fn bot(mut self, bot_id: &'a str) -> Self {
        self.bot_id = Some(bot_id);
        self
    }

    fn archived(mut self) -> Self {
        self.archived = true;
        self
    }

    fn external_channel(mut self, channel: &'a str) -> Self {
        self.external_channel = Some(channel);
        self
    }

    fn build(self) -> ChatThreadSummary {
        ChatThreadSummary {
            id: self.id.into(),
            owner: self.owner,
            scope_id: self.scope_id.map(str::to_owned),
            bot_id: self.bot_id.map(str::to_owned),
            title: self.title.into(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: self.last_message_at,
            last_sequence: 1,
            last_read_sequence: 1,
            unread_count: 0,
            has_unread_error: false,
            last_error: None,
            last_preview: None,
            active_acp_state: None,
            active_orchestration: None,
            archived: self.archived,
            external_channel: self
                .external_channel
                .map(|ch| canban_types::ExternalChannelMeta {
                    platform: ch.into(),
                    account_handle: None,
                    chat_title: None,
                    trigger_mode: "mention".into(),
                    bound_bot_id: MAIN_BOT_ID.into(),
                }),
            selected_worktree_path: None,
            created_at: self.last_message_at.saturating_sub(5_000),
        }
    }
}

fn verify_pure_ranking_and_guards(now_ms: u64) -> Result<()> {
    let proj_a = "proj-a";
    let proj_b = "proj-b";
    let wt_card_id = "card-wt-208";
    let wt_card_tid = format!("thread:card:{wt_card_id}");
    let conv_recent_tid = "thread:conv-recent";
    let conv_older_tid = "thread:conv-older";
    let conv_other_proj_tid = "thread:conv-other-proj";
    let conv_archived_tid = "thread:conv-archived";
    let conv_external_tid = "thread:conv-external";
    let enabled_bot_id = "bot-reviewer";
    let enabled_bot_tid = format!("thread:bot:{enabled_bot_id}");
    let disabled_bot_id = "bot-disabled";
    let disabled_bot_tid = format!("thread:bot:{disabled_bot_id}");
    let offline_thread_tid = "host::remote-off::thread:bot:main";

    let mut card: Card = serde_json::from_value(json!({
        "id": wt_card_id,
        "project_id": proj_a,
        "number": 208,
        "title": "Unified Workbench Annotations",
        "body": "Card body",
        "stage": "develop",
        "revision": 1,
        "created_at": now_ms - 50_000,
    }))?;
    card.worktree = Some("/sim/proj-a-wt".into());

    let snap = Snapshot {
        projects: vec![
            Project {
                id: proj_a.into(),
                name: "Proj A".into(),
                directory: "/sim/proj-a".into(),
                target_branch: Some("main".into()),
                workflow: Default::default(),
                autopilot_card_cap: None,
                created_at: 1,
                github: None,
                detected_github: None,
                github_disconnected: false,
                delivery_mode: Default::default(),
                agent_overrides: BTreeMap::new(),
                tags: Vec::new(),
            },
            Project {
                id: proj_b.into(),
                name: "Proj B".into(),
                directory: "/sim/proj-b".into(),
                target_branch: Some("main".into()),
                workflow: Default::default(),
                autopilot_card_cap: None,
                created_at: 2,
                github: None,
                detected_github: None,
                github_disconnected: false,
                delivery_mode: Default::default(),
                agent_overrides: BTreeMap::new(),
                tags: Vec::new(),
            },
        ],
        cards: vec![card],
        bots: vec![
            fixture_bot(MAIN_BOT_ID, "Chief", true, true, now_ms),
            fixture_bot(enabled_bot_id, "Reviewer Bot", true, false, now_ms),
            fixture_bot(disabled_bot_id, "Sleeping Bot", false, false, now_ms),
        ],
        chat_threads: vec![
            ThreadFixture::new(
                MAIN_THREAD_ID,
                ThreadOwner::Bot {
                    bot_id: MAIN_BOT_ID.into(),
                },
                "Chief",
                now_ms - 20_000,
            )
            .bot(MAIN_BOT_ID)
            .build(),
            ThreadFixture::new(
                &enabled_bot_tid,
                ThreadOwner::Bot {
                    bot_id: enabled_bot_id.into(),
                },
                "Reviewer Bot",
                now_ms - 30_000,
            )
            .bot(enabled_bot_id)
            .build(),
            ThreadFixture::new(
                &disabled_bot_tid,
                ThreadOwner::Bot {
                    bot_id: disabled_bot_id.into(),
                },
                "Sleeping Bot",
                now_ms - 15_000,
            )
            .bot(disabled_bot_id)
            .build(),
            ThreadFixture::new(
                &wt_card_tid,
                ThreadOwner::Resource(ResourceRef::new("card", wt_card_id, Some(proj_a.into()))),
                "Task #208",
                now_ms - 40_000,
            )
            .scope(proj_a)
            .build(),
            ThreadFixture::new(
                conv_recent_tid,
                ThreadOwner::conversation("conv-recent", proj_a),
                "Recent Proj A Conv",
                now_ms - 1_000,
            )
            .scope(proj_a)
            .build(),
            ThreadFixture::new(
                conv_older_tid,
                ThreadOwner::conversation("conv-older", proj_a),
                "Older Proj A Conv",
                now_ms - 9_000,
            )
            .scope(proj_a)
            .build(),
            ThreadFixture::new(
                conv_other_proj_tid,
                ThreadOwner::conversation("conv-other-proj", proj_b),
                "Other Project Conv",
                now_ms - 500,
            )
            .scope(proj_b)
            .build(),
            ThreadFixture::new(
                conv_archived_tid,
                ThreadOwner::conversation("conv-archived", proj_a),
                "Archived Conv",
                now_ms - 100,
            )
            .scope(proj_a)
            .archived()
            .build(),
            ThreadFixture::new(
                conv_external_tid,
                ThreadOwner::conversation("conv-external", proj_a),
                "Telegram Bridge",
                now_ms - 50,
            )
            .scope(proj_a)
            .external_channel("telegram")
            .build(),
            ThreadFixture::new(
                offline_thread_tid,
                ThreadOwner::Bot {
                    bot_id: "host::remote-off::main".into(),
                },
                "Offline Chief",
                now_ms - 10,
            )
            .bot("host::remote-off::main")
            .build(),
        ],
        ..Snapshot::default()
    };

    let hosts = vec![
        fixture_host("local", "Local Mac", true, now_ms),
        fixture_host("remote-off", "Remote Build", false, now_ms),
    ];

    // Guard error checks.
    ensure!(
        thread_send_guard_error(&snap, &hosts, conv_recent_tid).is_none(),
        "sendable conversation must pass guard"
    );
    ensure!(
        thread_send_guard_error(&snap, &hosts, conv_archived_tid)
            .is_some_and(|e| e.contains("archived")),
        "archived conversation must be rejected by guard"
    );
    ensure!(
        thread_send_guard_error(&snap, &hosts, conv_external_tid)
            .is_some_and(|e| e.contains("External channel")),
        "external channel conversation must be rejected by guard"
    );
    ensure!(
        thread_send_guard_error(&snap, &hosts, &disabled_bot_tid)
            .is_some_and(|e| e.contains("disabled")),
        "disabled bot thread must be rejected by guard"
    );
    ensure!(
        thread_send_guard_error(&snap, &hosts, offline_thread_tid)
            .is_some_and(|e| e.contains("offline")),
        "offline host thread must be rejected by guard"
    );

    // Full 4-tier ranking when focused on `chats` with `conv_older_tid` selected, on card worktree.
    let ranked_all = rank_conversation_targets(
        &snap,
        &hosts,
        &ConversationRankInput {
            focused_on_chats: true,
            focused_thread_id: Some(conv_older_tid),
            active_host_id: "local",
            active_project_id: Some(proj_a),
            active_checkout_cwd: Some("/sim/proj-a-wt/"),
            active_card_id: None,
        },
    );
    let ids: Vec<&str> = ranked_all.iter().map(|t| t.thread_id.as_str()).collect();
    ensure!(
        ids == vec![
            conv_older_tid,   // Tier 1: focused chats conversation
            &wt_card_tid,     // Tier 2: worktree-linked Card Task conversation
            conv_recent_tid,  // Tier 3: most recent active project conversation
            MAIN_THREAD_ID,   // Tier 4: Main Bot
            &enabled_bot_tid  // Tier 4: enabled custom bot
        ],
        "unexpected 4-tier ranking order: {ids:?}"
    );
    ensure!(
        ranked_all[0].rank == 1 && ranked_all[0].group == ConversationTargetGroup::Current,
        "tier 1 must be Current/rank=1"
    );
    ensure!(
        ranked_all[1].rank == 2 && ranked_all[1].group == ConversationTargetGroup::Project,
        "tier 2 must be Project/rank=2"
    );
    ensure!(
        ranked_all[2].rank == 3 && ranked_all[2].group == ConversationTargetGroup::Project,
        "tier 3 must be Project/rank=3"
    );
    ensure!(
        ranked_all[3].rank == 4
            && ranked_all[3].is_main_bot
            && ranked_all[3].group == ConversationTargetGroup::Bots,
        "tier 4 main bot metadata mismatch"
    );

    // When NOT on `chats` page: Tier 1 skipped -> worktree Card Task conversation wins (#1).
    let ranked_board = rank_conversation_targets(
        &snap,
        &hosts,
        &ConversationRankInput {
            focused_on_chats: false,
            focused_thread_id: Some(conv_older_tid),
            active_host_id: "local",
            active_project_id: Some(proj_a),
            active_checkout_cwd: Some("/sim/proj-a-wt"),
            active_card_id: None,
        },
    );
    ensure!(
        ranked_board.first().map(|t| t.thread_id.as_str()) == Some(wt_card_tid.as_str()),
        "when off chats page, worktree Card Task conversation must rank first: {ranked_board:?}"
    );

    // When off `chats` and on main checkout (no card worktree): most recent project conv wins.
    let ranked_main = rank_conversation_targets(
        &snap,
        &hosts,
        &ConversationRankInput {
            focused_on_chats: false,
            focused_thread_id: None,
            active_host_id: "local",
            active_project_id: Some(proj_a),
            active_checkout_cwd: Some("/sim/proj-a"),
            active_card_id: None,
        },
    );
    ensure!(
        ranked_main.first().map(|t| t.thread_id.as_str()) == Some(conv_recent_tid),
        "most recent active project conversation must win when no card worktree is active: {ranked_main:?}"
    );

    // When active project has no conversations and not on chats: Main Bot wins.
    let ranked_fallback = rank_conversation_targets(
        &snap,
        &hosts,
        &ConversationRankInput {
            focused_on_chats: false,
            focused_thread_id: Some(&disabled_bot_tid),
            active_host_id: "local",
            active_project_id: Some("proj-empty"),
            active_checkout_cwd: None,
            active_card_id: None,
        },
    );
    ensure!(
        ranked_fallback.first().map(|t| t.thread_id.as_str()) == Some(MAIN_THREAD_ID),
        "Main Bot must be fallback #1: {ranked_fallback:?}"
    );

    // Offline host returns zero targets (offline host filtered out completely).
    let ranked_offline = rank_conversation_targets(
        &snap,
        &hosts,
        &ConversationRankInput {
            focused_on_chats: true,
            focused_thread_id: Some(offline_thread_tid),
            active_host_id: "remote-off",
            active_project_id: None,
            active_checkout_cwd: None,
            active_card_id: None,
        },
    );
    ensure!(
        ranked_offline.is_empty(),
        "offline host must produce zero sendable targets: {ranked_offline:?}"
    );
    Ok(())
}

fn verify_pure_checkout_scope_isolation(seed: u64) -> Result<()> {
    let snap = Snapshot {
        projects: vec![
            Project {
                id: "p1".into(),
                name: "P1".into(),
                directory: "/sim/p1".into(),
                target_branch: Some("main".into()),
                workflow: Default::default(),
                autopilot_card_cap: None,
                created_at: 1,
                github: None,
                detected_github: None,
                github_disconnected: false,
                delivery_mode: Default::default(),
                agent_overrides: BTreeMap::new(),
                tags: Vec::new(),
            },
            Project {
                id: "p2".into(),
                name: "P2".into(),
                directory: "/sim/p2".into(),
                target_branch: Some("main".into()),
                workflow: Default::default(),
                autopilot_card_cap: None,
                created_at: 2,
                github: None,
                detected_github: None,
                github_disconnected: false,
                delivery_mode: Default::default(),
                agent_overrides: BTreeMap::new(),
                tags: Vec::new(),
            },
        ],
        ..Snapshot::default()
    };

    let s_main_empty = resolve_checkout_annotation_scope(&snap, "", "p1", "");
    let s_main_slash = resolve_checkout_annotation_scope(&snap, "local", "p1", "/sim/p1/");
    let s_wt = resolve_checkout_annotation_scope(&snap, "local", "p1", "/sim/p1-wt/");
    let s_p2 = resolve_checkout_annotation_scope(&snap, "local", "p2", "/sim/p2");
    let s_remote = resolve_checkout_annotation_scope(&snap, "remote-a", "p1", "/sim/p1");

    ensure!(
        s_main_empty == s_main_slash
            && normalize_checkout_path("/sim/p1/", Some("/sim/p1")).is_empty(),
        "main checkout paths must canonicalize identically"
    );
    ensure!(
        s_main_empty != s_wt && s_main_empty != s_p2 && s_main_empty != s_remote && s_wt != s_p2,
        "distinct checkouts/projects/hosts must map to distinct ReviewDraftScopes"
    );

    let mut store = ReviewDraftStore::default();
    let mut active: Option<ReviewDraftScope> = None;
    let mut live = ReviewDraftSnapshot::default();
    ensure!(!switch_draft_scope_pure(
        &mut active,
        &mut live,
        &mut store,
        None,
        s_main_empty.clone(),
    ));
    live.pending_comments.push(PendingInlineComment {
        id: format!("iso-main-{seed}"),
        path: "src/lib.rs".into(),
        section: String::new(),
        line: 3,
        end_line: None,
        side: "RIGHT".into(),
        source: AnnotationSource::File,
        snippet: "fn a() {}".into(),
        body: "Main note".into(),
        author: None,
        edited_by_user: false,
        ..Default::default()
    });
    live.submit_summary = "Main summary".into();

    // Switch to worktree -> empty live pool.
    ensure!(switch_draft_scope_pure(
        &mut active,
        &mut live,
        &mut store,
        None,
        s_wt.clone(),
    ));
    ensure!(
        live.pending_comments.is_empty() && live.submit_summary.is_empty(),
        "worktree checkout must start empty without leaking main checkout notes"
    );
    live.pending_comments.push(PendingInlineComment {
        id: format!("iso-wt-{seed}"),
        path: "src/wt.rs".into(),
        section: String::new(),
        line: 9,
        end_line: Some(11),
        side: "RIGHT".into(),
        source: AnnotationSource::Diff,
        snippet: "fn wt() {}".into(),
        body: "Worktree note".into(),
        author: None,
        edited_by_user: false,
        ..Default::default()
    });

    // Switch to project 2 -> empty live pool.
    ensure!(switch_draft_scope_pure(
        &mut active,
        &mut live,
        &mut store,
        None,
        s_p2.clone(),
    ));
    ensure!(
        live.pending_comments.is_empty(),
        "project 2 must not inherit project 1 or worktree notes"
    );

    // Switch back to main via `/sim/p1/` -> main checkout note + summary restored intact.
    ensure!(switch_draft_scope_pure(
        &mut active,
        &mut live,
        &mut store,
        None,
        s_main_slash,
    ));
    ensure!(
        live.pending_comments.len() == 1
            && live.pending_comments[0].body == "Main note"
            && live.submit_summary == "Main summary",
        "main checkout notes must restore cleanly after switching away and back"
    );
    Ok(())
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "workbench_annotations");
    cfg.remote_hosts = vec!["remote-a".into()];
    cfg.framed_local_transport = true;
    cfg.min_latency_ms = 2;
    cfg.max_latency_ms = 10;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        let now_ms = world.now_ms();
        let tag_num: u32 = world.rng.random_range(100..=999);

        // =====================================================================
        // PART 1 — Pure Logic Invariants
        // =====================================================================
        verify_pure_format_markdown(seed)?;
        world.hit("workbench_annotations.pure_format_markdown");

        verify_pure_ranking_and_guards(now_ms)?;
        world.hit("workbench_annotations.pure_ranking_and_guards");

        verify_pure_checkout_scope_isolation(seed)?;
        world.hit("workbench_annotations.pure_checkout_scope_isolation");

        // =====================================================================
        // PART 2 — Live SimWorld Setup (Projects, Worktree, Git Diff, Conversations, Disabled Bot)
        // =====================================================================
        let local_exec = world
            .exec_runner("local")
            .context("local SimExec unavailable")?;
        let remote_exec = world
            .exec_runner("remote-a")
            .context("remote-a SimExec unavailable")?;

        let repo_a_dir = world.project_dir(&format!("wb-notes-a-{seed}"))?;
        let repo_b_dir = world.project_dir(&format!("wb-notes-b-{seed}"))?;
        let remote_repo_dir = world.project_dir(&format!("wb-notes-remote-{seed}"))?;

        let base_lib_rs = concat!(
            "pub fn alpha() -> i32 {\n",
            "    1\n",
            "}\n",
            "pub fn beta() -> i32 {\n",
            "    2\n",
            "}\n",
            "pub fn gamma() -> i32 {\n",
            "    3\n",
            "}\n",
        );
        let modified_lib_rs = concat!(
            "pub fn alpha() -> i32 {\n",
            "    10\n",
            "}\n",
            "pub fn beta() -> i32 {\n",
            "    20\n",
            "}\n",
            "pub fn gamma() -> i32 {\n",
            "    30\n",
            "}\n",
        );

        local_exec.register_git_repo(&repo_a_dir, SimGitRepo::default());
        local_exec.write_worktree_file(&repo_a_dir, "src/lib.rs", base_lib_rs)?;

        let proj_a = world.client_call(
            "project.create",
            json!({
                "host_id": "local",
                "name": format!("Workbench Alpha {seed}"),
                "directory": repo_a_dir,
                "target_branch": "main",
            }),
            None,
        )?;
        let pid_a = proj_a["id"].as_str().context("proj_a id")?.to_owned();

        // Stage + commit baseline `src/lib.rs`, then create a worktree AND edit working tree so
        // `git.compare(HEAD..UNCOMMITTED)` produces a clean multi-line diff on `src/lib.rs`!
        let _ = world.client_call(
            "git.stage",
            json!({ "project_id": pid_a, "paths": ["src/lib.rs"] }),
            Some(&pid_a),
        )?;
        let _ = world.client_call(
            "git.commit",
            json!({ "project_id": pid_a, "message": "chore: seed baseline src/lib.rs" }),
            Some(&pid_a),
        )?;

        let wt_res = world.client_call(
            "worktree.create",
            json!({
                "project_id": pid_a,
                "branch": "feat/notes-wt",
                "launch": "none",
            }),
            Some(&pid_a),
        )?;
        let wt_path = wt_res["worktree"]["path"]
            .as_str()
            .context("wt_path")?
            .to_owned();

        // Modify main checkout and worktree independently so both have real diffs & files on disk.
        local_exec.write_worktree_file(&repo_a_dir, "src/lib.rs", modified_lib_rs)?;
        local_exec.write_worktree_file(
            &wt_path,
            "src/lib.rs",
            "pub fn alpha() -> i32 {\n    99\n}\n",
        )?;

        local_exec.register_git_repo(&repo_b_dir, SimGitRepo::default());
        local_exec.write_worktree_file(&repo_b_dir, "src/other.rs", "pub fn other() {}\n")?;
        let proj_b = world.client_call(
            "project.create",
            json!({
                "host_id": "local",
                "name": format!("Workbench Beta {seed}"),
                "directory": repo_b_dir,
                "target_branch": "main",
            }),
            None,
        )?;
        let pid_b = proj_b["id"].as_str().context("proj_b id")?.to_owned();

        remote_exec.register_git_repo(&remote_repo_dir, SimGitRepo::default());
        remote_exec.write_worktree_file(&remote_repo_dir, "src/rem.rs", "pub fn rem() {}\n")?;
        let proj_rem = world.client_call(
            "project.create",
            json!({
                "host_id": "remote-a",
                "name": format!("Remote Repo {seed}"),
                "directory": remote_repo_dir,
                "target_branch": "main",
            }),
            None,
        )?;
        let pid_rem = proj_rem["id"].as_str().context("proj_rem id")?.to_owned();

        // Create two real Project Conversations under Project A + a disabled custom bot on local.
        let conv_1_res = world.client_call(
            "chat.thread.create",
            json!({
                "project_id": pid_a,
                "title": "Primary Review Thread",
                "acp_agent": "codex",
            }),
            Some(&pid_a),
        )?;
        let conv_1_tid = conv_1_res["thread"]["id"]
            .as_str()
            .context("conv_1 thread id")?
            .to_owned();

        let conv_2_res = world.client_call(
            "chat.thread.create",
            json!({
                "project_id": pid_a,
                "title": "Secondary Target Thread",
                "acp_agent": "codex",
            }),
            Some(&pid_a),
        )?;
        let conv_2_tid = conv_2_res["thread"]["id"]
            .as_str()
            .context("conv_2 thread id")?
            .to_owned();

        let disabled_bot_res = world.client_call(
            "bot.create",
            json!({
                "host_id": "local",
                "name": "Disabled Guard Bot",
                "slug": "disabled-guard-bot",
                "scope": "specialist",
            }),
            None,
        )?;
        let disabled_bot_id = disabled_bot_res["bot"]["id"]
            .as_str()
            .or_else(|| disabled_bot_res["id"].as_str())
            .context("disabled bot id")?
            .to_owned();
        let _ = world.client_call(
            "bot.update",
            json!({
                "host_id": "local",
                "bot_id": disabled_bot_id,
                "enabled": false,
            }),
            None,
        )?;
        let disabled_bot_tid = format!("thread:bot:{disabled_bot_id}");

        world.heal_and_quiesce(10_000)?;

        // =====================================================================
        // PART 3 — Mounted 380px Right Workbench: Diff + Files Unified Pool
        // =====================================================================
        let mut ui = WorkbenchSession::new(
            world,
            seed,
            world.now_ms(),
            pid_a.clone(),
            conv_1_tid.clone(),
        )?;
        let initial_rpcs = ui.drain_rpcs(world)?;
        ensure!(
            initial_rpcs.iter().any(|m| m == "git.compare"),
            "mounted Workbench Diff tab must load git.compare from live AppServer, saw: {initial_rpcs:?}"
        );

        // 3a. Bottom Annotation Bar MUST be hidden at 0 notes on both Diff and Files tabs.
        ui.assert_bar_hidden("Diff tab at 0 notes")?;
        ui.press_tab("Files")?;
        ui.drain_rpcs(world)?;
        ui.assert_bar_hidden("Files tab at 0 notes")?;
        ui.press_tab("Diff")?;
        ui.drain_rpcs(world)?;

        // 3b. Diff tab: single-line gutter click on line 2 (`+ 10`).
        ui.press_label("Add review comment on src/lib.rs line 2")?;
        ui.set_editor_text(
            "Inline review comment",
            &format!("Diff single line note ({tag_num})"),
        )?;
        ui.press_label("Add diff annotation")?;

        ensure!(
            ui.mounted.visible_text("1 note ▴"),
            "Bottom Annotation Bar must appear with '1 note ▴' after first Diff comment"
        );
        let _ = ui.assert_bounded_node("Toggle notes drawer")?;
        let _ = ui.assert_bounded_node("Copy notes for Agent")?;
        let _ = ui.assert_bounded_node("Send notes to conversation")?;
        let _ = ui.assert_bounded_node("Choose conversation to send notes")?;

        // 3c. Diff tab: Shift+click multi-line range (anchor line 6 -> upward Shift+click line 4).
        ui.press_label("Add review comment on src/lib.rs line 6")?;
        ui.press_label_with_shift("Add review comment on src/lib.rs line 4")?;
        ui.set_editor_text(
            "Inline review comment",
            &format!("Diff range note L4-L6 ({tag_num})"),
        )?;
        ui.press_label("Add diff annotation")?;
        ensure!(
            ui.mounted.visible_text("2 notes ▴"),
            "Bottom Annotation Bar must advance to '2 notes ▴' after Shift+click range note"
        );

        // 3d. Diff tab: file-header `+ File comment`.
        ui.press_label("Add file comment on src/lib.rs")?;
        ui.set_editor_text(
            "Inline review comment",
            &format!("Diff file-level note ({tag_num})"),
        )?;
        ui.press_label("Add diff annotation")?;
        ensure!(
            ui.mounted.visible_text("3 notes ▴"),
            "Bottom Annotation Bar must advance to '3 notes ▴' after file-level note"
        );

        // 3e. Switch to Files tab -> bar stays visible with `3 notes ▴`; open `src/lib.rs`.
        ui.press_tab("Files")?;
        ensure!(
            ui.mounted.visible_text("3 notes ▴"),
            "Bottom Annotation Bar must remain visible with '3 notes ▴' on Files tab"
        );
        let repo_a_dir_open = repo_a_dir.clone();
        ui.act(move |u| {
            files::open(
                u,
                files::Scope {
                    host: "local".into(),
                    directory: repo_a_dir_open,
                    label: "Workbench Alpha".into(),
                },
                "src/lib.rs".into(),
                None,
            );
        })?;
        let file_rpcs = ui.drain_rpcs(world)?;
        ensure!(
            file_rpcs.iter().any(|m| m == "workspace.file.read"),
            "Files tab must read src/lib.rs from live AppServer, saw: {file_rpcs:?}"
        );

        // Multi-line selection (lines 2..4, 0-based rows 1..3) -> breadcrumb `+ Comment` button.
        ui.act(|u| {
            let api = files::active_editor(u).expect("mounted Files editor");
            api.set_selections(vec![EditorSelection::new(
                EditorPosition::new(1, 0),
                EditorPosition::new(3, 1),
            )]);
        })?;
        ui.press_label("Add Comment")?;
        ensure!(
            ui.mounted.visible_text("src/lib.rs:L2-L4"),
            "Files inline composer must display selected range 'src/lib.rs:L2-L4'"
        );
        ui.set_editor_text(
            "File annotation comment",
            &format!("Files selection note L2-L4 ({tag_num})"),
        )?;
        ui.press_label("Add file annotation")?;
        ensure!(
            ui.mounted.visible_text("4 notes ▴"),
            "Bottom Annotation Bar must show '4 notes ▴' after Files selection note"
        );

        // Caret-only fallback (line 8, 0-based row 7) -> `mod+shift+m` keyboard shortcut!
        ui.act(|u| {
            files::sidebar::open_tab(u, WorkbenchTab::Files);
            let api = files::active_editor(u).expect("mounted Files editor");
            api.set_selections(vec![EditorSelection::caret(EditorPosition::new(7, 4))]);
        })?;
        ui.dispatch_key("mod+shift+m")?;
        ensure!(
            ui.mounted.visible_text("src/lib.rs:L8"),
            "mod+shift+m must open Files composer at caret line 'src/lib.rs:L8'"
        );
        ui.set_editor_text(
            "File annotation comment",
            &format!("Files caret shortcut note L8 ({tag_num})"),
        )?;
        ui.press_label("Add file annotation")?;
        ensure!(
            ui.mounted.visible_text("5 notes ▴"),
            "Bottom Annotation Bar must show '5 notes ▴' after mod+shift+m note"
        );

        // #212: Whole-line hover shows GitHub-style `+` button in the left gutter,
        // clicking opens inline composer below that line, Shift+Click extends range,
        // and saved comment renders inline with Edit & Delete.
        let editor_wrapper_node = ui
            .mounted
            .node("Source file canvas")
            .context("missing 'Source file canvas' wrapper node")?;
        let line5_y = ui.read(|u| {
            let api = files::active_editor(u).expect("mounted Files editor");
            let bounds = api.range_bounds(nsh_base::editor::EditorRange::new(
                EditorPosition::new(4, 0),
                EditorPosition::new(4, 0),
            ));
            bounds
                .first()
                .map(|b| b.bounds.origin.y.0 + b.bounds.size.height.0 * 0.5)
        })?;
        let line5_y = line5_y.context("missing bounds for line 5 in Files editor")?;
        // Hover in the middle of the code line (x=180) — whole-line hover must show the left gutter `+`.
        ui.mouse_move_on_node(editor_wrapper_node, 180.0, line5_y)?;
        ensure!(
            ui.mounted.node("Add comment on line 5").is_some(),
            "whole-line hover on line 5 must reveal 'Add comment on line 5' gutter button"
        );
        ui.press_label("Add comment on line 5")?;
        ensure!(
            ui.mounted.visible_text("src/lib.rs:L5"),
            "clicking gutter '+' on line 5 must open inline composer for 'src/lib.rs:L5'"
        );
        // Verify composer is rendered inline BELOW line 5 (not pinned at the top of the panel).
        let editor_rect = ui
            .mounted
            .abs_rect(editor_wrapper_node)
            .context("missing Source file canvas abs_rect")?;
        let composer_node = ui
            .mounted
            .node("File annotation comment")
            .context("missing inline 'File annotation comment' editor")?;
        let composer_rect = ui
            .mounted
            .abs_rect(composer_node)
            .context("missing inline composer abs_rect")?;
        ensure!(
            composer_rect.1 >= editor_rect.1 + line5_y - 2.0,
            "Files comment composer ({composer_rect:?}) must render inline below line 5 (y={})",
            editor_rect.1 + line5_y
        );
        // Verify Add & Cancel buttons are NOT clipped outside the editor viewport horizontally or vertically.
        let add_btn = ui
            .mounted
            .node("Add file annotation")
            .context("missing 'Add file annotation' button")?;
        let add_btn_rect = ui
            .mounted
            .abs_rect(add_btn)
            .context("missing 'Add file annotation' abs_rect")?;
        ensure!(
            add_btn_rect.0 + add_btn_rect.2 <= editor_rect.0 + editor_rect.2 + 2.0
                && add_btn_rect.3 > 10.0,
            "Add file annotation button ({add_btn_rect:?}) must stay inside editor viewport ({editor_rect:?})"
        );

        // Shift+Click on line 7's `+` button extends the comment range to L5-L7.
        let line7_y = ui.read(|u| {
            let api = files::active_editor(u).expect("mounted Files editor");
            let bounds = api.range_bounds(nsh_base::editor::EditorRange::new(
                EditorPosition::new(6, 0),
                EditorPosition::new(6, 0),
            ));
            bounds
                .first()
                .map(|b| b.bounds.origin.y.0 + b.bounds.size.height.0 * 0.5)
        })?;
        let line7_y = line7_y.context("missing bounds for line 7 in Files editor")?;
        ui.mouse_move_on_node(editor_wrapper_node, 180.0, line7_y)?;
        ensure!(
            ui.mounted.node("Add comment on line 7").is_some(),
            "whole-line hover on line 7 must reveal 'Add comment on line 7' gutter button"
        );
        ui.press_label_with_shift("Add comment on line 7")?;
        ensure!(
            ui.mounted.visible_text("src/lib.rs:L5-L7"),
            "Shift+Click on line 7 gutter '+' must extend inline composer range to 'src/lib.rs:L5-L7'"
        );
        ui.set_editor_text(
            "File annotation comment",
            &format!("Inline gutter comment L5-L7 ({tag_num})"),
        )?;
        ui.press_label("Add file annotation")?;
        ensure!(
            ui.mounted.visible_text("6 notes ▴")
                && ui
                    .mounted
                    .visible_text(&format!("Inline gutter comment L5-L7 ({tag_num})"))
                && ui.mounted.node("Edit inline file comment L5-L7").is_some()
                && ui
                    .mounted
                    .node("Delete inline file comment L5-L7")
                    .is_some(),
            "saved Files comment must render inline under L5-L7 with Edit/Delete actions"
        );
        // Inline edit & delete cleanup so PART 4 observes the baseline 5 notes.
        ui.press_label("Edit inline file comment L5-L7")?;
        ui.set_editor_text(
            "File annotation comment",
            &format!("Inline gutter comment edited ({tag_num})"),
        )?;
        ui.press_label("Save file annotation")?;
        ensure!(
            ui.mounted
                .visible_text(&format!("Inline gutter comment edited ({tag_num})")),
            "inline Edit must update the saved inline comment body in place"
        );
        // Click the inline Delete button directly for the L5-L7 comment!
        ui.press_label("Delete inline file comment L5-L7")?;
        ensure!(
            ui.mounted.visible_text("5 notes ▴"),
            "removing the temporary inline comment must restore '5 notes ▴'"
        );

        // Verify ONE unified shared pool contains all 3 Diff + 2 Files notes.
        let pool = ui.read(|u| {
            files::workbench_review_state(u)
                .pending_comments
                .get_untracked()
        })?;
        ensure!(
            pool.len() == 5
                && pool[0].source == AnnotationSource::Diff
                && pool[0].line == 2
                && pool[0].end_line.is_none()
                && pool[1].source == AnnotationSource::Diff
                && pool[1].normalized_range() == Some((4, 6))
                && pool[2].source == AnnotationSource::Diff
                && pool[2].line == 0
                && pool[3].source == AnnotationSource::File
                && pool[3].normalized_range() == Some((2, 4))
                && pool[4].source == AnnotationSource::File
                && pool[4].line == 8
                && pool[4].end_line.is_none(),
            "unified shared annotation pool mismatch: {pool:#?}"
        );
        world.hit("workbench_annotations.mounted_diff_and_files_shared_pool");

        // =====================================================================
        // PART 4 — Notes Drawer: List, Edit, Discard, Summary, & Cross-Tab Jump
        // =====================================================================
        ui.press_label("Toggle notes drawer")?;
        ensure!(
            ui.mounted.visible_text("Notes (5)")
                && ui.mounted.visible_text("Diff")
                && ui.mounted.visible_text("File")
                && ui.mounted.visible_text("src/lib.rs:L4-L6")
                && ui.mounted.visible_text("src/lib.rs (file)")
                && ui.mounted.visible_text("src/lib.rs:L2-L4"),
            "Notes Drawer missing expected count, tags, or locations"
        );

        // Inline Edit note 1.
        let edited_body = format!("Edited Diff single line note ({tag_num})");
        ui.press_label("Edit note 1")?;
        ui.set_editor_text("Edit note comment", &edited_body)?;
        ui.press_label("Save edited note")?;
        ensure!(
            ui.mounted.visible_text(&edited_body),
            "Notes Drawer must reflect edited note body after Save"
        );

        // Discard note 5 -> count drops from 5 to 4.
        ui.press_label("Discard note 5")?;
        ensure!(
            ui.mounted.visible_text("Notes (4)") && ui.mounted.visible_text("4 notes ▾"),
            "Discarding note 5 must drop count to 4 in drawer and bar"
        );

        // Optional summary input.
        let summary_text = format!("Overall review summary ({tag_num})");
        ui.set_editor_text("Annotation summary", &summary_text)?;

        // Click-to-jump: currently on `Files` tab -> Jump to note 1 (Diff) switches to `Diff` tab!
        ui.press_label("Jump to note 1")?;
        let tab_after_diff_jump = ui.read(files::sidebar::active_tab)?;
        ensure!(
            tab_after_diff_jump == WorkbenchTab::Diff,
            "Clicking Diff note in Notes Drawer must jump to WorkbenchTab::Diff, got {tab_after_diff_jump:?}"
        );

        // Jump to note 4 (File) switches back to `Files` tab!
        ui.press_label("Jump to note 4")?;
        ui.drain_rpcs(world)?;
        let tab_after_file_jump = ui.read(files::sidebar::active_tab)?;
        ensure!(
            tab_after_file_jump == WorkbenchTab::Files,
            "Clicking File note in Notes Drawer must jump to WorkbenchTab::Files, got {tab_after_file_jump:?}"
        );
        ui.press_label("Close notes drawer")?;
        world.hit("workbench_annotations.mounted_notes_drawer_edit_discard_jump");

        // =====================================================================
        // PART 5 — Worktree & Project Checkout Scope Isolation + Clear
        // =====================================================================
        let pid_a_wt = pid_a.clone();
        let wt_path_open = wt_path.clone();
        ui.act(move |u| {
            files::sidebar::open_worktree_tab(
                u,
                WorkbenchWorktreeTarget {
                    project_id: pid_a_wt,
                    worktree_path: wt_path_open,
                    branch: "feat/notes-wt".into(),
                },
                WorkbenchTab::Diff,
            );
        })?;
        ui.drain_rpcs(world)?;
        ui.assert_bar_hidden("Project A worktree checkout after switching from main checkout")?;

        // Add one isolated worktree note.
        ui.press_label("Add file comment on src/lib.rs")?;
        ui.set_editor_text("Inline review comment", "Worktree isolated note")?;
        ui.press_label("Add diff annotation")?;
        ensure!(
            ui.mounted.visible_text("1 note ▴"),
            "Worktree checkout must track its own 1 note"
        );

        // Switch to Project B (selecting unscoped MAIN_THREAD_ID so workbench is not locked to
        // Project A's conversation) -> zero leakage!
        let pid_b_open = pid_b.clone();
        ui.act(move |u| {
            u.chats.selected_thread.set(MAIN_THREAD_ID.into());
            files::sidebar::open_worktree_tab(
                u,
                WorkbenchWorktreeTarget {
                    project_id: pid_b_open,
                    worktree_path: String::new(),
                    branch: String::new(),
                },
                WorkbenchTab::Diff,
            );
        })?;
        ui.drain_rpcs(world)?;
        ui.assert_bar_hidden("Project B checkout must not leak Project A / worktree notes")?;

        // Switch back to Project A worktree -> 1 note restored, then Clear -> 0 notes.
        let pid_a_wt2 = pid_a.clone();
        let wt_path_open2 = wt_path.clone();
        let conv_1_restore = conv_1_tid.clone();
        ui.act(move |u| {
            u.chats.selected_thread.set(conv_1_restore);
            files::sidebar::open_worktree_tab(
                u,
                WorkbenchWorktreeTarget {
                    project_id: pid_a_wt2,
                    worktree_path: wt_path_open2,
                    branch: "feat/notes-wt".into(),
                },
                WorkbenchTab::Diff,
            );
        })?;
        ui.drain_rpcs(world)?;
        ensure!(
            ui.mounted.visible_text("1 note ▴"),
            "Returning to worktree checkout must restore its 1 isolated note"
        );
        ui.press_label("Toggle notes drawer")?;
        ui.press_label("Clear notes")?;
        ui.assert_bar_hidden("Worktree checkout after pressing Clear")?;

        // Switch back to Project A main checkout -> all 4 original notes + summary untouched!
        let pid_a_main = pid_a.clone();
        ui.act(move |u| {
            files::sidebar::open_worktree_tab(
                u,
                WorkbenchWorktreeTarget {
                    project_id: pid_a_main,
                    worktree_path: String::new(),
                    branch: String::new(),
                },
                WorkbenchTab::Diff,
            );
        })?;
        ui.drain_rpcs(world)?;
        ensure!(
            ui.mounted.visible_text("4 notes ▴"),
            "Returning to Project A main checkout must restore all 4 notes intact after worktree Clear"
        );
        world.hit("workbench_annotations.mounted_checkout_isolation");

        // =====================================================================
        // PART 6 — Copy for Agent (Exact Markdown, Does NOT Clear Notes)
        // =====================================================================
        let expected_md = ui.read(move |u| {
            let st = files::workbench_review_state(u);
            let ctx = format!("Workbench Alpha {seed}");
            let summary = st.submit_summary.get_untracked();
            let comments = st.pending_comments.get_untracked();
            format_agent_annotations(&ctx, &summary, &comments)
        })?;
        ui.press_label("Copy notes for Agent")?;
        let (copied_md, count_after_copy) = ui.read(|u| {
            (
                files::workbench_last_copied_annotations(u),
                files::workbench_review_state(u)
                    .pending_comments
                    .with_untracked(Vec::len),
            )
        })?;
        ensure!(
            copied_md == expected_md
                && copied_md.contains(&edited_body)
                && copied_md.contains(&summary_text),
            "Copy must produce exact format_agent_annotations Markdown.\nExpected:\n{expected_md}\nGot:\n{copied_md}"
        );
        ensure!(
            count_after_copy == 4 && ui.mounted.visible_text("4 notes ▴"),
            "Copy MUST NOT clear annotations (count_after_copy={count_after_copy})"
        );
        world.hit("workbench_annotations.mounted_copy_preserves_notes");

        // =====================================================================
        // PART 7 — Direct Send (Smart Default) & Picker Send -> Live AppServer
        // =====================================================================
        ui.clear_rpc_history();
        ui.press_label("Send notes to conversation")?;
        let send_rpcs = ui.drain_rpcs(world)?;
        ensure!(
            send_rpcs.iter().any(|m| m == "chat.send"),
            "Direct Send must dispatch chat.send RPC, saw: {send_rpcs:?}"
        );
        ui.assert_bar_hidden("After direct Send to smart-default conversation")?;

        // Verify live AppServer persisted exact Agent Markdown in `conv_1_tid`!
        let conv_1_msgs = world.client_call(
            "chat.messages.list",
            json!({ "thread_id": conv_1_tid, "limit": 20 }),
            None,
        )?;
        let conv_1_list = conv_1_msgs["messages"]
            .as_array()
            .context("conv_1 chat.messages missing messages array")?;
        let delivered_1 = conv_1_list.iter().any(|m| {
            m["sender_kind"] == "user"
                && m["parts"].as_array().is_some_and(|parts| {
                    parts
                        .iter()
                        .any(|p| p["text"].as_str() == Some(expected_md.trim()))
                })
        });
        ensure!(
            delivered_1,
            "live AppServer thread '{conv_1_tid}' did not persist exact formatted Agent Markdown!\nMessages: {conv_1_msgs}"
        );

        // Add a fresh Diff note and send via the `Send ▾` Conversation Picker to `Secondary Target Thread`.
        ui.press_label("Add file comment on src/lib.rs")?;
        let picker_note_body = format!("Picker-routed note ({tag_num})");
        ui.set_editor_text("Inline review comment", &picker_note_body)?;
        ui.press_label("Add diff annotation")?;
        ensure!(ui.mounted.visible_text("1 note ▴"));

        ui.press_label("Choose conversation to send notes")?;
        ensure!(
            ui.mounted.visible_text("Current")
                && ui.mounted.visible_text("Project Conversations")
                && ui.mounted.visible_text("Bots")
                && ui.mounted.visible_text("Copy for Agent")
                && ui.mounted.visible_text("Dispatch to Card / Terminal…"),
            "Conversation picker missing required sections or secondary actions"
        );
        ensure!(
            !ui.mounted.contains_text("Insert into draft"),
            "Conversation picker MUST NOT include an 'Insert into draft' option"
        );

        let expected_picker_md = ui.read(move |u| {
            let st = files::workbench_review_state(u);
            let ctx = format!("Workbench Alpha {seed}");
            let summary = st.submit_summary.get_untracked();
            let comments = st.pending_comments.get_untracked();
            format_agent_annotations(&ctx, &summary, &comments)
        })?;
        ui.press_label("Send notes to Secondary Target Thread")?;
        let picker_rpcs = ui.drain_rpcs(world)?;
        ensure!(
            picker_rpcs.iter().any(|m| m == "chat.send"),
            "Picker send must dispatch chat.send RPC, saw: {picker_rpcs:?}"
        );
        ui.assert_bar_hidden("After picker Send to Secondary Target Thread")?;

        let conv_2_msgs = world.client_call(
            "chat.messages.list",
            json!({ "thread_id": conv_2_tid, "limit": 20 }),
            None,
        )?;
        let conv_2_list = conv_2_msgs["messages"]
            .as_array()
            .context("conv_2 chat.messages missing messages array")?;
        let delivered_2 = conv_2_list.iter().any(|m| {
            m["sender_kind"] == "user"
                && m["parts"].as_array().is_some_and(|parts| {
                    parts
                        .iter()
                        .any(|p| p["text"].as_str() == Some(expected_picker_md.trim()))
                })
        });
        ensure!(
            delivered_2,
            "live AppServer thread '{conv_2_tid}' did not persist picker-routed Agent Markdown!\nMessages: {conv_2_msgs}"
        );
        world.hit("workbench_annotations.mounted_direct_send_and_picker_to_server");

        // =====================================================================
        // PART 8 — Edge Cases: Offline Host, Disabled Bot, & Streaming Queueing
        // =====================================================================
        // 8a. Offline host guard: switch workbench to remote-a project, mark remote-a offline,
        //     add a note, press Send -> blocked, ZERO chat.send dispatched, note PRESERVED!
        let pid_rem_open = pid_rem.clone();
        ui.act(move |u| {
            files::sidebar::open_worktree_tab(
                u,
                WorkbenchWorktreeTarget {
                    project_id: pid_rem_open,
                    worktree_path: String::new(),
                    branch: String::new(),
                },
                WorkbenchTab::Diff,
            );
            u.chats
                .selected_thread
                .set("host::remote-a::thread:bot:main".into());
            u.hosts.update(|hosts| {
                for h in hosts.iter_mut() {
                    if h.id == "remote-a" {
                        h.connection = HostConnectionState::Offline {
                            error: "simulated offline".into(),
                            cached_at: None,
                        };
                    }
                }
            });
        })?;
        ui.drain_rpcs(world)?;

        // Add a note on remote-a checkout directly via Files tab.
        let rem_dir_open = remote_repo_dir.clone();
        ui.press_tab("Files")?;
        ui.act(move |u| {
            files::open(
                u,
                files::Scope {
                    host: "remote-a".into(),
                    directory: rem_dir_open,
                    label: "Remote Repo".into(),
                },
                "src/rem.rs".into(),
                None,
            );
        })?;
        ui.drain_rpcs(world)?;
        ui.press_label("Add Comment")?;
        ui.set_editor_text("File annotation comment", "Must survive offline send guard")?;
        ui.press_label("Add file annotation")?;
        ensure!(ui.mounted.visible_text("1 note ▴"));

        ui.clear_rpc_history();
        ui.press_label("Send notes to conversation")?;
        let offline_rpcs = ui.drain_rpcs(world)?;
        ensure!(
            !offline_rpcs.iter().any(|m| m == "chat.send")
                && !ui.rpc_history().iter().any(|(m, _)| m == "chat.send"),
            "Offline host guard must NOT dispatch chat.send, saw: {offline_rpcs:?}"
        );
        let offline_count = ui.read(|u| {
            files::workbench_review_state(u)
                .pending_comments
                .with_untracked(Vec::len)
        })?;
        ensure!(
            offline_count == 1 && ui.mounted.visible_text("1 note ▴"),
            "Offline host guard MUST NOT falsely clear annotations (count={offline_count})"
        );

        // 8b. UI-driven disabled-bot guard:
        //     (i) Confirm disabled bot does NOT appear in the Conversation Picker when enabled
        //         targets exist;
        //     (ii) When the focused thread is the disabled bot and all bots/convs are unavailable,
        //          clicking UI `"Send notes to conversation"` blocks send, dispatches ZERO
        //          `chat.send` RPCs, and preserves annotations!
        let pid_a_back = pid_a.clone();
        let conv_1_back = conv_1_tid.clone();
        ui.act(move |u| {
            files::sidebar::open_worktree_tab(
                u,
                WorkbenchWorktreeTarget {
                    project_id: pid_a_back,
                    worktree_path: String::new(),
                    branch: String::new(),
                },
                WorkbenchTab::Diff,
            );
            u.chats.selected_thread.set(conv_1_back);
        })?;
        ui.drain_rpcs(world)?;
        ui.press_tab("Diff")?;
        ui.press_label("Add file comment on src/lib.rs")?;
        ui.set_editor_text("Inline review comment", "Must survive disabled bot guard")?;
        ui.press_label("Add diff annotation")?;
        ensure!(ui.mounted.visible_text("1 note ▴"));

        ui.press_label("Choose conversation to send notes")?;
        ensure!(
            !ui.mounted.visible_text("Disabled Guard Bot"),
            "Disabled bot must be filtered out of Conversation Picker"
        );
        ui.press_label("Close conversation picker")?;

        // Isolate snapshot temporarily so the focused disabled bot is the only host target, then
        // click the real UI `"Send notes to conversation"` button.
        let saved_snap_for_restore = ui.read(|u| u.snapshot.get_untracked())?;
        let disabled_tid_ui = disabled_bot_tid.clone();
        let pid_a_dis = pid_a.clone();
        ui.act(move |u| {
            u.chats.selected_thread.set(disabled_tid_ui);
            u.snapshot.update(|s| {
                for b in &mut s.bots {
                    b.enabled = false;
                }
                s.chat_threads.retain(|t| t.bot_id.is_some());
            });
            files::sidebar::open_worktree_tab(
                u,
                WorkbenchWorktreeTarget {
                    project_id: pid_a_dis,
                    worktree_path: String::new(),
                    branch: String::new(),
                },
                WorkbenchTab::Diff,
            );
        })?;
        ui.clear_rpc_history();
        ui.press_label("Send notes to conversation")?;
        let disabled_rpcs = ui.drain_rpcs(world)?;
        ensure!(
            !disabled_rpcs.iter().any(|m| m == "chat.send")
                && !ui.rpc_history().iter().any(|(m, _)| m == "chat.send"),
            "UI-driven disabled bot guard must NOT dispatch chat.send, saw: {disabled_rpcs:?}"
        );
        let after_disabled_count = ui.read(|u| {
            files::workbench_review_state(u)
                .pending_comments
                .with_untracked(Vec::len)
        })?;
        ensure!(
            after_disabled_count == 1 && ui.mounted.visible_text("1 note ▴"),
            "UI-driven disabled bot guard MUST NOT falsely clear annotations (count={after_disabled_count})"
        );
        world.hit("workbench_annotations.mounted_ui_disabled_bot_guard");

        // Restore full snapshot and focused conversation for subsequent checks.
        let conv_1_back2 = conv_1_tid.clone();
        ui.act(move |u| {
            u.snapshot.set(saved_snap_for_restore);
            u.chats.selected_thread.set(conv_1_back2);
        })?;
        ui.drain_rpcs(world)?;

        // 8c. Streaming thread queueing (selected thread): mark `conv_1_tid` as actively
        //     streaming, keep a WIP chat composer draft untouched, press Send -> queued into
        //     `queued_messages`, composer draft preserved, and annotations cleared cleanly!
        let streaming_tid = conv_1_tid.clone();
        let stream_now = world.now_ms();
        ui.act(move |u| {
            u.chats.draft.set("WIP composer draft".into());
            u.snapshot.update(|s| {
                if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == streaming_tid) {
                    t.active_acp_state = Some(AcpSessionState::Running);
                }
            });
            u.chats.threads.update(|map| {
                map.insert(
                    streaming_tid.clone(),
                    ThreadMessagesState {
                        messages: vec![ChatMessage {
                            id: "stream-bot-msg".into(),
                            thread_id: streaming_tid,
                            sequence: 99,
                            client_request_key: None,
                            sender_kind: ChatSenderKind::Bot,
                            sender_id: MAIN_BOT_ID.into(),
                            profile_id: None,
                            external_sender: None,
                            parts: vec![ChatContentPart::Text {
                                text: "Streaming reply in progress...".into(),
                            }],
                            status: ChatMessageStatus::Streaming,
                            created_at: stream_now,
                            updated_at: stream_now,
                        }],
                        loading: false,
                        initialized: true,
                        highwater_sequence: 99,
                        has_more_before: false,
                        loading_older: false,
                        history_expanded: false,
                        error: String::new(),
                    },
                );
            });
        })?;

        ui.clear_rpc_history();
        ui.press_label("Send notes to conversation")?;
        let streaming_rpcs = ui.drain_rpcs(world)?;
        ensure!(
            !streaming_rpcs.iter().any(|m| m == "chat.send"),
            "Streaming thread send must queue client-side without racing chat.send"
        );
        ui.assert_bar_hidden("After queueing annotations on streaming thread")?;

        let check_tid = conv_1_tid.clone();
        let (queued_texts, preserved_draft) = ui.read(move |u| {
            let texts: Vec<String> = u.chats.queued_messages.with_untracked(|q| {
                q.get(&check_tid)
                    .map(|items| items.iter().map(|i| i.text.clone()).collect())
                    .unwrap_or_default()
            });
            (texts, u.chats.draft.get_untracked())
        })?;
        ensure!(
            queued_texts.len() == 1 && queued_texts[0].contains("Must survive disabled bot guard"),
            "Streaming thread must queue formatted annotations cleanly: {queued_texts:?}"
        );
        ensure!(
            preserved_draft == "WIP composer draft",
            "Queueing annotations on streaming thread must not clobber active composer draft: {preserved_draft:?}"
        );
        world.hit("workbench_annotations.mounted_offline_disabled_and_streaming_guards");

        // Clear simulated streaming state on `conv_1_tid` before next checks.
        let clear_stream_tid = conv_1_tid.clone();
        ui.act(move |u| {
            u.chats.queued_messages.update(|q| {
                q.remove(&clear_stream_tid);
            });
            u.snapshot.update(|s| {
                if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == clear_stream_tid) {
                    t.active_acp_state = Some(AcpSessionState::Idle);
                }
            });
            u.chats.threads.update(|map| {
                map.remove(&clear_stream_tid);
            });
        })?;

        // =====================================================================
        // PART 9 — `chat.send` RPC Failure Rollback (Same-Scope & Cross-Scope)
        // =====================================================================
        let rollback_body = format!("Must rollback on chat.send RPC error ({tag_num})");
        let rollback_summary = format!("Rollback summary ({tag_num})");
        ui.press_label("Add file comment on src/lib.rs")?;
        ui.set_editor_text("Inline review comment", &rollback_body)?;
        ui.press_label("Add diff annotation")?;
        ui.press_label("Toggle notes drawer")?;
        ui.set_editor_text("Annotation summary", &rollback_summary)?;
        ui.press_label("Close notes drawer")?;

        // 9a. Same-scope rollback: arm next `chat.send` to fail -> press Send -> drain -> restored!
        ui.arm_fail_next_chat_send("simulated transport failure");
        ui.press_label("Send notes to conversation")?;
        // Optimistically cleared before RPC completes:
        let during_rpc_count = ui.read(|u| {
            files::workbench_review_state(u)
                .pending_comments
                .with_untracked(Vec::len)
        })?;
        ensure!(
            during_rpc_count == 0,
            "Direct Send must optimistically clear notes before RPC resolves"
        );
        let rollback_rpcs = ui.drain_rpcs(world)?;
        ensure!(
            rollback_rpcs.iter().any(|m| m == "chat.send"),
            "Expected chat.send RPC during failure rollback test"
        );
        let (restored_bodies, restored_summary) = ui.read(|u| {
            let st = files::workbench_review_state(u);
            let bodies: Vec<String> = st
                .pending_comments
                .with_untracked(|v| v.iter().map(|c| c.body.clone()).collect());
            (bodies, st.submit_summary.get_untracked())
        })?;
        ensure!(
            restored_bodies == vec![rollback_body.clone()]
                && restored_summary == rollback_summary
                && ui.mounted.visible_text("1 note ▴"),
            "Failed chat.send must restore annotations & summary to active scope: bodies={restored_bodies:?}, summary={restored_summary:?}"
        );

        // 9b. Cross-scope rollback: press Send -> switch to Project A worktree BEFORE RPC fails
        //     -> fail RPC -> worktree stays empty (no leak), switching back to main restores note!
        ui.arm_fail_next_chat_send("simulated mid-switch disconnect");
        ui.press_label("Send notes to conversation")?;
        let pid_a_rb = pid_a.clone();
        let wt_rb = wt_path.clone();
        ui.act(move |u| {
            files::sidebar::open_worktree_tab(
                u,
                WorkbenchWorktreeTarget {
                    project_id: pid_a_rb,
                    worktree_path: wt_rb,
                    branch: "feat/notes-wt".into(),
                },
                WorkbenchTab::Diff,
            );
        })?;
        let _ = ui.drain_rpcs(world)?;
        ui.assert_bar_hidden(
            "Worktree checkout must not receive main checkout's rolled-back note",
        )?;

        let pid_a_rb_back = pid_a.clone();
        ui.act(move |u| {
            files::sidebar::open_worktree_tab(
                u,
                WorkbenchWorktreeTarget {
                    project_id: pid_a_rb_back,
                    worktree_path: String::new(),
                    branch: String::new(),
                },
                WorkbenchTab::Diff,
            );
        })?;
        ui.drain_rpcs(world)?;
        ensure!(
            ui.mounted.visible_text("1 note ▴"),
            "Main checkout must retain rolled-back note after cross-scope RPC failure"
        );
        ui.press_label("Toggle notes drawer")?;
        ui.press_label("Clear notes")?;
        world.hit("workbench_annotations.mounted_send_error_rollback");

        // =====================================================================
        // PART 10 — Card `review.draft.set` Sync with File-Level Comment (`line == 0`)
        // =====================================================================
        let draft_card = world.client_call(
            "card.create",
            json!({
                "project_id": pid_a,
                "title": format!("Card Draft Zero-Line Test ({seed})"),
                "body": "Verify file-level comment line=0 clamps to 1 for review.draft.set",
            }),
            Some(&pid_a),
        )?;
        let draft_card_id = draft_card["id"]
            .as_str()
            .context("draft_card id")?
            .to_owned();
        let draft_card_id_act = draft_card_id.clone();
        let zero_line_body = format!("Card file-level comment ({tag_num})");
        let zero_line_body_act = zero_line_body.clone();
        ui.act(move |u| {
            u.card.set(draft_card_id_act);
            u.review_state.mode.set("card".into());
            u.review_state
                .pending_comments
                .set(vec![PendingInlineComment {
                    id: "card-zero-line-note".into(),
                    path: "src/lib.rs".into(),
                    section: String::new(),
                    line: 0,
                    end_line: None,
                    side: "RIGHT".into(),
                    source: AnnotationSource::Diff,
                    snippet: String::new(),
                    body: zero_line_body_act,
                    author: None,
                    edited_by_user: false,
                    ..Default::default()
                }]);
            canban_ui::review::sync_pending_draft_to_server(u);
        })?;
        let draft_sync_rpcs = ui.drain_rpcs(world)?;
        ensure!(
            draft_sync_rpcs.iter().any(|m| m == "review.draft.set"),
            "Card sync_pending_draft_to_server must dispatch review.draft.set, saw: {draft_sync_rpcs:?}"
        );
        world.heal_and_quiesce(5_000)?;
        let snap_after_draft = world.client_merged_snapshot()?;
        let saved_draft = snap_after_draft
            .review_drafts
            .iter()
            .find(|d| d.card_id == draft_card_id)
            .context(
                "AppServer rejected or dropped review.draft.set for file-level comment (line=0)",
            )?;
        ensure!(
            saved_draft
                .comments
                .iter()
                .any(|c| c.path == "src/lib.rs" && c.line == 0 && c.body == zero_line_body),
            "Persisted Card ReviewDraft must preserve file-level line=0: {saved_draft:?}"
        );
        ui.act(|u| {
            u.card.set(String::new());
            u.review_state.pending_comments.set(Vec::new());
            u.review_state.mode.set("git".into());
        })?;
        let _ = world.client_call(
            "review.draft.clear",
            json!({"card_id": draft_card_id}),
            Some(&pid_a),
        )?;
        world.heal_and_quiesce(5_000)?;
        world.hit("workbench_annotations.card_review_draft_zero_line_clamped");

        // =====================================================================
        // PART 11 — Real Streaming Auto-Drain on Non-Selected Thread (`chats::state::init`)
        // =====================================================================
        // Refresh UI snapshot from live `AppServer` so earlier Part 7 turns have settled naturally,
        // then mark `conv_2_tid` (NON-selected while left pane stays on `conv_1_tid`) as actively
        // streaming AND pre-armed in `cancelled_threads`. Pick `Secondary Target Thread`
        // (`conv_2_tid`) -> queues note, clears `cancelled_threads`, then completing `conv_2_tid`'s
        // stream triggers automatic drain via `chats::state::init(ui)` and persists to `AppServer`!
        let settled_snap = world.client_merged_snapshot()?;
        let conv_2_settle = conv_2_tid.clone();
        ui.act(move |u| {
            u.chats.pending_turns.update(|m| {
                m.remove(&conv_2_settle);
            });
            u.snapshot.set(settled_snap);
        })?;
        ui.drain_rpcs(world)?;

        let auto_drain_body = format!("Auto-drained streaming note ({tag_num})");
        ui.press_label("Add file comment on src/lib.rs")?;
        ui.set_editor_text("Inline review comment", &auto_drain_body)?;
        ui.press_label("Add diff annotation")?;

        let conv_2_stream = conv_2_tid.clone();
        let stream_t2 = world.now_ms();
        ui.act(move |u| {
            u.chats.draft.set("Focused conv_1 WIP draft".into());
            u.chats.cancelled_threads.update(|s| {
                s.insert(conv_2_stream.clone());
            });
            u.snapshot.update(|s| {
                if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == conv_2_stream) {
                    t.active_acp_state = Some(AcpSessionState::Running);
                }
            });
            u.chats.threads.update(|map| {
                map.insert(
                    conv_2_stream.clone(),
                    ThreadMessagesState {
                        messages: vec![ChatMessage {
                            id: "conv2-stream-msg".into(),
                            thread_id: conv_2_stream,
                            sequence: 50,
                            client_request_key: None,
                            sender_kind: ChatSenderKind::Bot,
                            sender_id: MAIN_BOT_ID.into(),
                            profile_id: None,
                            external_sender: None,
                            parts: vec![ChatContentPart::Text {
                                text: "Working on conv2...".into(),
                            }],
                            status: ChatMessageStatus::Streaming,
                            created_at: stream_t2,
                            updated_at: stream_t2,
                        }],
                        loading: false,
                        initialized: true,
                        highwater_sequence: 50,
                        has_more_before: false,
                        loading_older: false,
                        history_expanded: false,
                        error: String::new(),
                    },
                );
            });
        })?;

        ui.clear_rpc_history();
        ui.press_label("Choose conversation to send notes")?;
        ui.press_label("Send notes to Secondary Target Thread")?;
        let pre_drain_rpcs = ui.drain_rpcs(world)?;
        ensure!(
            !pre_drain_rpcs.iter().any(|m| m == "chat.send"),
            "Non-selected streaming thread must queue rather than sending immediately"
        );
        let conv_2_chk = conv_2_tid.clone();
        let (cancelled_cleared, queued_len, draft_intact) = ui.read(move |u| {
            (
                !u.chats
                    .cancelled_threads
                    .with_untracked(|s| s.contains(&conv_2_chk)),
                u.chats
                    .queued_messages
                    .with_untracked(|q| q.get(&conv_2_chk).map_or(0, Vec::len)),
                u.chats.draft.get_untracked(),
            )
        })?;
        ensure!(
            cancelled_cleared && queued_len == 1 && draft_intact == "Focused conv_1 WIP draft",
            "Queueing onto non-selected streaming thread must clear cancelled_threads, queue 1 item, and keep conv_1 draft (cancelled_cleared={cancelled_cleared}, queued_len={queued_len}, draft={draft_intact:?})"
        );

        // Complete the active stream on `conv_2_tid` -> `chats::state::init(ui)` auto-drains!
        let conv_2_done = conv_2_tid.clone();
        ui.act(move |u| {
            u.chats.threads.update(|map| {
                if let Some(st) = map.get_mut(&conv_2_done) {
                    for m in &mut st.messages {
                        m.status = ChatMessageStatus::Completed;
                    }
                }
            });
            u.snapshot.update(|s| {
                if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == conv_2_done) {
                    t.active_acp_state = Some(AcpSessionState::Idle);
                }
            });
        })?;
        let auto_drain_rpcs = ui.drain_rpcs(world)?;
        ensure!(
            auto_drain_rpcs.iter().any(|m| m == "chat.send"),
            "Completing stream on non-selected thread must auto-drain queued annotation via chat.send, saw: {auto_drain_rpcs:?}"
        );
        let conv_2_after_drain = world.client_call(
            "chat.messages.list",
            json!({ "thread_id": conv_2_tid, "limit": 20 }),
            None,
        )?;
        let auto_drained_persisted = conv_2_after_drain["messages"]
            .as_array()
            .is_some_and(|arr| {
                arr.iter().any(|m| {
                    m["sender_kind"] == "user"
                        && m["parts"].as_array().is_some_and(|parts| {
                            parts.iter().any(|p| {
                                p["text"]
                                    .as_str()
                                    .is_some_and(|t| t.contains(&auto_drain_body))
                            })
                        })
                })
            });
        ensure!(
            auto_drained_persisted,
            "Auto-drained queued annotation was not persisted in live AppServer thread '{conv_2_tid}': {conv_2_after_drain}"
        );
        let conv_2_q_after = ui.read({
            let tid = conv_2_tid.clone();
            move |u| {
                u.chats
                    .queued_messages
                    .with_untracked(|q| q.get(&tid).map_or(0, Vec::len))
            }
        })?;
        ensure!(
            conv_2_q_after == 0,
            "queued_messages for '{conv_2_tid}' must be empty after auto-drain, got {conv_2_q_after}"
        );
        world.hit("workbench_annotations.mounted_streaming_auto_drain_non_selected");

        // =====================================================================
        // PART 12 — `Dispatch to Card / Terminal…` from Files-Only Workbench on Card Worktree
        // =====================================================================
        // Bind `draft_card_id` to `wt_path` in the snapshot so a fresh Files-only Workbench (Diff
        // NEVER mounted!) resolves the Card worktree, shows `Card Timeline` inside the Submit
        // drawer, dispatches `review.send_agent`, and clears the worktree's annotations!
        let mut files_only_ui = WorkbenchSession::new_with_options(
            world,
            seed.wrapping_add(101),
            world.now_ms(),
            pid_a.clone(),
            conv_1_tid.clone(),
            "files",
            WB_WIDTH,
        )?;
        let card_wt_id = draft_card_id.clone();
        let card_wt_path = wt_path.clone();
        let pid_a_card_wt = pid_a.clone();
        let card_wt_id_after = draft_card_id.clone();
        let card_wt_path_after = wt_path.clone();
        files_only_ui.act(move |u| {
            u.snapshot.update(|s| {
                if let Some(c) = s.cards.iter_mut().find(|c| c.id == card_wt_id) {
                    c.worktree = Some(card_wt_path.clone());
                    c.branch = Some("feat/notes-wt".into());
                }
            });
            files::sidebar::open_worktree_tab(
                u,
                WorkbenchWorktreeTarget {
                    project_id: pid_a_card_wt,
                    worktree_path: card_wt_path.clone(),
                    branch: "feat/notes-wt".into(),
                },
                WorkbenchTab::Files,
            );
            files::open(
                u,
                files::Scope {
                    host: "local".into(),
                    directory: card_wt_path,
                    label: "feat/notes-wt".into(),
                },
                "src/lib.rs".into(),
                None,
            );
        })?;
        files_only_ui.drain_rpcs(world)?;
        files_only_ui.act(move |u| {
            u.snapshot.update(|s| {
                if let Some(c) = s.cards.iter_mut().find(|c| c.id == card_wt_id_after) {
                    c.worktree = Some(card_wt_path_after.clone());
                    c.branch = Some("feat/notes-wt".into());
                }
            });
        })?;

        let dispatch_note_body = format!("Files-only worktree dispatch note ({tag_num})");
        files_only_ui.press_label("Add Comment")?;
        files_only_ui.set_editor_text("File annotation comment", &dispatch_note_body)?;
        files_only_ui.press_label("Add file annotation")?;
        ensure!(files_only_ui.mounted.visible_text("1 note ▴"));

        files_only_ui.press_label("Choose conversation to send notes")?;
        files_only_ui.press_label("Dispatch to Card or Terminal")?;
        ensure!(
            files_only_ui.mounted.visible_text("Card Timeline")
                && files_only_ui.mounted.visible_text("Card @Agent"),
            "Compact Submit drawer on Card worktree must expose Card Timeline & Card @Agent options"
        );
        files_only_ui.press_button("Card Timeline")?;
        files_only_ui.clear_rpc_history();
        files_only_ui.press_button("Post to Card Timeline")?;
        let dispatch_rpcs = files_only_ui.drain_rpcs(world)?;
        ensure!(
            dispatch_rpcs.iter().any(|m| m == "review.send_agent"),
            "Dispatch to Card Timeline must send review.send_agent RPC, saw: {dispatch_rpcs:?}"
        );
        files_only_ui.assert_bar_hidden("After Files-only Dispatch to Card Timeline")?;

        let card_tl = world.client_call(
            "timeline.list",
            json!({ "host_id": "local", "card_id": draft_card_id, "limit": 50, "view": "full" }),
            Some(&pid_a),
        )?;
        ensure!(
            card_tl.to_string().contains(&dispatch_note_body),
            "Card timeline on live AppServer missing dispatched Files-only annotation: {card_tl}"
        );
        world.hit("workbench_annotations.mounted_dispatch_to_card_terminal");

        // =====================================================================
        // PART 13 — `280px` Narrow Workbench Layout & Markdown Preview Mode Guard
        // =====================================================================
        local_exec.write_worktree_file(
            &repo_a_dir,
            "docs/very_long_architecture_notes_file.md",
            "# Heading\n\nParagraph one for narrow layout check.\n",
        )?;
        let mut narrow_ui = WorkbenchSession::new_with_options(
            world,
            seed.wrapping_add(202),
            world.now_ms(),
            pid_a.clone(),
            conv_1_tid.clone(),
            "files",
            WB_NARROW_WIDTH,
        )?;
        let repo_a_narrow = repo_a_dir.clone();
        narrow_ui.act(move |u| {
            files::open(
                u,
                files::Scope {
                    host: "local".into(),
                    directory: repo_a_narrow,
                    label: "Workbench Alpha".into(),
                },
                "docs/very_long_architecture_notes_file.md".into(),
                None,
            );
        })?;
        narrow_ui.drain_rpcs(world)?;
        // Dirty the `.md` file so dirty dot + preview toggle + `+ Comment` all share 280px width!
        narrow_ui.act(|u| {
            let api = files::active_editor(u).expect("mounted narrow md editor");
            api.insert("Updated ".into());
        })?;
        let add_btn_rect = narrow_ui.assert_bounded_node("Add Comment")?;
        ensure!(
            add_btn_rect.0 >= 40.0,
            "280px narrow breadcrumb '+ Comment' must leave room for breadcrumb path, got rect={add_btn_rect:?}"
        );

        // Toggle Markdown Preview mode -> `+ Comment` MUST be disabled and `mod+shift+m` ignored!
        narrow_ui.press_label("Toggle Markdown Preview")?;
        let add_btn_id = narrow_ui
            .mounted
            .node("Add Comment")
            .context("missing Add Comment button in Markdown Preview mode")?;
        ensure!(
            narrow_ui.mounted.is_disabled(add_btn_id),
            "Add Comment button must be disabled in Markdown Preview mode"
        );
        let _ = narrow_ui.dispatch_key("mod+shift+m");
        ensure!(
            narrow_ui.mounted.node("File annotation comment").is_none(),
            "mod+shift+m must not open File annotation composer during Markdown Preview mode"
        );

        // Return to Edit Markdown mode -> add a note -> all Bottom Bar controls stay inside 280px!
        narrow_ui.press_label("Toggle Markdown Preview")?;
        narrow_ui.press_label("Add Comment")?;
        narrow_ui.set_editor_text("File annotation comment", "Narrow 280px note")?;
        narrow_ui.press_label("Add file annotation")?;
        let _ = narrow_ui.assert_bounded_node("Toggle notes drawer")?;
        let _ = narrow_ui.assert_bounded_node("Copy notes for Agent")?;
        let _ = narrow_ui.assert_bounded_node("Send notes to conversation")?;
        let _ = narrow_ui.assert_bounded_node("Choose conversation to send notes")?;
        world.hit("workbench_annotations.mounted_narrow_280px_layout");

        // =====================================================================
        // PART 14 — Remote-Host First-Message-to-Remote-Bot Routing & Guard
        //           (when `snapshot.host_summaries` lacks `"remote-a"`)
        // =====================================================================
        let rem_disabled_bot_res = world.client_call(
            "bot.create",
            json!({
                "host_id": "remote-a",
                "name": "Remote Disabled Bot",
                "slug": "remote-disabled-bot",
                "scope": "specialist",
            }),
            None,
        )?;
        let rem_disabled_bot_id = rem_disabled_bot_res["bot"]["id"]
            .as_str()
            .or_else(|| rem_disabled_bot_res["id"].as_str())
            .context("remote disabled bot id")?
            .to_owned();
        let _ = world.client_call(
            "bot.update",
            json!({
                "host_id": "remote-a",
                "bot_id": rem_disabled_bot_id,
                "enabled": false,
            }),
            None,
        )?;
        world.heal_and_quiesce(5_000)?;

        let fresh_snap = world.client_merged_snapshot()?;
        let fresh_hosts = world.client().host_summaries();
        let mut stripped_snap = fresh_snap.clone();
        // Strip `host_summaries` and remove `remote-a`'s threads so this simulates a true first
        // message to a remote Bot before `snapshot.host_summaries` or `chat_threads` has it!
        stripped_snap.client.host_summaries.clear();
        stripped_snap
            .chat_threads
            .retain(|t| !t.id.starts_with("host::remote-a::"));
        let raw_rem_disabled = canban_types::split_qualified_host_id(&rem_disabled_bot_id)
            .map_or(rem_disabled_bot_id.as_str(), |(_, raw)| raw);
        let rem_disabled_tid = format!("host::remote-a::thread:bot:{raw_rem_disabled}");
        let rem_main_tid = "host::remote-a::thread:bot:main";

        ensure!(
            thread_send_guard_error(&stripped_snap, &fresh_hosts, &rem_disabled_tid)
                .is_some_and(|e| e.contains("disabled")),
            "Disabled remote bot guard must still trigger when snapshot.host_summaries lacks remote-a"
        );
        ensure!(
            thread_send_guard_error(&stripped_snap, &fresh_hosts, rem_main_tid).is_none(),
            "Online remote Main Bot must be sendable even when snapshot.host_summaries lacks remote-a"
        );

        let pid_rem_first = pid_rem.clone();
        let rem_first_dir = remote_repo_dir.clone();
        ui.act(move |u| {
            u.hosts.set(fresh_hosts);
            u.snapshot.set(stripped_snap);
            u.chats.selected_thread.set(rem_main_tid.into());
            files::sidebar::open_worktree_tab(
                u,
                WorkbenchWorktreeTarget {
                    project_id: pid_rem_first,
                    worktree_path: String::new(),
                    branch: String::new(),
                },
                WorkbenchTab::Files,
            );
            files::open(
                u,
                files::Scope {
                    host: "remote-a".into(),
                    directory: rem_first_dir,
                    label: "Remote Repo".into(),
                },
                "src/rem.rs".into(),
                None,
            );
        })?;
        ui.drain_rpcs(world)?;

        // Remote checkout still holds `"Must survive offline send guard"` from Part 8a!
        ensure!(
            ui.mounted.visible_text("1 note ▴"),
            "Remote checkout note from offline guard must still be waiting to send once online"
        );
        ui.clear_rpc_history();
        ui.press_label("Send notes to conversation")?;
        let rem_send_rpcs = ui.drain_rpcs(world)?;
        ensure!(
            rem_send_rpcs.iter().any(|m| m == "chat.send"),
            "First message to remote Main Bot must dispatch chat.send, saw: {rem_send_rpcs:?}"
        );
        let rem_chat_send_params = ui
            .rpc_history()
            .into_iter()
            .find_map(|(m, p)| (m == "chat.send").then_some(p))
            .context("missing recorded chat.send params for remote-a")?;
        ensure!(
            rem_chat_send_params["host_id"] == "remote-a",
            "Remote Bot first-message chat.send MUST set host_id='remote-a', got: {rem_chat_send_params}"
        );
        ui.assert_bar_hidden("After sending first message to online remote Main Bot")?;

        let rem_main_msgs = world.client_call(
            "chat.messages.list",
            json!({ "host_id": "remote-a", "thread_id": rem_main_tid, "limit": 20 }),
            None,
        )?;
        ensure!(
            rem_main_msgs
                .to_string()
                .contains("Must survive offline send guard"),
            "remote-a AppServer did not persist first-message annotations to Main Bot: {rem_main_msgs}"
        );
        world.hit("workbench_annotations.remote_bot_first_message_routing_and_guard");

        // =====================================================================
        // PART 15 — Discarding Last Note with Non-Empty `submit_summary` (No Orphan)
        // =====================================================================
        let orphan_summary = format!("Keep summary accessible ({tag_num})");
        ui.press_label("Add Comment")?;
        ui.set_editor_text("File annotation comment", "Temporary last note")?;
        ui.press_label("Add file annotation")?;
        ui.press_label("Toggle notes drawer")?;
        ui.set_editor_text("Annotation summary", &orphan_summary)?;
        ui.press_label("Discard note 1")?;

        // Drawer MUST stay open (`Notes (0)`, `No notes`) and bar stays visible as `Summary ▾`!
        ensure!(
            ui.mounted.visible_text("Notes (0)")
                && ui.mounted.visible_text("No notes")
                && ui.mounted.visible_text("Summary ▾"),
            "Discarding last note with non-empty summary must keep drawer & bar visible ('Summary ▾')"
        );
        ui.press_label("Close notes drawer")?;
        ensure!(
            ui.mounted.visible_text("Summary ▴"),
            "Closing drawer with non-empty summary must keep bottom bar visible as 'Summary ▴'"
        );
        ui.press_label("Copy notes for Agent")?;
        let summary_copied = ui.read(files::workbench_last_copied_annotations)?;
        ensure!(
            summary_copied.contains(&orphan_summary),
            "Copy with summary-only bar must copy summary Markdown, got: {summary_copied:?}"
        );
        ui.press_label("Toggle notes drawer")?;
        ui.press_label("Clear notes")?;
        ui.assert_bar_hidden("After clearing summary-only bar")?;
        world.hit("workbench_annotations.mounted_last_note_discard_preserves_summary");

        // =====================================================================
        // PART 16 — Compact Workbench Commits + Diff (#211):
        //           Top drawer when narrow (<780px), left 220px column when wide (>=780px),
        //           commit selection + Active commit banner + Return to Working.
        // =====================================================================
        ui.act(|u| files::sidebar::open_tab(u, WorkbenchTab::Diff))?;
        let _ = ui.drain_rpcs(world)?;
        ui.press_label("Toggle commits")?;
        let _ = ui.drain_rpcs(world)?;
        let loaded_commits_count = ui.read(|u| {
            files::workbench_review_state(u)
                .log_commits
                .with_untracked(Vec::len)
        })?;
        ensure!(
            loaded_commits_count > 0,
            "opening Commits in compact Diff must have commits populated (from git.refs or lazy git.log)"
        );
        let narrow_panel_id = ui
            .mounted
            .node("Compact commits panel")
            .context("missing 'Compact commits panel' in narrow compact Diff")?;
        let narrow_panel_rect = ui
            .mounted
            .abs_rect(narrow_panel_id)
            .context("missing narrow Compact commits panel rect")?;
        let narrow_diff_id = ui
            .mounted
            .node("Git diff code")
            .context("missing 'Git diff code' below narrow commits panel")?;
        let narrow_diff_rect = ui
            .mounted
            .abs_rect(narrow_diff_id)
            .context("missing narrow Git diff code rect")?;
        ensure!(
            (narrow_panel_rect.3 - 240.0).abs() <= 1.5
                && narrow_panel_rect.1 + narrow_panel_rect.3 <= narrow_diff_rect.1 + 1.0,
            "narrow (<780px) Compact commits panel must render as 240px top drawer above Diff: panel={narrow_panel_rect:?}, diff={narrow_diff_rect:?}"
        );
        let narrow_commits_list_id = ui
            .mounted
            .node("Git commits list")
            .context("missing 'Git commits list' inside narrow Compact commits panel")?;
        let narrow_commits_list_rect = ui
            .mounted
            .abs_rect(narrow_commits_list_id)
            .context("missing narrow Git commits list rect")?;
        ensure!(
            narrow_commits_list_rect.3 >= 80.0,
            "narrow 'Git commits list' scroll viewport must not collapse to 0px: rect={narrow_commits_list_rect:?}"
        );

        // Actually click a commit row from the loaded log -> Active commit banner appears -> Return to Working clears it.
        let first_commit = ui.read(|u| {
            files::workbench_review_state(u)
                .log_commits
                .with_untracked(|list| {
                    list.first().and_then(|c| {
                        let sha = c["sha"].as_str()?.to_owned();
                        let short = c["short_sha"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| sha.chars().take(7).collect());
                        Some((sha, short))
                    })
                })
        })?;
        let (_first_commit_sha, first_commit_short) =
            first_commit.context("expected at least one commit from git.log")?;
        ui.press_label(&format!("Inspect commit {first_commit_short}"))?;
        let _ = ui.drain_rpcs(world)?;
        ensure!(
            ui.mounted.node("Active commit banner").is_some()
                && ui.mounted.visible_text(&first_commit_short),
            "clicking commit row in compact Diff must show 'Active commit banner' with commit SHA {first_commit_short}"
        );
        ui.press_label("Return to working tree diff")?;
        let _ = ui.drain_rpcs(world)?;
        ensure!(
            ui.mounted.node("Active commit banner").is_none(),
            "clicking 'Return to working tree diff' must hide 'Active commit banner'"
        );

        // Widen workbench to >=780px -> Compact commits panel switches to 220px left column beside Diff!
        ui.core.set_viewport(size(px(920.), px(780.)));
        ui.pump()?;
        let wide_panel_id = ui
            .mounted
            .node("Compact commits panel")
            .context("missing 'Compact commits panel' in wide compact Diff")?;
        let wide_panel_rect = ui
            .mounted
            .abs_rect(wide_panel_id)
            .context("missing wide Compact commits panel rect")?;
        let wide_diff_id = ui
            .mounted
            .node("Git diff code")
            .context("missing 'Git diff code' beside wide commits panel")?;
        let wide_diff_rect = ui
            .mounted
            .abs_rect(wide_diff_id)
            .context("missing wide Git diff code rect")?;
        ensure!(
            (wide_panel_rect.2 - 220.0).abs() <= 1.5
                && wide_panel_rect.0 + wide_panel_rect.2 <= wide_diff_rect.0 + 1.5,
            "wide (>=780px) Compact commits panel must render as 220px left column beside Diff: panel={wide_panel_rect:?}, diff={wide_diff_rect:?}"
        );

        // =====================================================================
        // PART 17 — Card Worktree Workbench Parity: Notes Drawer `[✓]` Toggle,
        //           Severity/Author, Edit/Delete Server Sync (`review.draft.set`),
        //           and Compact Top Bar `Ask Reviewer`
        // =====================================================================
        let mut card_wb_ui = WorkbenchSession::new_with_options(
            world,
            seed.wrapping_add(303),
            world.now_ms(),
            pid_a.clone(),
            conv_1_tid.clone(),
            "diff",
            WB_WIDTH,
        )?;
        card_wb_ui.act({
            let pid_card = pid_a.clone();
            let wt_dir = wt_path.clone();
            let cid_card = draft_card_id.clone();
            move |u| {
                u.snapshot.update(|s| {
                    if let Some(c) = s.cards.iter_mut().find(|c| c.id == cid_card) {
                        c.worktree = Some(wt_dir.clone());
                        c.branch = Some("feat/notes-wt".into());
                    }
                });
                files::sidebar::open_worktree_tab(
                    u,
                    WorkbenchWorktreeTarget {
                        project_id: pid_card,
                        worktree_path: wt_dir,
                        branch: "feat/notes-wt".into(),
                    },
                    WorkbenchTab::Diff,
                );
            }
        })?;
        let _ = card_wb_ui.drain_rpcs(world)?;
        card_wb_ui.act({
            let wt_dir = wt_path.clone();
            let cid_card = draft_card_id.clone();
            move |u| {
                u.snapshot.update(|s| {
                    if let Some(c) = s.cards.iter_mut().find(|c| c.id == cid_card) {
                        c.worktree = Some(wt_dir.clone());
                        c.branch = Some("feat/notes-wt".into());
                    }
                });
            }
        })?;
        card_wb_ui.act(move |u| {
            let st = files::workbench_review_state(u);
            st.pending_comments.set(vec![
                PendingInlineComment {
                    id: "rev-blocker-1".into(),
                    path: "src/lib.rs".into(),
                    line: 10,
                    end_line: None,
                    side: "RIGHT".into(),
                    source: AnnotationSource::Diff,
                    section: String::new(),
                    snippet: "unsafe_call();".into(),
                    body: "Guard against null deref".into(),
                    author: Some("Security Reviewer".into()),
                    origin: canban_types::ReviewCommentOrigin::Reviewer,
                    severity: Some(canban_types::ReviewSeverity::Blocker),
                    status: canban_types::ReviewCommentStatus::Active,
                    edited_by_user: false,
                    reviewer_id: Some("bot:security-reviewer".into()),
                    ..Default::default()
                },
                PendingInlineComment {
                    id: "human-note-2".into(),
                    path: "src/lib.rs".into(),
                    line: 22,
                    end_line: None,
                    side: "RIGHT".into(),
                    source: AnnotationSource::File,
                    section: String::new(),
                    snippet: "let x = 1;".into(),
                    body: "Initial human note".into(),
                    author: None,
                    origin: canban_types::ReviewCommentOrigin::Human,
                    severity: None,
                    status: canban_types::ReviewCommentStatus::Active,
                    edited_by_user: false,
                    reviewer_id: None,
                    ..Default::default()
                },
            ]);
        })?;
        let _ = card_wb_ui.drain_rpcs(world)?;
        card_wb_ui.act({
            let wt_dir = wt_path.clone();
            let cid_card = draft_card_id.clone();
            move |u| {
                u.snapshot.update(|s| {
                    if let Some(c) = s.cards.iter_mut().find(|c| c.id == cid_card) {
                        c.worktree = Some(wt_dir.clone());
                        c.branch = Some("feat/notes-wt".into());
                    }
                });
            }
        })?;

        let active_scope_now = card_wb_ui.read(|u| {
            files::workbench_review_state(u)
                .active_draft_scope
                .get_untracked()
        })?;
        ensure!(
            matches!(active_scope_now, Some(ReviewDraftScope::Card { ref card_id, .. }) if card_id == &draft_card_id),
            "Card worktree must resolve ReviewDraftScope::Card({draft_card_id}), got: {active_scope_now:?}"
        );

        // Right Workbench Diff on Card worktree exposes Ask Reviewer split button.
        ensure!(
            card_wb_ui.mounted.visible_text("Reviewer"),
            "Right Workbench Diff on Card worktree must render compact Ask Reviewer button"
        );

        // Open Notes Drawer -> verify count parity, Blocker badge, and author label.
        card_wb_ui.press_label("Toggle notes drawer")?;
        ensure!(
            card_wb_ui.mounted.visible_text("Notes (2)")
                && card_wb_ui.mounted.visible_text("Blocker")
                && card_wb_ui.mounted.visible_text("Security Reviewer"),
            "Notes Drawer must show 'Notes (2)', 'Blocker', and 'Security Reviewer'"
        );

        // Toggle `[✓]` on note 1 -> header becomes `Notes (1/2)`, bottom bar becomes `1 note ▾`,
        // and `review.draft.set` syncs Dismissed status to server.
        card_wb_ui.clear_rpc_history();
        card_wb_ui.press_label("Exclude note 1 from Send")?;
        let toggle_rpcs = card_wb_ui.drain_rpcs(world)?;
        ensure!(
            toggle_rpcs.iter().any(|m| m == "review.draft.set"),
            "Toggling [✓] in Notes Drawer must sync review.draft.set, saw: {toggle_rpcs:?}"
        );
        ensure!(
            card_wb_ui.mounted.visible_text("Notes (1/2)")
                && card_wb_ui.mounted.visible_text("1 note ▾"),
            "Dismissing 1 of 2 notes must align Notes Drawer ('Notes (1/2)') with bottom bar ('1 note ▾')"
        );

        // Edit note 2 in Notes Drawer -> Save must sync `review.draft.set` with updated body.
        card_wb_ui.clear_rpc_history();
        card_wb_ui.press_label("Edit note 2")?;
        card_wb_ui.set_editor_text("Edit note comment", "Edited human note synced")?;
        card_wb_ui.press_label("Save edited note")?;
        let edit_rpcs = card_wb_ui.drain_rpcs(world)?;
        ensure!(
            edit_rpcs.iter().any(|m| m == "review.draft.set"),
            "Saving edited note in Notes Drawer must sync review.draft.set, saw: {edit_rpcs:?}"
        );
        let draft_after_edit = world
            .server("local")
            .context("missing local server")?
            .snapshot()?
            .review_drafts
            .into_iter()
            .find(|d| d.card_id == draft_card_id)
            .context("missing review draft after Notes Drawer edit")?;
        ensure!(
            draft_after_edit
                .comments
                .iter()
                .any(|c| c.id == "human-note-2" && c.body.contains("Edited human note synced")),
            "Server review-draft must reflect edited note body: {:?}",
            draft_after_edit.comments
        );

        // Discard note 2 in Notes Drawer -> must sync `review.draft.set` with only 1 note remaining.
        card_wb_ui.clear_rpc_history();
        card_wb_ui.press_label("Discard note 2")?;
        let del_rpcs = card_wb_ui.drain_rpcs(world)?;
        ensure!(
            del_rpcs.iter().any(|m| m == "review.draft.set"),
            "Discarding note in Notes Drawer must sync review.draft.set, saw: {del_rpcs:?}"
        );
        let draft_after_del = world
            .server("local")
            .context("missing local server")?
            .snapshot()?
            .review_drafts
            .into_iter()
            .find(|d| d.card_id == draft_card_id)
            .context("missing review draft after Notes Drawer delete")?;
        ensure!(
            draft_after_del.comments.len() == 1
                && draft_after_del.comments[0].id == "rev-blocker-1"
                && draft_after_del.comments[0].status
                    == canban_types::ReviewCommentStatus::Dismissed,
            "Server review-draft must reflect deleted note & dismissed status: {:?}",
            draft_after_del.comments
        );

        // Final quiesce, oracle verification, and zero-OS-spawn check.
        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        for (host, handle) in &world.servers {
            ensure!(
                handle.exec.blocked_commands().is_empty(),
                "[{host}] unexpected host OS commands blocked during workbench_annotations: {:?}",
                handle.exec.blocked_commands()
            );
        }

        Ok(finalize_digest(world))
    })
}
