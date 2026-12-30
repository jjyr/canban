//! Named DST scenario: `chat_worktree_attribution`.
//!
//! End-to-end deterministic verification of:
//! 1. **#2 Post-Turn Worktree Attribution Convergence**:
//!    - MCP `canban_worktree_create` records thread-scoped `ManagedWorktree.created_by_thread_id`
//!      and binds `ChatThread.selected_worktree_path`.
//!    - Overlapping two-session turns on the same project (`Session A` on `wt-A`, `Session B` on
//!      `wt-B`) produce ZERO cross-attribution and NEVER attribute another Card's `card.worktree`.
//!    - Concurrent unowned worktree creation (`git worktree add`) during overlapping turns (including
//!      when Session B finishes before Session A) is guarded via `saw_concurrent_project_turn` +
//!      `project_turn_epoch` (zero false attach), while a solo non-concurrent turn DOES attach.
//!    - Removing a worktree (`worktree.remove`) clears `ChatThread.selected_worktree_path` and
//!      defensively falls back to `project.directory`; Task thread selecting Project Main sticks in
//!      UI while keeping Task post-turn attribution scoped to `card.worktree`.
//! 2. **#3 Single Source of Truth Context Branch Pill & Per-Thread Switcher**:
//!    - Real `canban_ui::chats::chrome_bar` + `files::sidebar::workbench_panel` mounted in headless
//!      `SimMountedTree`: verifies exactly ONE Context Branch Pill (no duplicate `⎇` chip), atomic
//!      per-thread following across Session A ↔ Session B with zero bleed, and persisted switching.

use anyhow::{Context, Result, ensure};
use canban_bots::{ChatContentPart, ChatMessage, ChatMessageStatus};
use canban_exec::CommandRunner;
use canban_mcp::{
    JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpSourceTrust, McpTokenClaims,
};
use canban_types::{MAIN_BOT_ID, ResourceRef, Snapshot};
use canban_ui::{
    chats,
    files::sidebar::{
        self, WorkbenchCheckoutTarget, resolve_thread_checkout_target,
        resolve_workbench_checkout_untracked,
    },
    presenter::Ui,
};
use nsh_core::{element::Root, prelude::*};
use serde_json::{Value, json};

use crate::{
    acp_fake::SimAcpScriptedTurn,
    exec::SimGitRepo,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    ui_probe::{SimMountedTree, SimPropHandle, new_headless_core},
    world::{SimWorld, SimWorldConfig, run_with_world},
};

pub const CHAT_WORKTREE_ATTRIBUTION_REQUIRED_COVERAGE: &[&str] = &[
    "chat.worktree.mcp_thread_ownership",
    "chat.worktree.concurrent_zero_cross_attribution",
    "chat.worktree.card_ownership_excluded",
    "chat.worktree.concurrent_unowned_guarded",
    "chat.worktree.solo_unowned_attributed",
    "chat.worktree.stale_removed_fallback",
    "ui.chat.single_branch_pill_follows_thread",
];

fn slow_turn(first: &str, second: &str, delay_ms: u64) -> SimAcpScriptedTurn {
    SimAcpScriptedTurn {
        updates: vec![
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": first }
            }),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": second }
            }),
        ],
        inter_chunk_delay_ms: delay_ms,
        ..SimAcpScriptedTurn::default()
    }
}

fn list_messages(world: &SimWorld, thread_id: &str) -> Result<Vec<ChatMessage>> {
    let val = world
        .server("local")
        .context("local server missing")?
        .call(
            "chat.messages.list",
            json!({ "thread_id": thread_id, "limit": 200 }),
        )?;
    Ok(serde_json::from_value(val["messages"].clone())?)
}

fn worktree_embed_paths(msg: &ChatMessage) -> Vec<String> {
    msg.parts
        .iter()
        .filter_map(|part| {
            let ChatContentPart::RichEmbed(embed) = part else {
                return None;
            };
            if embed.kind != "worktree" {
                return None;
            }
            embed
                .payload
                .get("worktree_path")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

fn normalize_path(p: &str) -> &str {
    let trimmed = p.trim();
    if trimmed.len() > 1 {
        trimmed.trim_end_matches('/')
    } else {
        trimmed
    }
}

#[derive(Default)]
struct UiProbeState {
    selected_thread: String,
    thread_checkout: Option<WorkbenchCheckoutTarget>,
    workbench_checkout: Option<WorkbenchCheckoutTarget>,
}

type Probe = SimPropHandle<UiProbeState>;

#[derive(Clone, PartialEq, Props)]
struct WorktreeUxProps {
    #[prop(default)]
    snapshot: Prop<Value>,
    #[prop(default)]
    thread_a: Prop<String>,
    #[prop(default)]
    thread_b: Prop<String>,
    #[prop(default)]
    thread_card: Prop<String>,
    #[prop(default)]
    probe: Prop<Probe>,
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn WorktreeUxHarness(props: WorktreeUxProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now);
    let snap: Snapshot = serde_json::from_value(props.snapshot.get_untracked()).unwrap();
    let thread_a = props.thread_a.get_untracked();
    let thread_b = props.thread_b.get_untracked();
    let thread_card = props.thread_card.get_untracked();
    ui.snapshot.set(snap);
    ui.page.set("chats".into());
    ui.chats.selected_thread.set(thread_a.clone());
    sidebar::open_tab(ui, sidebar::WorkbenchTab::Diff);

    let probe = props.probe.get_untracked();
    effect(move || {
        let tid = ui.chats.selected_thread.get();
        let tc = resolve_thread_checkout_target(ui, &tid);
        let wc = resolve_workbench_checkout_untracked(ui);
        let mut out = probe.0.lock().unwrap();
        out.selected_thread = tid;
        out.thread_checkout = tc;
        out.workbench_checkout = wc;
    });

    let ta = thread_a.clone();
    let tb = thread_b.clone();
    let tc = thread_card.clone();
    view()
        .w_full()
        .h_full()
        .flex_1()
        .flex_col()
        .child(
            view()
                .flex_row()
                .child(
                    canban_ui_kit::action("Select A", canban_ui_kit::Variant::Quiet, move |_| {
                        ui.chats.selected_thread.set(ta.clone());
                    })
                    .accessibility_label("Select A"),
                )
                .child(
                    canban_ui_kit::action("Select B", canban_ui_kit::Variant::Quiet, move |_| {
                        ui.chats.selected_thread.set(tb.clone());
                    })
                    .accessibility_label("Select B"),
                )
                .child(
                    canban_ui_kit::action(
                        "Select Card",
                        canban_ui_kit::Variant::Quiet,
                        move |_| {
                            ui.chats.selected_thread.set(tc.clone());
                        },
                    )
                    .accessibility_label("Select Card"),
                ),
        )
        .child(
            view()
                .w_full()
                .h(px(42.))
                .flex_row()
                .items_center()
                .overflow_hidden()
                .child(chats::chrome_bar(ui)),
        )
        .child(sidebar::workbench_panel(ui))
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "chat_worktree_attribution");
    cfg.remote_hosts.clear();
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        let repo_dir = world.project_dir("worktree-attr-repo")?;
        std::fs::create_dir_all(format!("{repo_dir}/.git"))?;
        let exec = world.exec_runner("local").context("local exec missing")?;
        exec.register_git_repo(&repo_dir, SimGitRepo::default());

        let proj_val = world.client_call(
            "project.create",
            json!({
                "name": "AttrRepo",
                "directory": repo_dir,
            }),
            None,
        )?;
        let project_id = proj_val["id"]
            .as_str()
            .context("project.create missing id")?
            .to_owned();

        // Create two Project Conversations: Session A and Session B.
        let conv_a = world.client_call(
            "chat.thread.create",
            json!({
                "project_id": project_id,
                "title": "Session A",
                "acp_agent": "codex",
            }),
            None,
        )?;
        let thread_a = conv_a["thread"]["id"]
            .as_str()
            .context("Session A thread id missing")?
            .to_owned();

        let conv_b = world.client_call(
            "chat.thread.create",
            json!({
                "project_id": project_id,
                "title": "Session B",
                "acp_agent": "codex",
            }),
            None,
        )?;
        let thread_b = conv_b["thread"]["id"]
            .as_str()
            .context("Session B thread id missing")?
            .to_owned();

        // Create a Task Card (`card_c`) with its own worktree (`wt_card`).
        let card_wt_res = world.client_call(
            "worktree.create",
            json!({
                "project_id": project_id,
                "branch": "feat/card-owned",
                "launch": "none",
            }),
            None,
        )?;
        let card_wt_id = card_wt_res["worktree"]["id"]
            .as_str()
            .context("card worktree id missing")?
            .to_owned();
        let wt_card_path = card_wt_res["worktree"]["path"]
            .as_str()
            .context("card worktree path missing")?
            .to_owned();
        let card_res = world.client_call(
            "worktree.promote",
            json!({
                "worktree_id": card_wt_id,
                "title": "Owned Task Card",
                "body": "Card with dedicated worktree",
            }),
            None,
        )?;
        let card_id = card_res["id"]
            .as_str()
            .context("promoted card id missing")?
            .to_owned();
        let thread_card = format!("thread:card:{card_id}");

        // =========================================================================
        // PART 1: MCP `canban_worktree_create` Thread-Scoped Ownership
        // =========================================================================
        let srv = world.server("local").context("local server missing")?;
        let issue_conv_token = |sess_id: &str, tid: &str| -> Result<String> {
            let conv_id = tid.strip_prefix("thread:").unwrap_or(tid);
            srv.mcp_registry().issue_token(
                sess_id,
                McpTokenClaims {
                    actor_kind: McpActorKind::Bot,
                    bot_id: Some(MAIN_BOT_ID.to_owned()),
                    scope_id: Some(project_id.clone()),
                    resource_ref: Some(ResourceRef::new("conversation", conv_id, None)),
                    source_trust: McpSourceTrust::TrustedOwner,
                    enabled_toolsets: vec!["core".into(), "git".into()],
                    issued_at: srv.now_ms() as i64,
                    expires_at: None,
                },
            )
        };
        let tok_a = issue_conv_token("sess-a", &thread_a)?;
        let tok_b = issue_conv_token("sess-b", &thread_b)?;

        let create_a_resp = srv
            .mcp_call_in_process(
                &tok_a,
                JsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION.to_owned(),
                    id: Some(JsonRpcId::Number(1)),
                    method: "tools/call".to_owned(),
                    params: json!({
                        "name": "canban_worktree_create",
                        "arguments": {
                            "project_id": project_id,
                            "branch": "feat/session-a",
                        }
                    }),
                },
            )
            .context("canban_worktree_create A returned None")?;
        ensure!(
            create_a_resp.error.is_none(),
            "canban_worktree_create A failed: {create_a_resp:?}"
        );
        let create_b_resp = srv
            .mcp_call_in_process(
                &tok_b,
                JsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION.to_owned(),
                    id: Some(JsonRpcId::Number(2)),
                    method: "tools/call".to_owned(),
                    params: json!({
                        "name": "canban_worktree_create",
                        "arguments": {
                            "project_id": project_id,
                            "branch": "feat/session-b",
                        }
                    }),
                },
            )
            .context("canban_worktree_create B returned None")?;
        ensure!(
            create_b_resp.error.is_none(),
            "canban_worktree_create B failed: {create_b_resp:?}"
        );

        let snap_after_mcp = srv.snapshot()?;
        let wt_a = snap_after_mcp
            .worktrees
            .iter()
            .find(|w| w.branch == "feat/session-a")
            .context("wt-A missing after MCP create")?
            .clone();
        let wt_b = snap_after_mcp
            .worktrees
            .iter()
            .find(|w| w.branch == "feat/session-b")
            .context("wt-B missing after MCP create")?
            .clone();
        ensure!(
            wt_a.created_by_thread_id.as_deref() == Some(thread_a.as_str()),
            "wt-A created_by_thread_id mismatch: {:?}",
            wt_a.created_by_thread_id
        );
        ensure!(
            wt_b.created_by_thread_id.as_deref() == Some(thread_b.as_str()),
            "wt-B created_by_thread_id mismatch: {:?}",
            wt_b.created_by_thread_id
        );
        let th_a_summary = snap_after_mcp
            .chat_threads
            .iter()
            .find(|t| t.id == thread_a)
            .context("Session A summary missing")?;
        let th_b_summary = snap_after_mcp
            .chat_threads
            .iter()
            .find(|t| t.id == thread_b)
            .context("Session B summary missing")?;
        ensure!(
            th_a_summary
                .selected_worktree_path
                .as_deref()
                .map(normalize_path)
                == Some(normalize_path(&wt_a.path)),
            "Session A selected_worktree_path not bound to wt-A: {:?}",
            th_a_summary.selected_worktree_path
        );
        ensure!(
            th_b_summary
                .selected_worktree_path
                .as_deref()
                .map(normalize_path)
                == Some(normalize_path(&wt_b.path)),
            "Session B selected_worktree_path not bound to wt-B: {:?}",
            th_b_summary.selected_worktree_path
        );
        world.hit("chat.worktree.mcp_thread_ownership");

        // =========================================================================
        // PART 2: Overlapping Two-Session Turns — Zero Cross-Attribution & Card Exclusion
        // =========================================================================
        let acp = world
            .acp("local")
            .context("local SimAcpTransport missing")?;
        acp.enqueue_turn(slow_turn("Session A working ", "Session A done.", 500));
        acp.enqueue_turn(slow_turn("Session B working ", "Session B done.", 500));

        let send_a = world.client_call(
            "chat.send",
            json!({
                "thread_id": thread_a,
                "text": "Edit wt-A",
                "client_request_key": format!("attr-a1-{seed}"),
            }),
            None,
        )?;
        let asst_a1 = send_a["assistant_message_id"]
            .as_str()
            .context("asst_a1 missing")?
            .to_owned();

        let send_b = world.client_call(
            "chat.send",
            json!({
                "thread_id": thread_b,
                "text": "Edit wt-B",
                "client_request_key": format!("attr-b1-{seed}"),
            }),
            None,
        )?;
        let asst_b1 = send_b["assistant_message_id"]
            .as_str()
            .context("asst_b1 missing")?
            .to_owned();

        // Wait until BOTH turns are actively streaming concurrently, then mutate all three worktrees.
        world.wait_until(5_000, |w| {
            let ma = list_messages(w, &thread_a)?;
            let mb = list_messages(w, &thread_b)?;
            Ok(ma
                .iter()
                .any(|m| m.id == asst_a1 && m.status == ChatMessageStatus::Streaming)
                && mb
                    .iter()
                    .any(|m| m.id == asst_b1 && m.status == ChatMessageStatus::Streaming))
        })?;

        exec.write_worktree_file(&wt_a.path, "a_change.rs", "pub fn a() {}\n")?;
        exec.write_worktree_file(&wt_b.path, "b_change.rs", "pub fn b() {}\n")?;
        exec.write_worktree_file(&wt_card_path, "card_change.rs", "pub fn card() {}\n")?;

        // Wait for both turns to complete AND post-turn attribution to settle.
        world.wait_until(10_000, |w| {
            let ma = list_messages(w, &thread_a)?;
            let mb = list_messages(w, &thread_b)?;
            let a_ok = ma.iter().any(|m| {
                m.id == asst_a1
                    && m.status == ChatMessageStatus::Completed
                    && !worktree_embed_paths(m).is_empty()
            });
            let b_ok = mb.iter().any(|m| {
                m.id == asst_b1
                    && m.status == ChatMessageStatus::Completed
                    && !worktree_embed_paths(m).is_empty()
            });
            Ok(a_ok && b_ok)
        })?;
        // Pump extra deterministic time to ensure any late background attribution would have landed.
        world.advance(std::time::Duration::from_millis(200))?;

        let msg_a1 = list_messages(world, &thread_a)?
            .into_iter()
            .find(|m| m.id == asst_a1)
            .context("msg_a1 missing")?;
        let msg_b1 = list_messages(world, &thread_b)?
            .into_iter()
            .find(|m| m.id == asst_b1)
            .context("msg_b1 missing")?;
        let embeds_a1 = worktree_embed_paths(&msg_a1);
        let embeds_b1 = worktree_embed_paths(&msg_b1);

        ensure!(
            embeds_a1.len() == 1 && normalize_path(&embeds_a1[0]) == normalize_path(&wt_a.path),
            "Session A must attribute ONLY wt-A, got: {embeds_a1:?}"
        );
        ensure!(
            embeds_b1.len() == 1 && normalize_path(&embeds_b1[0]) == normalize_path(&wt_b.path),
            "Session B must attribute ONLY wt-B, got: {embeds_b1:?}"
        );
        world.hit("chat.worktree.concurrent_zero_cross_attribution");
        world.hit("chat.worktree.card_ownership_excluded");

        // =========================================================================
        // PART 3: Concurrent Unowned Worktree Creation Guard vs Solo Unowned Attach
        // =========================================================================
        // Turn A2 runs longer (800ms) than Turn B2 (300ms) so B2 finishes BEFORE A2!
        acp.enqueue_turn(slow_turn("A2 start ", "A2 end.", 800));
        acp.enqueue_turn(slow_turn("B2 start ", "B2 end.", 300));

        let send_a2 = world.client_call(
            "chat.send",
            json!({
                "thread_id": thread_a,
                "text": "Concurrent A2",
                "client_request_key": format!("attr-a2-{seed}"),
            }),
            None,
        )?;
        let asst_a2 = send_a2["assistant_message_id"]
            .as_str()
            .context("asst_a2 missing")?
            .to_owned();
        let send_b2 = world.client_call(
            "chat.send",
            json!({
                "thread_id": thread_b,
                "text": "Concurrent B2",
                "client_request_key": format!("attr-b2-{seed}"),
            }),
            None,
        )?;
        let asst_b2 = send_b2["assistant_message_id"]
            .as_str()
            .context("asst_b2 missing")?
            .to_owned();

        world.wait_until(5_000, |w| {
            let ma = list_messages(w, &thread_a)?;
            let mb = list_messages(w, &thread_b)?;
            Ok(ma
                .iter()
                .any(|m| m.id == asst_a2 && m.status == ChatMessageStatus::Streaming)
                && mb
                    .iter()
                    .any(|m| m.id == asst_b2 && m.status == ChatMessageStatus::Streaming))
        })?;

        // Create an unowned worktree directly via git during the overlap.
        let unowned_dir = world.project_dir("wt-unowned-concurrent")?;
        let add_spec = canban_exec::CommandSpec::new("git")
            .args([
                "worktree",
                "add",
                "-b",
                "feat/unowned-concurrent",
                &unowned_dir,
            ])
            .cwd(&repo_dir);
        let add_out = exec.run(&add_spec)?;
        ensure!(
            add_out.success(),
            "git worktree add unowned failed: {}",
            String::from_utf8_lossy(&add_out.stderr)
        );

        world.wait_until(10_000, |w| {
            let ma = list_messages(w, &thread_a)?;
            let mb = list_messages(w, &thread_b)?;
            Ok(ma
                .iter()
                .any(|m| m.id == asst_a2 && m.status == ChatMessageStatus::Completed)
                && mb
                    .iter()
                    .any(|m| m.id == asst_b2 && m.status == ChatMessageStatus::Completed))
        })?;
        world.advance(std::time::Duration::from_millis(300))?;

        let msg_a2 = list_messages(world, &thread_a)?
            .into_iter()
            .find(|m| m.id == asst_a2)
            .context("msg_a2 missing")?;
        let msg_b2 = list_messages(world, &thread_b)?
            .into_iter()
            .find(|m| m.id == asst_b2)
            .context("msg_b2 missing")?;
        ensure!(
            !worktree_embed_paths(&msg_a2)
                .iter()
                .any(|p| normalize_path(p) == normalize_path(&unowned_dir)),
            "Session A falsely attached concurrent unowned worktree: {:?}",
            worktree_embed_paths(&msg_a2)
        );
        ensure!(
            !worktree_embed_paths(&msg_b2)
                .iter()
                .any(|p| normalize_path(p) == normalize_path(&unowned_dir)),
            "Session B falsely attached concurrent unowned worktree: {:?}",
            worktree_embed_paths(&msg_b2)
        );
        world.hit("chat.worktree.concurrent_unowned_guarded");

        // Now run a SOLO non-concurrent turn on Session A creating `wt-solo` -> MUST attribute!
        acp.enqueue_turn(slow_turn("Solo A start ", "Solo A end.", 300));
        let send_solo = world.client_call(
            "chat.send",
            json!({
                "thread_id": thread_a,
                "text": "Solo unowned create",
                "client_request_key": format!("attr-solo-{seed}"),
            }),
            None,
        )?;
        let asst_solo = send_solo["assistant_message_id"]
            .as_str()
            .context("asst_solo missing")?
            .to_owned();
        world.wait_until(5_000, |w| {
            let ma = list_messages(w, &thread_a)?;
            Ok(ma
                .iter()
                .any(|m| m.id == asst_solo && m.status == ChatMessageStatus::Streaming))
        })?;
        let solo_dir = world.project_dir("wt-unowned-solo")?;
        let solo_out = exec.run(
            &canban_exec::CommandSpec::new("git")
                .args(["worktree", "add", "-b", "feat/unowned-solo", &solo_dir])
                .cwd(&repo_dir),
        )?;
        ensure!(solo_out.success(), "git worktree add solo failed");

        world.wait_until(10_000, |w| {
            let ma = list_messages(w, &thread_a)?;
            Ok(ma.iter().any(|m| {
                m.id == asst_solo
                    && m.status == ChatMessageStatus::Completed
                    && worktree_embed_paths(m)
                        .iter()
                        .any(|p| normalize_path(p) == normalize_path(&solo_dir))
            }))
        })?;
        world.hit("chat.worktree.solo_unowned_attributed");

        // =========================================================================
        // PART 4: Headless UI Single Pill + Per-Thread Workbench Following (A ↔ B ↔ Card)
        // =========================================================================
        // Also verify Task thread explicitly selecting Project Main sticks cleanly!
        let card_main_update = world.client_call(
            "chat.thread.update",
            json!({
                "thread_id": thread_card,
                "selected_worktree_path": repo_dir,
            }),
            None,
        )?;
        ensure!(
            card_main_update["thread"]["selected_worktree_path"]
                .as_str()
                .map(normalize_path)
                == Some(normalize_path(&repo_dir)),
            "Task thread explicit Project Main selection should persist, got: {card_main_update:?}"
        );

        let snap_for_ui = world.server("local").unwrap().snapshot()?;
        let now_ms = world.now_ms();
        let (mut core, clock) = new_headless_core(1440., 900., now_ms);
        let _clock = clock.enter();
        core.set_tree_order_tracking(true);
        let probe: Probe = SimPropHandle::new(UiProbeState::default());
        let snap_val = serde_json::to_value(&snap_for_ui)?;
        let ta_prop = thread_a.clone();
        let tb_prop = thread_b.clone();
        let tc_prop = thread_card.clone();
        let probe_prop = probe.clone();
        core.mount_root(&Root::new::<WorktreeUxHarness>(move || WorktreeUxProps {
            snapshot: snap_val.clone().into(),
            thread_a: ta_prop.clone().into(),
            thread_b: tb_prop.clone().into(),
            thread_card: tc_prop.clone().into(),
            probe: probe_prop.clone().into(),
            now_ms: now_ms.into(),
        }));
        let mut mounted = SimMountedTree::default();
        mounted.pump(&mut core, &clock);

        // Session A active: resolves wt-A on BOTH Pill and Right Workbench, exactly ONE branch pill.
        {
            let st = probe.0.lock().unwrap();
            ensure!(
                st.thread_checkout
                    .as_ref()
                    .is_some_and(|c| normalize_path(&c.cwd) == normalize_path(&wt_a.path)),
                "UI Session A thread_checkout mismatch: {:?}",
                st.thread_checkout
            );
            ensure!(
                st.workbench_checkout
                    .as_ref()
                    .is_some_and(|c| normalize_path(&c.cwd) == normalize_path(&wt_a.path)),
                "UI Session A workbench_checkout mismatch: {:?}",
                st.workbench_checkout
            );
        }
        ensure!(
            mounted.visible_node_prefix("Switch branch (").is_some(),
            "Expected visible Context Branch Pill in chrome_bar; visible_texts={:?}",
            mounted.all_visible_texts()
        );
        let duplicate_chips = mounted
            .all_visible_texts()
            .into_iter()
            .filter(|t| t.starts_with("⎇ "))
            .count();
        ensure!(
            duplicate_chips == 0,
            "Expected 0 duplicate `⎇ ` chips, found {duplicate_chips}"
        );

        // Switch to Session B -> atomically follows wt-B with zero bleed from Session A.
        mounted.press(&mut core, &clock, "Select B")?;
        {
            let st = probe.0.lock().unwrap();
            ensure!(
                st.thread_checkout
                    .as_ref()
                    .is_some_and(|c| normalize_path(&c.cwd) == normalize_path(&wt_b.path)),
                "UI Session B thread_checkout mismatch: {:?}",
                st.thread_checkout
            );
            ensure!(
                st.workbench_checkout
                    .as_ref()
                    .is_some_and(|c| normalize_path(&c.cwd) == normalize_path(&wt_b.path)),
                "UI Session B workbench_checkout mismatch: {:?}",
                st.workbench_checkout
            );
        }

        // Switch to Task Card thread -> honors explicit Project Main selection without snapping back.
        mounted.press(&mut core, &clock, "Select Card")?;
        {
            let st = probe.0.lock().unwrap();
            ensure!(
                st.thread_checkout
                    .as_ref()
                    .is_some_and(|c| normalize_path(&c.cwd) == normalize_path(&repo_dir)
                        && !c.using_card_worktree),
                "UI Task thread Project Main override should stick: {:?}",
                st.thread_checkout
            );
        }

        // Switch back to Session A -> restores wt-A cleanly.
        mounted.press(&mut core, &clock, "Select A")?;
        {
            let st = probe.0.lock().unwrap();
            ensure!(
                st.thread_checkout
                    .as_ref()
                    .is_some_and(|c| normalize_path(&c.cwd) == normalize_path(&wt_a.path)),
                "UI Session A restore mismatch: {:?}",
                st.thread_checkout
            );
        }
        world.hit("ui.chat.single_branch_pill_follows_thread");

        // =========================================================================
        // PART 5: Stale / Removed Worktree Cleanup & Fallback
        // =========================================================================
        world.client_call(
            "worktree.remove",
            json!({
                "worktree_id": wt_b.id,
                "force": true,
            }),
            None,
        )?;
        let snap_after_remove = world.server("local").unwrap().snapshot()?;
        let th_b_after = snap_after_remove
            .chat_threads
            .iter()
            .find(|t| t.id == thread_b)
            .context("Session B missing after worktree.remove")?;
        ensure!(
            th_b_after.selected_worktree_path.is_none(),
            "worktree.remove must clear Session B selected_worktree_path, got: {:?}",
            th_b_after.selected_worktree_path
        );

        // Run a turn on Session B modifying Project Main -> cleanly attributes project.directory!
        acp.enqueue_turn(slow_turn("B fallback ", "B fallback done.", 250));
        let send_b3 = world.client_call(
            "chat.send",
            json!({
                "thread_id": thread_b,
                "text": "Edit main after wt-B removal",
                "client_request_key": format!("attr-b3-{seed}"),
            }),
            None,
        )?;
        let asst_b3 = send_b3["assistant_message_id"]
            .as_str()
            .context("asst_b3 missing")?
            .to_owned();
        world.wait_until(5_000, |w| {
            let mb = list_messages(w, &thread_b)?;
            Ok(mb
                .iter()
                .any(|m| m.id == asst_b3 && m.status == ChatMessageStatus::Streaming))
        })?;
        exec.write_worktree_file(&repo_dir, "main_fallback.rs", "pub fn main_fb() {}\n")?;
        world.wait_until(10_000, |w| {
            let mb = list_messages(w, &thread_b)?;
            Ok(mb.iter().any(|m| {
                m.id == asst_b3
                    && m.status == ChatMessageStatus::Completed
                    && worktree_embed_paths(m)
                        .iter()
                        .any(|p| normalize_path(p) == normalize_path(&repo_dir))
            }))
        })?;
        world.hit("chat.worktree.stale_removed_fallback");

        // =========================================================================
        // PART 6: External Git Worktree UI Discovery & Stale Self-Healing
        // =========================================================================
        let ext_wt_dir = std::path::Path::new(&repo_dir).join(".worktrees/ext-ui-branch");
        exec.add_external_worktree(&repo_dir, "feat/ext-ui", &ext_wt_dir)?;
        let refs_ext = world.client_call("git.refs", json!({ "project_id": project_id }), None)?;
        let disc = sidebar::parse_git_discovery(&refs_ext);
        let snap_ext = world.server("local").unwrap().snapshot()?;
        let discovered_list =
            sidebar::collect_project_checkouts(&snap_ext, &project_id, Some(&disc));
        ensure!(
            discovered_list.iter().any(|co| {
                co.kind == canban_types::ProjectCheckoutKind::ExternalWorktree
                    && normalize_path(&co.path) == normalize_path(&ext_wt_dir.to_string_lossy())
                    && co.branch.as_deref() == Some("feat/ext-ui")
            }),
            "collect_project_checkouts must surface external git worktree from git.refs: {discovered_list:?}"
        );
        // Verify Quick Open discovery surfaces external git worktrees cleanly without duplicating
        // managed worktrees or project roots.
        let mut qo_disc = std::collections::BTreeMap::new();
        qo_disc.insert(project_id.clone(), disc.clone());
        let qo_candidates = canban_ui::quick_open::model::candidates_with_tags_and_discovery(
            &snap_ext,
            &std::collections::BTreeSet::new(),
            &qo_disc,
        );
        ensure!(
            qo_candidates.iter().any(|c| matches!(
                &c.target,
                canban_ui::quick_open::model::Target::ExternalWorktree { project_id: pid, path, branch }
                    if pid == &project_id
                        && normalize_path(path) == normalize_path(&ext_wt_dir.to_string_lossy())
                        && branch == "feat/ext-ui"
            )),
            "Quick Open candidates must include discovered ExternalWorktree: {qo_candidates:?}"
        );
        // Verify Mobile DiffTarget supports both Card and external Checkout targets cleanly.
        let mobile_ext_target = canban_ui::mobile::diff::DiffTarget::Checkout {
            project_id: project_id.clone(),
            cwd: ext_wt_dir.to_string_lossy().into_owned(),
            branch: Some("feat/ext-ui".to_owned()),
            title: "feat/ext-ui".to_owned(),
        };
        ensure!(
            mobile_ext_target.card_id().is_none()
                && mobile_ext_target.title() == "feat/ext-ui"
                && mobile_ext_target.route_key().contains(&project_id),
            "Mobile DiffTarget::Checkout mismatch: {mobile_ext_target:?}"
        );

        // Persist external worktree on Session B and verify UI target trusts it before discovery,
        // enriches live branch from discovery, and self-heals when absent from discovery.
        world.client_call(
            "chat.thread.update",
            json!({
                "thread_id": thread_b,
                "selected_worktree_path": ext_wt_dir.to_string_lossy(),
            }),
            None,
        )?;
        let snap_with_ext_sel = world.server("local").unwrap().snapshot()?;
        let before_disc = sidebar::resolve_thread_checkout_target_in_snapshot_with_discovery(
            &snap_with_ext_sel,
            &thread_b,
            None,
        )
        .context("thread_b target missing before discovery")?;
        ensure!(
            normalize_path(&before_disc.cwd) == normalize_path(&ext_wt_dir.to_string_lossy())
                && before_disc.using_card_worktree
                && before_disc.selected_worktree_label.is_none(),
            "before git.refs discovery, external worktree must be trusted without folder-basename masking: {before_disc:?}"
        );
        let mut disc_map = std::collections::BTreeMap::new();
        disc_map.insert(project_id.clone(), disc.clone());
        let with_disc = sidebar::resolve_thread_checkout_target_in_snapshot_with_discovery(
            &snap_with_ext_sel,
            &thread_b,
            Some(&disc_map),
        )
        .context("thread_b target missing with discovery")?;
        ensure!(
            normalize_path(&with_disc.cwd) == normalize_path(&ext_wt_dir.to_string_lossy())
                && with_disc.selected_worktree_label.as_deref() == Some("feat/ext-ui"),
            "with discovery, external worktree must surface live branch label: {with_disc:?}"
        );
        // Simulate external `git worktree remove` reflected in fresh discovery -> self-heals to project root.
        let mut stale_disc = disc;
        stale_disc
            .checkouts
            .retain(|co| normalize_path(&co.path) != normalize_path(&ext_wt_dir.to_string_lossy()));
        disc_map.insert(project_id.clone(), stale_disc);
        let healed = sidebar::resolve_thread_checkout_target_in_snapshot_with_discovery(
            &snap_with_ext_sel,
            &thread_b,
            Some(&disc_map),
        )
        .context("thread_b target missing after stale self-heal")?;
        ensure!(
            normalize_path(&healed.cwd) == normalize_path(&repo_dir) && !healed.using_card_worktree,
            "stale externally-removed worktree must self-heal back to project root: {healed:?}"
        );

        world.wait_until(5_000, |w| {
            Ok(w.client_merged_snapshot()?
                .chat_threads
                .iter()
                .all(|t| t.active_acp_state.is_none()))
        })?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
