//! Mobile Chats machine/bot hierarchy, multi-host bots parity, new-conversation creation,
//! and board card creation DST verifiers.

use super::Mounted;
use crate::scenarios::ui_harness::MountedProbeSession;
use crate::trace::record_coverage_hit;
use crate::ui_probe::SimPropHandle;
use anyhow::{Context, Result, ensure};
use canban_types::{
    Bot, ChannelAccountStatus, ChannelAccountSummary, ChannelBinding, ChannelBindingKind,
    ChannelPlatform, ChannelPolicyConfig, ChatThread, ChatThreadSummary, ExternalChannelMeta,
    GLOBAL_PROJECT_ID, HostConnectionState, HostSummary, MAIN_BOT_ID, MAIN_THREAD_ID,
    PendingAction, PendingActionStatus, Project, ResourceRef, Snapshot, SourceTrust, ThreadOwner,
    bot_thread_id, qualify_host_id,
};
use canban_ui::{
    chats::state::AcpRuntimesState,
    mobile::{self, MobileRoute, MobileState, MobileTab},
    presenter::Ui,
};
use nsh_core::{ApproxTextEngine, Core, EventKind, EventPayload, element::Root, prelude::*};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::oneshot;

pub(super) fn verify_chats_badge_and_machine_hierarchy(
    now_ms: u64,
    template_project: &Project,
) -> Result<()> {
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
        selected_worktree_path: None,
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
pub(super) fn verify_mobile_multihost_bots_parity(now_ms: u64) -> Result<()> {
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
            selected_worktree_path: None,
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
    let snap_val = json!(active_snap);
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
        viewport_w,
        844.,
        now_ms,
        &Root::new::<MobileChatsListProbe>(move || MobileChatsListProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            search_query: String::new().into(),
        }),
    )
    .into_parts();
    let _clock = clock.enter();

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
    let long_snap_val = json!(long_host_snap);
    let (_core_long, mounted_long, _clock_long) = MountedProbeSession::mount_standard(
        viewport_w,
        844.,
        now_ms,
        &Root::new::<MobileChatsListProbe>(move || MobileChatsListProbeProps {
            snapshot: long_snap_val.clone().into(),
            now_ms: now_ms.into(),
            search_query: String::new().into(),
        }),
    )
    .into_parts();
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

pub(super) fn verify_mobile_chats_hierarchy_layout(
    now_ms: u64,
    template_project: &Project,
) -> Result<()> {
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
            selected_worktree_path: None,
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
    let snap_val = json!(snap);
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
        viewport_w,
        844.,
        now_ms,
        &Root::new::<MobileChatsListProbe>(move || MobileChatsListProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            search_query: String::new().into(),
        }),
    )
    .into_parts();
    let _clock = clock.enter();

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

pub(super) fn verify_mobile_new_conversation_flow(
    now_ms: u64,
    base_snapshot: &Snapshot,
) -> Result<()> {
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

    let driver = NewConvDriver::default();
    let snap_val = json!(snap);
    let probe_driver = driver.clone();
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
        412.,
        915.,
        now_ms,
        &Root::new::<MobileNewConvProbe>(move || MobileNewConvProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            driver: probe_driver.clone().into(),
        }),
    )
    .into_parts();
    let _clock = clock.enter();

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
        selected_worktree_path: None,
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
        selected_worktree_path: None,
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
        selected_worktree_path: None,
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
        selected_worktree_path: None,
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

pub(super) fn verify_mobile_create_card_flow(now_ms: u64, base_snapshot: &Snapshot) -> Result<()> {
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
    let _rt = runtime.enter();
    let driver = BoardCreateDriver::default();
    let cap = driver.clone();
    let snap_val = json!(snap);
    let pid_a = proj_a.id.clone();
    let pid_a_prop = pid_a.clone();
    let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
        412.,
        915.,
        now_ms,
        &Root::new::<MobileBoardCreateProbe>(move || MobileBoardCreateProbeProps {
            snapshot: snap_val.clone().into(),
            now_ms: now_ms.into(),
            project_id: pid_a_prop.clone().into(),
            driver: cap.clone().into(),
        }),
    )
    .into_parts();
    let _time = clock.enter();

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
