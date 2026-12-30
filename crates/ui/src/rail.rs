//! Unified 240px single workspace sidebar, shared by desktop shell and Gallery.
//!
//! Replaces the legacy 56pt icon rail + 224pt inner chats sidebar with one persistent,
//! collapsible (`⌘\`) workspace sidebar:
//! - Top: Unified `[🔍 Search…  ⌘K]` bar (opens Quick Open)
//! - Body: `BOTS [+]` (default `Bot` + user Bots + platform badges + nested `#group` threads),
//!   and `Machine -> General [+] + Projects [▦] [⑂] [+]` + nested conversations
//! - Footer (36pt): `Schedules (N)` + `Archive` + `Insights` + `Updates` + `Settings`

use crate::chats::state::{self, AcpRuntimesState, MachineChatGroup, ProjectedBot};
use crate::presenter::*;
use canban_types::{AcpSessionState, ChannelAccountStatus, ChannelPlatform, HostConnectionState};
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

pub const WORKSPACE_SIDEBAR_WIDTH: f32 = 240.;

#[cfg(target_os = "macos")]
const SIDEBAR_TOGGLE_KEY: &str = "mod+\\";
#[cfg(not(target_os = "macos"))]
const SIDEBAR_TOGGLE_KEY: &str = "ctrl+\\";

/// Unified single-slot sidebar status indicator for Bots, Conversations, External Groups,
/// Tasks, and Merge Batches.
///
/// Mutually exclusive priority (highest wins):
/// `Failed > Permission > Thinking > Replied > Idle`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThreadIndicator {
    /// No active turn, no unread reply, and no error or approval block.
    Idle,
    /// Agent finished at least one unread reply: steady `SUCCESS` dot.
    Replied,
    /// Agent is actively starting/running/thinking: `ACCENT` breathing dot.
    Thinking,
    /// Waiting on human permission or open approval action: `ATTENTION` shield icon.
    Permission { tooltip: String },
    /// Failed turn, workflow error, or merge conflict: `DANGER` alert icon.
    Failed { tooltip: String },
}

/// Pure priority resolver for a sidebar thread's single-slot status indicator.
pub fn resolve_thread_indicator(
    snap: &canban_types::Snapshot,
    thread: Option<&canban_types::ChatThreadSummary>,
    thread_id: &str,
    include_global_actions: bool,
    extra_thinking: bool,
    extra_attention: Option<String>,
) -> ThreadIndicator {
    // 1. Failed (DANGER): unread turn failure or failure-class task/merge-batch attention.
    if let Some(t) = thread
        && t.has_unread_error
    {
        let tooltip = t
            .last_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "Turn failed".to_owned());
        return ThreadIndicator::Failed { tooltip };
    }
    if let Some(ref reason) = extra_attention
        && crate::components::activity::task_attention_color(reason) == DANGER
    {
        return ThreadIndicator::Failed {
            tooltip: reason.clone(),
        };
    }

    // 2. Permission / Needs Action (ATTENTION): waiting_permission (parent or child orchestration),
    //    open PendingAction, or non-danger task/merge-batch attention (blocked / human review / paused).
    let orch_waiting_permission = thread
        .and_then(|t| t.active_orchestration.as_ref())
        .is_some_and(|b| b.waiting_permission_count > 0);
    let waiting_permission = orch_waiting_permission
        || thread.and_then(|t| t.active_acp_state) == Some(AcpSessionState::WaitingPermission)
        || snap
            .acp_sessions
            .iter()
            .any(|s| s.thread_id == thread_id && s.state == AcpSessionState::WaitingPermission);
    let thread_host = snap.host_of(thread_id);
    let open_action = snap.pending_actions.iter().find(|a| {
        a.status.is_open()
            && (a.thread_id == thread_id
                || (include_global_actions
                    && state::pending_action_host(snap, a) == thread_host
                    && (a.kind == "channel_pairing"
                        || a.thread_id.trim().is_empty()
                        || state::is_main_thread_id(&a.thread_id))))
    });
    if waiting_permission || open_action.is_some() {
        let tooltip = open_action
            .map(|a| a.title.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "Approval required".to_owned());
        return ThreadIndicator::Permission { tooltip };
    }
    if let Some(reason) = extra_attention {
        return ThreadIndicator::Permission { tooltip: reason };
    }

    // 3. Thinking / Running (ACCENT breathing dot) — primary session turn state ONLY.
    //    Background swarm workers and subagents are surfaced independently via their
    //    compact numeric counter so they never mask a primary Replied / Idle state.
    let thinking = extra_thinking
        || matches!(
            thread.and_then(|t| t.active_acp_state),
            Some(AcpSessionState::Starting | AcpSessionState::Running)
        )
        || snap.acp_sessions.iter().any(|s| {
            s.thread_id == thread_id
                && matches!(
                    s.state,
                    AcpSessionState::Starting | AcpSessionState::Running
                )
        });
    if thinking {
        return ThreadIndicator::Thinking;
    }

    // 4. Replied / Unread (SUCCESS solid dot).
    if thread.is_some_and(|t| t.unread_count > 0) {
        return ThreadIndicator::Replied;
    }

    // 5. Idle / Read.
    ThreadIndicator::Idle
}

/// Host-scoped single-slot status indicator resolver for Bot rows (`primary` and `other_host_bots`).
/// Strictly scopes `pending_actions` via `state::pending_action_matches_bot` so approvals/pairings
/// on one host never bleed onto another host's `main` bot.
pub fn resolve_bot_thread_indicator(
    snap: &canban_types::Snapshot,
    thread: Option<&canban_types::ChatThreadSummary>,
    host_id: &str,
    bare_bot_id: &str,
    thread_id: &str,
    is_main: bool,
) -> ThreadIndicator {
    if let Some(t) = thread
        && t.has_unread_error
    {
        let tooltip = t
            .last_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "Turn failed".to_owned());
        return ThreadIndicator::Failed { tooltip };
    }

    let orch_waiting_permission = thread
        .and_then(|t| t.active_orchestration.as_ref())
        .is_some_and(|b| b.waiting_permission_count > 0);
    let waiting_permission = orch_waiting_permission
        || thread.and_then(|t| t.active_acp_state) == Some(AcpSessionState::WaitingPermission)
        || snap
            .acp_sessions
            .iter()
            .any(|s| s.thread_id == thread_id && s.state == AcpSessionState::WaitingPermission);
    let open_action = snap.pending_actions.iter().find(|a| {
        state::pending_action_matches_bot(snap, a, host_id, bare_bot_id, thread_id, is_main)
    });
    if waiting_permission || open_action.is_some() {
        let tooltip = open_action
            .map(|a| a.title.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "Approval required".to_owned());
        return ThreadIndicator::Permission { tooltip };
    }

    let thinking = matches!(
        thread.and_then(|t| t.active_acp_state),
        Some(AcpSessionState::Starting | AcpSessionState::Running)
    ) || snap.acp_sessions.iter().any(|s| {
        s.thread_id == thread_id
            && matches!(
                s.state,
                AcpSessionState::Starting | AcpSessionState::Running
            )
    });
    if thinking {
        return ThreadIndicator::Thinking;
    }

    if thread.is_some_and(|t| t.unread_count > 0) {
        return ThreadIndicator::Replied;
    }

    ThreadIndicator::Idle
}

fn render_thread_indicator(indicator: ThreadIndicator) -> Option<View> {
    match indicator {
        ThreadIndicator::Idle => None,
        ThreadIndicator::Replied => Some(
            view()
                .key("thread-indicator-replied")
                .w(px(14.))
                .h(px(14.))
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .label("New reply")
                .tooltip(hint_tooltip("New reply").placement(Placement::Right))
                .child(status_dot(SUCCESS)),
        ),
        ThreadIndicator::Thinking => Some(
            view()
                .key("thread-indicator-thinking")
                .w(px(14.))
                .h(px(14.))
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .label("Thinking")
                .tooltip(hint_tooltip("Thinking").placement(Placement::Right))
                .child(live_dot(ACCENT)),
        ),
        ThreadIndicator::Permission { tooltip } => {
            let a11y = tooltip.clone();
            Some(
                view()
                    .key("thread-indicator-permission")
                    .w(px(14.))
                    .h(px(14.))
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .label(a11y)
                    .tooltip(hint_tooltip(tooltip).placement(Placement::Right))
                    .child(
                        icon_tinted(Icon::ShieldAlert, ATTENTION)
                            .w(px(12.5))
                            .h(px(12.5)),
                    ),
            )
        }
        ThreadIndicator::Failed { tooltip } => {
            let a11y = tooltip.clone();
            Some(
                view()
                    .key("thread-indicator-failed")
                    .w(px(14.))
                    .h(px(14.))
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .label(a11y)
                    .tooltip(hint_tooltip(tooltip).placement(Placement::Right))
                    .child(
                        icon_tinted(Icon::TriangleAlert, DANGER)
                            .w(px(12.5))
                            .h(px(12.5)),
                    ),
            )
        }
    }
}

fn compact_sidebar_age(now_ms: u64, ts: u64) -> Option<String> {
    (ts > 0).then(|| crate::components::activity::compact_duration(now_ms.saturating_sub(ts)))
}

fn render_thread_trailing(
    age: Option<String>,
    orchestration_counter: Option<String>,
    indicator: ThreadIndicator,
    mutating: Option<Memo<bool>>,
) -> View {
    let mut strip = view().flex_row().items_center().gap_1().flex_shrink_0();
    if let Some(age) = age.filter(|s| !s.is_empty()) {
        strip = strip.child(
            muted(age)
                .font_family(MONO_FONT)
                .text_size(px(10.))
                .tabular_nums()
                .flex_shrink_0(),
        );
    }
    if let Some(counter) = orchestration_counter.filter(|s| !s.is_empty()) {
        strip = strip.child(
            muted(counter)
                .font_family(MONO_FONT)
                .text_size(px(10.5))
                .tabular_nums()
                .flex_shrink_0(),
        );
    }
    let dot_slot = if let Some(ind) = render_thread_indicator(indicator) {
        ind
    } else if let Some(mutating) = mutating {
        view()
            .w(px(14.))
            .h(px(14.))
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .child(when(move || mutating.get(), || live_dot(MUTED)))
    } else {
        view().w(px(14.)).h(px(14.)).flex_shrink_0()
    };
    strip.child(dot_slot)
}

#[derive(Clone, PartialEq, Eq)]
struct PlatformBadge {
    platform: ChannelPlatform,
    status: ChannelAccountStatus,
}

#[derive(Clone, PartialEq, Eq)]
struct ExternalGroupRow {
    thread_id: String,
    title: String,
    indicator: ThreadIndicator,
    orchestration_counter: Option<String>,
    last_activity_at: u64,
}

#[derive(Clone, PartialEq, Eq)]
struct BotRow {
    bot_id: String,
    thread_id: String,
    display_name: String,
    host_id: String,
    host_name: String,
    host_offline: bool,
    is_multi_host: bool,
    acp_agent: String,
    is_main: bool,
    enabled: bool,
    selected: bool,
    indicator: ThreadIndicator,
    orchestration_counter: Option<String>,
    last_activity_at: u64,
    platforms: Vec<PlatformBadge>,
    groups: Vec<ExternalGroupRow>,
}

#[derive(Clone, PartialEq, Eq)]
struct ConversationRow {
    thread_id: String,
    title: String,
    card_id: Option<String>,
    card_number: Option<u64>,
    is_merge_batch: bool,
    indicator: ThreadIndicator,
    orchestration_counter: Option<String>,
    created_at: u64,
    last_activity_at: u64,
}

fn compare_conversation_rows(a: &ConversationRow, b: &ConversationRow) -> std::cmp::Ordering {
    b.created_at
        .cmp(&a.created_at)
        .then_with(|| a.thread_id.cmp(&b.thread_id))
}

fn archive_task_conversation(ui: Ui, card_id: &str) {
    crate::card_actions::archive(ui.focused_pane(), card_id);
}

#[derive(Clone, PartialEq, Eq)]
struct GeneralRow {
    scope_id: String,
    creating: bool,
    conversations: Vec<ConversationRow>,
}

#[derive(Clone, PartialEq, Eq)]
struct ProjectRow {
    project_id: String,
    name: String,
    repo_backed: bool,
    pending_review_count: usize,
    creating: bool,
    autopilot: Option<(String, Tone, String)>,
    conversations: Vec<ConversationRow>,
}

#[derive(Clone, PartialEq, Eq)]
struct WorkspaceSidebarModel {
    is_multi_host: bool,
    bots: Vec<BotRow>,
    other_host_bots: Vec<BotRow>,
    machines: Vec<MachineChatGroup<GeneralRow, ProjectRow>>,
    active_page: String,
    active_project: String,
    selected_thread: String,
}

fn platform_icon_color(st: ChannelAccountStatus) -> ThemeColor {
    match st {
        ChannelAccountStatus::Connected => ACCENT,
        ChannelAccountStatus::Connecting | ChannelAccountStatus::RateLimited => ATTENTION,
        ChannelAccountStatus::AuthError => DANGER,
        ChannelAccountStatus::Disconnected => MUTED,
    }
}

fn build_external_group_row(
    snap: &canban_types::Snapshot,
    t: &canban_types::ChatThreadSummary,
) -> ExternalGroupRow {
    let title = t
        .external_channel
        .as_ref()
        .and_then(|ext| ext.chat_title.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if t.title.trim().is_empty() {
                "External chat".to_owned()
            } else {
                t.title.clone()
            }
        });
    let indicator = resolve_thread_indicator(snap, Some(t), &t.id, false, false, None);
    let orchestration_counter = crate::chats::orchestration::format_thread_orchestration_counter(
        t.active_orchestration.as_ref(),
    );
    ExternalGroupRow {
        thread_id: t.id.clone(),
        title,
        indicator,
        orchestration_counter,
        last_activity_at: if t.last_message_at > 0 {
            t.last_message_at
        } else {
            t.created_at
        },
    }
}

fn build_workspace_sidebar_model(ui: Ui) -> WorkspaceSidebarModel {
    let pane = ui.focused_pane();
    let active_page = pane.page.get();
    let active_project = pane.project.get();
    let selected_thread = pane.chats.selected_thread.get();
    let hosts = ui.hosts.get();
    let runtimes = ui.chats.acp_runtimes.get();
    let runtimes_by_host = ui.chats.acp_runtimes_by_host.get();
    let empty_runtimes = AcpRuntimesState::default();
    let creating_scopes = state::creating_conversation_scopes(ui);
    let st_review = pane.review_state;
    let _draft_rev = st_review.draft_store_revision.get();
    let active_draft_scope = st_review.active_draft_scope.get();
    let active_draft_len = st_review.pending_comments.with(Vec::len);

    ui.snapshot.with(|snap| {
        let on_chats = active_page == "chats";
        let projection = state::collect_multihost_bots(snap, &hosts, &selected_thread);
        let is_multi_host = projection.is_multi_host;
        let operating_host = projection.operating_host.clone();

        // Collect all non-archived external channel threads once; match them strictly by
        // `(host_id, bare_bot_id)` using `state::external_thread_matches_bot`.
        let ext_threads: Vec<&canban_types::ChatThreadSummary> = snap
            .chat_threads
            .iter()
            .filter(|t| !t.archived && t.external_channel.is_some())
            .collect();
        let mut matched_ext_ids: BTreeSet<String> = BTreeSet::new();

        let build_bot_row = |pb: ProjectedBot, matched_ext_ids: &mut BTreeSet<String>| -> BotRow {
            let thread = snap.chat_threads.iter().find(|t| t.id == pb.thread_id);
            let indicator = if pb.bot.enabled {
                resolve_bot_thread_indicator(
                    snap,
                    thread,
                    &pb.host_id,
                    &pb.bare_bot_id,
                    &pb.thread_id,
                    pb.is_main,
                )
            } else {
                ThreadIndicator::Idle
            };

            // Host-scoped platform status badges from bound channel accounts or default_bot_id.
            let mut seen_acc = BTreeSet::new();
            let mut platforms = Vec::new();
            for bind in &snap.channel_bindings {
                if !bind.enabled {
                    continue;
                }
                if state::channel_binding_matches_bot(snap, bind, &pb.host_id, &pb.bare_bot_id)
                    && seen_acc.insert(bind.account_id.clone())
                    && let Some(acc) = snap.channel_accounts.iter().find(|a| {
                        a.id == bind.account_id
                            && state::channel_account_belongs_to_host(snap, a, &pb.host_id)
                    })
                {
                    platforms.push(PlatformBadge {
                        platform: acc.platform,
                        status: acc.status,
                    });
                }
            }
            for acc in &snap.channel_accounts {
                if !acc.enabled {
                    continue;
                }
                if state::channel_account_matches_bot(snap, acc, &pb.host_id, &pb.bare_bot_id)
                    && seen_acc.insert(acc.id.clone())
                {
                    platforms.push(PlatformBadge {
                        platform: acc.platform,
                        status: acc.status,
                    });
                }
            }

            // Host-scoped nested external channel groups bound to this bot.
            let mut groups = Vec::new();
            for t in &ext_threads {
                if state::external_thread_matches_bot(snap, t, &pb.host_id, &pb.bare_bot_id) {
                    matched_ext_ids.insert(t.id.clone());
                    groups.push(build_external_group_row(snap, t));
                }
            }

            let orchestration_counter = if pb.bot.enabled {
                crate::chats::orchestration::format_thread_orchestration_counter(
                    thread.and_then(|t| t.active_orchestration.as_ref()),
                )
            } else {
                None
            };

            let host_rt = runtimes_by_host.get(&pb.host_id).unwrap_or_else(|| {
                if pb.host_id == operating_host || pb.host_id == "local" {
                    &runtimes
                } else {
                    &empty_runtimes
                }
            });
            let selected = on_chats
                && state::thread_matches_bot(
                    snap,
                    &selected_thread,
                    &pb.thread_id,
                    &pb.host_id,
                    pb.is_main,
                );

            BotRow {
                bot_id: pb.bot_id,
                thread_id: pb.thread_id,
                display_name: pb.display_name,
                host_id: pb.host_id,
                host_name: pb.host_name,
                host_offline: pb.host_offline,
                is_multi_host,
                acp_agent: state::bot_effective_acp_agent(&pb.bot, host_rt),
                is_main: pb.is_main,
                enabled: pb.bot.enabled,
                selected,
                indicator,
                orchestration_counter,
                last_activity_at: thread.map(|t| t.last_message_at).unwrap_or(0),
                platforms,
                groups,
            }
        };

        let mut bots: Vec<BotRow> = projection
            .primary
            .into_iter()
            .map(|pb| build_bot_row(pb, &mut matched_ext_ids))
            .collect();
        let mut other_host_bots: Vec<BotRow> = projection
            .other_host_bots
            .into_iter()
            .map(|pb| build_bot_row(pb, &mut matched_ext_ids))
            .collect();

        if bots.is_empty() && other_host_bots.is_empty() {
            let main_tid = state::find_main_thread_id_for_host(snap, &operating_host);
            let main_thread = snap.chat_threads.iter().find(|t| t.id == main_tid);
            let main_counter = crate::chats::orchestration::format_thread_orchestration_counter(
                main_thread.and_then(|t| t.active_orchestration.as_ref()),
            );
            let host_name = state::resolve_host_display_name(snap, &hosts, &operating_host);
            let host_offline = state::is_host_offline(snap, &hosts, &operating_host);
            let selected = on_chats
                && state::thread_matches_bot(
                    snap,
                    &selected_thread,
                    &main_tid,
                    &operating_host,
                    true,
                );
            bots.push(BotRow {
                bot_id: "main".to_owned(),
                thread_id: main_tid.clone(),
                display_name: "Bot".to_owned(),
                host_id: operating_host.clone(),
                host_name,
                host_offline,
                is_multi_host,
                acp_agent: if runtimes.default_acp_agent.trim().is_empty() {
                    "agy".to_owned()
                } else {
                    runtimes.default_acp_agent.clone()
                },
                is_main: true,
                enabled: true,
                selected,
                indicator: resolve_bot_thread_indicator(
                    snap,
                    main_thread,
                    &operating_host,
                    "main",
                    &main_tid,
                    true,
                ),
                orchestration_counter: main_counter,
                last_activity_at: main_thread.map(|t| t.last_message_at).unwrap_or(0),
                platforms: Vec::new(),
                groups: Vec::new(),
            });
        }

        // Attach any leftover unmatched external groups ONLY to the same host's main bot,
        // never across hosts.
        for t in &ext_threads {
            if matched_ext_ids.contains(&t.id) {
                continue;
            }
            let thread_host = if let Some(th) = snap.client.resolve_host(&t.id) {
                th
            } else if let Some(ext) = t.external_channel.as_ref() {
                snap.host_of(&ext.bound_bot_id)
            } else {
                "local"
            };
            let row = build_external_group_row(snap, t);
            if let Some(target_bot) = bots
                .iter_mut()
                .find(|b| b.is_main && b.host_id == thread_host)
                .or_else(|| {
                    other_host_bots
                        .iter_mut()
                        .find(|b| b.is_main && b.host_id == thread_host)
                })
            {
                target_bot.groups.push(row);
            }
        }

        // Collect per-host General & Project conversations alongside active non-archived Task conversations.
        let mut general_by_host: BTreeMap<String, Vec<ConversationRow>> = BTreeMap::new();
        let mut convs_by_project: BTreeMap<String, Vec<ConversationRow>> = BTreeMap::new();
        for t in &snap.chat_threads {
            if t.archived {
                continue;
            }
            if t.owner.is_conversation() {
                let Some(pid) = state::conversation_project_id(t) else {
                    continue;
                };
                let title = if t.title.trim().is_empty() {
                    "New conversation".to_owned()
                } else {
                    t.title.clone()
                };
                let row = ConversationRow {
                    thread_id: t.id.clone(),
                    title,
                    card_id: None,
                    card_number: None,
                    is_merge_batch: false,
                    indicator: resolve_thread_indicator(snap, Some(t), &t.id, false, false, None),
                    orchestration_counter:
                        crate::chats::orchestration::format_thread_orchestration_counter(
                            t.active_orchestration.as_ref(),
                        ),
                    created_at: t.created_at,
                    last_activity_at: if t.last_message_at > 0 {
                        t.last_message_at
                    } else {
                        t.created_at
                    },
                };
                if state::is_global_project(&pid) {
                    general_by_host
                        .entry(snap.host_of(&t.id).to_owned())
                        .or_default()
                        .push(row);
                } else {
                    convs_by_project.entry(pid).or_default().push(row);
                }
                continue;
            }

            let is_merge_batch = matches!(
                &t.owner,
                canban_types::ThreadOwner::Resource(r) if r.kind == "merge_batch"
            ) || state::strip_host_prefix(&t.id)
                .starts_with("thread:merge_batch:");
            if is_merge_batch {
                let batch_opt = match &t.owner {
                    canban_types::ThreadOwner::Resource(r) if r.kind == "merge_batch" => snap
                        .merge_batches
                        .iter()
                        .find(|b| b.id == r.id || b.thread_id.as_deref() == Some(t.id.as_str())),
                    _ => snap
                        .merge_batches
                        .iter()
                        .find(|b| b.thread_id.as_deref() == Some(t.id.as_str())),
                };
                let pid_opt = batch_opt
                    .map(|b| b.project_id.clone())
                    .or_else(|| match &t.owner {
                        canban_types::ThreadOwner::Resource(r) => r.scope_id.clone(),
                        _ => None,
                    })
                    .or_else(|| t.scope_id.clone())
                    .filter(|s| !s.trim().is_empty() && !state::is_global_project(s));
                let batch_running =
                    batch_opt.is_some_and(|b| matches!(b.state.as_str(), "queued" | "running"));
                let attention_tooltip = batch_opt.and_then(|b| {
                    if matches!(b.state.as_str(), "failed" | "blocked") {
                        b.error
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| Some(format!("Merge batch {}", b.state)))
                    } else if b.active() && b.failure_kind.is_some() {
                        match b.failure_kind.as_deref() {
                            Some("conflict") => Some("Merge conflict in batch".to_owned()),
                            Some("test_failure") => Some("Batch tests failed".to_owned()),
                            _ => b.error.clone(),
                        }
                    } else {
                        None
                    }
                });
                let title = if !t.title.trim().is_empty() {
                    t.title.clone()
                } else if let Some(b) = batch_opt {
                    let nums = b
                        .items
                        .iter()
                        .filter(|i| !i.evicted)
                        .map(|i| format!("#{}", i.card_number))
                        .collect::<Vec<_>>()
                        .join(", ");
                    if nums.is_empty() {
                        format!("Merge batch ({})", b.short_id())
                    } else {
                        format!("Merge batch ({nums})")
                    }
                } else {
                    "Merge batch".to_owned()
                };
                let row = ConversationRow {
                    thread_id: t.id.clone(),
                    title,
                    card_id: None,
                    card_number: None,
                    is_merge_batch: true,
                    indicator: resolve_thread_indicator(
                        snap,
                        Some(t),
                        &t.id,
                        false,
                        batch_running,
                        attention_tooltip,
                    ),
                    orchestration_counter:
                        crate::chats::orchestration::format_thread_orchestration_counter(
                            t.active_orchestration.as_ref(),
                        ),
                    created_at: t.created_at,
                    last_activity_at: if t.last_message_at > 0 {
                        t.last_message_at
                    } else {
                        t.created_at
                    },
                };
                if let Some(pid) = pid_opt {
                    convs_by_project.entry(pid).or_default().push(row);
                } else {
                    let th = snap.host_of(&t.id);
                    let host = if th == "local" {
                        batch_opt.map(|b| snap.host_of(&b.id)).unwrap_or(th)
                    } else {
                        th
                    };
                    general_by_host
                        .entry(host.to_owned())
                        .or_default()
                        .push(row);
                }
                continue;
            }

            let is_card_thread = matches!(
                &t.owner,
                canban_types::ThreadOwner::Resource(r) if r.kind == "card"
            ) || state::strip_host_prefix(&t.id).starts_with("thread:card:");
            if !is_card_thread {
                continue;
            }
            let active_session = t.active_acp_state.is_some_and(AcpSessionState::is_active)
                || snap
                    .acp_sessions
                    .iter()
                    .any(|s| s.thread_id == t.id && s.state.is_active());
            if !(active_session
                || t.unread_count > 0
                || t.has_unread_error
                || t.last_message_at > 0)
            {
                continue;
            }
            let Some(card) = state::card_for_thread(snap, &t.id) else {
                continue;
            };
            if card.archived_at.is_some() || card.removed_at.is_some() {
                continue;
            }
            let title = if !card.title.trim().is_empty() {
                card.title.clone()
            } else if !t.title.trim().is_empty() {
                t.title.clone()
            } else {
                format!("Task #{}", card.number)
            };
            let task_attention = crate::components::activity::task_needs_attention(snap, card);
            let row = ConversationRow {
                thread_id: t.id.clone(),
                title,
                card_id: Some(card.id.clone()),
                card_number: Some(card.number),
                is_merge_batch: false,
                indicator: resolve_thread_indicator(
                    snap,
                    Some(t),
                    &t.id,
                    false,
                    false,
                    task_attention,
                ),
                orchestration_counter:
                    crate::chats::orchestration::format_thread_orchestration_counter(
                        t.active_orchestration.as_ref(),
                    ),
                created_at: t.created_at,
                last_activity_at: if t.last_message_at > 0 {
                    t.last_message_at
                } else {
                    t.created_at
                },
            };
            if card.project_id.trim().is_empty() || state::is_global_project(&card.project_id) {
                let th = snap.host_of(&t.id);
                let host = if th == "local" {
                    snap.card_host(&card.id)
                } else {
                    th
                };
                general_by_host
                    .entry(host.to_owned())
                    .or_default()
                    .push(row);
            } else {
                convs_by_project
                    .entry(card.project_id.clone())
                    .or_default()
                    .push(row);
            }
        }
        for list in general_by_host.values_mut() {
            list.sort_by(compare_conversation_rows);
        }
        for list in convs_by_project.values_mut() {
            list.sort_by(compare_conversation_rows);
        }

        let mut extra_host_ids: Vec<String> = general_by_host.keys().cloned().collect();
        for scope in &creating_scopes {
            if state::is_global_project(scope)
                && let Some((host, _)) = canban_types::split_qualified_host_id(scope)
                && !host.trim().is_empty()
            {
                extra_host_ids.push(host.trim().to_owned());
            }
        }

        let machines = state::group_chat_machines(
            snap,
            &hosts,
            extra_host_ids,
            |host_id, _machine_name| {
                let scope_id = state::general_scope_for_host(host_id);
                let conversations = general_by_host.remove(host_id).unwrap_or_default();
                Some(GeneralRow {
                    creating: creating_scopes.contains(&scope_id),
                    scope_id,
                    conversations,
                })
            },
            |project, _machine_name| {
                let mut convs = convs_by_project.remove(&project.id).unwrap_or_default();
                let bare = state::strip_host_prefix(&project.id);
                if bare != project.id
                    && let Some(extra) = convs_by_project.remove(bare)
                {
                    convs.extend(extra);
                    convs.sort_by(compare_conversation_rows);
                }
                let repo_backed = !project.directory.trim().is_empty()
                    || project.github.is_some()
                    || project.detected_github.is_some();
                let host = snap.project_host(&project.id);
                let pending_review_count = if repo_backed {
                    st_review.draft_store.with(|store| {
                        crate::review::model::rail_pending_count_pure(
                            active_draft_scope.as_ref(),
                            active_draft_len,
                            store,
                            host,
                            &project.id,
                            &active_page,
                        )
                    })
                } else {
                    0
                };
                let autopilot = crate::autopilot::autopilot_for_project(snap, &project.id)
                    .filter(|ap| {
                        ap.status != canban_types::AutopilotStatus::Off
                            || snap.chat_threads.iter().any(|t| t.id == ap.thread_id)
                    })
                    .map(|ap| {
                        (
                            ap.thread_id.clone(),
                            crate::autopilot::autopilot_tone(ap.status, ap.pause_reason),
                            crate::autopilot::autopilot_sidebar_badge(ap),
                        )
                    });
                Some(ProjectRow {
                    project_id: project.id.clone(),
                    name: project.name.clone(),
                    repo_backed,
                    pending_review_count,
                    creating: creating_scopes.contains(&project.id),
                    autopilot,
                    conversations: convs,
                })
            },
        );

        WorkspaceSidebarModel {
            is_multi_host,
            bots,
            other_host_bots,
            machines,
            active_page,
            active_project,
            selected_thread,
        }
    })
}

pub fn sidebar(ui: Ui) -> impl IntoElement {
    // Global `⌘\` / `Ctrl+\` toggle shortcut works across all workspace pages.
    effect(move || {
        let active = !ui.overlays.quick_open.get()
            && ui.utility_bar.popup.get().is_empty()
            && !ui.chats.popovers.rename_conv_open.get();
        if !active {
            return;
        }
        on_key_with(
            SIDEBAR_TOGGLE_KEY,
            KeyOptions {
                when: nsh_core::keymap::When::Always,
                over_focused: nsh_core::keymap::OverFocused::Always,
                ..Default::default()
            },
            move |_| state::toggle_sidebar(ui),
        );
    });

    let open = computed(move || !ui.chats.sidebar_collapsed.get());
    let presence = canban_ui_kit::motion::Presence::new(open);
    when(
        move || presence.mounted.get(),
        move || sidebar_body(ui, presence),
    )
}

fn sidebar_body(ui: Ui, presence: canban_ui_kit::motion::Presence) -> impl IntoElement {
    let model = computed(move || build_workspace_sidebar_model(ui));
    let other_bots_expanded = signal(false);

    let search_bar = view()
        .w_full()
        .flex_shrink_0()
        .px_2()
        .py_1p5()
        .border_b_1()
        .border_color(BORDER)
        .child(
            press_target()
                .w_full()
                .h(px(28.))
                .px_2()
                .rounded(px(RADIUS_MD))
                .bg(INSET)
                .hover(|s| s.bg(SELECTED))
                .focus(|s| s.border_1().border_color(ACCENT))
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1p5()
                .accessibility_label("Search workspace")
                .on_press(move |_: &()| {
                    ui.focused_pane().show_search(false);
                })
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .min_w(px(0.))
                        .child(
                            icon_tinted(Icon::Search, MUTED)
                                .w(px(13.))
                                .h(px(13.))
                                .flex_shrink_0(),
                        )
                        .child(muted("Search…").text_size(px(12.)).truncate()),
                )
                .child(
                    muted(crate::commands::shortcuts::QUICK_OPEN_DISPLAY)
                        .font_family(MONO_FONT)
                        .text_size(px(10.5))
                        .flex_shrink_0(),
                ),
        );

    let footer = view()
        .h(px(36.))
        .w_full()
        .flex_shrink_0()
        .px_2()
        .border_t_1()
        .border_color(BORDER)
        .bg(SURFACE)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1()
        .child({
            let active = computed(move || ui.focused_pane().page.get() == "schedules");
            let count = computed(move || crate::schedules::attention_count(ui));
            press_target()
                .h(px(26.))
                .px_1p5()
                .rounded(px(RADIUS_MD))
                .bg(move || if active.get() { INSET } else { CLEAR })
                .hover(|s| s.bg(INSET))
                .flex_row()
                .items_center()
                .gap_1()
                .accessibility_label("Schedules")
                .on_press(move |_: &()| {
                    crate::schedules::open(ui.focused_pane(), None, None);
                })
                .child(
                    icon_tinted(
                        Icon::Clock,
                        move || {
                            if active.get() { ACCENT } else { MUTED }
                        },
                    )
                    .w(px(13.))
                    .h(px(13.))
                    .flex_shrink_0(),
                )
                .child(
                    label("Schedules")
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || if active.get() { TEXT } else { MUTED }),
                )
                .child(when(
                    move || count.get() > 0,
                    move || status(move || count.get().to_string(), Tone::Attention),
                ))
        })
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_0p5()
                .flex_shrink_0()
                .child(footer_icon_btn(
                    Icon::Archive,
                    "Archive",
                    move || ui.focused_pane().page.get() == "archive",
                    move || crate::archive::open_conversations(ui.focused_pane()),
                ))
                .child(footer_icon_btn(
                    Icon::Insights,
                    "Insights",
                    move || ui.focused_pane().page.get() == "insights",
                    move || ui.focused_pane().navigate("insights"),
                ))
                .child(crate::updates::rail(ui))
                .child(footer_icon_btn(
                    Icon::Settings,
                    "Settings",
                    move || ui.focused_pane().page.get() == "settings",
                    move || {
                        crate::utilities::close(ui);
                        ui.focused_pane().navigate("settings");
                    },
                )),
        );

    view()
        .element_ref(&presence.region)
        .bind_opacity(&presence.opacity)
        .w(px(WORKSPACE_SIDEBAR_WIDTH))
        .h_full()
        .flex_shrink_0()
        .flex_col()
        .bg(SURFACE)
        .border_r_1()
        .border_color(BORDER)
        .child(search_bar)
        .child(scroll().flex_1().min_h(px(0.)).child(dynamic(move || {
            let m = model.get();
            let on_chats = m.active_page == "chats";
            let on_board = matches!(
                m.active_page.as_str(),
                "board"
                    | "card"
                    | "new-project"
                    | "new-card"
                    | "drafts"
                    | "workflows"
                    | "project-location"
            );
            let on_review = m.active_page == "review";
            let mut col = view().w_full().p_2().gap_0p5().min_w(px(0.));

            // 1. BOTS [+]
            col = col.child(section_heading_row(
                "BOTS",
                false,
                view()
                    .flex_row()
                    .items_center()
                    .gap_0p5()
                    .child(mini_icon_btn(Icon::Plus, "New Bot", false, move || {
                        crate::chats::open_create_bot_drawer(ui);
                    })),
            ));

            let now_ms = ui.now_ms();
            for bot in m.bots {
                let tid = bot.thread_id.clone();
                let bid = bot.bot_id.clone();
                let groups = bot.groups.clone();
                col = col.child(bot_row_item(
                    bot,
                    now_ms,
                    false,
                    move || {
                        state::open_thread(ui.focused_pane(), tid.clone());
                    },
                    move || {
                        state::open_edit_bot_drawer(ui.focused_pane(), bid.clone());
                    },
                ));
                for grp in groups {
                    let grp_selected = on_chats && m.selected_thread == grp.thread_id;
                    let gtid = grp.thread_id.clone();
                    col = col.child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .pl_3()
                            .child(external_group_item(
                                grp.title,
                                grp_selected,
                                grp.indicator,
                                grp.orchestration_counter,
                                compact_sidebar_age(now_ms, grp.last_activity_at),
                                move || state::open_thread(ui.focused_pane(), gtid.clone()),
                            )),
                    );
                }
            }

            if m.is_multi_host && !m.other_host_bots.is_empty() {
                col = col.child(other_host_bots_section(
                    ui,
                    m.other_host_bots,
                    on_chats,
                    m.selected_thread.clone(),
                    other_bots_expanded,
                ));
            }

            // 2. Machine [📁+] -> General [+] + Projects [▦] [⑂] [+]
            for machine in m.machines {
                let machine_host_id = machine.host_id.clone();
                let machine_name = machine.machine_name.clone();
                let machine_offline = machine.offline;
                let machine_has_projects = !machine.projects.is_empty();
                col = col.child(machine_heading(
                    ui,
                    machine.host_id,
                    machine.machine_name,
                    machine.offline,
                    machine.offline_connection,
                    machine.next_retry_at,
                ));
                if let Some(general) = machine.general {
                    let scope_conv = general.scope_id.clone();
                    let general_creating = general.creating;
                    let actions = view()
                        .flex_row()
                        .items_center()
                        .gap_0p5()
                        .flex_shrink_0()
                        .child(mini_create_conv_btn(
                            state::general_create_button_label(&machine_name),
                            state::general_creating_button_label(&machine_name, true),
                            general.creating,
                            move || {
                                state::create_conversation(ui.focused_pane(), scope_conv.clone());
                            },
                        ));

                    col = col.child(project_heading_row(
                        "General".to_owned(),
                        false,
                        general_creating,
                        actions,
                        None,
                        None,
                    ));

                    if general.creating {
                        col = col.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .pl_3()
                                .child(creating_conversation_item()),
                        );
                    }

                    for conv in general.conversations {
                        let selected = on_chats && m.selected_thread == conv.thread_id;
                        col = col.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .pl_3()
                                .child(render_sidebar_conversation_row(ui, conv, selected)),
                        );
                    }
                }
                if !machine_offline && !machine_has_projects {
                    let hid = machine_host_id.clone();
                    let label_tip = if machine_host_id == "local" {
                        "New Project".to_owned()
                    } else {
                        format!("New Project on {machine_name}")
                    };
                    col = col.child(empty_host_new_project_row(label_tip, move || {
                        ui.focused_pane().open_new_project(Some(hid.clone()));
                    }));
                }
                for project in machine.projects {
                    let pid_board = project.project_id.clone();
                    let pid_diff = project.project_id.clone();
                    let pid_conv = project.project_id.clone();
                    let proj_board_active = on_board && m.active_project == project.project_id;
                    let proj_diff_active = on_review && m.active_project == project.project_id;
                    let pending = project.pending_review_count;
                    let pin_actions = proj_board_active || proj_diff_active || project.creating;

                    let mut actions = view().flex_row().items_center().gap_0p5().flex_shrink_0();
                    actions = actions.child(mini_icon_btn(
                        Icon::Board,
                        format!("Open {} Board", project.name),
                        proj_board_active,
                        move || {
                            ui.focused_pane().select_project(pid_board.clone());
                        },
                    ));
                    if project.repo_backed {
                        actions = actions.child(mini_icon_btn(
                            Icon::Compare,
                            format!("Open {} Git Diff", project.name),
                            proj_diff_active,
                            move || {
                                let pane = ui.focused_pane();
                                pane.project.set(pid_diff.clone());
                                crate::review::open_compare(pane);
                            },
                        ));
                    }
                    actions = actions.child(mini_create_conv_btn(
                        format!("New {} conversation", project.name),
                        format!("Creating {} conversation…", project.name),
                        project.creating,
                        move || {
                            state::create_conversation(ui.focused_pane(), pid_conv.clone());
                        },
                    ));

                    let pinned_badge = (project.repo_backed && pending > 0)
                        .then(|| reminder_count(move || pending, || true).into_element());

                    let ap_dot_tone = project
                        .autopilot
                        .as_ref()
                        .filter(|(_, _, b)| !b.is_empty())
                        .map(|(_, tone, _)| *tone);
                    col = col.child(project_heading_row(
                        project.name,
                        proj_board_active || proj_diff_active,
                        pin_actions,
                        actions,
                        pinned_badge,
                        ap_dot_tone,
                    ));

                    if let Some((ap_tid, ap_tone, ap_badge)) = project.autopilot {
                        let selected = on_chats && m.selected_thread == ap_tid;
                        let tid_open = ap_tid.clone();
                        let fg = crate::autopilot::autopilot_fg(ap_tone);
                        col = col.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .pl_3()
                                .child(
                                    press_target()
                                        .w_full()
                                        .h(px(28.))
                                        .px_2()
                                        .rounded(px(RADIUS_SM))
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap_1p5()
                                        .style_when(selected, |s| s.bg(SELECTED))
                                        .hover(|s| s.bg(CARD_HOVER))
                                        .on_press(move |_: &()| {
                                            state::open_thread(ui.focused_pane(), tid_open.clone());
                                        })
                                        .child(
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .min_w(px(0.))
                                                .child(canban_ui_kit::status_dot(fg))
                                                .child(
                                                    label("Autopilot")
                                                        .text_size(px(12.5))
                                                        .font_weight(if selected {
                                                            FontWeight::SEMIBOLD
                                                        } else {
                                                            FontWeight::MEDIUM
                                                        })
                                                        .text_color(if selected {
                                                            TEXT
                                                        } else {
                                                            MUTED
                                                        })
                                                        .truncate(),
                                                ),
                                        )
                                        .children((!ap_badge.is_empty()).then(|| {
                                            text(ap_badge)
                                                .font_family(MONO_FONT)
                                                .text_size(px(CAPTION_SIZE))
                                                .text_color(fg)
                                                .flex_shrink_0()
                                        })),
                                ),
                        );
                    }

                    if project.creating {
                        col = col.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .pl_3()
                                .child(creating_conversation_item()),
                        );
                    }

                    for conv in project.conversations {
                        let selected = on_chats && m.selected_thread == conv.thread_id;
                        col = col.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .pl_3()
                                .child(render_sidebar_conversation_row(ui, conv, selected)),
                        );
                    }
                }
            }

            col.into_element()
        })))
        .child(footer)
}

fn render_sidebar_conversation_row(ui: Ui, conv: ConversationRow, selected: bool) -> AnyElement {
    let tid = conv.thread_id.clone();
    if let (Some(card_id), Some(card_number)) = (conv.card_id.clone(), conv.card_number) {
        let cid_archive = card_id.clone();
        task_conversation_item(
            ui,
            conv,
            card_id,
            card_number,
            selected,
            move || state::open_thread(ui.focused_pane(), tid.clone()),
            move || archive_task_conversation(ui, &cid_archive),
        )
        .into_element()
    } else if conv.is_merge_batch {
        let tid_archive = conv.thread_id.clone();
        merge_batch_conversation_item(
            ui,
            conv,
            selected,
            move || state::open_thread(ui.focused_pane(), tid.clone()),
            move || {
                state::update_conversation(
                    ui.focused_pane(),
                    tid_archive.clone(),
                    None,
                    Some(true),
                    None,
                    None,
                );
            },
        )
        .into_element()
    } else {
        let tid_rename = conv.thread_id.clone();
        let title_rename = conv.title.clone();
        let tid_archive = conv.thread_id.clone();
        conversation_item(
            ui,
            conv,
            selected,
            move || state::open_thread(ui.focused_pane(), tid.clone()),
            move || {
                let pane = ui.focused_pane();
                if pane.page.get_untracked() != "chats" {
                    pane.navigate("chats");
                }
                state::open_rename_conversation(pane, tid_rename.clone(), title_rename.clone());
            },
            move || {
                state::update_conversation(
                    ui.focused_pane(),
                    tid_archive.clone(),
                    None,
                    Some(true),
                    None,
                    None,
                );
            },
        )
        .into_element()
    }
}

fn footer_icon_btn(
    icon_kind: Icon,
    tooltip_text: &'static str,
    active: impl Fn() -> bool + Copy + 'static,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    view().tooltip(hint_tooltip(tooltip_text)).child(
        press_target()
            .w(px(26.))
            .h(px(26.))
            .rounded(px(RADIUS_MD))
            .items_center()
            .justify_center()
            .bg(move || if active() { INSET } else { CLEAR })
            .hover(|s| s.bg(INSET))
            .focus(|s| s.border_1().border_color(ACCENT))
            .accessibility_label(tooltip_text)
            .on_press(on_click)
            .child(
                icon_tinted(icon_kind, move || if active() { ACCENT } else { MUTED })
                    .w(px(14.))
                    .h(px(14.)),
            ),
    )
}

fn mini_icon_btn(
    icon_kind: Icon,
    tooltip_text: impl Into<SharedString>,
    active: bool,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    mini_icon_btn_disabled(icon_kind, tooltip_text, active, || false, on_click)
}

fn mini_icon_btn_disabled(
    icon_kind: Icon,
    tooltip_text: impl Into<SharedString>,
    active: bool,
    disabled: impl Fn() -> bool + 'static,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    let tip: SharedString = tooltip_text.into();
    view().tooltip(hint_tooltip(tip.clone())).child(
        press_target()
            .w(px(20.))
            .h(px(20.))
            .rounded(px(RADIUS_SM))
            .items_center()
            .justify_center()
            .bg(if active { INSET } else { CLEAR })
            .hover(|s| s.bg(INSET))
            .focus(|s| s.border_1().border_color(ACCENT))
            .accessibility_label(tip)
            .disabled(disabled)
            .on_press(on_click)
            .child(
                icon_tinted(icon_kind, if active { ACCENT } else { MUTED })
                    .w(px(12.))
                    .h(px(12.)),
            ),
    )
}

fn mini_create_conv_btn(
    tooltip_text: impl Into<SharedString>,
    creating_tooltip_text: impl Into<SharedString>,
    creating: bool,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    let tip: SharedString = if creating {
        creating_tooltip_text.into()
    } else {
        tooltip_text.into()
    };
    let child: AnyElement = if creating {
        loading_spinner(12., ACCENT).into_element()
    } else {
        icon_tinted(Icon::Plus, MUTED)
            .w(px(12.))
            .h(px(12.))
            .into_element()
    };
    view().tooltip(hint_tooltip(tip.clone())).child(
        press_target()
            .w(px(20.))
            .h(px(20.))
            .rounded(px(RADIUS_SM))
            .items_center()
            .justify_center()
            .bg(CLEAR)
            .hover(|s| s.bg(INSET))
            .focus(|s| s.border_1().border_color(ACCENT))
            .accessibility_label(tip)
            .disabled(creating)
            .on_press(on_click)
            .child(child),
    )
}

fn creating_conversation_item() -> impl IntoElement {
    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(26.))
        .px_2()
        .py_0p5()
        .rounded(px(RADIUS_MD))
        .flex_row()
        .items_center()
        .gap_1p5()
        .opacity(0.75)
        .child(loading_spinner(12., ACCENT))
        .child(
            muted("Creating…")
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .flex_1()
                .min_w(px(0.))
                .truncate(),
        )
}

fn section_heading_row(
    title: &'static str,
    top_divider: bool,
    trailing: impl IntoElement,
) -> impl IntoElement {
    let mut row = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .pl_2()
        .pr_1()
        .pb_1()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1();
    if top_divider {
        row = row.mt_2().pt_2p5().border_t_1().border_color(BORDER);
    } else {
        row = row.pt_1();
    }
    row.child(
        muted(title)
            .text_size(px(10.5))
            .font_weight(FontWeight::SEMIBOLD)
            .flex_1()
            .min_w(px(0.))
            .truncate(),
    )
    .child(
        view()
            .flex_row()
            .items_center()
            .flex_shrink_0()
            .child(trailing),
    )
}

fn machine_heading(
    ui: Ui,
    host_id: String,
    machine_name: String,
    offline: bool,
    offline_connection: Option<HostConnectionState>,
    next_retry_at: Option<u64>,
) -> impl IntoElement {
    let is_reconnecting = matches!(
        offline_connection,
        Some(HostConnectionState::Connecting | HostConnectionState::Reconnecting { .. })
    );
    let can_retry = offline
        && !is_reconnecting
        && !matches!(
            offline_connection,
            Some(HostConnectionState::KeyMismatch { .. })
        )
        && !offline_connection
            .as_ref()
            .is_some_and(state::is_disabled_host_connection);
    let online_trailing = (!offline).then(|| {
        let hid = host_id.clone();
        let tip = if host_id == "local" {
            "New Project".to_owned()
        } else {
            format!("New Project on {machine_name}")
        };
        view()
            .flex_shrink_0()
            .child(mini_icon_btn(Icon::FolderPlus, tip, false, move || {
                ui.focused_pane().open_new_project(Some(hid.clone()));
            }))
    });
    let offline_trailing = offline.then(move || {
        let conn = offline_connection.unwrap_or_else(|| HostConnectionState::Offline {
            error: String::new(),
            cached_at: None,
        });
        let status_text = crate::hosts::live_offline_status_text(ui, conn, next_retry_at);
        let hid = host_id.clone();
        view()
            .flex_row()
            .items_center()
            .gap_1()
            .flex_shrink_0()
            .child(
                muted(status_text)
                    .text_size(px(10.))
                    .text_color(if is_reconnecting { ACCENT } else { MUTED })
                    .tabular_nums()
                    .flex_shrink_0(),
            )
            .children(can_retry.then(move || {
                press_target()
                    .px_1()
                    .py_0p5()
                    .rounded(px(RADIUS_SM))
                    .cursor_pointer()
                    .hover(|s| s.bg(CARD_HOVER))
                    .tooltip(hint_tooltip("Retry now").placement(Placement::Right))
                    .accessibility_label(Some(SharedString::from("Retry now")))
                    .child(
                        muted("Retry")
                            .text_size(px(10.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ACCENT),
                    )
                    .on_press(move |_: &()| {
                        crate::hosts::reconnect_host(ui, Some(hid.clone()));
                    })
            }))
    });

    let mut row = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .mt_3()
        .pt_2p5()
        .pb_1()
        .pl_2()
        .border_t_1()
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5();
    row = if offline { row.pr_2() } else { row.pr_1() };
    row.child(
        view()
            .flex_1()
            .min_w(px(0.))
            .overflow_hidden()
            .flex_row()
            .items_center()
            .gap_1p5()
            .child(view().flex_shrink_0().child(status_dot(if !offline {
                SUCCESS
            } else if is_reconnecting {
                ACCENT
            } else {
                MUTED
            })))
            .child(
                muted(machine_name.to_uppercase())
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .flex_1()
                    .min_w(px(0.))
                    .truncate(),
            ),
    )
    .children(online_trailing)
    .children(offline_trailing)
}

fn empty_host_new_project_row(
    tooltip_text: impl Into<SharedString>,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    let tip: SharedString = tooltip_text.into();
    view()
        .w_full()
        .min_w(px(0.))
        .tooltip(hint_tooltip(tip.clone()))
        .child(
            press_target()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .min_h(px(26.))
                .pl_2p5()
                .pr_2()
                .py_0p5()
                .rounded(px(RADIUS_MD))
                .flex_row()
                .items_center()
                .gap_1p5()
                .bg(CLEAR)
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .accessibility_label(tip)
                .on_press(on_click)
                .child(icon_tinted(Icon::Plus, MUTED).w(px(12.)).h(px(12.)))
                .child(
                    muted("New project")
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        )
}

fn project_heading_row(
    title: String,
    highlighted: bool,
    pin_actions: bool,
    actions: impl IntoElement,
    pinned_badge: Option<AnyElement>,
    autopilot_dot: Option<Tone>,
) -> impl IntoElement {
    let hovered = signal(false);
    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .mt_2()
        .pt_1()
        .pb_0p5()
        .pl_2p5()
        .pr_1()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1()
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_1p5()
                .tooltip(hint_tooltip(title.clone()).placement(Placement::Right))
                .children(
                    autopilot_dot
                        .map(|t| canban_ui_kit::status_dot(crate::autopilot::autopilot_fg(t))),
                )
                .child(
                    label(title)
                        .text_size(px(12.))
                        .font_weight(if highlighted {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if highlighted { TEXT } else { MUTED })
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_0p5()
                .flex_shrink_0()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .flex_shrink_0()
                        .opacity(move || {
                            if pin_actions || hovered.get() {
                                1.0_f32
                            } else {
                                0.35_f32
                            }
                        })
                        .child(actions),
                )
                .children(pinned_badge),
        )
}

fn other_host_bots_section(
    ui: Ui,
    other_bots: Vec<BotRow>,
    on_chats: bool,
    selected_thread: String,
    expanded: Signal<bool>,
) -> impl IntoElement {
    let count = other_bots.len();
    let noun = if count == 1 {
        "other host bot"
    } else {
        "other host bots"
    };
    let toggle_label = move || {
        let arrow = if expanded.get() { "▾" } else { "▸" };
        format!("{arrow} {count} {noun}")
    };
    let a11y = format!("Toggle {count} {noun}");

    view()
        .w_full()
        .min_w(px(0.))
        .gap_0p5()
        .child(
            press_target()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .min_h(px(24.))
                .px_2()
                .py_0p5()
                .rounded(px(RADIUS_MD))
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .flex_row()
                .items_center()
                .accessibility_label(a11y)
                .on_press(move || {
                    expanded.update(|v| *v = !*v);
                })
                .child(
                    muted(toggle_label)
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        )
        .child(when(
            move || expanded.get(),
            move || {
                let mut rows = view().w_full().min_w(px(0.)).gap_0p5();
                for bot in other_bots.clone() {
                    let tid = bot.thread_id.clone();
                    let bid = bot.bot_id.clone();
                    let groups = bot.groups.clone();
                    let now_ms = ui.now_ms();
                    rows = rows.child(bot_row_item(
                        bot,
                        now_ms,
                        true,
                        move || {
                            state::open_thread(ui.focused_pane(), tid.clone());
                        },
                        move || {
                            state::open_edit_bot_drawer(ui.focused_pane(), bid.clone());
                        },
                    ));
                    for grp in groups {
                        let grp_selected = on_chats && selected_thread == grp.thread_id;
                        let gtid = grp.thread_id.clone();
                        rows = rows.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .pl_3()
                                .child(external_group_item(
                                    grp.title,
                                    grp_selected,
                                    grp.indicator,
                                    grp.orchestration_counter,
                                    compact_sidebar_age(now_ms, grp.last_activity_at),
                                    move || state::open_thread(ui.focused_pane(), gtid.clone()),
                                )),
                        );
                    }
                }
                rows
            },
        ))
}

fn bot_row_item(
    bot: BotRow,
    now_ms: u64,
    quiet: bool,
    on_click: impl Fn() + 'static,
    on_settings: impl Fn() + Clone + 'static,
) -> impl IntoElement {
    let selected = bot.selected;
    let icon_kind = crate::runtimes::agent_icon(&bot.acp_agent.trim().to_ascii_lowercase());
    let hovered = signal(false);
    let display_name = bot.display_name;
    let show_host_suffix = bot.is_multi_host && !bot.host_name.trim().is_empty();
    let tooltip_text = if show_host_suffix {
        if bot.host_offline {
            format!("{display_name} · {} (Offline)", bot.host_name)
        } else {
            format!("{display_name} · {}", bot.host_name)
        }
    } else {
        display_name.clone()
    };

    let mut right = view().flex_row().items_center().gap_1().flex_shrink_0();
    for plat in bot.platforms {
        right = right.child(
            icon_tinted(
                crate::chats::state::channel_platform_icon(plat.platform),
                platform_icon_color(plat.status),
            )
            .w(px(12.5))
            .h(px(12.5))
            .flex_shrink_0(),
        );
    }
    let unread_emphasis = bot.enabled && bot.indicator == ThreadIndicator::Replied;
    if !bot.enabled {
        right = right.child(status("Off", Tone::Neutral));
    } else {
        right = right.child(
            render_thread_trailing(
                compact_sidebar_age(now_ms, bot.last_activity_at),
                bot.orchestration_counter,
                bot.indicator,
                None,
            )
            .opacity(move || if hovered.get() { 0.0_f32 } else { 1.0_f32 }),
        );
    }

    let dimmed = bot.host_offline || (quiet && !selected);
    let icon_color = if !bot.enabled || dimmed {
        if selected { ACCENT } else { MUTED }
    } else if selected || bot.is_main {
        ACCENT
    } else {
        MUTED
    };
    let name_color = if !bot.enabled || dimmed {
        if selected { TEXT } else { MUTED }
    } else {
        TEXT
    };
    let name_weight = if selected || (!quiet && !bot.host_offline && bot.is_main) || unread_emphasis
    {
        FontWeight::SEMIBOLD
    } else {
        FontWeight::MEDIUM
    };

    let title_block: AnyElement = if show_host_suffix {
        let mut suffix = view()
            .flex_row()
            .items_center()
            .gap_1()
            .flex_shrink(0.5)
            .min_w(px(0.))
            .max_w(px(86.))
            .overflow_hidden()
            .child(muted("·").text_size(px(11.)).flex_shrink_0());
        if bot.host_offline {
            suffix = suffix.child(view().flex_shrink_0().child(status_dot(MUTED)));
        }
        suffix = suffix.child(
            muted(bot.host_name)
                .text_size(px(11.))
                .min_w(px(0.))
                .truncate(),
        );
        view()
            .flex_1()
            .min_w(px(0.))
            .overflow_hidden()
            .flex_row()
            .items_center()
            .gap_1()
            .child(
                label(display_name)
                    .text_size(px(12.5))
                    .text_color(name_color)
                    .font_weight(name_weight)
                    .flex_shrink(1.0)
                    .min_w(px(0.))
                    .truncate(),
            )
            .child(suffix)
            .into_element()
    } else {
        label(display_name)
            .text_size(px(12.5))
            .text_color(name_color)
            .font_weight(name_weight)
            .flex_1()
            .min_w(px(0.))
            .truncate()
            .into_element()
    };

    let row_opacity = if bot.host_offline && !selected {
        0.68_f32
    } else if quiet && !selected {
        0.82_f32
    } else {
        1.0_f32
    };

    view()
        .relative()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(28.))
        .rounded(px(RADIUS_MD))
        .flex_row()
        .items_center()
        .bg(move || {
            if selected {
                ELEVATED
            } else if hovered.get() {
                CARD_HOVER
            } else {
                CLEAR
            }
        })
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
        .children(selected.then(|| {
            view()
                .absolute()
                .left_0()
                .top(px(5.))
                .bottom(px(5.))
                .w(px(2.))
                .rounded_full()
                .bg(ACCENT)
        }))
        .child(
            press_target()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .min_h(px(28.))
                .px_2()
                .py_1()
                .rounded(px(RADIUS_MD))
                .opacity(row_opacity)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1p5()
                .focus(|s| s.border_1().border_color(ACCENT))
                .tooltip(hint_tooltip(tooltip_text).placement(Placement::Right))
                .on_press(on_click)
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(
                            icon_tinted(icon_kind, icon_color)
                                .w(px(13.))
                                .h(px(13.))
                                .flex_shrink_0(),
                        )
                        .child(title_block),
                )
                .child(right),
        )
        .child(
            view()
                .absolute()
                .top_0()
                .bottom_0()
                .right_0()
                .pr_1()
                .pl_2()
                .rounded_r(px(6.))
                .bg(INSET)
                .flex_row()
                .items_center()
                .opacity(move || if hovered.get() { 1.0_f32 } else { 0.0_f32 })
                .pointer_events(move || {
                    if hovered.get() {
                        PointerEvents::Auto
                    } else {
                        PointerEvents::None
                    }
                })
                .child(mini_icon_btn(
                    Icon::Settings,
                    "Bot Settings",
                    false,
                    on_settings,
                )),
        )
}

fn external_group_item(
    title: String,
    selected: bool,
    indicator: ThreadIndicator,
    orchestration_counter: Option<String>,
    age: Option<String>,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    let unread_emphasis = indicator == ThreadIndicator::Replied;
    let mut row = press_target()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(26.))
        .px_2()
        .py_0p5()
        .rounded(px(RADIUS_MD))
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .bg(if selected { ELEVATED } else { CLEAR })
        .hover(move |s| s.bg(if selected { ELEVATED } else { CARD_HOVER }))
        .focus(|s| s.border_1().border_color(ACCENT))
        .tooltip(hint_tooltip(title.clone()).placement(Placement::Right))
        .on_press(on_click)
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_1()
                .child(
                    muted("#")
                        .font_family(MONO_FONT)
                        .text_size(px(11.5))
                        .text_color(if selected { ACCENT } else { MUTED })
                        .flex_shrink_0(),
                )
                .child(
                    label(title)
                        .text_size(px(12.))
                        .font_weight(if selected || unread_emphasis {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        );
    row = row.child(render_thread_trailing(
        age,
        orchestration_counter,
        indicator,
        None,
    ));
    row
}

fn task_conversation_item(
    ui: Ui,
    conv: ConversationRow,
    card_id: String,
    card_number: u64,
    selected: bool,
    on_click: impl Fn() + 'static,
    on_archive: impl Fn() + 'static,
) -> impl IntoElement {
    let ConversationRow {
        title,
        indicator,
        orchestration_counter,
        last_activity_at,
        ..
    } = conv;
    let age = compact_sidebar_age(ui.now_ms(), last_activity_at);
    let tooltip_text = format!("#{card_number} {title}");
    let hovered = signal(false);
    let mutating = computed(move || ui.is_entity_mutating(&card_id));
    let unread_emphasis = indicator == ThreadIndicator::Replied;
    let mut main_row = press_target()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(26.))
        .px_2()
        .py_0p5()
        .rounded(px(RADIUS_MD))
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .focus(|s| s.border_1().border_color(ACCENT))
        .tooltip(hint_tooltip(tooltip_text).placement(Placement::Right))
        .on_press(on_click)
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(
                    muted(format!("#{card_number}"))
                        .font_family(MONO_FONT)
                        .text_size(px(11.5))
                        .text_color(if selected { ACCENT } else { MUTED })
                        .flex_shrink_0(),
                )
                .child(
                    label(title)
                        .text_size(px(12.))
                        .font_weight(if selected || unread_emphasis {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        );
    main_row = main_row.child(
        render_thread_trailing(age, orchestration_counter, indicator, Some(mutating))
            .opacity(move || if hovered.get() { 0.0_f32 } else { 1.0_f32 }),
    );

    view()
        .relative()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(26.))
        .rounded(px(RADIUS_MD))
        .flex_row()
        .items_center()
        .bg(move || {
            if selected {
                ELEVATED
            } else if hovered.get() {
                CARD_HOVER
            } else {
                CLEAR
            }
        })
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
        .children(selected.then(|| {
            view()
                .absolute()
                .left_0()
                .top(px(4.))
                .bottom(px(4.))
                .w(px(2.))
                .rounded_full()
                .bg(ACCENT)
        }))
        .child(main_row)
        .child(
            view()
                .absolute()
                .top_0()
                .bottom_0()
                .right_0()
                .pr_1()
                .pl_2()
                .rounded_r(px(6.))
                .bg(INSET)
                .flex_row()
                .items_center()
                .opacity(move || if hovered.get() { 1.0_f32 } else { 0.0_f32 })
                .pointer_events(move || {
                    if hovered.get() {
                        PointerEvents::Auto
                    } else {
                        PointerEvents::None
                    }
                })
                .child(mini_icon_btn_disabled(
                    Icon::Archive,
                    "Archive task",
                    false,
                    move || mutating.get(),
                    on_archive,
                )),
        )
}

fn conversation_item(
    ui: Ui,
    conv: ConversationRow,
    selected: bool,
    on_click: impl Fn() + 'static,
    on_rename: impl Fn() + 'static,
    on_archive: impl Fn() + 'static,
) -> impl IntoElement {
    let ConversationRow {
        thread_id,
        title,
        indicator,
        orchestration_counter,
        last_activity_at,
        ..
    } = conv;
    let age = compact_sidebar_age(ui.now_ms(), last_activity_at);
    let hovered = signal(false);
    let mutating = computed(move || ui.is_entity_mutating(&thread_id));
    let unread_emphasis = indicator == ThreadIndicator::Replied;
    let mut main_row = press_target()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(26.))
        .px_2()
        .py_0p5()
        .rounded(px(RADIUS_MD))
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .focus(|s| s.border_1().border_color(ACCENT))
        .tooltip(hint_tooltip(title.clone()).placement(Placement::Right))
        .on_press(on_click)
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(
                    icon_tinted(Icon::MessageSquare, if selected { ACCENT } else { MUTED })
                        .w(px(12.))
                        .h(px(12.))
                        .flex_shrink_0(),
                )
                .child(
                    label(title)
                        .text_size(px(12.))
                        .font_weight(if selected || unread_emphasis {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        );
    main_row = main_row.child(
        render_thread_trailing(age, orchestration_counter, indicator, Some(mutating))
            .opacity(move || if hovered.get() { 0.0_f32 } else { 1.0_f32 }),
    );

    view()
        .relative()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(26.))
        .rounded(px(RADIUS_MD))
        .flex_row()
        .items_center()
        .bg(move || {
            if selected {
                ELEVATED
            } else if hovered.get() {
                CARD_HOVER
            } else {
                CLEAR
            }
        })
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
        .children(selected.then(|| {
            view()
                .absolute()
                .left_0()
                .top(px(4.))
                .bottom(px(4.))
                .w(px(2.))
                .rounded_full()
                .bg(ACCENT)
        }))
        .child(main_row)
        .child(
            view()
                .absolute()
                .top_0()
                .bottom_0()
                .right_0()
                .pr_1()
                .pl_2()
                .rounded_r(px(6.))
                .bg(INSET)
                .flex_row()
                .items_center()
                .gap_0p5()
                .opacity(move || if hovered.get() { 1.0_f32 } else { 0.0_f32 })
                .pointer_events(move || {
                    if hovered.get() {
                        PointerEvents::Auto
                    } else {
                        PointerEvents::None
                    }
                })
                .child(mini_icon_btn_disabled(
                    Icon::Edit,
                    "Rename conversation",
                    false,
                    move || mutating.get(),
                    on_rename,
                ))
                .child(mini_icon_btn_disabled(
                    Icon::Archive,
                    "Archive conversation",
                    false,
                    move || mutating.get(),
                    on_archive,
                )),
        )
}

fn merge_batch_conversation_item(
    ui: Ui,
    conv: ConversationRow,
    selected: bool,
    on_click: impl Fn() + 'static,
    on_archive: impl Fn() + 'static,
) -> impl IntoElement {
    let ConversationRow {
        thread_id,
        title,
        indicator,
        orchestration_counter,
        last_activity_at,
        ..
    } = conv;
    let age = compact_sidebar_age(ui.now_ms(), last_activity_at);
    let hovered = signal(false);
    let mutating = computed(move || ui.is_entity_mutating(&thread_id));
    let unread_emphasis = indicator == ThreadIndicator::Replied;
    let mut main_row = press_target()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(26.))
        .px_2()
        .py_0p5()
        .rounded(px(RADIUS_MD))
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .focus(|s| s.border_1().border_color(ACCENT))
        .tooltip(hint_tooltip(title.clone()).placement(Placement::Right))
        .on_press(on_click)
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(
                    view().flex_shrink_0().label("Merge batch icon").child(
                        icon_tinted(Icon::GitMerge, if selected { ACCENT } else { MUTED })
                            .w(px(12.))
                            .h(px(12.)),
                    ),
                )
                .child(
                    label(title)
                        .text_size(px(12.))
                        .font_weight(if selected || unread_emphasis {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        );
    main_row = main_row.child(
        render_thread_trailing(age, orchestration_counter, indicator, Some(mutating))
            .opacity(move || if hovered.get() { 0.0_f32 } else { 1.0_f32 }),
    );

    view()
        .relative()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(26.))
        .rounded(px(RADIUS_MD))
        .flex_row()
        .items_center()
        .bg(move || {
            if selected {
                ELEVATED
            } else if hovered.get() {
                CARD_HOVER
            } else {
                CLEAR
            }
        })
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
        .children(selected.then(|| {
            view()
                .absolute()
                .left_0()
                .top(px(4.))
                .bottom(px(4.))
                .w(px(2.))
                .rounded_full()
                .bg(ACCENT)
        }))
        .child(main_row)
        .child(
            view()
                .absolute()
                .top_0()
                .bottom_0()
                .right_0()
                .pr_1()
                .pl_2()
                .rounded_r(px(6.))
                .bg(INSET)
                .flex_row()
                .items_center()
                .opacity(move || if hovered.get() { 1.0_f32 } else { 0.0_f32 })
                .pointer_events(move || {
                    if hovered.get() {
                        PointerEvents::Auto
                    } else {
                        PointerEvents::None
                    }
                })
                .child(mini_icon_btn_disabled(
                    Icon::Archive,
                    "Archive merge batch",
                    false,
                    move || mutating.get(),
                    on_archive,
                )),
        )
}
