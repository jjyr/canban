//! Mobile Chats root list screen, conversation grouping/filtering, onboarding checklist,
//! instant conversation creation, swipe archive/read actions, and archived conversations sheet.

use super::{
    MobileRoute, MobileState, MobileTab,
    chats::{compact_age, is_global_project, remote_host_for_entity},
    chrome::{
        MOBILE_BODY, MOBILE_SECTION, SwipeAction, debounced_search_signal, disclosure_chevron,
        empty_state, hairline_divider, hairline_divider_inset, hairline_list_inset, is_web_offline,
        mobile_field, mobile_footnote, mobile_inline_button, mobile_sheet, mobile_title,
        section_header, swipe_row, tab_scroll_bottom_pad, trigger_haptic,
    },
};
use crate::chats::{
    presenters::format_plain_preview,
    state::{self as chat_state, has_available_acp_runtime, strip_host_prefix},
    turn_engine,
};
use crate::presenter::*;
use canban_types::{
    AcpSessionState, ChatThread, ChatThreadSummary, GLOBAL_PROJECT_ID, ThreadOwner,
};
use canban_ui_kit::{pull_refresh_scroll, tokens::*, *};
use nsh_core::{Haptic, prelude::*};
use serde_json::json;
use std::{collections::BTreeMap, rc::Rc};

fn conversation_matches_query(
    row: &ConversationRow,
    extra_scope: Option<&str>,
    query: &str,
) -> bool {
    if query.is_empty() {
        return true;
    }
    let mut fields = vec![row.title.clone(), row.group_label.clone()];
    if let Some(scope) = extra_scope
        && !scope.is_empty()
    {
        fields.push(scope.to_owned());
    }
    if let Some(preview) = &row.preview {
        fields.push(preview.clone());
    }
    canban_ui_kit::search::score(&fields, query).is_some()
}

#[derive(Clone, PartialEq)]
struct ConversationRow {
    thread_id: String,
    title: String,
    group_label: String,
    preview: Option<String>,
    draft_preview: Option<String>,
    last_message_at: u64,
    created_at: u64,
    unread: u64,
    has_unread_error: bool,
    needs_you: usize,
    active_state: Option<AcpSessionState>,
    active_orchestration: Option<canban_types::ThreadOrchestrationBadge>,
}

#[derive(Clone, PartialEq)]
struct ConversationGroup {
    project_id: String,
    label: String,
    heading: String,
    is_general: bool,
    conversations: Vec<ConversationRow>,
}

type MachineChatSection = chat_state::MachineChatGroup<ConversationGroup, ConversationGroup>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatsRootFilter {
    All,
    NeedsYou,
    Unread,
}

#[derive(Clone, PartialEq)]
struct ChatsListModel {
    has_acp_runtime: bool,
    installed_acp_count: usize,
    show_onboarding: bool,
    search_active: bool,
    filter_active: bool,
    needs_you_total: usize,
    unread_total: u64,
    bots: super::bots::MobileBotsList,
    machines: Vec<MachineChatSection>,
    archived_conversations: Vec<ConversationRow>,
}

pub(super) fn thread_conversation_project_id(thread: &ChatThreadSummary) -> Option<&str> {
    if let Some(sid) = thread
        .scope_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(sid);
    }
    match &thread.owner {
        ThreadOwner::Resource(r) => r
            .scope_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        ThreadOwner::Bot { .. } => None,
    }
}

fn build_chats_list_model(
    ui: Ui,
    search_query: Signal<String>,
    filter_sig: Signal<ChatsRootFilter>,
) -> ChatsListModel {
    let profiles = ui.runtimes.get();
    let runtimes = ui.chats.acp_runtimes.get();
    let runtimes_by_host = ui.chats.acp_runtimes_by_host.get();
    let has_acp_runtime = has_available_acp_runtime(&runtimes, &profiles);
    let installed_acp_count = runtimes.runtimes.iter().filter(|r| r.installed).count();
    let query = search_query.get().trim().to_owned();
    let search_active = !query.is_empty();
    let filter = filter_sig.get();
    let filter_active = filter != ChatsRootFilter::All;
    let hosts = ui.hosts.get();
    let drafts = ui.chats.composer.drafts_by_thread.get();
    let draft_for = |tid: &str| -> Option<String> {
        drafts
            .get(tid)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    let web_offline = is_web_offline();
    ui.snapshot.with(|s| {
        let mut bots = super::bots::build_bots_list_with_host_runtimes(
            s,
            &hosts,
            &runtimes,
            &runtimes_by_host,
            "",
            &query,
        );
        for b in bots
            .primary
            .iter_mut()
            .chain(bots.other_host_bots.iter_mut())
        {
            b.draft_preview = draft_for(&b.thread_id);
            for n in &mut b.nested_threads {
                n.draft_preview = draft_for(&n.thread_id);
            }
        }
        let bot_needs_you = |b: &super::bots::BotListRow| -> usize {
            b.needs_you.max(
                b.active_orchestration
                    .as_ref()
                    .map(|o| o.waiting_permission_count as usize)
                    .unwrap_or(0),
            ) + b
                .nested_threads
                .iter()
                .map(|n| {
                    n.needs_you.max(
                        n.active_orchestration
                            .as_ref()
                            .map(|o| o.waiting_permission_count as usize)
                            .unwrap_or(0),
                    )
                })
                .sum::<usize>()
        };
        let bot_unread = |b: &super::bots::BotListRow| -> u64 {
            b.unread + b.nested_threads.iter().map(|n| n.unread).sum::<u64>()
        };
        let mut needs_you_total: usize = bots
            .primary
            .iter()
            .chain(bots.other_host_bots.iter())
            .map(bot_needs_you)
            .sum();
        let mut unread_total: u64 = bots
            .primary
            .iter()
            .chain(bots.other_host_bots.iter())
            .map(bot_unread)
            .sum();

        if filter_active {
            let keep_bot = |b: &mut super::bots::BotListRow| -> bool {
                match filter {
                    ChatsRootFilter::All => true,
                    ChatsRootFilter::NeedsYou => {
                        b.nested_threads.retain(|n| {
                            n.needs_you > 0
                                || n.active_orchestration
                                    .as_ref()
                                    .is_some_and(|o| o.waiting_permission_count > 0)
                        });
                        b.needs_you > 0
                            || b.active_orchestration
                                .as_ref()
                                .is_some_and(|o| o.waiting_permission_count > 0)
                            || !b.nested_threads.is_empty()
                    }
                    ChatsRootFilter::Unread => {
                        b.nested_threads.retain(|n| n.unread > 0);
                        b.unread > 0 || !b.nested_threads.is_empty()
                    }
                }
            };
            bots.primary.retain_mut(keep_bot);
            bots.other_host_bots.retain_mut(keep_bot);
        }

        let mut general_by_host: BTreeMap<String, Vec<ConversationRow>> = BTreeMap::new();
        let mut by_project: BTreeMap<String, Vec<ConversationRow>> = BTreeMap::new();
        let mut archived_conversations: Vec<ConversationRow> = Vec::new();

        for thread in s.chat_threads.iter() {
            let is_ap = crate::autopilot::is_autopilot_thread(&thread.id, Some(&thread.owner));
            if !thread.owner.is_conversation() && !is_ap {
                continue;
            }
            let thread_host = s.host_of(&thread.id);
            let raw_pid = if is_ap {
                thread.scope_id.as_deref().or_else(|| {
                    crate::autopilot::autopilot_project_id_for_thread(
                        &thread.id,
                        Some(&thread.owner),
                    )
                })
            } else {
                thread_conversation_project_id(thread)
            };
            let matched_project = raw_pid
                .filter(|pid| !is_global_project(pid))
                .and_then(|pid| {
                    s.projects.iter().find(|p| {
                        p.id == pid
                            || (s.host_of(&p.id) == thread_host
                                && strip_host_prefix(&p.id) == strip_host_prefix(pid))
                    })
                });
            let group_label = matched_project.map(|p| p.name.clone()).unwrap_or_else(|| {
                if thread.archived {
                    chat_state::general_display_name(s, thread_host)
                } else {
                    "General".to_owned()
                }
            });
            let title = if thread.title.trim().is_empty() {
                if is_ap {
                    "Autopilot".to_owned()
                } else {
                    "New conversation".to_owned()
                }
            } else {
                thread.title.clone()
            };
            let active_state = s
                .acp_sessions
                .iter()
                .find(|a| a.thread_id == thread.id && a.state.is_active())
                .map(|a| a.state)
                .or(thread.active_acp_state);
            let needs_you = s
                .pending_actions
                .iter()
                .filter(|a| a.status.is_open() && a.thread_id == thread.id)
                .count();
            let row = ConversationRow {
                thread_id: thread.id.clone(),
                title,
                group_label,
                preview: thread.last_preview.clone(),
                draft_preview: draft_for(&thread.id),
                last_message_at: thread.last_message_at,
                created_at: thread.created_at,
                unread: thread.unread_count,
                has_unread_error: thread.has_unread_error,
                needs_you,
                active_state,
                active_orchestration: thread.active_orchestration.clone(),
            };
            if thread.archived {
                archived_conversations.push(row);
            } else {
                needs_you_total += row.needs_you.max(
                    row.active_orchestration
                        .as_ref()
                        .map(|o| o.waiting_permission_count as usize)
                        .unwrap_or(0),
                );
                unread_total += row.unread;
                let keep_conv = match filter {
                    ChatsRootFilter::All => true,
                    ChatsRootFilter::NeedsYou => {
                        row.needs_you > 0
                            || row
                                .active_orchestration
                                .as_ref()
                                .is_some_and(|o| o.waiting_permission_count > 0)
                    }
                    ChatsRootFilter::Unread => row.unread > 0,
                };
                if keep_conv {
                    if let Some(proj) = matched_project {
                        by_project.entry(proj.id.clone()).or_default().push(row);
                    } else {
                        general_by_host
                            .entry(thread_host.to_owned())
                            .or_default()
                            .push(row);
                    }
                }
            }
        }

        let sort_convs = |list: &mut Vec<ConversationRow>| {
            list.sort_by(|a, b| {
                let a_ap = crate::autopilot::is_autopilot_thread(&a.thread_id, None);
                let b_ap = crate::autopilot::is_autopilot_thread(&b.thread_id, None);
                b_ap.cmp(&a_ap)
                    .then_with(|| b.last_message_at.cmp(&a.last_message_at))
                    .then_with(|| b.created_at.cmp(&a.created_at))
                    .then_with(|| a.thread_id.cmp(&b.thread_id))
            });
        };

        for list in general_by_host.values_mut() {
            sort_convs(list);
        }
        for list in by_project.values_mut() {
            sort_convs(list);
        }
        sort_convs(&mut archived_conversations);

        let extra_host_ids: Vec<String> = general_by_host.keys().cloned().collect();

        let machines = chat_state::group_chat_machines(
            s,
            &hosts,
            extra_host_ids,
            |host_id, machine_name| {
                let scope_id = chat_state::general_scope_for_host(host_id);
                let mut convs = general_by_host.remove(host_id).unwrap_or_default();
                if search_active {
                    convs.retain(|row| conversation_matches_query(row, Some(machine_name), &query));
                }
                if (search_active || filter_active) && convs.is_empty() {
                    return None;
                }
                Some(ConversationGroup {
                    project_id: scope_id,
                    label: "General".to_owned(),
                    heading: "General".to_owned(),
                    is_general: true,
                    conversations: convs,
                })
            },
            |project, machine_name| {
                let mut convs = by_project.remove(&project.id).unwrap_or_default();
                if search_active {
                    convs.retain(|row| conversation_matches_query(row, Some(machine_name), &query));
                }
                if (search_active || filter_active) && convs.is_empty() {
                    return None;
                }
                Some(ConversationGroup {
                    project_id: project.id.clone(),
                    label: project.name.clone(),
                    heading: project.name.clone(),
                    is_general: false,
                    conversations: convs,
                })
            },
        );

        let show_onboarding = !has_acp_runtime && runtimes.loaded && !web_offline;

        ChatsListModel {
            has_acp_runtime,
            installed_acp_count,
            show_onboarding,
            search_active,
            filter_active,
            needs_you_total,
            unread_total,
            bots,
            machines,
            archived_conversations,
        }
    })
}

fn onboarding_checklist(
    has_acp_runtime: bool,
    installed_acp_count: usize,
    state: MobileState,
) -> View {
    let acp_status = if has_acp_runtime {
        format!("{} installed", installed_acp_count.max(1))
    } else {
        "None detected".to_owned()
    };

    let row = view()
        .w_full()
        .min_h(px(54.))
        .px_4()
        .py_2p5()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .gap_0p5()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            view()
                                .w(px(7.))
                                .h(px(7.))
                                .rounded_full()
                                .bg(if has_acp_runtime { SUCCESS } else { ATTENTION }),
                        )
                        .child(mobile_title("Agent Runtime").truncate()),
                )
                .child(mobile_footnote(acp_status).truncate()),
        )
        .child(mobile_inline_button(
            "Agent Runtimes",
            if has_acp_runtime {
                Variant::Quiet
            } else {
                Variant::Primary
            },
            move |_| {
                trigger_haptic(Haptic::Selection);
                state.select_tab(MobileTab::Settings);
            },
        ))
        .into_element();

    view()
        .w_full()
        .gap_1()
        .child(view().px_3().child(section_header("SETUP", None)))
        .child(hairline_divider())
        .child(hairline_list_inset(vec![row], 16.0))
        .child(hairline_divider())
}

fn create_and_open_conversation(ui: Ui, state: MobileState, project_id: String) {
    let scope_key = chat_state::resolve_conversation_scope(ui, &project_id);
    let target_host = chat_state::conversation_scope_host(ui, &scope_key);
    let is_general = is_global_project(&scope_key);
    let rpc_project_id = if is_general {
        GLOBAL_PROJECT_ID.to_owned()
    } else {
        scope_key.clone()
    };
    trigger_haptic(Haptic::Selection);

    let now_ms = ui.now_ms();
    let conv_id = format!("conv-{}", ui.next_id());
    let bare_thread_id = format!("thread:{conv_id}");
    let is_remote = !target_host.is_empty() && target_host != "local";
    let thread_id = if is_remote {
        canban_types::qualify_host_id(&target_host, &bare_thread_id)
    } else {
        bare_thread_id.clone()
    };
    let summary = ChatThreadSummary {
        id: thread_id.clone(),
        owner: ThreadOwner::conversation(conv_id, rpc_project_id.clone()),
        scope_id: Some(rpc_project_id.clone()),
        bot_id: None,
        title: "New conversation".to_owned(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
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
    };
    ui.snapshot.update(|s| {
        s.client
            .record_entity_host(thread_id.clone(), target_host.clone());
        if !s.chat_threads.iter().any(|t| t.id == thread_id) {
            s.chat_threads.push(summary);
        }
    });
    turn_engine::seed_empty_thread_cache(ui, &thread_id);
    state.open_tab_route(
        MobileTab::Chats,
        MobileRoute::Chat {
            thread_id: thread_id.clone(),
        },
    );

    if !ui.has_rpc_dispatcher() {
        return;
    }

    let mut params = json!({
        "project_id": rpc_project_id,
        "thread_id": bare_thread_id,
    });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }

    let optimistic_tid = thread_id;
    dispatch_complete_concurrent(ui, "chat.thread.create", params, move |res| match res {
        Ok(val) => {
            let offline_queued = crate::presenter::is_true_offline_queued(&val);
            let created_thread = serde_json::from_value::<ChatThread>(val["thread"].clone()).ok();
            let raw_tid_opt = created_thread
                .as_ref()
                .map(|t| t.id.as_str())
                .or_else(|| val["thread"]["id"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(raw_tid) = raw_tid_opt {
                let server_tid = raw_tid.to_owned();
                if let Some(th) = created_thread
                    && let Some(mut snap) = ui.snapshot.try_get()
                {
                    snap.client
                        .record_entity_host(server_tid.clone(), target_host.clone());
                    let summary = ChatThreadSummary {
                        id: server_tid.clone(),
                        owner: th.owner,
                        scope_id: th.scope_id,
                        bot_id: th.bot_id,
                        title: th.title,
                        acp_agent: th.acp_agent,
                        acp_model: th.acp_model,
                        reasoning_effort: th.reasoning_effort,
                        orchestrator: th.orchestrator,
                        pinned: th.pinned,
                        last_message_at: th.last_message_at,
                        last_sequence: th.last_sequence,
                        last_read_sequence: 0,
                        unread_count: 0,
                        has_unread_error: false,
                        last_error: None,
                        last_preview: None,
                        active_acp_state: None,
                        active_orchestration: None,
                        archived: th.archived,
                        external_channel: th.external_channel,
                        selected_worktree_path: None,
                        created_at: th.created_at,
                    };
                    if let Some(existing) = snap
                        .chat_threads
                        .iter_mut()
                        .find(|t| t.id == optimistic_tid || t.id == server_tid)
                    {
                        *existing = summary;
                    } else {
                        snap.chat_threads.push(summary);
                    }
                    if server_tid != optimistic_tid {
                        snap.chat_threads.retain(|t| t.id != optimistic_tid);
                        snap.client.entity_hosts.remove(&optimistic_tid);
                    }
                    let _ = ui.snapshot.try_set(snap);
                }
                if server_tid != optimistic_tid {
                    turn_engine::seed_empty_thread_cache(ui, &server_tid);
                    let currently_on_optimistic = state.stack.with_untracked(|routes| {
                        matches!(
                            routes.last(),
                            Some(MobileRoute::Chat { thread_id }) if thread_id == &optimistic_tid
                        )
                    });
                    if currently_on_optimistic {
                        state.open_tab_route(
                            MobileTab::Chats,
                            MobileRoute::Chat {
                                thread_id: server_tid,
                            },
                        );
                    }
                }
            } else if offline_queued && ui.toast.with_untracked(String::is_empty) {
                ui.notify("Queued for reconnect");
            }
        }
        Err(err) => {
            if turn_engine::remove_empty_thread_cache(ui, &optimistic_tid) {
                ui.snapshot.update(|s| {
                    s.chat_threads.retain(|t| t.id != optimistic_tid);
                    s.client.entity_hosts.remove(&optimistic_tid);
                });
                let currently_on_optimistic = state.stack.with_untracked(|routes| {
                    matches!(
                        routes.last(),
                        Some(MobileRoute::Chat { thread_id }) if thread_id == &optimistic_tid
                    )
                });
                if currently_on_optimistic {
                    state.pop();
                }
            }
            let _ = ui.operation_error.try_set(err);
        }
    });
}

fn draft_badge_pill() -> View {
    let (bg, fg) = tone_colors(Tone::Attention);
    view()
        .px_1p5()
        .py_0p5()
        .rounded(px(RADIUS_SM))
        .bg(bg)
        .flex_shrink_0()
        .child(
            text("Draft")
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(fg),
        )
}

fn archive_conversation_from_list(ui: Ui, thread_id: String) {
    if !ui.has_rpc_dispatcher() {
        let tid = thread_id.clone();
        ui.snapshot.update(|s| {
            if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid) {
                t.archived = true;
            }
        });
        ui.notify("Conversation archived");
        return;
    }
    if ui.is_entity_pending_untracked(&thread_id) {
        return;
    }
    let op_id = ui.begin_in_flight(
        thread_id.clone(),
        InFlightMutationKind::ThreadArchive { archived: true },
    );
    let mut params = json!({ "thread_id": thread_id, "archived": true });
    if let Some(host) = remote_host_for_entity(ui, &thread_id) {
        params["host_id"] = json!(host);
    }
    dispatch_complete_concurrent(ui, "chat.thread.update", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            ui.notify("Conversation archived");
        }
        Err(err) => {
            ui.finish_in_flight(
                op_id,
                false,
                Some(format!("Failed to archive conversation: {err}")),
            );
        }
    });
}

fn mark_conversation_read_from_list(ui: Ui, thread_id: String) {
    let tid = thread_id.clone();
    ui.snapshot.update(|s| {
        if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid) {
            t.unread_count = 0;
            t.has_unread_error = false;
        }
    });
    if ui.has_rpc_dispatcher() {
        let host_opt = remote_host_for_entity(ui, &thread_id);
        let mut params = json!({ "thread_id": thread_id });
        if let Some(ref h) = host_opt {
            params["host_id"] = json!(h);
        }
        ui.spawn(async move {
            if let Ok(val) = ui
                .call_routed_async("chat.mark_read", params, host_opt.as_deref())
                .await
            {
                ui.record_committed_write("chat.mark_read", &val, "");
            }
        });
    }
    ui.notify("Marked read");
}

fn conversation_row(ui: Ui, row: ConversationRow, now_ms: u64, state: MobileState) -> AnyElement {
    let tid = row.thread_id.clone();
    let tid_archive = row.thread_id.clone();
    let tid_read = row.thread_id.clone();
    let orch_counter = crate::chats::orchestration::format_thread_orchestration_counter(
        row.active_orchestration.as_ref(),
    );
    let is_thinking = matches!(
        row.active_state,
        Some(AcpSessionState::Starting | AcpSessionState::Running)
    );
    let waiting_permission = row.active_state == Some(AcpSessionState::WaitingPermission);
    let effective_needs = row.needs_you.max(
        row.active_orchestration
            .as_ref()
            .map(|b| b.waiting_permission_count as usize)
            .unwrap_or(0),
    );
    let needs_permission = effective_needs > 0 || waiting_permission;
    let unread_emphasis = row.unread > 0;
    let draft_text = row
        .draft_preview
        .as_deref()
        .map(|raw| format_plain_preview(raw, 64))
        .filter(|s| !s.is_empty());
    let preview_text = row
        .preview
        .as_deref()
        .map(|raw| format_plain_preview(raw, 72))
        .filter(|s| !s.is_empty());
    let ts = if row.last_message_at > 0 {
        row.last_message_at
    } else {
        row.created_at
    };
    let age_text = (ts > 0).then(|| compact_age(now_ms, ts));

    let secondary_row: Option<AnyElement> = if let Some(draft) = draft_text {
        Some(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .min_w(px(0.))
                .child(draft_badge_pill())
                .child(
                    text(draft)
                        .text_size(px(12.))
                        .text_color(TEXT)
                        .opacity(0.84)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                )
                .into_element(),
        )
    } else {
        preview_text.map(|preview| {
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .min_w(px(0.))
                .child(
                    view()
                        .w(px(2.))
                        .h(px(11.))
                        .rounded_full()
                        .bg(BORDER)
                        .flex_shrink_0(),
                )
                .child(
                    text(preview)
                        .text_size(px(12.))
                        .text_color(MUTED)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                )
                .into_element()
        })
    };

    let row_btn = press_target()
        .app_class(motion::COLOR_TRANSITION)
        .w_full()
        .min_h(px(48.))
        .py_2()
        .pl_8()
        .pr_4()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .active(|s| s.bg(CARD_HOVER))
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .gap_0p5()
                .child(
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(
                            text(row.title)
                                .text_size(px(14.))
                                .font_weight(if unread_emphasis {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(TEXT)
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        ),
                )
                .children(secondary_row),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .flex_shrink_0()
                .children(age_text.map(|age| mobile_footnote(age).tabular_nums().flex_shrink_0()))
                .children(orch_counter.map(|c| {
                    text(c)
                        .font_family(MONO_FONT)
                        .text_size(px(11.))
                        .text_color(MUTED)
                        .tabular_nums()
                        .flex_shrink_0()
                }))
                .child(
                    view()
                        .w(px(16.))
                        .h(px(16.))
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .children(if row.has_unread_error {
                            Some(
                                icon_tinted(Icon::TriangleAlert, DANGER)
                                    .w(px(12.5))
                                    .h(px(12.5))
                                    .into_element(),
                            )
                        } else if needs_permission {
                            Some(
                                icon_tinted(Icon::ShieldAlert, ATTENTION)
                                    .w(px(12.5))
                                    .h(px(12.5))
                                    .into_element(),
                            )
                        } else if is_thinking {
                            Some(super::chrome::mobile_live_dot(ACCENT).into_element())
                        } else if row.unread > 0 {
                            Some(status_dot(SUCCESS).into_element())
                        } else {
                            None
                        }),
                )
                .child(icon_tinted(Icon::Forward, MUTED).w(px(14.)).h(px(14.))),
        )
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            state.push_chat(tid.clone());
        });

    let swipe_left = Some(SwipeAction {
        label: "Archive",
        icon: Icon::Archive,
        tone: Tone::Attention,
        on_trigger: Rc::new(move || {
            archive_conversation_from_list(ui, tid_archive.clone());
        }),
    });
    let swipe_right = (row.unread > 0).then(|| SwipeAction {
        label: "Read",
        icon: Icon::Check,
        tone: Tone::Info,
        on_trigger: Rc::new(move || {
            mark_conversation_read_from_list(ui, tid_read.clone());
        }),
    });

    swipe_row(row_btn, swipe_right, swipe_left).into_element()
}

fn restore_archived_conversation(ui: Ui, thread_id: String) {
    trigger_haptic(Haptic::Selection);
    if !ui.has_rpc_dispatcher() {
        let tid = thread_id.clone();
        ui.snapshot.update(|s| {
            if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid) {
                t.archived = false;
            }
        });
        ui.notify("Conversation unarchived");
        return;
    }
    if ui.is_entity_pending_untracked(&thread_id) {
        return;
    }
    let op_id = ui.begin_in_flight(
        thread_id.clone(),
        InFlightMutationKind::ThreadArchive { archived: false },
    );
    let mut params = json!({ "thread_id": thread_id, "archived": false });
    if let Some(host) = remote_host_for_entity(ui, &thread_id) {
        params["host_id"] = json!(host);
    }
    dispatch_complete_concurrent(ui, "chat.thread.update", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            ui.notify("Conversation unarchived");
        }
        Err(err) => {
            ui.finish_in_flight(
                op_id,
                false,
                Some(format!("Failed to unarchive conversation: {err}")),
            );
        }
    });
}

fn archived_conversation_row(
    ui: Ui,
    row: ConversationRow,
    now_ms: u64,
    state: MobileState,
    open: Signal<bool>,
) -> AnyElement {
    let tid_open = row.thread_id.clone();
    let tid_restore = row.thread_id.clone();
    let tid_dis = row.thread_id.clone();
    let preview_text = row
        .preview
        .as_deref()
        .map(|raw| format_plain_preview(raw, 72))
        .filter(|s| !s.is_empty());
    let ts = if row.last_message_at > 0 {
        row.last_message_at
    } else {
        row.created_at
    };
    let age_text = (ts > 0).then(|| compact_age(now_ms, ts));
    let meta = match age_text {
        Some(age) => format!("{} · {age}", row.group_label),
        None => row.group_label,
    };
    let a11y_title = row.title.clone();

    view()
        .w_full()
        .min_w(px(0.))
        .min_h(px(56.))
        .py_2()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2p5()
        .child(
            press_target()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(44.))
                .overflow_hidden()
                .justify_center()
                .gap_0p5()
                .active(|s| s.opacity(0.72))
                .accessibility_label(Some(SharedString::from(a11y_title)))
                .child(mobile_title(row.title).truncate().min_w(px(0.)))
                .child(
                    mobile_footnote(meta)
                        .tabular_nums()
                        .truncate()
                        .min_w(px(0.)),
                )
                .children(preview_text.map(|preview| {
                    text(preview)
                        .text_size(px(11.5))
                        .text_color(MUTED)
                        .opacity(0.78)
                        .truncate()
                        .min_w(px(0.))
                }))
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    let _ = open.try_set(false);
                    state.push_chat(tid_open.clone());
                }),
        )
        .child(
            mobile_inline_button("Restore", Variant::Secondary, move |_| {
                restore_archived_conversation(ui, tid_restore.clone());
            })
            .flex_shrink_0()
            .disabled(move || ui.is_entity_pending(&tid_dis)),
        )
        .into_element()
}

fn archived_conversations_sheet_body(
    ui: Ui,
    state: MobileState,
    model: Memo<ChatsListModel>,
    search: Signal<String>,
    open: Signal<bool>,
) -> impl IntoElement {
    let debounced_search = debounced_search_signal(search, 120);
    let search_bar = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_2()
        .child(
            mobile_field(search, "Search archived conversations…")
                .flex_1()
                .min_w(px(0.))
                .return_key_type(ReturnKeyType::Search),
        )
        .child(when(
            move || !search.with(String::is_empty),
            move || {
                press_target()
                    .w(px(44.))
                    .h(px(44.))
                    .rounded(px(RADIUS))
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .active(|s| s.opacity(0.72))
                    .accessibility_label(Some(SharedString::from("Clear search")))
                    .child(icon_tinted(Icon::Close, MUTED).w(px(16.)).h(px(16.)))
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        search.set(String::new());
                    })
            },
        ));

    view()
        .w_full()
        .min_w(px(0.))
        .gap_3()
        .child(search_bar)
        .child(dynamic(move || {
            let m = model.get();
            let now_ms = ui.now_ms();
            let query = debounced_search.get();
            let q = query.trim();

            if m.archived_conversations.is_empty() {
                return empty_state(
                    Icon::Archive,
                    Tone::Neutral,
                    "No archived conversations",
                    "",
                    None,
                )
                .into_element();
            }

            let rows: Vec<AnyElement> = m
                .archived_conversations
                .into_iter()
                .filter(|row| conversation_matches_query(row, None, q))
                .map(|row| archived_conversation_row(ui, row, now_ms, state, open))
                .collect();

            if rows.is_empty() {
                return empty_state(
                    Icon::Search,
                    Tone::Neutral,
                    "No matching conversations",
                    "",
                    None,
                )
                .into_element();
            }

            view()
                .w_full()
                .min_w(px(0.))
                .child(hairline_divider())
                .child(hairline_list_inset(rows, 0.0))
                .child(hairline_divider())
                .into_element()
        }))
}

fn archived_conversations_entry_row(
    count: usize,
    archived_open: Signal<bool>,
    archived_search: Signal<String>,
) -> View {
    let row = press_target()
        .w_full()
        .min_w(px(0.))
        .min_h(px(48.))
        .px_4()
        .py_2p5()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .active(|s| s.bg(INSET).opacity(0.72))
        .accessibility_label(Some(SharedString::from(format!(
            "Archived conversations, {count}"
        ))))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2p5()
                .flex_1()
                .min_w(px(0.))
                .child(
                    icon_tinted(Icon::Archive, MUTED)
                        .w(px(16.))
                        .h(px(16.))
                        .flex_shrink_0(),
                )
                .child(mobile_title("Archived").truncate().min_w(px(0.))),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .flex_shrink_0()
                .child(
                    view().px_1p5().py_0p5().rounded_full().bg(INSET).child(
                        text(count.to_string())
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(MUTED)
                            .tabular_nums(),
                    ),
                )
                .child(disclosure_chevron()),
        )
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            archived_search.set(String::new());
            archived_open.set(true);
        });

    view()
        .w_full()
        .min_w(px(0.))
        .child(hairline_divider())
        .child(row)
        .child(hairline_divider())
}

/// Root `Chats` tab screen.
pub fn screen(ui: Ui, state: MobileState) -> impl IntoElement {
    let debounced_search = debounced_search_signal(ui.chats.bot_search, 120);
    let root_filter = signal(ChatsRootFilter::All);
    let model = computed(move || build_chats_list_model(ui, debounced_search, root_filter));
    let onboarding_memo = computed(move || {
        model.with(|m| {
            (
                m.show_onboarding && !m.search_active && !m.filter_active,
                m.has_acp_runtime,
                m.installed_acp_count,
            )
        })
    });
    let triage_counts_memo = computed(move || model.with(|m| (m.needs_you_total, m.unread_total)));
    let search_empty_memo = computed(move || {
        model.with(|m| {
            let has_machine_convs = m.machines.iter().any(|mach| {
                mach.general
                    .as_ref()
                    .is_some_and(|g| !g.conversations.is_empty())
                    || mach.projects.iter().any(|p| !p.conversations.is_empty())
            });
            let bots_empty = m.bots.primary.is_empty() && m.bots.other_host_bots.is_empty();
            (m.search_active || m.filter_active) && bots_empty && !has_machine_convs
        })
    });
    let bots_memo =
        computed(move || model.with(|m| (m.bots.clone(), m.search_active || m.filter_active)));
    let machines_memo = computed(move || model.with(|m| m.machines.clone()));
    let archived_count_memo = computed(move || model.with(|m| m.archived_conversations.len()));
    let other_hosts_expanded = signal(false);
    let archived_open = signal(false);
    let archived_search = signal(String::new());
    let scroll_ref = element_ref();
    let refreshing = signal(false);

    let list_view = pull_refresh_scroll(
        scroll()
            .w_full()
            .flex_1()
            .min_h(px(0.))
            .bg(BACKGROUND)
            .child(
                view()
                    .w_full()
                    .pt_2()
                    .pb(px(tab_scroll_bottom_pad()))
                    .gap_5()
                    .child(
                        view().w_full().px_4().child(
                            view()
                                .w_full()
                                .min_h(px(44.))
                                .pl_3()
                                .pr_1()
                                .rounded(px(RADIUS))
                                .bg(INSET)
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    icon_tinted(Icon::Search, MUTED)
                                        .w(px(16.))
                                        .h(px(16.))
                                        .flex_shrink_0(),
                                )
                                .child(
                                    nsh_base::input()
                                        .value(move || ui.chats.bot_search.get())
                                        .on_change(move |v: &str| {
                                            ui.chats.bot_search.set(v.to_owned())
                                        })
                                        .placeholder("Search chats…")
                                        .return_key_type(ReturnKeyType::Search)
                                        .flex_1()
                                        .min_w(px(0.))
                                        .min_h(px(44.))
                                        .py_0()
                                        .text_size(px(MOBILE_BODY))
                                        .text_color(TEXT),
                                )
                                .child(when(
                                    move || !ui.chats.bot_search.with(String::is_empty),
                                    move || {
                                        press_target()
                                            .w(px(44.))
                                            .h(px(44.))
                                            .rounded(px(RADIUS))
                                            .items_center()
                                            .justify_center()
                                            .flex_shrink_0()
                                            .active(|s| s.opacity(0.72))
                                            .accessibility_label(Some(SharedString::from(
                                                "Clear search",
                                            )))
                                            .child(
                                                icon_tinted(Icon::Close, MUTED)
                                                    .w(px(16.))
                                                    .h(px(16.)),
                                            )
                                            .on_press(move |_: &()| {
                                                trigger_haptic(Haptic::Selection);
                                                ui.chats.bot_search.set(String::new());
                                            })
                                    },
                                )),
                        ),
                    )
                    .child(dynamic(move || {
                        let (needs_cnt, unread_cnt) = triage_counts_memo.get();
                        let cur = root_filter.get();
                        let pill = |target: ChatsRootFilter, label_text: String| {
                            let active = cur == target;
                            press_target()
                                .min_h(px(44.))
                                .min_w(px(44.))
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .active(|s| s.opacity(0.75))
                                .child(
                                    view()
                                        .h(px(32.))
                                        .px_3()
                                        .rounded_full()
                                        .bg(if active { ELEVATED } else { SURFACE })
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            text(label_text)
                                                .text_size(px(12.5))
                                                .font_weight(if active {
                                                    FontWeight::SEMIBOLD
                                                } else {
                                                    FontWeight::MEDIUM
                                                })
                                                .tabular_nums()
                                                .text_color(if active { TEXT } else { MUTED }),
                                        ),
                                )
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    root_filter.set(target);
                                })
                        };
                        let needs_lbl = if needs_cnt > 0 {
                            format!("Needs You {needs_cnt}")
                        } else {
                            "Needs You".to_owned()
                        };
                        let unread_lbl = if unread_cnt > 0 {
                            format!("Unread {unread_cnt}")
                        } else {
                            "Unread".to_owned()
                        };
                        let mut pills_row = view()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .px_4()
                            .child(pill(ChatsRootFilter::All, "All".to_owned()))
                            .child(pill(ChatsRootFilter::NeedsYou, needs_lbl))
                            .child(pill(ChatsRootFilter::Unread, unread_lbl));
                        if unread_cnt > 0 {
                            pills_row = pills_row.child(
                                press_target()
                                    .app_class(motion::CONTROL_TRANSITION)
                                    .min_h(px(44.))
                                    .min_w(px(44.))
                                    .px_2p5()
                                    .rounded_full()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .active(|s| s.opacity(0.82).scale(0.96))
                                    .accessibility_label(Some(SharedString::from("Mark All Read")))
                                    .child(
                                        text("Mark All Read")
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(ACCENT),
                                    )
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        let targets: Vec<(String, Option<String>)> =
                                            ui.snapshot.with_untracked(|s| {
                                                s.chat_threads
                                                    .iter()
                                                    .filter(|t| {
                                                        !t.archived
                                                            && (t.unread_count > 0
                                                                || t.has_unread_error)
                                                    })
                                                    .map(|t| {
                                                        (
                                                            t.id.clone(),
                                                            remote_host_for_entity(ui, &t.id),
                                                        )
                                                    })
                                                    .collect()
                                            });
                                        if targets.is_empty() {
                                            return;
                                        }
                                        ui.snapshot.update(|s| {
                                            for t in &mut s.chat_threads {
                                                if !t.archived {
                                                    t.unread_count = 0;
                                                    t.has_unread_error = false;
                                                }
                                            }
                                        });
                                        ui.spawn(async move {
                                            for (tid, host_opt) in targets {
                                                let mut params = json!({ "thread_id": tid });
                                                if let Some(ref h) = host_opt {
                                                    params["host_id"] = json!(h);
                                                }
                                                let _ = ui
                                                    .call_routed_async(
                                                        "chat.mark_read",
                                                        params,
                                                        host_opt.as_deref(),
                                                    )
                                                    .await;
                                            }
                                        });
                                        ui.notify("Marked all read");
                                    }),
                            );
                        }
                        scroll()
                            .horizontal()
                            .scrollbar(false)
                            .w_full()
                            .min_w(px(0.))
                            .child(pills_row)
                            .into_element()
                    }))
                    .child(dynamic(move || {
                        let (show, has_acp, installed_count) = onboarding_memo.get();
                        if show {
                            onboarding_checklist(has_acp, installed_count, state).into_element()
                        } else {
                            view().hidden().into_element()
                        }
                    }))
                    .child(when(
                        move || search_empty_memo.get(),
                        || {
                            empty_state(
                                Icon::Search,
                                Tone::Neutral,
                                "No matching chats",
                                "",
                                None,
                            )
                        },
                    ))
                    .child(dynamic(move || {
                        if search_empty_memo.get() {
                            return view().hidden().into_element();
                        }
                        let (bots, search_active) = bots_memo.get();
                        let bots_empty = bots.primary.is_empty() && bots.other_host_bots.is_empty();
                        if bots_empty && search_active {
                            return view().hidden().into_element();
                        }
                        super::bots::render_bots_section(
                            ui,
                            state,
                            bots,
                            search_active,
                            other_hosts_expanded,
                            ui.now_ms(),
                        )
                        .into_element()
                    }))
                    .child(
                        view()
                            .w_full()
                            .gap_5()
                            .style_when(move || search_empty_memo.get(), |s| s.hidden())
                            .child(each(
                                move || machines_memo.get(),
                                |mach: &MachineChatSection| mach.host_id.clone(),
                                move |mach_sig, _| {
                                    let header_meta = computed(move || {
                                        mach_sig.with(|m| {
                                            (
                                                m.host_id.clone(),
                                                m.machine_name.clone(),
                                                m.offline,
                                                m.offline_connection.clone(),
                                                m.next_retry_at,
                                            )
                                        })
                                    });
                                    let groups_memo = computed(move || {
                                        mach_sig.with(|m| {
                                            m.general
                                                .iter()
                                                .chain(m.projects.iter())
                                                .cloned()
                                                .collect::<Vec<_>>()
                                        })
                                    });
                                    view()
                                        .w_full()
                                        .min_w(px(0.))
                                        .gap_2()
                                        .child(dynamic(move || {
                                            let (
                                                offline_host_id,
                                                machine_name,
                                                offline,
                                                offline_conn,
                                                offline_retry_at,
                                            ) = header_meta.get();
                                            let is_reconnecting = matches!(
                                                offline_conn,
                                                Some(
                                                    canban_types::HostConnectionState::Connecting
                                                        | canban_types::HostConnectionState::Reconnecting { .. }
                                                )
                                            );
                                            let can_retry = offline
                                                && !is_reconnecting
                                                && !matches!(
                                                    offline_conn,
                                                    Some(canban_types::HostConnectionState::KeyMismatch { .. })
                                                )
                                                && !offline_conn
                                                    .as_ref()
                                                    .is_some_and(chat_state::is_disabled_host_connection);
                                            view()
                                                .w_full()
                                                .min_w(px(0.))
                                                .overflow_hidden()
                                                .px_4()
                                                .pt_1()
                                                .flex_row()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(
                                                    view()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap_2()
                                                        .min_w(px(0.))
                                                        .flex_1()
                                                        .overflow_hidden()
                                                        .child(
                                                            view()
                                                                .w(px(7.))
                                                                .h(px(7.))
                                                                .rounded_full()
                                                                .bg(if !offline {
                                                                    SUCCESS
                                                                } else if is_reconnecting {
                                                                    ACCENT
                                                                } else {
                                                                    MUTED
                                                                })
                                                                .flex_shrink_0(),
                                                        )
                                                        .child(
                                                            text(machine_name.to_uppercase())
                                                                .text_size(px(MOBILE_SECTION))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .letter_spacing(px(0.6))
                                                                .text_color(MUTED)
                                                                .truncate()
                                                                .flex_1()
                                                                .min_w(px(0.))
                                                                .overflow_hidden(),
                                                        ),
                                                )
                                                .children(offline.then(move || {
                                                    let conn = offline_conn.unwrap_or_else(|| {
                                                        canban_types::HostConnectionState::Offline {
                                                            error: String::new(),
                                                            cached_at: None,
                                                        }
                                                    });
                                                    let live_text =
                                                        crate::hosts::live_offline_status_text(
                                                            ui,
                                                            conn,
                                                            offline_retry_at,
                                                        );
                                                    view()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap_1p5()
                                                        .flex_shrink_0()
                                                        .child(status(
                                                            live_text,
                                                            if is_reconnecting {
                                                                Tone::Info
                                                            } else {
                                                                Tone::Neutral
                                                            },
                                                        ))
                                                        .children(can_retry.then(move || {
                                                            let hid = offline_host_id.clone();
                                                            press_target()
                                                                .px_2p5()
                                                                .min_h(px(44.))
                                                                .min_w(px(44.))
                                                                .rounded(px(RADIUS_MD))
                                                                .items_center()
                                                                .justify_center()
                                                                .cursor_pointer()
                                                                .active(|s| s.opacity(0.72))
                                                                .accessibility_label(Some(
                                                                    SharedString::from("Retry now"),
                                                                ))
                                                                .child(
                                                                    text("Retry")
                                                                        .text_size(px(12.))
                                                                        .font_weight(
                                                                            FontWeight::MEDIUM,
                                                                        )
                                                                        .text_color(ACCENT),
                                                                )
                                                                .on_press(move |_: &()| {
                                                                    trigger_haptic(
                                                                        Haptic::Selection,
                                                                    );
                                                                    crate::hosts::reconnect_host(
                                                                        ui,
                                                                        Some(hid.clone()),
                                                                    );
                                                                })
                                                        }))
                                                }))
                                        }))
                                        .child(
                                            view().w_full().min_w(px(0.)).gap_3().child(each(
                                                move || groups_memo.get(),
                                                |group: &ConversationGroup| {
                                                    group.project_id.clone()
                                                },
                                                move |group_sig, _| {
                                                    let group_header_meta = computed(move || {
                                                        let mach_name = header_meta
                                                            .with(|(_, n, _, _, _)| n.clone());
                                                        group_sig.with(|g| {
                                                            (
                                                                g.project_id.clone(),
                                                                g.label.clone(),
                                                                g.heading.clone(),
                                                                g.is_general,
                                                                mach_name,
                                                            )
                                                        })
                                                    });
                                                    let convs_memo = computed(move || {
                                                        group_sig.with(|g| g.conversations.clone())
                                                    });
                                                    view()
                                                        .w_full()
                                                        .min_w(px(0.))
                                                        .child(dynamic(move || {
                                                            let (
                                                                pid,
                                                                label,
                                                                heading,
                                                                is_general,
                                                                machine_name,
                                                            ) = group_header_meta.get();
                                                            let a11y_label = if is_general {
                                                                chat_state::general_create_button_label(
                                                                    &machine_name,
                                                                )
                                                            } else {
                                                                format!("New {label} conversation")
                                                            };
                                                            let group_icon = if is_general {
                                                                Icon::MessageSquare
                                                            } else {
                                                                Icon::Folder
                                                            };
                                                            view()
                                                                .w_full()
                                                                .min_w(px(0.))
                                                                .min_h(px(44.))
                                                                .pl_4()
                                                                .pr_2()
                                                                .flex_row()
                                                                .items_center()
                                                                .justify_between()
                                                                .gap_2()
                                                                .child(
                                                                    view()
                                                                        .flex_row()
                                                                        .items_center()
                                                                        .gap_2()
                                                                        .flex_1()
                                                                        .min_w(px(0.))
                                                                        .child(
                                                                            icon_tinted(
                                                                                group_icon, MUTED,
                                                                            )
                                                                            .w(px(15.))
                                                                            .h(px(15.))
                                                                            .flex_shrink_0(),
                                                                        )
                                                                        .child(
                                                                            text(heading)
                                                                                .text_size(px(15.))
                                                                                .font_weight(
                                                                                    FontWeight::SEMIBOLD,
                                                                                )
                                                                                .text_color(TEXT)
                                                                                .truncate()
                                                                                .min_w(px(0.))
                                                                                .flex_1(),
                                                                        ),
                                                                )
                                                                .child(
                                                                    press_target()
                                                                        .w(px(44.))
                                                                        .h(px(44.))
                                                                        .rounded(px(RADIUS))
                                                                        .items_center()
                                                                        .justify_center()
                                                                        .flex_shrink_0()
                                                                        .active(|s| {
                                                                            s.bg(INSET)
                                                                                .opacity(0.72)
                                                                        })
                                                                        .accessibility_label(Some(
                                                                            SharedString::from(
                                                                                a11y_label,
                                                                            ),
                                                                        ))
                                                                        .child(
                                                                            icon_tinted(
                                                                                Icon::Plus, ACCENT,
                                                                            )
                                                                            .w(px(18.))
                                                                            .h(px(18.)),
                                                                        )
                                                                        .on_press(move |_: &()| {
                                                                            create_and_open_conversation(
                                                                                ui,
                                                                                state,
                                                                                pid.clone(),
                                                                            );
                                                                        }),
                                                                )
                                                        }))
                                                        .child(each(
                                                            move || convs_memo.get(),
                                                            |row: &ConversationRow| {
                                                                row.thread_id.clone()
                                                            },
                                                            move |row_sig, idx_sig| {
                                                                view()
                                                                    .w_full()
                                                                    .min_w(px(0.))
                                                                    .child(when(
                                                                        move || idx_sig.get() > 0,
                                                                        || {
                                                                            hairline_divider_inset(
                                                                                32.0,
                                                                            )
                                                                        },
                                                                    ))
                                                                    .child(dynamic(move || {
                                                                        conversation_row(
                                                                            ui,
                                                                            row_sig.get(),
                                                                            ui.now_ms(),
                                                                            state,
                                                                        )
                                                                    }))
                                                            },
                                                        ))
                                                },
                                            )),
                                        )
                                        .child(hairline_divider())
                                },
                            )),
                    )
                    .child(dynamic(move || {
                        let archived_count = archived_count_memo.get();
                        if archived_count > 0 {
                            archived_conversations_entry_row(
                                archived_count,
                                archived_open,
                                archived_search,
                            )
                            .into_element()
                        } else {
                            view().hidden().into_element()
                        }
                    })),
            ),
        scroll_ref,
        move || refreshing.get(),
        move || refresh_from_pull(ui, refreshing),
    );

    view()
        .size_full()
        .relative()
        .flex_col()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(list_view)
        .child(dynamic(move || {
            if archived_open.get() {
                let close_cb: Rc<dyn Fn()> = Rc::new(move || {
                    let _ = archived_open.try_set(false);
                });
                mobile_sheet(
                    "Archived Conversations".to_owned(),
                    false,
                    close_cb,
                    archived_conversations_sheet_body(
                        ui,
                        state,
                        model,
                        archived_search,
                        archived_open,
                    ),
                )
                .into_element()
            } else {
                view().hidden().into_element()
            }
        }))
}
