//! Headless `nsh_core` mounted UI probe suites for `client_pages`:
//! - [`verify_ui_task_agent_mentions_and_mobile_mine`]: `@` bot-only autocomplete via
//!   `ReferenceScope`, Desktop + Mobile chat label rendering, and `BoardFilter::Mine`.
//! - [`verify_selection_remember_coalescing`]: deferred `last_project` persistence coalescing
//!   and transient vs. permanent failure handling.
//! - [`verify_usage_lifecycle_ui`]: cold-boot, project-switch, cross-host push isolation,
//!   stale push rejection, `resync` scoping, and unknown-host arrival usage fetch probes.

use anyhow::{Context, Result, ensure};
use canban_types::{AppEvent, HostConnectionState, Snapshot};
use canban_ui::backend::BackendEvent;
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub(super) fn verify_ui_task_agent_mentions_and_mobile_mine(
    world: &mut crate::world::SimWorld,
) -> Result<()> {
    use canban_types::{
        Bot, Card, ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind,
        ChatThreadSummary,
    };
    use nsh_core::{
        ApproxTextEngine, Core, element::Root, geometry::size, prelude::*, time::Clock,
    };
    use std::time::{Duration, UNIX_EPOCH};

    let now_ms = world.now_ms();
    let bot_enabled: Bot = serde_json::from_value(json!({
        "id": "bot-sec",
        "slug": "sec-auditor",
        "name": "Sec Auditor",
        "scope": "specialist",
        "acp_agent": "agy",
        "role_instruction": "Audit security",
        "enabled": true,
        "created_at": now_ms,
        "updated_at": now_ms,
    }))?;
    let mut bot_disabled = bot_enabled.clone();
    bot_disabled.id = "bot-off".into();
    bot_disabled.slug = "disabled-bot".into();
    bot_disabled.name = "Disabled Bot".into();
    bot_disabled.enabled = false;

    let project: canban_types::Project = serde_json::from_value(json!({
        "id": "proj-ui-check",
        "name": "UI Check",
        "directory": "/tmp/ui-check",
        "workflow": canban_types::Workflow::default(),
        "created_at": now_ms,
    }))?;
    let task_thread_id = "thread:card:card-ui-check".to_owned();
    let task_thread: ChatThreadSummary = serde_json::from_value(json!({
        "id": task_thread_id,
        "owner": { "type": "resource", "kind": "card", "id": "card-ui-check", "scope_id": project.id },
        "scope_id": project.id,
        "acp_agent": "codex",
        "title": "UI Attribution Check",
        "last_message_at": now_ms,
        "last_sequence": 2,
        "last_read_sequence": 2,
        "created_at": now_ms,
    }))?;
    let msg_agent = ChatMessage {
        id: "msg-agent-1".into(),
        thread_id: task_thread_id.clone(),
        sequence: 1,
        client_request_key: None,
        sender_kind: ChatSenderKind::Agent,
        sender_id: "task_agent".into(),
        profile_id: Some("codex".into()),
        external_sender: None,
        parts: vec![ChatContentPart::Text {
            text: "Default task reply body".into(),
        }],
        status: ChatMessageStatus::Completed,
        created_at: now_ms - 2_000,
        updated_at: now_ms - 2_000,
    };
    let msg_bot = ChatMessage {
        id: "msg-bot-2".into(),
        thread_id: task_thread_id.clone(),
        sequence: 2,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: bot_enabled.id.clone(),
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Text {
            text: "Routed bot reply body".into(),
        }],
        status: ChatMessageStatus::Completed,
        created_at: now_ms - 1_000,
        updated_at: now_ms - 1_000,
    };
    let snap = Snapshot {
        projects: vec![project.clone()],
        bots: vec![bot_enabled.clone(), bot_disabled],
        chat_threads: vec![task_thread],
        default_acp_agent: Some("agy".into()),
        ..Default::default()
    };

    // 1. `@` autocomplete candidates contain enabled Bots only (no runtimes, no disabled Bots, no legacy roles).
    let cands = canban_ui::references::ReferenceScope::new(&snap, &project.id).candidates(
        '@',
        "",
        nsh_base::EditorRange::new(
            nsh_base::EditorPosition::new(0, 0),
            nsh_base::EditorPosition::new(0, 0),
        ),
    );
    ensure!(
        cands.len() == 1
            && cands[0].label == "sec-auditor"
            && cands[0].insert_text.as_deref() == Some("@sec-auditor "),
        "@ autocomplete must contain enabled Bots only (no runtimes/disabled/legacy roles), got: {cands:?}"
    );
    for forbidden in [
        "codex",
        "claude",
        "agy",
        "pi",
        "developer",
        "reviewer",
        "planner",
        "merger",
        "disabled-bot",
    ] {
        ensure!(
            !cands
                .iter()
                .any(|c| c.label.trim_start_matches('@') == forbidden),
            "@ autocomplete leaked forbidden candidate '{forbidden}': {cands:?}"
        );
    }

    // 2. Mount real Desktop `chats::screen` and Mobile `mobile::chats::pushed_page` and assert
    //    speaker labels are `"Task Agent"` and `"Sec Auditor"` (no `@` prefix, no `@codex`/`@developer`).
    #[derive(Clone, PartialEq, Props)]
    struct ChatLabelProbeProps {
        #[prop(default)]
        snap: Prop<crate::ui_probe::SimPropHandle<Snapshot>>,
        #[prop(default)]
        msgs: Prop<crate::ui_probe::SimPropHandle<Vec<ChatMessage>>>,
        #[prop(default)]
        tid: Prop<String>,
        #[prop(default)]
        mobile: Prop<bool>,
        #[prop(default)]
        now_ms: Prop<u64>,
    }
    #[component]
    fn ChatLabelProbe(props: ChatLabelProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let now_ms = props.now_ms.get_untracked();
        let ui = canban_ui::presenter::Ui::with_clock(move || now_ms);
        ui.onboarded.set(true);
        ui.snapshot_ready.set(true);
        ui.snapshot.set(props.snap.get_untracked().lock().clone());
        let msgs = props.msgs.get_untracked().lock().clone();
        let tid = props.tid.get_untracked();
        ui.chats.selected_thread.set(tid.clone());
        ui.chats.threads.update(|map| {
            map.insert(
                tid.clone(),
                canban_ui::chats::state::ThreadMessagesState {
                    messages: msgs,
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
        if props.mobile.get_untracked() {
            let st = canban_ui::mobile::MobileState::new();
            let mut rt_state = canban_ui::chats::state::AcpRuntimesState::fallback_preview();
            rt_state.loaded = true;
            ui.chats.acp_runtimes.set(rt_state);
            st.push_chat(tid);
            view()
                .w(px(390.))
                .h(px(844.))
                .child(canban_ui::mobile::screen(ui, st))
                .into_element()
        } else {
            view()
                .w(px(800.))
                .h(px(900.))
                .child(canban_ui::chats::screen(ui))
                .into_element()
        }
    }

    for (surface, mobile, w, h) in [
        ("Desktop", false, 800.0_f32, 900.0_f32),
        ("Mobile", true, 390.0_f32, 844.0_f32),
    ] {
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
        let _clock = clock.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(w), px(h)));
        core.set_components(nsh_base::registry());
        core.set_tree_order_tracking(true);
        let snap_h = crate::ui_probe::SimPropHandle::new(snap.clone());
        let msgs_h = crate::ui_probe::SimPropHandle::new(vec![msg_agent.clone(), msg_bot.clone()]);
        let tid_c = task_thread_id.clone();
        core.mount_root(&Root::new::<ChatLabelProbe>(move || ChatLabelProbeProps {
            snap: snap_h.clone().into(),
            msgs: msgs_h.clone().into(),
            tid: tid_c.clone().into(),
            mobile: mobile.into(),
            now_ms: now_ms.into(),
        }));
        let mut mounted = crate::ui_probe::SimMountedTree::default();
        mounted
            .pump_settled(&mut core, &clock)
            .with_context(|| format!("mount {surface} chat attribution probe"))?;
        let texts: Vec<String> = mounted
            .nodes
            .values()
            .map(|n| n.text.clone())
            .filter(|t| !t.is_empty())
            .collect();
        ensure!(
            texts.iter().any(|t| t == "Task Agent"),
            "{surface} Task Conversation must render 'Task Agent' sender label; texts={texts:?}"
        );
        ensure!(
            texts.iter().any(|t| t == "Sec Auditor"),
            "{surface} Task Conversation must render Bot display name 'Sec Auditor' without '@' prefix; texts={texts:?}"
        );
        for forbidden in [
            "@developer",
            "@reviewer",
            "@planner",
            "@merger",
            "@codex",
            "@agy",
            "@sec-auditor",
        ] {
            ensure!(
                !texts.iter().any(|t| t == forbidden),
                "{surface} Task Conversation leaked forbidden sender label '{forbidden}'; texts={texts:?}"
            );
        }
    }
    world.hit("profile_removal.ui_task_agent_and_bot_only_mentions");

    // 3. Mobile `BoardFilter::Mine` semantics via `canban_types::BoardFilter::matches_card`
    //    (author/creator semantics: `created_by` or GitHub `author_login`, case-insensitive, no `assignee`).
    let mut f_mine = canban_types::BoardFilter::default();
    f_mine.set_author("mine", "");
    let card_created_by_me: Card = serde_json::from_value(json!({
        "id": "c-mine-creator",
        "project_id": project.id,
        "number": 1,
        "title": "Created by Alice",
        "body": "",
        "stage": "backlog",
        "revision": 1,
        "created_at": now_ms,
        "created_by": "Alice",
        "assignee": "bob",
    }))?;
    let card_other_creator: Card = serde_json::from_value(json!({
        "id": "c-mine-other",
        "project_id": project.id,
        "number": 2,
        "title": "Created by Bob (legacy assignee Alice)",
        "body": "",
        "stage": "backlog",
        "revision": 1,
        "created_at": now_ms,
        "created_by": "bob",
        "assignee": "alice",
    }))?;
    let card_gh_mine: Card = serde_json::from_value(json!({
        "id": "c-mine-gh",
        "project_id": project.id,
        "number": 3,
        "title": "GH Issue by alice",
        "body": "",
        "stage": "backlog",
        "revision": 1,
        "created_at": now_ms,
        "content": {
            "kind": "github_issue",
            "source": {
                "repository_id": 100,
                "repository": "acme/repo",
                "issue_id": 300,
                "number": 3,
                "url": "https://github.com/acme/repo/issues/3"
            }
        }
    }))?;
    let gh_cache_alice: canban_types::GitHubIssueSnapshot = serde_json::from_value(json!({
        "id": "gh-issue-300",
        "project_id": project.id,
        "source": {
            "repository_id": 100,
            "repository": "acme/repo",
            "issue_id": 300,
            "number": 3,
            "url": "https://github.com/acme/repo/issues/3"
        },
        "title": "GH Issue by alice",
        "body": "",
        "state": "open",
        "author_id": 1,
        "author_login": "ALICE",
        "assignees": ["bob"],
        "labels": [],
        "updated_at": "2026-12-01T00:00:00Z",
        "synced_at": now_ms
    }))?;
    let gh_cache_bob = canban_types::GitHubIssueSnapshot {
        author_login: "bob".into(),
        assignees: vec!["alice".into()],
        ..gh_cache_alice.clone()
    };
    ensure!(
        f_mine.matches_card(&card_created_by_me, None, Some("alice")),
        "BoardFilter::Mine must match created_by case-insensitively"
    );
    ensure!(
        !f_mine.matches_card(&card_other_creator, None, Some("alice")),
        "BoardFilter::Mine must NOT match legacy assignee when created_by differs"
    );
    ensure!(
        f_mine.matches_card(&card_gh_mine, Some(&gh_cache_alice), Some("alice")),
        "BoardFilter::Mine must match GitHub author_login case-insensitively"
    );
    ensure!(
        !f_mine.matches_card(&card_gh_mine, Some(&gh_cache_bob), Some("alice")),
        "BoardFilter::Mine must NOT match GitHub assignee when author_login differs"
    );
    ensure!(
        !f_mine.matches_card(&card_created_by_me, None, None),
        "BoardFilter::Mine must return false when active login is None"
    );
    world.hit("profile_removal.mobile_board_filter_mine");
    Ok(())
}

pub(super) fn verify_selection_remember_coalescing(
    now_ms: u64,
    seed: u64,
    base_snapshot: &Snapshot,
) -> Result<()> {
    use crate::ui_probe::{SimMountedTree, SimPropHandle, new_headless_core};
    use nsh_core::{ApproxTextEngine, Core, element::Root, prelude::*};
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };
    use tokio::sync::oneshot;

    type RememberReq = (&'static str, Value, oneshot::Sender<Result<Value>>);
    type RememberAction = Box<dyn FnOnce(canban_ui::presenter::Ui) + Send>;

    #[derive(Default)]
    struct RememberDriverState {
        next: Option<RememberAction>,
        requests: VecDeque<RememberReq>,
    }
    type RememberDriver = SimPropHandle<RememberDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct RememberProbeProps {
        #[prop(default)]
        snapshot: Prop<Value>,
        #[prop(default)]
        now_ms: Prop<u64>,
        #[prop(default)]
        seed: Prop<u64>,
        #[prop(default)]
        driver: Prop<RememberDriver>,
    }

    #[component]
    fn RememberProbe(props: RememberProbeProps) -> impl IntoElement {
        let now_ms = props.now_ms.get_untracked();
        let driver = props.driver.get_untracked();
        let ui = canban_ui::presenter::Ui::with_clock(move || now_ms);
        let req_driver = driver.clone();
        ui.set_rpc_dispatcher(
            canban_types::deterministic_id_gen(props.seed.get_untracked()),
            move |method, params, _project| {
                let (tx, rx) = oneshot::channel();
                req_driver.lock().requests.push_back((method, params, tx));
                async move { rx.await? }
            },
        );
        let snapshot: Snapshot =
            serde_json::from_value(props.snapshot.get_untracked()).expect("remember snapshot");
        let first_id = snapshot
            .projects
            .first()
            .map(|p| p.id.clone())
            .unwrap_or_default();
        batch(move || {
            ui.snapshot.set(snapshot);
            ui.project.set(first_id);
            ui.snapshot_ready.set(false);
        });
        canban_ui::projects::selection::remember(ui);
        view()
            .size_full()
            .child(
                view()
                    .absolute()
                    .label("__remember_act")
                    .on_press(move |_: &()| {
                        let action = driver.lock().next.take().expect("queued remember action");
                        action(ui);
                    }),
            )
    }

    let mut snap = base_snapshot.clone();
    let template = snap
        .projects
        .first()
        .context("base snapshot must contain at least one project")?
        .clone();
    snap.projects.clear();
    for id in ["rem-a", "rem-b", "rem-c", "rem-d"] {
        let mut p = template.clone();
        p.id = id.to_owned();
        p.name = format!("Proj {id}");
        snap.projects.push(p);
    }

    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let (mut core, clock) = new_headless_core(400., 300., now_ms);
    let _time = clock.enter();
    let _rt = runtime.enter();
    let driver = RememberDriver::default();
    let cap = driver.clone();
    let snap_val = serde_json::to_value(&snap)?;
    core.mount_root(&Root::new::<RememberProbe>(move || RememberProbeProps {
        snapshot: snap_val.clone().into(),
        now_ms: now_ms.into(),
        seed: seed.into(),
        driver: cap.clone().into(),
    }));

    let mut mounted = SimMountedTree::default();
    mounted.pump(&mut core, &clock);
    let run_act = |core: &mut Core<ApproxTextEngine>,
                   mounted: &mut SimMountedTree,
                   f: RememberAction|
     -> Result<()> {
        driver.lock().next.replace(f);
        mounted.press(core, &clock, "__remember_act")
    };

    // 1. While snapshot_ready == false, switching projects must not dispatch any write.
    run_act(
        &mut core,
        &mut mounted,
        Box::new(|ui| ui.project.set("rem-b".into())),
    )?;
    ensure!(
        driver.lock().requests.is_empty(),
        "selection::remember must wait until snapshot_ready is true"
    );

    // 2. Enabling snapshot_ready triggers saving rem-b, and rapid switches while in-flight
    //    coalesce intermediate rem-c so only the latest rem-d is persisted next.
    run_act(
        &mut core,
        &mut mounted,
        Box::new(|ui| ui.snapshot_ready.set(true)),
    )?;
    let first_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected utilities.configure for rem-b once snapshot_ready=true")?;
    ensure!(
        first_req.0 == "utilities.configure" && first_req.1["last_project"] == "rem-b",
        "unexpected first remember RPC: {} {}",
        first_req.0,
        first_req.1
    );
    run_act(
        &mut core,
        &mut mounted,
        Box::new(|ui| ui.project.set("rem-c".into())),
    )?;
    run_act(
        &mut core,
        &mut mounted,
        Box::new(|ui| ui.project.set("rem-d".into())),
    )?;
    ensure!(
        driver.lock().requests.is_empty(),
        "selection::remember must keep at most one utilities.configure write in flight"
    );
    let _ = first_req.2.send(Ok(json!({})));
    mounted.pump(&mut core, &clock);

    let coalesced_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected coalesced utilities.configure for rem-d")?;
    ensure!(
        coalesced_req.0 == "utilities.configure" && coalesced_req.1["last_project"] == "rem-d",
        "selection::remember must coalesce rem-c and save final rem-d, got {} {}",
        coalesced_req.0,
        coalesced_req.1
    );

    // 3. Transient connectivity failure must stay quiet and retry on reconnect_epoch bump.
    let _ = coalesced_req
        .2
        .send(Err(anyhow::anyhow!("Network request failed: timeout")));
    mounted.pump(&mut core, &clock);
    let err_after_transient = Arc::new(Mutex::new(String::new()));
    let err_slot = err_after_transient.clone();
    run_act(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            *err_slot.lock().unwrap() = ui.operation_error.get_untracked();
        }),
    )?;
    ensure!(
        err_after_transient.lock().unwrap().is_empty(),
        "transient utilities.configure failure must not pop operation_error"
    );
    run_act(
        &mut core,
        &mut mounted,
        Box::new(|ui| ui.bump_reconnect_epoch()),
    )?;
    let retried_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected selection::remember retry after reconnect_epoch bump")?;
    ensure!(
        retried_req.0 == "utilities.configure" && retried_req.1["last_project"] == "rem-d",
        "unexpected retried remember RPC: {} {}",
        retried_req.0,
        retried_req.1
    );
    let _ = retried_req.2.send(Ok(json!({})));
    mounted.pump(&mut core, &clock);
    ensure!(
        driver.lock().requests.is_empty(),
        "expected remember queue idle after successful retry"
    );

    // 4. Permanent error surfaces operation_error with operation_error_transient == false.
    run_act(
        &mut core,
        &mut mounted,
        Box::new(|ui| ui.project.set("rem-a".into())),
    )?;
    let perm_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected utilities.configure for rem-a")?;
    let _ = perm_req.2.send(Err(anyhow::anyhow!("HTTP 403 Forbidden")));
    mounted.pump(&mut core, &clock);
    let perm_state = Arc::new(Mutex::new((String::new(), true)));
    let perm_slot = perm_state.clone();
    run_act(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            *perm_slot.lock().unwrap() = (
                ui.operation_error.get_untracked(),
                ui.operation_error_transient.get_untracked(),
            );
        }),
    )?;
    let (err_msg, is_transient) = perm_state.lock().unwrap().clone();
    ensure!(
        err_msg.contains("403") && !is_transient,
        "permanent utilities.configure failure must populate operation_error with transient=false, got err={err_msg:?} transient={is_transient}"
    );
    Ok(())
}

pub(super) fn verify_usage_lifecycle_ui(
    now_ms: u64,
    seed: u64,
    base_snapshot: &Snapshot,
) -> Result<()> {
    use crate::ui_probe::{SimMountedTree, SimPropHandle, new_headless_core, sim_host_summary};
    use nsh_core::{ApproxTextEngine, Core, element::Root, prelude::*};
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };
    use tokio::sync::oneshot;

    type UsageReq = (&'static str, Value, oneshot::Sender<Result<Value>>);
    type UsageAction = Box<dyn FnOnce(canban_ui::presenter::Ui) + Send>;

    #[derive(Default)]
    struct UsageDriverState {
        next: Option<UsageAction>,
        requests: VecDeque<UsageReq>,
    }
    type UsageDriver = SimPropHandle<UsageDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct UsageProbeProps {
        #[prop(default)]
        snapshot: Prop<Value>,
        #[prop(default)]
        now_ms: Prop<u64>,
        #[prop(default)]
        seed: Prop<u64>,
        #[prop(default)]
        driver: Prop<UsageDriver>,
    }

    #[component]
    fn UsageProbe(props: UsageProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let now_ms = props.now_ms.get_untracked();
        let driver = props.driver.get_untracked();
        let ui = canban_ui::presenter::Ui::with_clock(move || now_ms);
        let req_driver = driver.clone();
        ui.set_rpc_dispatcher(
            canban_types::deterministic_id_gen(props.seed.get_untracked()),
            move |method, params, _project| {
                let (tx, rx) = oneshot::channel();
                req_driver.lock().requests.push_back((method, params, tx));
                async move { rx.await? }
            },
        );
        let snapshot: Snapshot =
            serde_json::from_value(props.snapshot.get_untracked()).expect("usage snapshot");
        batch(move || {
            ui.all_runtimes.update(|runtimes| {
                if !runtimes.iter().any(|r| !r.is_identity() && r.id == "agy") {
                    runtimes.push(canban_types::RuntimeConfig {
                        id: "agy".into(),
                        name: Some("Antigravity".into()),
                        enabled: true,
                        identity: false,
                        preset: Some("agy".into()),
                        ..Default::default()
                    });
                }
            });
            ui.snapshot.set(snapshot);
            ui.snapshot_ready.set(true);
        });
        canban_ui::utilities::init(ui);
        view()
            .size_full()
            .child(canban_ui::utilities::bar(ui))
            .child(canban_ui::mobile::settings::usage_quota_section(ui))
            .child(
                view()
                    .absolute()
                    .label("__usage_act")
                    .on_press(move |_: &()| {
                        let action = driver.lock().next.take().expect("queued usage action");
                        action(ui);
                    }),
            )
    }

    let mut snap = base_snapshot.clone();
    let template = snap
        .projects
        .first()
        .context("base snapshot must contain at least one project")?
        .clone();
    snap.projects.clear();
    snap.client.entity_hosts.clear();
    snap.client.host_summaries.retain(|k, _| k == "local");

    let mut local_proj = template.clone();
    local_proj.id = "local-proj".into();
    local_proj.name = "Local Proj".into();
    snap.projects.push(local_proj);
    snap.client
        .entity_hosts
        .insert("local-proj".into(), "local".into());

    let remote_a_id = canban_types::qualify_host_id("remote-a", "proj-a");
    let mut remote_a_proj = template.clone();
    remote_a_proj.id = remote_a_id.clone();
    remote_a_proj.name = "Remote A Proj".into();
    snap.projects.push(remote_a_proj);
    snap.client
        .entity_hosts
        .insert(remote_a_id.clone(), "remote-a".into());
    snap.client.host_summaries.insert(
        "remote-a".into(),
        canban_types::HostSummary {
            transport_label: "tcp".into(),
            endpoint_label: "remote-a".into(),
            ..sim_host_summary(
                "remote-a",
                "Remote A",
                false,
                HostConnectionState::Connected {
                    rtt_ms: 12,
                    api_version: 1,
                    version: "0.1.0".into(),
                    platform: "linux".into(),
                },
                now_ms,
            )
        },
    );

    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let (mut core, clock) = new_headless_core(400., 300., now_ms);
    let _time = clock.enter();
    let _rt = runtime.enter();
    let driver = UsageDriver::default();
    let cap = driver.clone();
    let snap_val = serde_json::to_value(&snap)?;
    core.mount_root(&Root::new::<UsageProbe>(move || UsageProbeProps {
        snapshot: snap_val.clone().into(),
        now_ms: now_ms.into(),
        seed: seed.into(),
        driver: cap.clone().into(),
    }));

    let mut mounted = SimMountedTree::default();
    let mut seen_labels: BTreeSet<String> = BTreeSet::new();
    let record_labels = |mounted: &SimMountedTree, seen: &mut BTreeSet<String>| {
        for n in mounted.nodes.values() {
            if let Some(lbl) = n.label.as_deref() {
                seen.insert(lbl.to_owned());
            }
        }
    };
    mounted.pump(&mut core, &clock);
    record_labels(&mounted, &mut seen_labels);
    let run_act = |core: &mut Core<ApproxTextEngine>,
                   mounted: &mut SimMountedTree,
                   seen: &mut BTreeSet<String>,
                   action: UsageAction|
     -> Result<()> {
        driver.lock().next.replace(action);
        mounted.press(core, &clock, "__usage_act")?;
        record_labels(mounted, seen);
        Ok(())
    };
    let read_usage = |core: &mut Core<ApproxTextEngine>,
                      mounted: &mut SimMountedTree,
                      seen: &mut BTreeSet<String>|
     -> Result<Value> {
        let out = Arc::new(Mutex::new(Value::Null));
        let slot = out.clone();
        run_act(
            core,
            mounted,
            seen,
            Box::new(move |ui| {
                *slot.lock().unwrap() = ui.usage.get_untracked();
            }),
        )?;
        let val = out.lock().unwrap().clone();
        Ok(val)
    };

    // 1. Cold boot with empty project must request `usage.status` for "local".
    let local_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected initial usage.status for local on mount")?;
    ensure!(
        local_req.0 == "usage.status" && local_req.1["host_id"] == "local",
        "unexpected initial usage RPC: {} {}",
        local_req.0,
        local_req.1
    );

    // 2. Switching active project to a remote host must reactively trigger `usage.status` for that host.
    let remote_a_for_switch = remote_a_id.clone();
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(move |ui| {
            ui.project.set(remote_a_for_switch);
        }),
    )?;
    let remote_a_req = driver.lock().requests.pop_front().context(
        "switching to remote-a project must reactively request usage.status for remote-a",
    )?;
    ensure!(
        remote_a_req.0 == "usage.status" && remote_a_req.1["host_id"] == "remote-a",
        "unexpected remote-a usage RPC: {} {}",
        remote_a_req.0,
        remote_a_req.1
    );

    // 3. Cross-host push isolation + push-arrives-before-RPC race:
    //    - A late push from "local" must be dropped while active host is "remote-a".
    //    - A push from "remote-a" populates codex + agy readings.
    //    - Resolving the in-flight RPCs with `{busy: true, readings: []}` must NOT overwrite them.
    let populated_readings = json!([
        {
            "provider": "codex",
            "account": "eng@example.com",
            "auth": "present",
            "windows": [{"name": "Session", "used": 0.0, "remaining": 100.0, "resets_at": null}],
            "error": null
        },
        {
            "provider": "agy",
            "account": "Current account",
            "auth": "present",
            "windows": [{"id": "gemini-weekly", "name": "Gemini · Weekly", "used": 92.0, "remaining": 8.0, "summary": true, "resets_at": null}],
            "error": null
        }
    ]);
    let pushed_state = json!({
        "readings": populated_readings,
        "busy": false,
        "updated_at": 2000,
        "error": null
    });
    let pushed_for_remote = pushed_state.clone();
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(move |ui| {
            canban_ui::handle_backend_events(
                ui,
                vec![
                    BackendEvent::UsageChanged {
                        host_id: "local".into(),
                        state: json!({
                            "readings": [{"provider": "claude", "auth": "present", "windows": []}],
                            "busy": false,
                            "updated_at": 2100,
                            "error": null
                        }),
                    },
                    BackendEvent::UsageChanged {
                        host_id: "remote-a".into(),
                        state: pushed_for_remote,
                    },
                ],
            );
        }),
    )?;
    let _ = local_req.2.send(Ok(json!({
        "readings": [{"provider": "claude", "auth": "present", "windows": []}],
        "busy": false,
        "updated_at": 2200,
        "error": null
    })));
    let _ = remote_a_req.2.send(Ok(json!({
        "readings": [],
        "busy": true,
        "updated_at": null,
        "error": null
    })));
    mounted.pump(&mut core, &clock);
    record_labels(&mounted, &mut seen_labels);
    let after_race = read_usage(&mut core, &mut mounted, &mut seen_labels)?;
    let providers: Vec<&str> = after_race["readings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["provider"].as_str())
        .collect();
    ensure!(
        after_race["host_id"] == "remote-a" && providers == vec!["codex", "agy"],
        "push-vs-RPC race or cross-host push corrupted usage readings: {after_race:?}"
    );

    // 4. Stale older push is rejected; newer signed-out empty push clears readings.
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::handle_backend_events(
                ui,
                vec![BackendEvent::UsageChanged {
                    host_id: "remote-a".into(),
                    state: json!({
                        "readings": [],
                        "busy": false,
                        "updated_at": 1500,
                        "error": null
                    }),
                }],
            );
        }),
    )?;
    let after_stale = read_usage(&mut core, &mut mounted, &mut seen_labels)?;
    ensure!(
        after_stale["readings"]
            .as_array()
            .is_some_and(|rows| rows.len() == 2),
        "older usage push must not overwrite newer readings: {after_stale:?}"
    );
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::handle_backend_events(
                ui,
                vec![BackendEvent::UsageChanged {
                    host_id: "remote-a".into(),
                    state: json!({
                        "readings": [],
                        "busy": false,
                        "updated_at": 3000,
                        "error": null
                    }),
                }],
            );
        }),
    )?;
    let after_logout = read_usage(&mut core, &mut mounted, &mut seen_labels)?;
    ensure!(
        after_logout["readings"]
            .as_array()
            .is_some_and(|rows| rows.is_empty()),
        "newer empty usage push must clear signed-out readings: {after_logout:?}"
    );

    // 5. `resync` event refreshes usage ONLY when it matches the active usage host.
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::handle_backend_events(
                ui,
                vec![BackendEvent::Host {
                    host_id: "remote-b".into(),
                    event: AppEvent::Changed {
                        topic: "resync",
                        card_id: None,
                    },
                }],
            );
        }),
    )?;
    ensure!(
        driver.lock().requests.is_empty(),
        "resync for inactive host remote-b must not trigger usage.status"
    );
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::handle_backend_events(
                ui,
                vec![BackendEvent::Host {
                    host_id: "remote-a".into(),
                    event: AppEvent::Changed {
                        topic: "resync",
                        card_id: None,
                    },
                }],
            );
        }),
    )?;
    let resync_req = driver
        .lock()
        .requests
        .pop_front()
        .context("resync for active host remote-a must trigger usage.status")?;
    ensure!(
        resync_req.0 == "usage.status" && resync_req.1["host_id"] == "remote-a",
        "unexpected resync usage RPC: {} {}",
        resync_req.0,
        resync_req.1
    );
    let _ = resync_req.2.send(Ok(json!({
        "readings": populated_readings,
        "busy": false,
        "updated_at": 4000,
        "error": null
    })));
    mounted.pump(&mut core, &clock);
    record_labels(&mounted, &mut seen_labels);
    let after_resync = read_usage(&mut core, &mut mounted, &mut seen_labels)?;
    let resync_providers: Vec<&str> = after_resync["readings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["provider"].as_str())
        .collect();
    ensure!(
        resync_providers == vec!["codex", "agy"],
        "resync recovery must restore codex and agy readings: {after_resync:?}"
    );
    ensure!(
        seen_labels.contains("Refresh Codex subscription usage")
            && seen_labels.contains("Refresh Antigravity subscription usage"),
        "utilities::bar must render both Codex and Antigravity usage chips once populated; seen={seen_labels:?}"
    );
    let current_labels = |mounted: &SimMountedTree| -> BTreeSet<String> {
        mounted
            .nodes
            .values()
            .filter_map(|n| n.label.clone())
            .collect()
    };
    let both_visible = current_labels(&mounted);
    ensure!(
        both_visible.contains("Refresh Codex subscription usage")
            && both_visible.contains("Refresh Antigravity subscription usage"),
        "expected both Codex and Antigravity chips currently mounted; got={both_visible:?}"
    );

    // 5a. Disabling a direct runtime (`codex` or `agy`) via `ui.apply_config` must immediately
    //     hide BOTH the desktop `utilities::bar` chip AND the mobile `usage_quota_section` row
    //     even when readings remain present and role identities (`developer`) keep `preset: "codex"`.
    let current_texts = |mounted: &SimMountedTree| -> BTreeSet<String> {
        mounted
            .nodes
            .values()
            .filter(|n| !n.text.is_empty())
            .map(|n| n.text.clone())
            .collect()
    };
    let both_mobile_texts = current_texts(&mounted);
    ensure!(
        both_mobile_texts.iter().any(|t| t.starts_with("Codex"))
            && both_mobile_texts
                .iter()
                .any(|t| t.starts_with("Antigravity")),
        "mobile usage_quota_section must render both Codex and Antigravity rows when enabled; got={both_mobile_texts:?}"
    );
    let make_cfg = |codex_enabled: bool, agy_enabled: bool| -> canban_types::Config {
        let mut cfg = canban_types::Config::default();
        for r in &mut cfg.runtimes {
            if !r.is_identity() && r.id == "codex" {
                r.enabled = codex_enabled;
            }
        }
        cfg.runtimes.push(canban_types::RuntimeConfig {
            id: "agy".into(),
            name: Some("Antigravity".into()),
            enabled: agy_enabled,
            identity: false,
            preset: Some("agy".into()),
            ..Default::default()
        });
        cfg
    };
    let cfg_codex_off = make_cfg(false, true);
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(move |ui| {
            ui.apply_config(&cfg_codex_off);
        }),
    )?;
    let after_codex_disabled = current_labels(&mounted);
    let after_codex_mobile = current_texts(&mounted);
    ensure!(
        !after_codex_disabled.contains("Refresh Codex subscription usage")
            && after_codex_disabled.contains("Refresh Antigravity subscription usage")
            && !after_codex_mobile.iter().any(|t| t.starts_with("Codex"))
            && after_codex_mobile
                .iter()
                .any(|t| t.starts_with("Antigravity")),
        "apply_config disabling direct codex runtime must immediately hide Codex in both desktop & mobile while keeping Antigravity; desktop={after_codex_disabled:?} mobile={after_codex_mobile:?}"
    );
    // Cross-host Settings branch (`usage_host != effective_config_host`): while active project is
    // on `remote-a`, opening Settings scoped to `local` (where `codex=false, agy=true`) must read
    // `remote-a`'s host config (`Config::default()`: `codex=true, agy=false`) rather than `local`'s
    // `ui.all_runtimes`.
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            batch(move || {
                ui.settings_host.set("local".into());
                ui.page.set("settings".into());
            });
        }),
    )?;
    let cross_host_labels = current_labels(&mounted);
    ensure!(
        cross_host_labels.contains("Refresh Codex subscription usage")
            && !cross_host_labels.contains("Refresh Antigravity subscription usage"),
        "cross-host Settings (`settings_host=local` while usage host is `remote-a`) must filter by remote-a config; got={cross_host_labels:?}"
    );
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            ui.page.set("board".into());
        }),
    )?;
    let cfg_both_off = make_cfg(false, false);
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(move |ui| {
            ui.apply_config(&cfg_both_off);
        }),
    )?;
    let after_agy_disabled = current_labels(&mounted);
    let after_agy_mobile = current_texts(&mounted);
    ensure!(
        !after_agy_disabled.contains("Refresh Codex subscription usage")
            && !after_agy_disabled.contains("Refresh Antigravity subscription usage")
            && !after_agy_mobile.iter().any(|t| t.starts_with("Codex"))
            && !after_agy_mobile
                .iter()
                .any(|t| t.starts_with("Antigravity")),
        "apply_config disabling both codex and agy must hide both in desktop & mobile; desktop={after_agy_disabled:?} mobile={after_agy_mobile:?}"
    );
    let cfg_both_on = make_cfg(true, true);
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(move |ui| {
            ui.apply_config(&cfg_both_on);
        }),
    )?;
    let restored_chips = current_labels(&mounted);
    let restored_mobile = current_texts(&mounted);
    ensure!(
        restored_chips.contains("Refresh Codex subscription usage")
            && restored_chips.contains("Refresh Antigravity subscription usage")
            && restored_mobile.iter().any(|t| t.starts_with("Codex"))
            && restored_mobile.iter().any(|t| t.starts_with("Antigravity")),
        "re-enabling codex and agy via apply_config must immediately restore both desktop & mobile usage; desktop={restored_chips:?} mobile={restored_mobile:?}"
    );

    // 5b. Unrelated snapshot update on the same host must NOT over-invalidate `target` or emit new RPCs.
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            ui.snapshot.update(|s| {
                if let Some(proj) = s.projects.first_mut() {
                    proj.name.push_str(" (updated)");
                }
            });
        }),
    )?;
    ensure!(
        driver.lock().requests.is_empty(),
        "unrelated snapshot mutation on the same host must not trigger redundant usage.status RPC"
    );

    // 5c. Direct RPC-response `should_apply_usage_response` guard + `usage_resync` superseding an
    //     in-flight hung poll (`usage_loading == true`):
    //     - Start a hung poll (usage_loading becomes true).
    //     - Deliver `resync` for active host remote-a -> MUST bypass `usage_loading` and dispatch a fresh RPC.
    //     - Resolve the fresh RPC with `{busy: true, readings: []}` (no preceding push!) -> MUST NOT
    //       clobber existing codex + agy readings, and `usage_loading` must clear back to false.
    //     - Resolving the earlier hung poll afterwards with empty readings is ignored via epoch.
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::utilities::usage(ui, "remote-a".into(), false);
        }),
    )?;
    let hung_poll = driver
        .lock()
        .requests
        .pop_front()
        .context("expected in-flight poll usage.status for remote-a")?;
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::handle_backend_events(
                ui,
                vec![BackendEvent::Host {
                    host_id: "remote-a".into(),
                    event: AppEvent::Changed {
                        topic: "resync",
                        card_id: None,
                    },
                }],
            );
        }),
    )?;
    let superseding_resync = driver.lock().requests.pop_front().context(
        "resync must supersede an in-flight hung usage_loading poll for the active host",
    )?;
    ensure!(
        superseding_resync.0 == "usage.status" && superseding_resync.1["host_id"] == "remote-a",
        "unexpected superseding resync RPC: {} {}",
        superseding_resync.0,
        superseding_resync.1
    );
    let _ = superseding_resync.2.send(Ok(json!({
        "readings": [],
        "busy": true,
        "updated_at": null,
        "error": null
    })));
    let _ = hung_poll.2.send(Ok(json!({
        "readings": [],
        "busy": false,
        "updated_at": 9999,
        "error": null
    })));
    mounted.pump(&mut core, &clock);
    record_labels(&mounted, &mut seen_labels);
    let (after_busy_rpc, loading_after_busy_rpc) = {
        let out = Arc::new(Mutex::new((Value::Null, true)));
        let slot = out.clone();
        run_act(
            &mut core,
            &mut mounted,
            &mut seen_labels,
            Box::new(move |ui| {
                *slot.lock().unwrap() =
                    (ui.usage.get_untracked(), ui.usage_loading.get_untracked());
            }),
        )?;
        out.lock().unwrap().clone()
    };
    let busy_rpc_providers: Vec<&str> = after_busy_rpc["readings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["provider"].as_str())
        .collect();
    ensure!(
        !loading_after_busy_rpc && busy_rpc_providers == vec!["codex", "agy"],
        "busy-empty RPC response must preserve existing readings and clear usage_loading: loading={loading_after_busy_rpc} state={after_busy_rpc:?}"
    );

    // 5d. Manual `force = true` refresh resets `updated_at` baseline so a backwards host clock step
    //     is accepted instead of pinning stale readings forever.
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::utilities::usage(ui, "remote-a".into(), true);
        }),
    )?;
    let manual_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected manual usage.refresh for remote-a")?;
    ensure!(
        manual_req.0 == "usage.refresh" && manual_req.1["host_id"] == "remote-a",
        "unexpected manual usage RPC: {} {}",
        manual_req.0,
        manual_req.1
    );
    let _ = manual_req.2.send(Ok(json!({
        "readings": [
            {
                "provider": "codex",
                "account": "eng@example.com",
                "auth": "present",
                "windows": [{"name": "Session", "used": 10.0, "remaining": 90.0, "resets_at": null}],
                "error": null
            }
        ],
        "busy": false,
        "updated_at": 3500,
        "error": null
    })));
    mounted.pump(&mut core, &clock);
    record_labels(&mounted, &mut seen_labels);
    let after_clock_step = read_usage(&mut core, &mut mounted, &mut seen_labels)?;
    ensure!(
        after_clock_step["updated_at"] == 3500
            && after_clock_step["readings"][0]["windows"][0]["remaining"] == 90.0,
        "manual refresh must accept backwards clock step updated_at=3500: {after_clock_step:?}"
    );

    // 5e. Empty `host_id` (e.g. unpairing last remote host on pure-remote mobile) must clear stale
    //     readings, reset `usage_loading`, and bump `usage_epoch`.
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::utilities::usage(ui, String::new(), false);
        }),
    )?;
    let after_empty_host = read_usage(&mut core, &mut mounted, &mut seen_labels)?;
    ensure!(
        after_empty_host["readings"]
            .as_array()
            .is_some_and(|rows| rows.is_empty())
            && after_empty_host.get("host_id").is_none(),
        "empty host_id must clear stale usage state: {after_empty_host:?}"
    );

    // 6. Snapshot arrival populating a previously unknown remote host triggers reactive usage fetch.
    let remote_b_id = canban_types::qualify_host_id("remote-b", "proj-b");
    let remote_b_for_switch = remote_b_id.clone();
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(move |ui| {
            ui.project.set(remote_b_for_switch);
        }),
    )?;
    // Before snapshot knows about `remote-b`, `project_host` falls back to `"local"`.
    let fallback_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected fallback local usage.status before remote-b snapshot arrives")?;
    ensure!(
        fallback_req.0 == "usage.status" && fallback_req.1["host_id"] == "local",
        "unexpected pre-snapshot fallback usage RPC: {} {}",
        fallback_req.0,
        fallback_req.1
    );
    let _ = fallback_req.2.send(Ok(json!({
        "readings": [],
        "busy": false,
        "updated_at": 4100,
        "error": null
    })));
    let remote_b_for_snap = remote_b_id.clone();
    let template_for_b = template.clone();
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(move |ui| {
            ui.snapshot.update(|s| {
                let mut proj = template_for_b;
                proj.id = remote_b_for_snap.clone();
                proj.name = "Remote B Proj".into();
                s.projects.push(proj);
                s.client
                    .entity_hosts
                    .insert(remote_b_for_snap, "remote-b".into());
                s.client.host_summaries.insert(
                    "remote-b".into(),
                    canban_types::HostSummary {
                        transport_label: "tcp".into(),
                        endpoint_label: "remote-b".into(),
                        ..sim_host_summary(
                            "remote-b",
                            "Remote B",
                            false,
                            HostConnectionState::Connected {
                                rtt_ms: 15,
                                api_version: 1,
                                version: "0.1.0".into(),
                                platform: "linux".into(),
                            },
                            now_ms,
                        )
                    },
                );
            });
        }),
    )?;
    let remote_b_req = driver.lock().requests.pop_front().context(
        "snapshot arrival for remote-b must reactively trigger usage.status for remote-b",
    )?;
    ensure!(
        remote_b_req.0 == "usage.status" && remote_b_req.1["host_id"] == "remote-b",
        "unexpected post-snapshot remote-b usage RPC: {} {}",
        remote_b_req.0,
        remote_b_req.1
    );
    let _ = remote_b_req.2.send(Ok(json!({
        "readings": [],
        "busy": false,
        "updated_at": 4200,
        "error": null
    })));
    mounted.pump(&mut core, &clock);
    Ok(())
}

/// Regression: Desktop `snapshot_catchup_seq` (unified with Mobile's `pending_turn_skips_fetch_for_seq`)
/// must skip the single expected `+1` user-message echo while `local_highwater <= baseline_sequence`
/// and ACP is active, yet MUST trigger incremental `chat.messages.list` catchup when WS drops the
/// assistant reply `ChatDelta` and `app.state` advances to `last_sequence = N+2` with
/// `active_acp_state = None` while `pending_turns` is still armed.
pub(super) fn verify_desktop_missed_delta_catchup_during_pending_turn(
    world: &mut crate::world::SimWorld,
) -> Result<()> {
    use crate::ui_probe::{SimMountedTree, SimPropHandle, new_headless_core, sim_host_summary};
    use canban_types::{
        AcpSessionState, Bot, ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind,
        ChatThreadSummary, MAIN_BOT_ID, MAIN_THREAD_ID,
    };
    use nsh_core::{ApproxTextEngine, Core, element::Root, prelude::*};
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };
    use tokio::sync::oneshot;

    type DeskReq = (&'static str, Value, oneshot::Sender<Result<Value>>);
    type DeskAct = Box<dyn FnOnce(canban_ui::presenter::Ui) + Send>;

    #[derive(Default)]
    struct DeskCatchupDriverState {
        next: Option<DeskAct>,
        requests: VecDeque<DeskReq>,
        sent_log: Vec<(&'static str, Value)>,
    }
    type DeskCatchupDriver = SimPropHandle<DeskCatchupDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct DeskCatchupProbeProps {
        #[prop(default)]
        snapshot: Prop<Value>,
        #[prop(default)]
        now_ms: Prop<u64>,
        #[prop(default)]
        seed: Prop<u64>,
        #[prop(default)]
        driver: Prop<DeskCatchupDriver>,
    }

    #[component]
    fn DeskCatchupProbe(props: DeskCatchupProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let now_ms = props.now_ms.get_untracked();
        let driver = props.driver.get_untracked();
        let ui = canban_ui::presenter::Ui::with_clock(move || now_ms);
        let req_driver = driver.clone();
        ui.set_rpc_dispatcher(
            canban_types::deterministic_id_gen(props.seed.get_untracked()),
            move |method, params, _project| {
                let (tx, rx) = oneshot::channel();
                {
                    let mut guard = req_driver.lock();
                    guard.sent_log.push((method, params.clone()));
                    guard.requests.push_back((method, params, tx));
                }
                async move { rx.await? }
            },
        );
        let snapshot: Snapshot =
            serde_json::from_value(props.snapshot.get_untracked()).expect("desktop catchup snap");
        let mut runtimes = canban_ui::chats::state::AcpRuntimesState::fallback_preview();
        runtimes.loaded = true;
        batch(move || {
            ui.onboarded.set(true);
            ui.page.set("chats".into());
            ui.chats.selected_thread.set(MAIN_THREAD_ID.to_owned());
            ui.chats.acp_runtimes.set(runtimes);
            ui.snapshot.set(snapshot);
            ui.snapshot_ready.set(true);
        });
        canban_ui::chats::init(ui);
        view()
            .size_full()
            .relative()
            .child(canban_ui::chats::screen(ui))
            .child(
                view()
                    .absolute()
                    .label("__desk_catchup_act")
                    .on_press(move |_: &()| {
                        let action = driver
                            .lock()
                            .next
                            .take()
                            .expect("queued desktop catchup action");
                        action(ui);
                    }),
            )
    }

    let now_ms = world.now_ms();
    let thread_id = MAIN_THREAD_ID.to_owned();
    let main_bot: Bot = serde_json::from_value(json!({
        "id": MAIN_BOT_ID,
        "slug": "bot",
        "name": "Bot",
        "scope": "global",
        "acp_agent": "codex",
        "role_instruction": "Chief assistant",
        "enabled": true,
        "created_at": now_ms,
        "updated_at": now_ms,
    }))?;
    let main_thread: ChatThreadSummary = serde_json::from_value(json!({
        "id": thread_id,
        "owner": { "type": "bot", "bot_id": MAIN_BOT_ID },
        "bot_id": MAIN_BOT_ID,
        "acp_agent": "codex",
        "title": "Bot",
        "last_message_at": now_ms,
        "last_sequence": 10,
        "last_read_sequence": 10,
        "created_at": now_ms,
    }))?;
    let mut snap = Snapshot {
        bots: vec![main_bot],
        chat_threads: vec![main_thread],
        default_acp_agent: Some("codex".into()),
        ..Default::default()
    };
    snap.client.host_summaries.insert(
        "local".into(),
        sim_host_summary(
            "local",
            "Local",
            true,
            HostConnectionState::Connected {
                rtt_ms: 10,
                api_version: 1,
                version: "0.1.0".into(),
                platform: "linux".into(),
            },
            now_ms,
        ),
    );

    let make_msg = |seq: u64,
                    sender: &str,
                    sender_kind: ChatSenderKind,
                    text: &str,
                    req_key: Option<&str>|
     -> ChatMessage {
        ChatMessage {
            id: format!("desk-catchup-msg-{seq}"),
            thread_id: thread_id.clone(),
            sequence: seq,
            client_request_key: req_key.map(str::to_owned),
            sender_kind,
            sender_id: sender.to_owned(),
            profile_id: None,
            external_sender: None,
            parts: vec![ChatContentPart::Text {
                text: text.to_owned(),
            }],
            status: ChatMessageStatus::Completed,
            created_at: now_ms.saturating_sub((30 - seq) * 1_000),
            updated_at: now_ms.saturating_sub((30 - seq) * 1_000),
        }
    };

    let server_msgs: Arc<Mutex<Vec<ChatMessage>>> = Arc::new(Mutex::new(vec![make_msg(
        10,
        MAIN_BOT_ID,
        ChatSenderKind::Bot,
        "Desktop previous reply seq 10",
        None,
    )]));

    let (mut core, clock) = new_headless_core(1280.0, 800.0, now_ms);
    let driver = DeskCatchupDriver::new(DeskCatchupDriverState::default());
    let snap_val = serde_json::to_value(&snap)?;
    let cap = driver.clone();
    core.mount_root(&Root::new::<DeskCatchupProbe>(move || {
        DeskCatchupProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            seed: 2026_0202_u64.into(),
            driver: cap.clone().into(),
        }
    }));
    let mut mounted = SimMountedTree::default();
    mounted.pump(&mut core, &clock);

    let drain_rpcs = |driver: &DeskCatchupDriver, msgs_ref: &Arc<Mutex<Vec<ChatMessage>>>| {
        while let Some((method, params, tx)) = {
            let mut guard = driver.lock();
            guard.requests.pop_front()
        } {
            let resp = match method {
                "chat.messages.list" => {
                    let after = params
                        .get("after_sequence")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let list: Vec<ChatMessage> = msgs_ref
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|m| m.sequence > after)
                        .cloned()
                        .collect();
                    json!({ "messages": list, "has_more_before": false })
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
    let act = |core: &mut Core<ApproxTextEngine>,
               mounted: &mut SimMountedTree,
               f: DeskAct|
     -> Result<()> {
        driver.lock().next.replace(f);
        mounted.press(core, &clock, "__desk_catchup_act")
    };

    drain_rpcs(&driver, &server_msgs);
    mounted.pump(&mut core, &clock);
    ensure!(
        mounted.contains_text("Desktop previous reply seq 10"),
        "Desktop chat must render initial seq 10 message before pending turn"
    );

    // 1. Arm pending_turns at baseline_sequence=10 while local_highwater=10 and ACP is active.
    //    Advancing snapshot to last_sequence=11 (expected +1 user echo) must NOT trigger a
    //    redundant chat.messages.list fetch.
    driver.lock().sent_log.clear();
    let tid_skip = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            ui.chats.pending_turns.update(|m| {
                m.insert(
                    tid_skip.clone(),
                    canban_ui::chats::state::PendingTurnState {
                        started_at_ms: now_ms,
                        request_key: "desk-sync-req-11".to_owned(),
                        assistant_message_id: None,
                        baseline_sequence: 10,
                        is_native_steer: false,
                    },
                );
            });
            ui.snapshot.update(|s| {
                let t = s
                    .chat_threads
                    .iter_mut()
                    .find(|t| t.id == tid_skip)
                    .expect("main thread in desktop snapshot");
                t.last_sequence = 11;
                t.active_acp_state = Some(AcpSessionState::Running);
            });
        }),
    )?;
    mounted.pump(&mut core, &clock);
    ensure!(
        !driver
            .lock()
            .sent_log
            .iter()
            .any(|(m, _)| *m == "chat.messages.list"),
        "Desktop snapshot_catchup_seq must skip redundant fetch for expected baseline+1 user echo while ACP is active"
    );

    // 2. Local user msg (seq=11) lands locally (local_highwater=11) while pending_turns stays
    //    armed at baseline=10. Server completes assistant reply at seq=12, WS drops the ChatDelta,
    //    and app.state advances to last_sequence=12 with active_acp_state=None.
    let user_msg_11 = make_msg(
        11,
        "user",
        ChatSenderKind::User,
        "Desktop sent message seq 11",
        Some("desk-sync-req-11"),
    );
    let reply_msg_12 = make_msg(
        12,
        MAIN_BOT_ID,
        ChatSenderKind::Bot,
        "Desktop completed reply seq 12 after missed delta",
        None,
    );
    {
        let mut msgs = server_msgs.lock().unwrap();
        msgs.push(user_msg_11.clone());
        msgs.push(reply_msg_12);
    }
    driver.lock().sent_log.clear();
    let tid_catchup = thread_id.clone();
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            ui.chats.threads.update(|map| {
                let entry = map
                    .get_mut(&tid_catchup)
                    .expect("initialized thread cache entry");
                entry.messages.push(user_msg_11);
                entry.highwater_sequence = 11;
            });
            ui.snapshot.update(|s| {
                let t = s
                    .chat_threads
                    .iter_mut()
                    .find(|t| t.id == tid_catchup)
                    .expect("main thread in desktop snapshot");
                t.last_sequence = 12;
                t.active_acp_state = None;
            });
        }),
    )?;
    drain_rpcs(&driver, &server_msgs);
    mounted.pump(&mut core, &clock);

    ensure!(
        driver
            .lock()
            .sent_log
            .iter()
            .any(|(m, _)| *m == "chat.messages.list"),
        "Desktop must fetch chat.messages.list when summary_last_sequence=12 exceeds local_highwater=11 during pending_turns"
    );
    ensure!(
        mounted.contains_text("Desktop sent message seq 11")
            && mounted.contains_text("Desktop completed reply seq 12 after missed delta"),
        "Desktop must render both seq 11 user message and seq 12 assistant reply after missed-delta catchup"
    );
    let pending_remaining = Arc::new(Mutex::new(true));
    let pending_remaining_cb = Arc::clone(&pending_remaining);
    let tid_check = thread_id;
    act(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            *pending_remaining_cb.lock().unwrap() = ui
                .chats
                .pending_turns
                .with_untracked(|m| m.contains_key(&tid_check));
        }),
    )?;
    ensure!(
        !*pending_remaining.lock().unwrap(),
        "Desktop must clear pending_turns once missed-delta catchup reconciles seq 12 assistant reply"
    );

    Ok(())
}
