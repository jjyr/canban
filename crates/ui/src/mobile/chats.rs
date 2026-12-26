//! Mobile Chats root tab & pushed Chat thread view:
//! - Root list: pinned `Bot` (`MAIN_THREAD_ID`), decoupled ACP runtime cold-start check,
//!   and per-`Machine` `General` + `Project` Conversation sections with instant `+` creation.
//! - Pushed thread (`MobileRoute::Chat { thread_id }`): ultra-minimal flat canvas with unified
//!   ACP engine/model pill, collapsible sticky `Needs You (N)` bar (global for `Bot`,
//!   per-thread filtered for Conversations), rich Markdown rendering (Copy action),
//!   inline `ActionCard` buttons wired to `action.resolve`, collapsible Tool Calls, Diff summaries,
//!   animated streaming indicator, in-flight `Queue` + `Stop` (with queue bar `Steer`),
//!   and Conversation / Bot Settings (`Switch Engine/Model`, `Rename`, `Archive`, `Delete`).
use super::{
    CardSegment, MobileRoute, MobileSheet, MobileState, MobileTab,
    chrome::{
        MOBILE_BODY, MOBILE_SECTION, SwipeAction, composer_bottom_pad, debounced_search_signal,
        disclosure_chevron, effective_keyboard_height, empty_state, hairline_divider,
        hairline_divider_inset, hairline_list, hairline_list_inset, ios_header_reconnect_item,
        is_ios, is_web_offline, mobile_connection_alert_strip, mobile_field, mobile_footnote,
        mobile_inline_button, mobile_pushed_header, mobile_sheet, mobile_title, section_header,
        swipe_row, tab_scroll_bottom_pad, trigger_haptic,
    },
};
use crate::chats::{
    commands as chat_commands,
    state::{
        self as chat_state, AcpRuntimesState, has_available_acp_runtime, is_main_bot,
        is_main_thread_id, strip_host_prefix,
    },
    turn_engine::{
        self, FetchPageMode, FetchedMessagesReconcileInput, ThreadFetchSkipDecision,
        ThreadFetchSkipInput, TurnDispatchMode, TurnDispatchRequest,
    },
};
use crate::presenter::*;
use canban_types::{
    AcpSessionState, AppEvent, BotCommandInfo, ChatContentPart, ChatMessage, ChatMessageStatus,
    ChatSenderKind, ChatThread, ChatThreadSummary, ExternalChannelMeta, GLOBAL_PROJECT_ID,
    MAIN_BOT_ID, OrchestratorConfig, PendingAction, PendingActionStatus, ThreadOwner,
    next_chat_follow_state,
};
use canban_ui_kit::{pull_refresh_scroll, tokens::*, *};
use nsh_base::nav_page;
use nsh_core::{
    Haptic,
    element::{desktop::MenuItem, header::HeaderItem},
    prelude::*,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    time::Duration,
};

use super::chat_config::{
    archive_conversation, open_quick_model_picker, open_thread_settings,
    quick_model_picker_sheet_body, thread_settings_sheet_body,
};
use super::chat_messages::{
    MessageRenderEnv, MobileMessageCtx, MobileVisibleMsgItem, chat_thread_loading_skeleton,
    format_mobile_elapsed_short, pulsing_dots, render_mobile_message, render_sticky_needs_you_row,
};
#[allow(unused_imports)]
pub(crate) use super::chat_messages::{render_image_preview, render_mobile_action_card};
use crate::chats::presenters::{
    external_channel_header_lines, format_bot_title, format_plain_preview,
    message_has_visible_content as mobile_message_has_visible_content, qualify_bot_id_for_host,
    resolve_thread_host_id, streaming_phase_label,
};

pub use super::bots::{
    BotChannelBadge, BotListRow, MobileBotsList, NestedExternalThreadRow, build_bots_list,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MobileImageAttachment {
    pub name: String,
    pub mime_type: String,
    pub data_base64: String,
}

/// Returns `true` when any event in `batch` indicates that an open mobile chat
/// thread should refresh its message list (including non-streaming / background
/// Bot replies, completed messages, and in-place message updates).
pub fn should_refresh_chat_on_events(batch: &[AppEvent]) -> bool {
    batch.iter().any(|ev| {
        matches!(
            ev,
            AppEvent::Changed {
                topic: "resync" | "chat",
                ..
            }
        )
    })
}

pub(super) fn is_global_project(project_id: &str) -> bool {
    let bare = canban_types::unqualified_entity_id(project_id.trim());
    canban_types::is_global_project_id(bare) || bare == "__global__"
}

const MAX_MOBILE_ATTACHED_IMAGES: usize = 8;

#[cfg(not(target_arch = "wasm32"))]
fn pick_mobile_images(ui: Ui, attached_images: Signal<Vec<MobileImageAttachment>>) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
    ui.spawn(async move {
        let result = file_dialog()
            .title("Attach images")
            .button_label("Attach")
            .open_files()
            .await;
        match result {
            Ok(paths) if !paths.is_empty() => {
                let mut added = Vec::new();
                for path in paths {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "image.png".to_owned());
                    let Ok(data) = std::fs::read(&path) else {
                        continue;
                    };
                    if data.len() > MAX_IMAGE_BYTES {
                        let _ = ui
                            .operation_error
                            .try_set(format!("{name} exceeds 8 MiB image limit"));
                        continue;
                    }
                    let mime = nsh_core::platform::clipboard::Image::sniff(&data)
                        .map(|img| img.mime.to_owned())
                        .or_else(|| {
                            let ext = path
                                .extension()
                                .and_then(|e| e.to_str())
                                .map(str::to_ascii_lowercase)?;
                            match ext.as_str() {
                                "png" => Some("image/png".to_owned()),
                                "jpg" | "jpeg" => Some("image/jpeg".to_owned()),
                                "gif" => Some("image/gif".to_owned()),
                                "webp" => Some("image/webp".to_owned()),
                                _ => None,
                            }
                        });
                    let Some(mime_type) = mime else {
                        continue;
                    };
                    added.push(MobileImageAttachment {
                        name,
                        mime_type,
                        data_base64: STANDARD.encode(&data),
                    });
                }
                if !added.is_empty()
                    && let Some(mut list) = attached_images.try_get()
                {
                    let remaining = MAX_MOBILE_ATTACHED_IMAGES.saturating_sub(list.len());
                    if added.len() > remaining {
                        ui.notify("Up to 8 images per message");
                    }
                    list.extend(added.into_iter().take(remaining));
                    let _ = attached_images.try_set(list);
                }
            }
            Ok(_) => {}
            Err(err) => {
                let _ = ui.operation_error.try_set(err);
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
fn pick_mobile_images(ui: Ui, attached_images: Signal<Vec<MobileImageAttachment>>) {
    ui.spawn(async move {
        let picked = crate::backend_web::pick_web_images().await;
        if picked.is_empty() {
            return;
        }
        let added: Vec<MobileImageAttachment> = picked
            .into_iter()
            .filter(|img| !img.data_base64.trim().is_empty())
            .map(|img| MobileImageAttachment {
                name: if img.name.trim().is_empty() {
                    "image.png".to_owned()
                } else {
                    img.name
                },
                mime_type: if img.media_type.trim().is_empty() {
                    "image/png".to_owned()
                } else {
                    img.media_type
                },
                data_base64: img.data_base64,
            })
            .collect();
        if !added.is_empty()
            && let Some(mut list) = attached_images.try_get()
        {
            let remaining = MAX_MOBILE_ATTACHED_IMAGES.saturating_sub(list.len());
            if added.len() > remaining {
                ui.notify("Up to 8 images per message");
            }
            list.extend(added.into_iter().take(remaining));
            let _ = attached_images.try_set(list);
        }
    });
}

fn to_chat_images(
    ui: Ui,
    imgs: Vec<MobileImageAttachment>,
) -> Vec<chat_state::ChatImageAttachment> {
    let now_ms = ui.now_ms();
    imgs.into_iter()
        .map(|img| chat_state::ChatImageAttachment {
            id: ui.chats.next_request_key("mob-img", now_ms),
            name: img.name,
            mime_type: img.mime_type,
            data_base64: img.data_base64,
        })
        .collect()
}

fn from_chat_images(imgs: Vec<chat_state::ChatImageAttachment>) -> Vec<MobileImageAttachment> {
    imgs.into_iter()
        .map(|img| MobileImageAttachment {
            name: img.name,
            mime_type: img.mime_type,
            data_base64: img.data_base64,
        })
        .collect()
}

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

pub(super) fn status_pill(label_text: impl Into<SharedString>, tone: Tone) -> View {
    let (bg, fg) = tone_colors(tone);
    view()
        .px_1p5()
        .py_0p5()
        .rounded_full()
        .bg(bg)
        .flex_shrink_0()
        .child(
            text(label_text.into())
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg),
        )
}

pub(super) fn compact_age(now_ms: u64, ts: u64) -> String {
    crate::components::activity::compact_duration(now_ms.saturating_sub(ts))
}

/// Total actionable badge count for the mobile `Chats` tab, aligned with desktop (`needs_you.max(unread)`).
pub(crate) fn badge_count(ui: Ui) -> usize {
    ui.snapshot.with(|s| {
        let needs_you = chat_state::needs_you_count_all_hosts(s);
        let unread = chat_state::visible_chats_unread_count_all_hosts(s);
        needs_you.max(unread)
    })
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

fn thread_conversation_project_id(thread: &ChatThreadSummary) -> Option<&str> {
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
            if !thread.owner.is_conversation() {
                continue;
            }
            let thread_host = s.host_of(&thread.id);
            let raw_pid = thread_conversation_project_id(thread);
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
                "New conversation".to_owned()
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
                b.last_message_at
                    .cmp(&a.last_message_at)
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

pub(super) fn remote_host_for_entity(ui: Ui, entity_id: &str) -> Option<String> {
    if let Some((host, _)) = canban_types::split_qualified_host_id(entity_id) {
        return (host != "local" && !host.is_empty()).then(|| host.to_owned());
    }
    ui.snapshot.with_untracked(|s| {
        let host = s.host_of(entity_id);
        (host != "local" && !host.is_empty()).then(|| host.to_owned())
    })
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
        bot_id: Some(MAIN_BOT_ID.to_owned()),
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
        created_at: now_ms,
    };
    ui.snapshot.update(|s| {
        if !target_host.is_empty() {
            s.entity_hosts
                .insert(thread_id.clone(), target_host.clone());
        }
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
                    if !target_host.is_empty() {
                        snap.entity_hosts
                            .insert(server_tid.clone(), target_host.clone());
                    }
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
                        snap.entity_hosts.remove(&optimistic_tid);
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
                    s.entity_hosts.remove(&optimistic_tid);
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
        .rounded(px(4.))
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
    let orch_waiting_perm = row
        .active_orchestration
        .as_ref()
        .is_some_and(|b| b.waiting_permission_count > 0);
    let orch_counter = crate::chats::orchestration::format_thread_orchestration_counter(
        row.active_orchestration.as_ref(),
    );
    let is_active = row.active_state.is_some_and(|st| st.is_active()) || orch_counter.is_some();
    let effective_needs = row.needs_you.max(
        row.active_orchestration
            .as_ref()
            .map(|b| b.waiting_permission_count as usize)
            .unwrap_or(0),
    );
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
                        .children(if orch_waiting_perm {
                            Some(status_dot(ATTENTION))
                        } else if is_active {
                            Some(super::chrome::mobile_live_dot(ACCENT))
                        } else {
                            None
                        })
                        .children(orch_counter.map(|c| {
                            text(c)
                                .font_family(MONO_FONT)
                                .text_size(px(11.))
                                .text_color(MUTED)
                                .tabular_nums()
                                .flex_shrink_0()
                        }))
                        .child(
                            text(row.title)
                                .text_size(px(14.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(TEXT)
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        )
                        .children(
                            age_text.map(|age| mobile_footnote(age).tabular_nums().flex_shrink_0()),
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
                .children((effective_needs > 0).then(|| {
                    view()
                        .px_2()
                        .py_0p5()
                        .rounded_full()
                        .bg(if orch_waiting_perm {
                            ATTENTION_FILL
                        } else {
                            ACCENT_FILL
                        })
                        .child(
                            text(format!("Needs You {effective_needs}"))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(ON_ACCENT)
                                .tabular_nums(),
                        )
                }))
                .children((effective_needs == 0 && row.unread > 0).then(|| {
                    view().px_1p5().py_0p5().rounded_full().bg(INSET).child(
                        text(row.unread.to_string())
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(TEXT)
                            .tabular_nums(),
                    )
                }))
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
                    .rounded(px(8.))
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
                                .rounded(px(12.))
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
                                            .rounded(px(8.))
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
                                                                .rounded(px(6.))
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
                                                                        .rounded(px(8.))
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

#[derive(Clone, PartialEq)]
pub(super) struct ChatThreadViewModel {
    pub(super) thread_id: String,
    pub(super) host_id: String,
    pub(super) host_name: String,
    pub(super) host_offline: bool,
    pub(super) is_multi_host: bool,
    pub(super) bot_id: Option<String>,
    pub(super) session: canban_types::ResolvedSessionConfig,
    pub(super) bot_enabled: bool,
    pub(super) title: String,
    pub(super) subtitle: Option<String>,
    pub(super) acp_label: String,
    pub(super) has_acp_runtime: bool,
    pub(super) supports_image: bool,
    pub(super) is_main: bool,
    pub(super) is_conversation: bool,
    pub(super) is_task_thread: bool,
    pub(super) scope_id: Option<String>,
    pub(super) card_id: Option<String>,
    pub(super) last_sequence: u64,
    pub(super) active_acp_state: Option<AcpSessionState>,
    pub(super) open_actions: Vec<PendingAction>,
    pub(super) shell_terminal_id: Option<String>,
    pub(super) bot_names: BTreeMap<String, (String, bool)>,
    pub(super) external_channel: Option<ExternalChannelMeta>,
}

pub(super) fn resolve_model_display_name(
    agent: &str,
    model_id: &str,
    runtimes: &AcpRuntimesState,
) -> String {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let collapsed = super::bots::collapsed_models_for_agent(runtimes, agent);
    if let Some((_, label)) = collapsed
        .iter()
        .find(|(id, _)| super::bots::matches_collapsed_model(trimmed, id, &collapsed))
    {
        return label.clone();
    }
    if let Some(caps) = runtimes
        .runtime(agent)
        .and_then(|r| r.capabilities.as_ref())
        && let Some(opt) = caps
            .models
            .iter()
            .find(|opt| opt.id.trim().eq_ignore_ascii_case(trimmed))
    {
        let name = opt.name.trim();
        if !name.is_empty() {
            return name.to_owned();
        }
    }
    trimmed.to_owned()
}

pub fn format_thread_acp_label(
    agent: &str,
    model: Option<&str>,
    effort: Option<&str>,
    orchestrator: Option<&OrchestratorConfig>,
    runtimes: &AcpRuntimesState,
) -> String {
    let resolved = chat_state::resolve_ui_session_config_from_layers(
        canban_types::SessionConfigLayer {
            agent: Some(agent),
            model,
            effort,
            orchestrator,
        },
        None,
        runtimes,
    );
    format_resolved_mobile_session_label(&resolved, runtimes)
}

fn format_resolved_mobile_session_label(
    resolved: &canban_types::ResolvedSessionConfig,
    runtimes: &AcpRuntimesState,
) -> String {
    let agent = resolved.agent.as_str();
    let rt = runtimes.runtime(agent);
    let eff_model = resolved.display_model.as_deref();
    let eff_is_orch = eff_model.is_some_and(chat_state::is_any_orchestrator_model_id)
        && (!runtimes.loaded || super::bots::runtime_supports_orchestrator(runtimes, agent));
    if eff_is_orch {
        return format!(
            "{agent} · {}",
            chat_state::acp_orchestrator_pill_summary(resolved.effective_orchestrator.as_ref(), rt)
        );
    }
    let (norm_model, norm_effort) = super::bots::normalize_legacy_model_and_effort(
        eff_model,
        resolved.configured_effort.as_deref(),
        runtimes,
        agent,
    );
    let resolved_effort =
        chat_state::resolve_effective_display_effort(rt, eff_model, norm_effort.as_deref());
    let mut parts = vec![agent.to_owned()];
    if !norm_model.is_empty() {
        let display = resolve_model_display_name(agent, &norm_model, runtimes);
        if !display.is_empty() {
            parts.push(display);
        }
    }
    if let Some(eff_lbl) = chat_state::reasoning_effort_short_label(resolved_effort.as_deref()) {
        parts.push(eff_lbl.to_owned());
    }
    parts.join(" · ")
}

fn build_thread_view_model(ui: Ui, thread_id: &str) -> ChatThreadViewModel {
    let profiles = ui.runtimes.get();
    let hosts = ui.hosts.get();
    let thread_host = ui.snapshot.with(|s| resolve_thread_host_id(s, thread_id));
    let runtimes = chat_state::acp_runtimes_for_host(ui, &thread_host);
    let raw_has_acp_runtime = has_available_acp_runtime(&runtimes, &profiles);
    let web_offline = is_web_offline();
    ui.snapshot.with(|s| {
        let is_multi_host = chat_state::is_multi_host_workspace(s, &hosts);
        let host_name = chat_state::resolve_host_display_name(s, &hosts, &thread_host);
        let host_offline = chat_state::is_host_offline(s, &hosts, &thread_host);
        let has_acp_runtime =
            raw_has_acp_runtime || host_offline || web_offline || !runtimes.loaded;
        let thread = s.chat_threads.iter().find(|t| t.id == thread_id);
        let card_id = chat_state::card_id_for_thread(s, thread_id);
        let is_task_thread = card_id.is_some();
        let is_conversation = !is_task_thread
            && (thread.is_some_and(|t| t.owner.is_conversation())
                || strip_host_prefix(thread_id).starts_with("thread:conv-"));
        let is_thread_configurable = is_conversation || is_task_thread;
        let owner_bot_id = thread.and_then(|t| match &t.owner {
            ThreadOwner::Bot { bot_id } => Some(bot_id.as_str()),
            _ => None,
        });
        let thread_bot_id = thread
            .and_then(|t| t.external_channel.as_ref().map(|e| e.bound_bot_id.as_str()))
            .or_else(|| thread.and_then(|t| t.bot_id.as_deref()))
            .or(owner_bot_id);
        let bot = thread_bot_id
            .and_then(|bid| {
                s.bots
                    .iter()
                    .find(|b| b.id == bid && s.host_of(&b.id) == thread_host)
                    .or_else(|| {
                        s.bots.iter().find(|b| {
                            s.host_of(&b.id) == thread_host
                                && strip_host_prefix(&b.id) == strip_host_prefix(bid)
                        })
                    })
            })
            .or_else(|| {
                if is_main_thread_id(thread_id) || is_conversation {
                    s.bots
                        .iter()
                        .find(|b| is_main_bot(b) && s.host_of(&b.id) == thread_host)
                } else {
                    None
                }
            });
        let is_main = !is_conversation
            && !is_task_thread
            && (is_main_thread_id(thread_id) || bot.is_some_and(is_main_bot));
        let scope_id = thread
            .and_then(|t| thread_conversation_project_id(t).map(str::to_owned))
            .or_else(|| thread.and_then(|t| t.scope_id.clone()))
            .or_else(|| chat_state::card_for_thread(s, thread_id).map(|c| c.project_id.clone()))
            .or_else(|| bot.and_then(|b| b.scope_id.clone()));
        let subtitle = if is_conversation {
            let label = match scope_id.as_deref() {
                None => chat_state::general_display_name(s, &thread_host),
                Some(pid) if is_global_project(pid) => {
                    chat_state::general_display_name(s, &thread_host)
                }
                Some(pid) => s
                    .projects
                    .iter()
                    .find(|p| {
                        p.id == pid
                            || (s.host_of(&p.id) == thread_host
                                && strip_host_prefix(&p.id) == strip_host_prefix(pid))
                    })
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| chat_state::general_display_name(s, &thread_host)),
            };
            Some(label)
        } else {
            None
        };
        let title = if let Some(card) = chat_state::card_for_thread(s, thread_id) {
            if !card.title.trim().is_empty() {
                card.title.clone()
            } else {
                format!("Task #{}", card.number)
            }
        } else if is_conversation {
            thread
                .map(|t| t.title.clone())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| "New conversation".to_owned())
        } else if is_main {
            let raw = bot
                .map(|b| b.name.clone())
                .or_else(|| thread.map(|t| t.title.clone()))
                .unwrap_or_default();
            format_bot_title(&raw, true)
        } else {
            bot.map(|b| format_bot_title(&b.name, false))
                .or_else(|| {
                    thread
                        .map(|t| t.title.clone())
                        .filter(|n| !n.trim().is_empty())
                })
                .unwrap_or_else(|| "Chat".to_owned())
        };
        let session = chat_state::resolve_ui_session_config(thread, bot, &runtimes);
        let acp_label = format_resolved_mobile_session_label(&session, &runtimes);
        let supports_image = match runtimes
            .runtime(&session.agent)
            .and_then(|r| r.capabilities.as_ref())
        {
            Some(caps) => caps.supports_image,
            None => chat_state::bot_supports_image(&runtimes, bot),
        };
        let bot_enabled = if is_thread_configurable {
            true
        } else {
            bot.map(|b| b.enabled).unwrap_or(true)
        };
        let active_acp_state = s
            .acp_sessions
            .iter()
            .find(|a| a.thread_id == thread_id && a.state.is_active())
            .map(|a| a.state)
            .or_else(|| thread.and_then(|t| t.active_acp_state));

        let external_channel = thread.and_then(|t| t.external_channel.clone());
        let resolved_bot_id = bot
            .map(|b| b.id.clone())
            .or_else(|| thread_bot_id.map(|bid| qualify_bot_id_for_host(s, &thread_host, bid)));
        let bare_bot_id = resolved_bot_id
            .as_deref()
            .map(strip_host_prefix)
            .unwrap_or(MAIN_BOT_ID);

        let open_actions: Vec<PendingAction> = s
            .pending_actions
            .iter()
            .filter(|a| {
                if !a.status.is_open() || chat_state::pending_action_host(s, a) != thread_host {
                    return false;
                }
                if external_channel.is_some() {
                    a.thread_id == thread_id
                } else if !is_conversation && !is_task_thread {
                    chat_state::pending_action_matches_bot(
                        s,
                        a,
                        &thread_host,
                        bare_bot_id,
                        thread_id,
                        is_main,
                    )
                } else {
                    a.thread_id == thread_id
                        || card_id.as_deref().is_some_and(|cid| {
                            a.resource_ref
                                .as_ref()
                                .is_some_and(|r| r.kind == "card" && r.id == cid)
                        })
                }
            })
            .cloned()
            .collect();

        let shell_terminal_id = s
            .terminals
            .iter()
            .find(|t| {
                if let Some(cid) = card_id.as_deref() {
                    t.origin_card_id.as_deref() == Some(cid)
                } else if let Some(pid) = scope_id.as_deref() {
                    t.origin_card_id.as_deref().is_some_and(|cid| {
                        s.cards.iter().any(|c| c.id == cid && c.project_id == pid)
                    })
                } else {
                    false
                }
            })
            .map(|t| t.id.clone());

        let bot_names = s
            .bots
            .iter()
            .map(|b| (b.id.clone(), (b.name.clone(), is_main_bot(b))))
            .collect();

        ChatThreadViewModel {
            thread_id: thread_id.to_owned(),
            host_id: thread_host,
            host_name,
            host_offline,
            is_multi_host,
            bot_id: resolved_bot_id,
            session,
            bot_enabled,
            title,
            subtitle,
            acp_label,
            has_acp_runtime,
            supports_image,
            is_main,
            is_conversation,
            is_task_thread,
            scope_id,
            card_id,
            last_sequence: thread.map(|t| t.last_sequence).unwrap_or(0),
            active_acp_state,
            open_actions,
            shell_terminal_id,
            bot_names,
            external_channel,
        }
    })
}

fn card_has_workspace(card: &canban_types::Card) -> bool {
    card.worktree.is_some()
        || card.branch.is_some()
        || card.is_github_pr()
        || card.pull_request.is_some()
}

fn thread_diff_card_id(ui: Ui, m: &ChatThreadViewModel) -> Option<String> {
    if let Some(cid) = m.card_id.as_deref() {
        return ui.snapshot.with_untracked(|s| {
            s.cards
                .iter()
                .find(|c| c.id == cid && card_has_workspace(c))
                .map(|c| c.id.clone())
        });
    }
    let pid = m.scope_id.as_deref().filter(|p| !is_global_project(p))?;
    ui.snapshot.with_untracked(|s| {
        s.cards
            .iter()
            .find(|c| c.project_id == pid && c.active() && card_has_workspace(c))
            .map(|c| c.id.clone())
    })
}

fn encode_thread_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

fn handle_workbench_action(
    ui: Ui,
    state: MobileState,
    m: &ChatThreadViewModel,
    action: &str,
    bot_settings_open: Signal<bool>,
) {
    trigger_haptic(Haptic::Selection);
    match action {
        "bot_settings" | "channel_bindings" | "rename" | "delete" => {
            open_thread_settings(ui, state, m, bot_settings_open);
        }
        "archive" => {
            if m.is_conversation {
                archive_conversation(ui, state, m.thread_id.clone(), bot_settings_open);
            }
        }
        "copy_link" => {
            let link = format!("/?thread={}", encode_thread_query(&m.thread_id));
            drop(set_clipboard_text(&link));
            ui.notify("Link copied");
        }
        "board" => {
            if let Some(pid) = m.scope_id.clone().filter(|p| !is_global_project(p)) {
                ui.project.set(pid);
            }
            state.select_tab(MobileTab::Board);
        }
        "diff" => {
            if let Some(cid) = thread_diff_card_id(ui, m) {
                state.push_card(cid, CardSegment::Diff);
            } else {
                ui.notify("No active Card diff");
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        "shell" => {
            if let Some(tid) = m.shell_terminal_id.clone() {
                state.push_terminal(tid);
            } else if let Some(cid) = m.card_id.clone() {
                state.push_card(cid, CardSegment::Shell);
            } else {
                ui.notify("No active shell session");
            }
        }
        _ => {}
    }
}

/// Compact ACP engine/model label for a thread (used by Task Card Conversation header).
pub(super) fn thread_acp_label(ui: Ui, thread_id: &str) -> String {
    build_thread_view_model(ui, thread_id).acp_label
}

/// Reusable mobile Conversation body (ACP engine bar, Needs You strip, streaming feed,
/// `/` slash command & skill picker, and unified Composer) shared by `pushed_page` and
/// `mobile/card.rs` (`CardSegment::Conversation`).
pub(super) fn embedded_thread_view_with_settings(
    ui: Ui,
    state: MobileState,
    thread_id: String,
    top_slot: Option<AnyElement>,
    quick_model_picker_open: Signal<bool>,
) -> View {
    let init_host = ui
        .snapshot
        .with_untracked(|s| resolve_thread_host_id(s, &thread_id));
    chat_state::ensure_acp_runtimes_for_host(ui, &init_host);
    let model = computed({
        let tid = thread_id.clone();
        move || build_thread_view_model(ui, &tid)
    });
    let bot_settings_open = signal(false);
    thread_view_inner(
        ui,
        state,
        thread_id,
        model,
        bot_settings_open,
        quick_model_picker_open,
        top_slot,
    )
}

/// Pushed mobile Chat thread page (`MobileRoute::Chat { thread_id }`).
pub fn pushed_page(ui: Ui, state: MobileState, thread_id: String) -> impl IntoElement {
    let init_host = ui
        .snapshot
        .with_untracked(|s| resolve_thread_host_id(s, &thread_id));
    chat_state::ensure_acp_runtimes_for_host(ui, &init_host);
    let model = computed({
        let tid = thread_id.clone();
        move || build_thread_view_model(ui, &tid)
    });
    let initial_drawer_open = if ui.chats.drawer_open.get_untracked() {
        ui.chats.drawer_open.set(false);
        let m_init = model.get_untracked();
        if m_init.is_conversation || m_init.is_task_thread {
            true
        } else {
            open_thread_settings(ui, state, &m_init, signal(false));
            false
        }
    } else {
        false
    };
    let bot_settings_open = signal(initial_drawer_open);
    let quick_model_picker_open = signal(false);
    let body = thread_view_inner(
        ui,
        state,
        thread_id.clone(),
        model,
        bot_settings_open,
        quick_model_picker_open,
        None,
    );
    pushed_page_shell(
        ui,
        state,
        thread_id,
        model,
        bot_settings_open,
        quick_model_picker_open,
        body,
    )
}

use crate::components::composer::{
    ComposerTrigger, ComposerTriggerKind, apply_composer_completion, collect_agent_candidates,
    collect_task_candidates, detect_composer_trigger,
};

fn thread_view_inner(
    ui: Ui,
    state: MobileState,
    thread_id: String,
    model: Memo<ChatThreadViewModel>,
    bot_settings_open: Signal<bool>,
    quick_model_picker_open: Signal<bool>,
    top_slot: Option<AnyElement>,
) -> View {
    // Retry loading ACP runtimes whenever the active thread's host changes or reconnects.
    let runtime_host_state = computed(move || model.with(|m| (m.host_id.clone(), m.host_offline)));
    effect(move || {
        let (host_id, host_offline) = runtime_host_state.get();
        if !host_offline {
            chat_state::ensure_acp_runtimes_for_host(ui, &host_id);
        }
    });
    let needs_you_expanded = signal(true);
    chat_state::hydrate_thread_from_cache(ui, &thread_id);
    let (initial_msgs, initial_has_more_before, initial_initialized, _) =
        turn_engine::cached_thread_snapshot(ui, &thread_id).unwrap_or_default();
    let initially_hydrated = !initial_msgs.is_empty() || initial_initialized;
    let messages: Signal<Vec<ChatMessage>> = signal(initial_msgs);
    let has_more_before = signal(initial_has_more_before);
    let loading_older = signal(false);
    let visible_limit = signal(10_usize);
    let hydrated = signal(initially_hydrated);
    if !initially_hydrated {
        let hydrate_timer = set_timeout(Duration::from_millis(16), move || {
            let _ = hydrated.try_set(true);
        });
        cleanup(move || {
            drop(hydrate_timer);
        });
    }
    let scroll_ref = element_ref();
    let follow = signal(true);
    let unseen_below = signal(0_usize);
    let prev_msg_len = stored(messages.with_untracked(Vec::len));
    let retry_tick = signal(0u64);
    let force_reload_tick = signal(0u64);
    let loading = signal(false);
    let load_error = signal(String::new());
    let initial_draft = ui
        .chats
        .composer
        .drafts_by_thread
        .with_untracked(|map| map.get(&thread_id).cloned().unwrap_or_default());
    let draft = signal(initial_draft);
    let attached_images: Signal<Vec<MobileImageAttachment>> = signal(Vec::new());
    {
        let tid_key = thread_id.clone();
        effect(move || {
            let text_now = draft.get();
            let imgs_now = attached_images.get();
            let refs: Vec<(&str, &str, &str)> = imgs_now
                .iter()
                .map(|i| {
                    (
                        i.name.as_str(),
                        i.mime_type.as_str(),
                        i.data_base64.as_str(),
                    )
                })
                .collect();
            let cur_fp = chat_state::send_payload_fingerprint(&text_now, &refs);
            turn_engine::invalidate_stale_pending_send_key(ui, &tid_key, &cur_fp);
        });
    }
    let expanded_tools: Signal<BTreeSet<String>> = signal(BTreeSet::new());
    let fetch_epoch = stored(0u64);
    let bot_commands: Signal<Vec<BotCommandInfo>> = signal(Vec::new());
    let commands_epoch = stored(0u64);
    let commands_key = stored(Option::<(String, String, String)>::None);
    let commands_event_tick = signal(0u64);
    let last_commands_event_tick = stored(0u64);
    let last_marked_read: Signal<Option<(String, u64)>> = signal(None);
    let last_scroll_metrics = stored((0.0_f32, 0.0_f32));
    let pending_prepend_anchor: Stored<Option<(f32, f32)>> = stored(None);
    let last_scroll_tid = stored(String::new());
    effect(move || {
        let tid = model.with(|m| m.thread_id.clone());
        let msg_len = messages.with(Vec::len);
        let is_hydrated = hydrated.get();
        let is_following = follow.get();
        if last_scroll_tid.replace(tid.clone()) != tid {
            pending_prepend_anchor.replace(None);
            follow.set(true);
            unseen_below.set(0);
            prev_msg_len.replace(msg_len);
        } else {
            let prev_len = prev_msg_len.replace(msg_len);
            if is_following {
                if unseen_below.get_untracked() > 0 {
                    unseen_below.set(0);
                }
            } else if msg_len > prev_len && pending_prepend_anchor.get().is_none() {
                unseen_below.update(|n| *n = n.saturating_add(msg_len - prev_len));
            }
        }
        if is_hydrated && msg_len > 0 && is_following {
            scroll_ref.scroll_to_end(false);
        }
    });
    let last_reconnect_epoch = stored(ui.reconnect_epoch.get_untracked());

    // Unified real-time `BackendEvent::ChatDelta` observer shared by Native Mobile and WebUI:
    // Coalesces bursty text/thinking appends with a deterministic 32ms leading+trailing gate
    // while flushing immediately on `FullMessage`, structural part/status changes, or >= 32ms elapsed.
    const DELTA_COALESCE_MS: u64 = 32;
    let last_seen_delta_seq = stored(ui.chats.sync_cursors.delta_seq.get_untracked());
    let pending_delta_patches: std::rc::Rc<std::cell::RefCell<Vec<canban_types::ChatDeltaPatch>>> =
        std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let pending_delta_rolled_over = std::rc::Rc::new(std::cell::Cell::new(false));
    let last_delta_flush_ms = std::rc::Rc::new(std::cell::Cell::new(0_u64));
    let delta_flush_timer: std::rc::Rc<std::cell::RefCell<Option<Spawned<()>>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let delta_disposed = std::rc::Rc::new(std::cell::Cell::new(false));
    {
        let delta_flush_timer = std::rc::Rc::clone(&delta_flush_timer);
        let pending_delta_patches = std::rc::Rc::clone(&pending_delta_patches);
        let pending_delta_rolled_over = std::rc::Rc::clone(&pending_delta_rolled_over);
        let delta_disposed = std::rc::Rc::clone(&delta_disposed);
        cleanup(move || {
            delta_disposed.set(true);
            pending_delta_patches.borrow_mut().clear();
            pending_delta_rolled_over.set(false);
            if let Some(handle) = delta_flush_timer.borrow_mut().take() {
                handle.cancel();
            }
        });
    }
    let flush_pending_deltas = {
        let tid_flush = thread_id.clone();
        let delta_flush_timer = std::rc::Rc::clone(&delta_flush_timer);
        let pending_delta_patches = std::rc::Rc::clone(&pending_delta_patches);
        let pending_delta_rolled_over = std::rc::Rc::clone(&pending_delta_rolled_over);
        let last_delta_flush_ms = std::rc::Rc::clone(&last_delta_flush_ms);
        let delta_disposed = std::rc::Rc::clone(&delta_disposed);
        std::rc::Rc::new(move || {
            if let Some(handle) = delta_flush_timer.borrow_mut().take() {
                handle.cancel();
            }
            if delta_disposed.get() {
                pending_delta_patches.borrow_mut().clear();
                pending_delta_rolled_over.set(false);
                return;
            }
            let patches = std::mem::take(&mut *pending_delta_patches.borrow_mut());
            let rolled_over = pending_delta_rolled_over.replace(false);
            if !rolled_over && patches.is_empty() {
                return;
            }
            let Some(mut list) = messages.try_get() else {
                return;
            };
            let list_before = rolled_over.then(|| list.clone());
            let mut needs_fallback = false;
            let mut merged_from_cache = false;
            if rolled_over {
                // `delta_log` evicted entries between `prev_seq + 1` and `log.front()`; merge
                // monotonically from `ui.chats.threads[tid]` (updated inline by
                // `apply_chat_delta_event`) and request a fallback reload if the thread cache is
                // uninitialized or any message remains `Streaming`.
                let cached_entry = turn_engine::cached_thread_snapshot(ui, &tid_flush)
                    .map(|(msgs, _, init, _)| (init, msgs));
                if let Some((initialized, cached_msgs)) = cached_entry {
                    if !cached_msgs.is_empty() {
                        chat_state::merge_chat_messages_monotonic(&mut list, cached_msgs, false);
                        merged_from_cache = true;
                    }
                    if !initialized {
                        needs_fallback = true;
                    }
                } else {
                    needs_fallback = true;
                }
            }
            // When `rolled_over` already merged `ui.chats.threads[tid]`, skip replaying
            // `patches`: `apply_chat_delta_event` already applied every delta up to
            // `delta_seq` inline to `ui.chats.threads[tid]`, so re-applying surviving
            // `AppendText`/`AppendThinking` patches would double-append chunks on an
            // active `Streaming` message.
            if !merged_from_cache {
                for patch in patches {
                    if matches!(
                        patch,
                        canban_types::ChatDeltaPatch::SessionTokenUsage { .. }
                    ) {
                        continue;
                    }
                    if let canban_types::ChatDeltaPatch::FullMessage { message } = patch {
                        if let Some(key) = message.client_request_key.as_deref() {
                            list.retain(|m| {
                                !(chat_state::is_placeholder_message(m)
                                    && m.client_request_key.as_deref() == Some(key))
                            });
                        }
                        if let Some(existing) = list.iter_mut().find(|m| m.id == message.id) {
                            *existing =
                                canban_sync::merge_chat_message_monotonic(existing, &message);
                        } else {
                            list.push(message);
                        }
                        chat_state::sort_chat_messages_preserving_order(&mut list);
                    } else {
                        let (ok, _) =
                            chat_state::apply_incremental_delta_to_messages(&mut list, &patch);
                        if !ok {
                            needs_fallback = true;
                        }
                    }
                }
            }
            if rolled_over
                && list
                    .iter()
                    .any(|m| m.status == ChatMessageStatus::Streaming)
            {
                needs_fallback = true;
            }
            last_delta_flush_ms.set(ui.now_ms());
            let list_changed = list_before.as_ref().is_none_or(|before| before != &list);
            if list_changed {
                let _ = messages.try_set(list);
                let _ = hydrated.try_set(true);
            }
            if needs_fallback && let Some(n) = force_reload_tick.try_get() {
                let _ = force_reload_tick.try_set(n.wrapping_add(1));
            }
        })
    };
    {
        let tid_delta = thread_id.clone();
        let pending_delta_patches = std::rc::Rc::clone(&pending_delta_patches);
        let pending_delta_rolled_over = std::rc::Rc::clone(&pending_delta_rolled_over);
        let last_delta_flush_ms = std::rc::Rc::clone(&last_delta_flush_ms);
        let delta_flush_timer = std::rc::Rc::clone(&delta_flush_timer);
        let flush_pending_deltas = std::rc::Rc::clone(&flush_pending_deltas);
        effect(move || {
            let cur_seq = ui.chats.sync_cursors.delta_seq.get();
            let prev_seq = last_seen_delta_seq.get();
            if cur_seq == prev_seq {
                return;
            }
            last_seen_delta_seq.replace(cur_seq);
            let (rolled_over, matching): (bool, Vec<canban_types::ChatDeltaPatch>) = ui
                .chats
                .delta_log
                .try_with(|log| {
                    let rolled = log
                        .front()
                        .is_some_and(|(first, _, _)| *first > prev_seq.saturating_add(1));
                    let patches = log
                        .iter()
                        .filter(|(seq, ev_tid, _)| {
                            *seq > prev_seq
                                && (ev_tid == &tid_delta
                                    || strip_host_prefix(ev_tid) == strip_host_prefix(&tid_delta))
                        })
                        .map(|(_, _, patch)| patch.clone())
                        .collect();
                    (rolled, patches)
                })
                .unwrap_or((false, Vec::new()));
            if !rolled_over && matching.is_empty() {
                return;
            }
            if rolled_over {
                pending_delta_rolled_over.set(true);
            }
            let has_immediate_patch = rolled_over
                || matching.iter().any(|patch| {
                    !matches!(
                        patch,
                        canban_types::ChatDeltaPatch::AppendText { .. }
                            | canban_types::ChatDeltaPatch::AppendThinking { .. }
                    )
                });
            pending_delta_patches.borrow_mut().extend(matching);
            let now_ms = ui.now_ms();
            let last_ms = last_delta_flush_ms.get();
            let elapsed = now_ms.saturating_sub(last_ms);
            if !cfg!(target_arch = "wasm32")
                || has_immediate_patch
                || last_ms == 0
                || elapsed >= DELTA_COALESCE_MS
            {
                flush_pending_deltas();
            } else if delta_flush_timer.borrow().is_none() {
                let wait_ms = DELTA_COALESCE_MS.saturating_sub(elapsed).max(1);
                let timer_cb = std::rc::Rc::clone(&delta_flush_timer);
                let flush_cb = std::rc::Rc::clone(&flush_pending_deltas);
                let handle = set_timeout(Duration::from_millis(wait_ms), move || {
                    let _ = timer_cb.borrow_mut().take();
                    flush_cb();
                });
                *delta_flush_timer.borrow_mut() = Some(handle);
            }
        });
    }

    let is_streaming = computed(move || {
        let m = model.get();
        let msg_active = messages.with(|list| {
            list.iter()
                .any(|msg| msg.status == ChatMessageStatus::Streaming)
        });
        msg_active || chat_state::thread_is_streaming_reactive(ui, &m.thread_id)
    });

    // Keep Mobile's local `messages` signal synchronized whenever shared `ui.chats.threads`
    // changes via non-`ChatDelta` paths (`load_thread_messages`, `send_payload`,
    // `hydrate_thread_from_cache`, `stop_turn`, action-card status updates). `ChatDelta` writes
    // never bump `thread_messages_sync`, keeping streaming exclusively on the coalesced
    // `delta_seq` / `delta_log` path without duplicate appends or WASM coalescing bypasses.
    {
        let tid_sync = thread_id.clone();
        let delta_flush_timer = std::rc::Rc::clone(&delta_flush_timer);
        let pending_delta_patches = std::rc::Rc::clone(&pending_delta_patches);
        let pending_delta_rolled_over = std::rc::Rc::clone(&pending_delta_rolled_over);
        let last_seen_sync = stored(
            ui.chats
                .sync_cursors
                .thread_messages_sync
                .with_untracked(|(seq, _)| *seq),
        );
        effect(move || {
            let (sync_seq, changed_tid) = ui.chats.sync_cursors.thread_messages_sync.get();
            if sync_seq == last_seen_sync.replace(sync_seq) {
                return;
            }
            if changed_tid != tid_sync
                && strip_host_prefix(&changed_tid) != strip_host_prefix(&tid_sync)
            {
                return;
            }
            // Cancel any buffered delta timer & clear pending patches before syncing from
            // `ui.chats.threads` (which already reflects all applied deltas up to `delta_seq`)
            // so buffered chunks can never double-apply on top of the synced snapshot.
            if let Some(handle) = delta_flush_timer.borrow_mut().take() {
                handle.cancel();
            }
            pending_delta_patches.borrow_mut().clear();
            pending_delta_rolled_over.set(false);
            let Some((cached_msgs, _, entry_initialized, _)) =
                turn_engine::cached_thread_snapshot(ui, &tid_sync)
            else {
                return;
            };
            if entry_initialized {
                if messages.with_untracked(|cur| cur != &cached_msgs) {
                    let _ = messages.try_set(cached_msgs);
                    let _ = hydrated.try_set(true);
                }
            } else if !cached_msgs.is_empty()
                && let Some(mut list) = messages.try_get()
            {
                let before = list.clone();
                chat_state::merge_chat_messages_monotonic(&mut list, cached_msgs, false);
                if list != before {
                    let _ = messages.try_set(list);
                    let _ = hydrated.try_set(true);
                }
            }
        });
    }

    // Seed offline/Gallery preview queue when streaming and `ui.chats.draft` carries a queued sample.
    if !ui.is_backend_connected() && is_streaming.get_untracked() {
        let preview_q = ui.chats.draft.get_untracked();
        if !preview_q.trim().is_empty() {
            turn_engine::enqueue_queued_message(
                ui,
                &thread_id,
                preview_q.trim().to_owned(),
                Vec::new(),
                ui.now_ms(),
            );
            ui.chats.draft.set(String::new());
        }
    }

    let fetch_inputs = computed(move || {
        let chat_epoch = ui.chats.epoch.get();
        model.with(|m| {
            (
                m.thread_id.clone(),
                m.last_sequence,
                m.open_actions.len(),
                m.active_acp_state,
                chat_epoch,
            )
        })
    });
    let last_force_tick = stored(0u64);
    let last_actions_by_thread: Stored<BTreeMap<String, Vec<(String, PendingActionStatus)>>> =
        stored(BTreeMap::new());
    effect(move || {
        let (tid, seq, _open_actions_len, active_acp_state, _chat_epoch) = fetch_inputs.get();
        let _r_tick = retry_tick.get();
        let r_epoch = ui.reconnect_epoch.get();
        let reconnect_bumped = last_reconnect_epoch.replace(r_epoch) != r_epoch;
        if reconnect_bumped {
            load_error.set(String::new());
        }
        let f_tick = force_reload_tick.get();
        let force_reload = last_force_tick.replace(f_tick) != f_tick;
        let thread_actions: Vec<(String, PendingActionStatus)> = ui.snapshot.with_untracked(|s| {
            s.pending_actions
                .iter()
                .filter(|a| a.thread_id == tid)
                .map(|a| (a.id.clone(), a.status))
                .collect()
        });
        let has_pending_action_change = last_actions_by_thread.with(|map| match map.get(&tid) {
            Some(prev) if prev == &thread_actions => false,
            Some(_) => {
                map.insert(tid.clone(), thread_actions);
                true
            }
            None => {
                map.insert(tid.clone(), thread_actions);
                false
            }
        });
        let must_reload = force_reload || has_pending_action_change || reconnect_bumped;

        chat_state::hydrate_thread_from_cache(ui, &tid);

        if !ui.has_rpc_dispatcher() {
            let seeded = turn_engine::cached_thread_messages_reactive(ui, &tid);
            if !seeded.is_empty() {
                messages.set(seeded);
            }
            loading.set(false);
            load_error.set(String::new());
            hydrated.set(true);
            return;
        }

        let local_has_streaming = messages.with_untracked(|list| {
            list.iter()
                .any(|msg| msg.status == ChatMessageStatus::Streaming)
        });
        let local_highwater = messages.with_untracked(|list| {
            list.iter()
                .filter(|msg| !chat_state::is_placeholder_message(msg))
                .map(|msg| msg.sequence)
                .max()
                .unwrap_or(0)
        });
        match turn_engine::evaluate_thread_fetch_skip(
            ui,
            ThreadFetchSkipInput {
                thread_id: &tid,
                local_has_streaming,
                local_highwater,
                hydrated: hydrated.get_untracked(),
                active_acp_state,
                summary_last_sequence: seq,
                must_reload,
            },
        ) {
            ThreadFetchSkipDecision::SkipCaughtUpDuringPendingTurn => return,
            ThreadFetchSkipDecision::SkipUseCached => {
                let (cached_msgs, _, _, last_seq) =
                    turn_engine::cached_thread_snapshot(ui, &tid).unwrap_or_default();
                if (!cached_msgs.is_empty() || messages.with_untracked(Vec::is_empty))
                    && messages.with_untracked(|cur| cur != &cached_msgs)
                {
                    messages.set(cached_msgs);
                }
                loading.set(false);
                load_error.set(String::new());
                hydrated.set(true);
                let already_marked =
                    last_marked_read
                        .try_get()
                        .flatten()
                        .is_some_and(|(marked_tid, marked_seq)| {
                            marked_tid == tid && marked_seq >= last_seq
                        });
                if last_seq > 0 && !already_marked {
                    let _ = last_marked_read.try_set(Some((tid.clone(), last_seq)));
                    let remote_host = remote_host_for_entity(ui, &tid);
                    let tid_read = tid.clone();
                    ui.spawn(async move {
                        let op_id = ui.begin_in_flight(
                            tid_read.clone(),
                            InFlightMutationKind::ThreadMarkRead,
                        );
                        let mut mark_params =
                            json!({ "thread_id": tid_read, "sequence": last_seq });
                        if let Some(ref h) = remote_host {
                            mark_params["host_id"] = json!(h);
                        }
                        let res = ui
                            .call_routed_async("chat.mark_read", mark_params, None)
                            .await;
                        match res {
                            Ok(val) => {
                                ui.record_committed_write("chat.mark_read", &val, "");
                                ui.finish_in_flight(op_id, true, None);
                            }
                            Err(_) => ui.finish_in_flight(op_id, false, None),
                        }
                    });
                }
                return;
            }
            ThreadFetchSkipDecision::Fetch => {}
        }

        let ticket = fetch_epoch.get().wrapping_add(1);
        fetch_epoch.replace(ticket);

        let local_min_streaming = messages.with_untracked(|list| {
            list.iter()
                .filter(|m| {
                    !chat_state::is_placeholder_message(m)
                        && m.status == ChatMessageStatus::Streaming
                })
                .map(|m| m.sequence)
                .min()
        });
        const MOBILE_MESSAGES_PAGE_LIMIT: u64 = crate::web_sync::WEB_CHAT_INITIAL_PAGE_LIMIT;
        let after_seq = turn_engine::compute_incremental_after_seq(
            ui,
            &tid,
            local_min_streaming,
            Some(seq),
            MOBILE_MESSAGES_PAGE_LIMIT,
        );
        if messages.with_untracked(Vec::is_empty) {
            loading.set(true);
        }
        let remote_host = remote_host_for_entity(ui, &tid);
        let delta_flush_timer = std::rc::Rc::clone(&delta_flush_timer);
        let pending_delta_patches = std::rc::Rc::clone(&pending_delta_patches);
        ui.spawn(async move {
            let mut req_limit = MOBILE_MESSAGES_PAGE_LIMIT;
            let mut req_max_bytes = crate::web_sync::WEB_CHAT_INITIAL_MAX_BYTES;
            let res: anyhow::Result<(Vec<ChatMessage>, Option<bool>)> = loop {
                let mut req_params = json!({
                    "thread_id": tid.clone(),
                    "limit": req_limit,
                    "max_bytes": req_max_bytes,
                });
                if let Some(after) = after_seq {
                    req_params["after_sequence"] = json!(after.saturating_sub(1));
                }
                if let Some(ref h) = remote_host {
                    req_params["host_id"] = json!(h);
                }
                match ui
                    .call_routed_async("chat.messages.list", req_params, None)
                    .await
                {
                    Ok(val) => {
                        let parsed = val
                            .get("messages")
                            .cloned()
                            .and_then(|v| serde_json::from_value(v).ok())
                            .unwrap_or_default();
                        let more = val.get("has_more_before").and_then(Value::as_bool);
                        break Ok((parsed, more));
                    }
                    Err(err) => {
                        if crate::web_sync::is_timeout_error_text(&err.to_string())
                            && let Some((next_limit, next_bytes)) =
                                crate::web_sync::next_shrunk_chat_page_budget(
                                    req_limit,
                                    req_max_bytes,
                                )
                        {
                            req_limit = next_limit;
                            req_max_bytes = next_bytes;
                            continue;
                        }
                        break Err(err);
                    }
                }
            };

            if fetch_epoch.try_with(|v| *v) != Some(ticket) {
                return;
            }
            let _ = loading.try_set(false);
            match res {
                Ok((parsed, incoming_has_more)) => {
                    if let Some(handle) = delta_flush_timer.borrow_mut().take() {
                        handle.cancel();
                    }
                    pending_delta_patches.borrow_mut().clear();
                    let page_mode = if after_seq.is_none() {
                        FetchPageMode::Full {
                            has_more_before: incoming_has_more,
                        }
                    } else {
                        FetchPageMode::Incremental
                    };
                    let Some(outcome) = turn_engine::reconcile_fetched_messages(
                        ui,
                        FetchedMessagesReconcileInput {
                            thread_id: tid.clone(),
                            incoming: parsed,
                            page_mode,
                            fallback_highwater_hint: Some(seq),
                            session_usage: None,
                            local_messages: Some(messages),
                        },
                    ) else {
                        return;
                    };
                    if after_seq.is_none()
                        && let Some(more) = incoming_has_more
                    {
                        let _ = has_more_before.try_set(more);
                    }
                    let last_seq = outcome.new_highwater;
                    let _ = hydrated.try_set(true);
                    let _ = load_error.try_set(String::new());
                    let already_marked = last_marked_read.try_get().flatten().is_some_and(
                        |(marked_tid, marked_seq)| marked_tid == tid && marked_seq >= last_seq,
                    );
                    if last_seq > 0 && !already_marked {
                        let _ = last_marked_read.try_set(Some((tid.clone(), last_seq)));
                        let op_id =
                            ui.begin_in_flight(tid.clone(), InFlightMutationKind::ThreadMarkRead);
                        let tid_read = tid.clone();
                        let mut mark_params =
                            json!({ "thread_id": tid_read, "sequence": last_seq });
                        if let Some(ref h) = remote_host {
                            mark_params["host_id"] = json!(h);
                        }
                        let res = ui
                            .call_routed_async("chat.mark_read", mark_params, None)
                            .await;
                        match res {
                            Ok(val) => {
                                ui.record_committed_write("chat.mark_read", &val, "");
                                ui.finish_in_flight(op_id, true, None);
                            }
                            Err(_) => ui.finish_in_flight(op_id, false, None),
                        }
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    let has_cached = messages.try_get().is_some_and(|list| !list.is_empty());
                    let _ = hydrated.try_set(true);
                    if !has_cached && !msg.contains("Chat thread not found") {
                        let _ = load_error.try_set(msg);
                    }
                }
            }
        });
    });

    // Listen for `bot_commands` events so mobile slash/skill suggestions update live
    // for Bots, Conversations, and Task Conversations alike.
    if let Some(mut events_rx) = ui.subscribe_backend() {
        ui.spawn(async move {
            while let Some(first) = events_rx.recv().await {
                let mut batch = vec![first];
                while let Ok(more) = events_rx.try_recv() {
                    batch.push(more);
                }
                let Some(cur_tick) = commands_event_tick.try_get() else {
                    break;
                };
                let matched = batch.iter().any(|ev| {
                    matches!(
                        ev.app_event(),
                        Some(AppEvent::Changed {
                            topic: "bot_commands" | "resync",
                            ..
                        })
                    )
                });
                if matched {
                    let _ = commands_event_tick.try_set(cur_tick.wrapping_add(1));
                }
                let app_events: Vec<AppEvent> = batch
                    .iter()
                    .filter_map(|ev| ev.app_event().cloned())
                    .collect();
                let is_resync = app_events.iter().any(|ev| {
                    matches!(
                        ev,
                        AppEvent::Changed {
                            topic: "resync",
                            ..
                        }
                    )
                });
                if is_resync && let Some(cur_force) = force_reload_tick.try_get() {
                    let _ = force_reload_tick.try_set(cur_force.wrapping_add(1));
                } else if should_refresh_chat_on_events(&app_events)
                    && let Some(cur_retry) = retry_tick.try_get()
                {
                    let _ = retry_tick.try_set(cur_retry.wrapping_add(1));
                }
            }
        });
    }

    // Fetch `acp.commands.list` whenever the active host, effective ACP runtime,
    // or workspace scope (project / card worktree) changes, or on push event.
    effect(move || {
        let m = model.get();
        let (host, scope_key, project_id) = ui.snapshot.with(|s| {
            (
                s.host_of(&m.thread_id).to_owned(),
                chat_state::commands_scope_key_for_thread(s, &m.thread_id),
                chat_state::thread_scope_project_id(s, &m.thread_id),
            )
        });
        let next_key = (!m.session.agent.trim().is_empty())
            .then(|| (host, m.session.agent.clone(), scope_key));
        let ev_tick = commands_event_tick.get();
        let prev_key = commands_key.with(|k| k.clone());
        let prev_tick = last_commands_event_tick.get();
        let key_changed = prev_key != next_key;
        let event_bumped = ev_tick != prev_tick;

        if key_changed {
            commands_key.replace(next_key.clone());
        }
        if event_bumped {
            last_commands_event_tick.replace(ev_tick);
        }
        if !key_changed && !event_bumped {
            return;
        }

        let ticket = commands_epoch.get().wrapping_add(1);
        commands_epoch.replace(ticket);

        let Some((_host_id, agent, _scope)) = next_key else {
            bot_commands.set(Vec::new());
            return;
        };
        if key_changed {
            bot_commands.set(Vec::new());
        }
        if !ui.is_backend_connected() {
            return;
        }
        let tid_req = m.thread_id.clone();
        let remote_host = remote_host_for_entity(ui, &tid_req);
        ui.spawn(async move {
            let mut params = json!({
                "acp_agent": agent,
                "thread_id": tid_req,
            });
            if let Some(pid) = project_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !canban_types::is_global_project_id(s))
            {
                params["project_id"] = json!(pid);
            }
            if let Some(h) = remote_host {
                params["host_id"] = json!(h);
            }
            let res = ui
                .call_routed_async("acp.commands.list", params, None)
                .await;
            if commands_epoch.try_with(|v| *v) != Some(ticket) {
                return;
            }
            if let Ok(val) = res {
                let parsed = chat_commands::parse_bot_commands_response(&val);
                let _ = bot_commands.try_set(parsed);
            }
        });
    });

    let dispatch_chat = {
        let tid_base = thread_id.clone();
        move |method: &'static str,
              text_val: String,
              images: Vec<MobileImageAttachment>,
              clear_composer: bool,
              restore_queue: Vec<chat_state::QueuedChatMessage>| {
            if text_val.trim().is_empty() && images.is_empty() {
                return;
            }
            follow.set(true);
            trigger_haptic(Haptic::Selection);
            let now_ms = ui.now_ms();
            let mode = TurnDispatchMode::from_method(method);
            let key_prefix = match mode {
                TurnDispatchMode::Steer => "mob-steer",
                TurnDispatchMode::Send => "mob-chat",
            };
            let payload_fp = {
                let refs: Vec<(&str, &str, &str)> = images
                    .iter()
                    .map(|i| {
                        (
                            i.name.as_str(),
                            i.mime_type.as_str(),
                            i.data_base64.as_str(),
                        )
                    })
                    .collect();
                chat_state::send_payload_fingerprint(&text_val, &refs)
            };
            let client_request_key = turn_engine::resolve_send_request_key(
                ui,
                &tid_base,
                key_prefix,
                &payload_fp,
                clear_composer,
                &restore_queue,
                now_ms,
            );

            if !ui.is_backend_connected() {
                let mut parts = Vec::new();
                if !text_val.trim().is_empty() {
                    parts.push(ChatContentPart::Text { text: text_val });
                }
                for img in images {
                    parts.push(ChatContentPart::Image {
                        name: img.name,
                        mime_type: img.mime_type,
                        data_base64: img.data_base64,
                        width: None,
                        height: None,
                    });
                }
                let next_seq = messages.with_untracked(|list| {
                    list.iter()
                        .filter(|m| m.sequence != u64::MAX)
                        .map(|m| m.sequence)
                        .max()
                        .unwrap_or(0)
                        .saturating_add(1)
                });
                let local_msg = ChatMessage {
                    id: format!("local:{client_request_key}"),
                    thread_id: tid_base.clone(),
                    sequence: next_seq,
                    client_request_key: Some(client_request_key),
                    sender_kind: ChatSenderKind::User,
                    sender_id: "user".to_owned(),
                    profile_id: None,
                    external_sender: None,
                    parts,
                    status: ChatMessageStatus::Completed,
                    created_at: now_ms,
                    updated_at: now_ms,
                };
                messages.update(|list| list.push(local_msg));
                if clear_composer {
                    draft.set(String::new());
                    attached_images.set(Vec::new());
                    ui.chats.composer.drafts_by_thread.update(|m| {
                        m.remove(&tid_base);
                    });
                    turn_engine::clear_pending_send_key(ui, &tid_base);
                }
                return;
            }

            let chat_images: Vec<chat_state::ChatImageAttachment> = images
                .iter()
                .map(|img| chat_state::ChatImageAttachment {
                    id: String::new(),
                    name: img.name.clone(),
                    mime_type: img.mime_type.clone(),
                    data_base64: img.data_base64.clone(),
                })
                .collect();
            let saved_text = text_val.clone();
            let saved_images = images;
            let saved_pending_send_key =
                if clear_composer && matches!(method, "chat.send" | "chat.steer") {
                    Some((client_request_key.clone(), payload_fp))
                } else {
                    None
                };
            let host_id = remote_host_for_entity(ui, &tid_base);
            let tid_clear = tid_base.clone();
            let tid_err = tid_base.clone();
            turn_engine::dispatch_turn_rpc(
                ui,
                TurnDispatchRequest {
                    thread_id: tid_base.clone(),
                    host_id,
                    mode,
                    text: text_val,
                    images: chat_images,
                    request_key: client_request_key,
                    saved_pending_send_key,
                    now_ms,
                    restore_queue,
                    assistant_placeholder_sender_id: None,
                    local_messages: Some(messages),
                    on_optimistic_armed: clear_composer.then(|| {
                        Box::new(move || {
                            let _ = draft.try_set(String::new());
                            let _ = attached_images.try_set(Vec::new());
                            ui.chats.composer.drafts_by_thread.update(|m| {
                                m.remove(&tid_clear);
                            });
                            turn_engine::clear_pending_send_key(ui, &tid_clear);
                        }) as Box<dyn FnOnce()>
                    }),
                    on_needs_fallback_reload: None,
                    on_error_rollback: clear_composer.then(|| {
                        Box::new(move |_err, saved_key| {
                            let mut restored_draft = false;
                            if draft.try_get().is_some_and(|d| d.trim().is_empty()) {
                                let _ = draft.try_set(saved_text.clone());
                                restored_draft = true;
                            }
                            if let Some(mut m) = ui.chats.composer.drafts_by_thread.try_get() {
                                if m.get(&tid_err).is_none_or(|d| d.trim().is_empty()) {
                                    m.insert(tid_err.clone(), saved_text);
                                    restored_draft = true;
                                }
                                let _ = ui.chats.composer.drafts_by_thread.try_set(m);
                            }
                            if !saved_images.is_empty()
                                && attached_images.try_get().is_some_and(|v| v.is_empty())
                            {
                                let _ = attached_images.try_set(saved_images);
                                restored_draft = true;
                            }
                            turn_engine::restore_pending_send_key_if_empty(
                                ui,
                                &tid_err,
                                saved_key,
                                restored_draft,
                                false,
                            );
                        })
                            as Box<dyn FnOnce(String, Option<(String, String)>)>
                    }),
                },
            );
        }
    };

    // Auto-drain first queued message when streaming finishes naturally (unless cancelled/stopping/suppressed).
    let was_streaming = stored(is_streaming.get_untracked());
    {
        let dispatch_drain = dispatch_chat.clone();
        let tid_drain = thread_id.clone();
        effect(move || {
            let stopping = turn_engine::is_thread_stopping_reactive(ui, &tid_drain);
            let now_streaming = is_streaming.get();
            if stopping {
                return;
            }
            let prev = was_streaming.replace(now_streaming);
            if prev
                && !now_streaming
                && let Some(item) = turn_engine::try_auto_drain_next_queued(ui, &tid_drain)
            {
                let restore = vec![item.clone()];
                let imgs = from_chat_images(item.images);
                dispatch_drain("chat.send", item.text, imgs, false, restore);
            }
        });
    }

    let send_or_queue = {
        let dispatch_send = dispatch_chat.clone();
        let tid_queue = thread_id.clone();
        move || {
            if !model.with_untracked(|m| m.bot_enabled) {
                return;
            }
            let text_val = draft.get_untracked().trim().to_owned();
            let imgs = attached_images.get_untracked();
            if text_val.is_empty() && imgs.is_empty() {
                return;
            }
            if is_streaming.get_untracked() {
                trigger_haptic(Haptic::Selection);
                let chat_imgs = to_chat_images(ui, imgs);
                turn_engine::enqueue_queued_message(
                    ui,
                    &tid_queue,
                    text_val,
                    chat_imgs,
                    ui.now_ms(),
                );
                draft.set(String::new());
                attached_images.set(Vec::new());
                ui.chats.composer.drafts_by_thread.update(|m| {
                    m.remove(&tid_queue);
                });
                turn_engine::clear_pending_send_key(ui, &tid_queue);
            } else {
                dispatch_send("chat.send", text_val, imgs, true, Vec::new());
            }
        }
    };

    let steer_now = {
        let dispatch_steer = dispatch_chat.clone();
        let tid_steer = thread_id.clone();
        move || {
            let text_val = draft.get_untracked().trim().to_owned();
            let imgs = attached_images.get_untracked();
            if !text_val.is_empty() || !imgs.is_empty() {
                dispatch_steer("chat.steer", text_val, imgs, true, Vec::new());
                return;
            }
            let Some((combined_text, combined_chat_images, restore_items)) =
                turn_engine::take_all_queued_for_steer(ui, &tid_steer)
            else {
                return;
            };
            let combined_images = from_chat_images(combined_chat_images);
            dispatch_steer(
                "chat.steer",
                combined_text,
                combined_images,
                false,
                restore_items,
            );
        }
    };

    let open_actions_memo = computed(move || model.with(|m| m.open_actions.clone()));
    let composer_focused = signal(false);
    let composer_input_ref = element_ref();
    effect(move || {
        if composer_focused.get() {
            needs_you_expanded.set(false);
        }
    });
    let streaming_started_ms = signal(if is_streaming.get_untracked() {
        ui.now_ms()
    } else {
        0_u64
    });
    effect(move || {
        if is_streaming.get() {
            if streaming_started_ms.get_untracked() == 0 {
                streaming_started_ms.set(ui.now_ms());
            }
        } else if streaming_started_ms.get_untracked() != 0 {
            streaming_started_ms.set(0);
        }
    });
    let elapsed_tick = signal(0_u64);
    let elapsed_timer = set_interval(Duration::from_secs(1), move || {
        if is_streaming.try_get() == Some(true)
            && let Some(n) = elapsed_tick.try_get()
        {
            let _ = elapsed_tick.try_set(n.wrapping_add(1));
        }
    });
    cleanup(move || drop(elapsed_timer));
    effect(move || {
        let Some(target_aid) = state.pending_focus_action.get() else {
            return;
        };
        let target = target_aid.trim();
        if target.is_empty() {
            state.pending_focus_action.set(None);
            return;
        }
        let matches_open = open_actions_memo.with(|actions| {
            actions
                .iter()
                .any(|a| a.id == target || strip_host_prefix(&a.id) == strip_host_prefix(target))
        });
        if matches_open {
            needs_you_expanded.set(true);
            state.pending_focus_action.set(None);
        }
    });
    let streaming_phase_memo = computed(move || {
        let active_state = model.with(|m| m.active_acp_state);
        messages.with(|msgs| streaming_phase_label(active_state, msgs))
    });
    let composer_placeholder = computed(move || {
        let streaming = is_streaming.get();
        let web_offline = is_web_offline();
        model.with(|m| {
            if !m.bot_enabled {
                "Bot disabled".to_owned()
            } else if let Some(ref ext) = m.external_channel {
                let handle = ext
                    .account_handle
                    .as_deref()
                    .map(|h| h.trim().trim_start_matches('@'))
                    .filter(|s| !s.is_empty())
                    .unwrap_or("bot");
                let chat = ext
                    .chat_title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&m.title);
                format!("Reply as @{handle} to {chat}…")
            } else if m.host_offline || web_offline {
                "Message (queues offline)…".to_owned()
            } else if streaming {
                "Queue follow-up…".to_owned()
            } else {
                "Message, #Task, @agent, /command…".to_owned()
            }
        })
    });

    let has_top_slot = top_slot.is_some();
    let show_jump_pill = computed(move || hydrated.get() && !follow.get());
    let jump_presence = motion::Presence::new(show_jump_pill);
    let has_streaming_msg = computed(move || {
        messages.with(|list| {
            list.iter()
                .any(|m| m.status == ChatMessageStatus::Streaming)
        })
    });
    let retry_sender: Rc<dyn Fn(String)> = {
        let dispatch_retry = dispatch_chat.clone();
        Rc::new(move |prompt: String| {
            if !prompt.trim().is_empty() {
                dispatch_retry("chat.send", prompt, Vec::new(), false, Vec::new());
            }
        })
    };

    view()
        .size_full()
        .relative()
        .flex_col()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(dynamic(move || {
            let open_actions = open_actions_memo.get();
            if open_actions.is_empty() {
                return view().into_element();
            }
            let count = open_actions.len();
            let rows: Vec<AnyElement> = open_actions
                .iter()
                .map(|act| render_sticky_needs_you_row(ui, state, act).into_element())
                .collect();
            let drawer_body = view()
                .w_full()
                .child(hairline_divider())
                .child(hairline_list_inset(rows, 16.0));
            view()
                .w_full()
                .border_b_1()
                .border_color(BORDER)
                .bg(SURFACE)
                .child(
                    nsh_base::collapsible()
                        .open(needs_you_expanded)
                        .reveal(move || !motion::reduced())
                        .child(
                            press_target()
                                .app_class(motion::COLOR_TRANSITION)
                                .w_full()
                                .min_h(px(44.))
                                .px_4()
                                .py_2()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .active(|s| s.bg(CARD_HOVER))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            view().w(px(7.)).h(px(7.)).rounded_full().bg(ATTENTION),
                                        )
                                        .child(
                                            text(format!("Needs You ({count})"))
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(TEXT)
                                                .tabular_nums(),
                                        ),
                                )
                                .child(dynamic(move || {
                                    icon_tinted(
                                        if needs_you_expanded.get() {
                                            Icon::ChevronDown
                                        } else {
                                            Icon::Forward
                                        },
                                        MUTED,
                                    )
                                    .w(px(13.))
                                    .h(px(13.))
                                    .into_element()
                                }))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    needs_you_expanded.update(|v| *v = !*v);
                                }),
                        )
                        .content(drawer_body),
                )
                .into_element()
        }))
        .child({
            let msg_env = computed(move || {
                model.with(|m| MessageRenderEnv {
                    bot_id: m.bot_id.clone(),
                    card_id: m.card_id.clone(),
                    bot_names: m.bot_names.clone(),
                    action_map: m
                        .open_actions
                        .iter()
                        .map(|a| (a.id.clone(), a.clone()))
                        .collect(),
                    active_acp_state: m.active_acp_state,
                    bot_enabled: m.bot_enabled,
                })
            });
            let retry_for_list = retry_sender.clone();
            let starter_sender = retry_sender.clone();

            view()
                .relative()
                .w_full()
                .flex_1()
                .min_h(px(0.))
                .child(
                    scroll()
                        .element_ref(&scroll_ref)
                        .size_full()
                        .on_scroll(move |e: &ScrollEvent| {
                            last_scroll_metrics.replace((e.offset.y.0, e.content_size.height.0));
                            let dist = e.content_size.height.0 - e.offset.y.0 - e.size.height.0;
                            let next = next_chat_follow_state(follow.get_untracked(), dist, 48.);
                            follow.set(next);
                            if next && unseen_below.get_untracked() > 0 {
                                unseen_below.set(0);
                            }
                        })
                        .child(
                            view()
                                .w_full()
                                .px_4()
                                .py_3()
                                .gap_0()
                                .on_layout(move |bounds: &Bounds<Points>| {
                                    let new_h = bounds.size.height.0;
                                    let cur_y = last_scroll_metrics.get().0;
                                    last_scroll_metrics.replace((cur_y, new_h));
                                    if let Some((prev_y, prev_h)) =
                                        pending_prepend_anchor.replace(None)
                                    {
                                        if new_h > prev_h + 0.5 {
                                            let target_y = (prev_y + (new_h - prev_h)).max(0.0);
                                            scroll_ref.scroll_to_offset(px(target_y), false);
                                            last_scroll_metrics.replace((target_y, new_h));
                                        } else if (new_h - prev_h).abs() <= 0.5 {
                                            pending_prepend_anchor.replace(Some((prev_y, prev_h)));
                                        }
                                    } else if hydrated.get_untracked() && follow.get_untracked() {
                                        scroll_ref.scroll_to_end(false);
                                    }
                                })
                                .children(top_slot)
                                .child(when(
                                    move || {
                                        !load_error.with(String::is_empty)
                                            && messages.with(Vec::is_empty)
                                    },
                                    move || {
                                        let (bg, fg) = tone_colors(Tone::Danger);
                                        view()
                                            .w_full()
                                            .min_w(px(0.))
                                            .px_3()
                                            .py_2()
                                            .rounded(px(8.))
                                            .bg(bg)
                                            .flex_row()
                                            .flex_wrap()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                text(move || load_error.get())
                                                    .flex_1()
                                                    .min_w(px(0.))
                                                    .text_size(px(13.))
                                                    .text_color(fg),
                                            )
                                            .child(
                                                view()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1()
                                                    .flex_shrink_0()
                                                    .child(
                                                        press_target()
                                                            .min_h(px(44.))
                                                            .min_w(px(44.))
                                                            .px_2p5()
                                                            .rounded(px(8.))
                                                            .items_center()
                                                            .justify_center()
                                                            .active(|s| s.opacity(0.72))
                                                            .child(
                                                                text("Retry")
                                                                    .text_size(px(13.))
                                                                    .font_weight(
                                                                        FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(fg),
                                                            )
                                                            .on_press(move |_: &()| {
                                                                trigger_haptic(Haptic::Selection);
                                                                load_error.set(String::new());
                                                                force_reload_tick.update(|n| {
                                                                    *n = n.wrapping_add(1)
                                                                });
                                                            }),
                                                    )
                                                    .child(when(
                                                        move || model.with(|m| m.is_conversation),
                                                        move || {
                                                            press_target()
                                                                .min_h(px(44.))
                                                                .min_w(px(44.))
                                                                .px_2p5()
                                                                .rounded(px(8.))
                                                                .items_center()
                                                                .justify_center()
                                                                .active(|s| s.opacity(0.72))
                                                                .child(
                                                                    text("Archive")
                                                                        .text_size(px(13.))
                                                                        .font_weight(
                                                                            FontWeight::SEMIBOLD,
                                                                        )
                                                                        .text_color(fg),
                                                                )
                                                                .on_press(move |_: &()| {
                                                                    let tid =
                                                                        model.with_untracked(|m| {
                                                                            m.thread_id.clone()
                                                                        });
                                                                    archive_conversation(
                                                                        ui,
                                                                        state,
                                                                        tid,
                                                                        bot_settings_open,
                                                                    );
                                                                })
                                                        },
                                                    )),
                                            )
                                    },
                                ))
                                .child(when(
                                    move || {
                                        !hydrated.get()
                                            || (loading.get() && messages.with(Vec::is_empty))
                                    },
                                    chat_thread_loading_skeleton,
                                ))
                                .child(when(
                                    move || {
                                        hydrated.get()
                                            && (messages
                                                .with(|list| list.len() > visible_limit.get())
                                                || has_more_before.get())
                                    },
                                    move || {
                                        press_target()
                                            .accessibility_label(Some(SharedString::from(
                                                "Load earlier",
                                            )))
                                            .w_full()
                                            .min_h(px(44.))
                                            .rounded(px(10.))
                                            .bg(INSET)
                                            .items_center()
                                            .justify_center()
                                            .active(|s| s.opacity(0.72))
                                            .child(
                                                text(move || {
                                                    if loading_older.get() {
                                                        "Loading earlier…"
                                                    } else {
                                                        "Load earlier"
                                                    }
                                                })
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(ACCENT),
                                            )
                                            .on_press(move |_: &()| {
                                                trigger_haptic(Haptic::Selection);
                                                follow.set(false);
                                                let (prev_y, prev_h) = last_scroll_metrics.get();
                                                pending_prepend_anchor
                                                    .replace(Some((prev_y, prev_h)));
                                                let current_len =
                                                    messages.with_untracked(Vec::len);
                                                let cur_vis = visible_limit.get_untracked();
                                                if current_len > cur_vis {
                                                    visible_limit
                                                        .update(|n| *n = n.saturating_add(20));
                                                    return;
                                                }
                                                if !has_more_before.get_untracked()
                                                    || loading_older.get_untracked()
                                                {
                                                    return;
                                                }
                                                let oldest_seq = messages.with_untracked(|list| {
                                                    list.iter()
                                                        .filter(|m| {
                                                            !chat_state::is_placeholder_message(m)
                                                        })
                                                        .map(|m| m.sequence)
                                                        .min()
                                                });
                                                let Some(before_seq) = oldest_seq else {
                                                    return;
                                                };
                                                let tid = model
                                                    .with_untracked(|m| m.thread_id.clone());
                                                let remote_host =
                                                    remote_host_for_entity(ui, &tid);
                                                loading_older.set(true);
                                                ui.spawn(async move {
                                                    let mut req_limit =
                                                        crate::web_sync::WEB_CHAT_OLDER_PAGE_LIMIT;
                                                    let mut req_max_bytes =
                                                        crate::web_sync::WEB_CHAT_INITIAL_MAX_BYTES;
                                                    let res: anyhow::Result<(
                                                        Vec<ChatMessage>,
                                                        bool,
                                                    )> = loop {
                                                        let mut req_params = json!({
                                                            "thread_id": tid.clone(),
                                                            "before_sequence": before_seq,
                                                            "limit": req_limit,
                                                            "max_bytes": req_max_bytes,
                                                        });
                                                        if let Some(ref h) = remote_host {
                                                            req_params["host_id"] = json!(h);
                                                        }
                                                        match ui
                                                            .call_routed_async(
                                                                "chat.messages.list",
                                                                req_params,
                                                                None,
                                                            )
                                                            .await
                                                        {
                                                            Ok(val) => {
                                                                let older: Vec<ChatMessage> = val
                                                                    .get("messages")
                                                                    .cloned()
                                                                    .and_then(|v| {
                                                                        serde_json::from_value(v)
                                                                            .ok()
                                                                    })
                                                                    .unwrap_or_default();
                                                                let more = val
                                                                    .get("has_more_before")
                                                                    .and_then(Value::as_bool)
                                                                    .unwrap_or(false);
                                                                break Ok((older, more));
                                                            }
                                                            Err(err) => {
                                                                if crate::web_sync::is_timeout_error_text(
                                                                    &err.to_string(),
                                                                ) && let Some((
                                                                    next_limit,
                                                                    next_bytes,
                                                                )) = crate::web_sync::next_shrunk_chat_page_budget(
                                                                    req_limit,
                                                                    req_max_bytes,
                                                                ) {
                                                                    req_limit = next_limit;
                                                                    req_max_bytes = next_bytes;
                                                                    continue;
                                                                }
                                                                break Err(err);
                                                            }
                                                        }
                                                    };
                                                    let _ = loading_older.try_set(false);
                                                    if let Ok((older, more)) = res {
                                                        let added = older.len();
                                                        let merged_list =
                                                            turn_engine::merge_older_messages(
                                                                ui, &tid, older, more,
                                                            );
                                                        let _ = messages.try_set(merged_list);
                                                        let _ = has_more_before.try_set(more);
                                                        if let Some(cur) = visible_limit.try_get() {
                                                            let _ = visible_limit.try_set(
                                                                cur.saturating_add(added.max(20)),
                                                            );
                                                        }
                                                    }
                                                });
                                            })
                                    },
                                ))
                                .child(each(
                                    move || {
                                        if !hydrated.get() {
                                            return Vec::new();
                                        }
                                        let limit = visible_limit.get();
                                        messages.with(|list| {
                                            let start = list.len().saturating_sub(limit);
                                            let slice = &list[start..];
                                            let mut last_user_prompt: Option<String> = list
                                                [..start]
                                                .iter()
                                                .rev()
                                                .find(|m| m.sender_kind == ChatSenderKind::User)
                                                .and_then(|m| {
                                                    let joined = m
                                                        .parts
                                                        .iter()
                                                        .filter_map(|p| match p {
                                                            ChatContentPart::Text { text }
                                                                if !text.trim().is_empty() =>
                                                            {
                                                                Some(text.trim())
                                                            }
                                                            _ => None,
                                                        })
                                                        .collect::<Vec<_>>()
                                                        .join("\n\n");
                                                    (!joined.is_empty()).then_some(joined)
                                                });
                                            let mut filtered: Vec<(
                                                ChatMessage,
                                                bool,
                                                Option<String>,
                                            )> = Vec::with_capacity(slice.len());
                                            for (i, msg) in slice.iter().enumerate() {
                                                let has_subsequent_user_turn =
                                                    slice[i + 1..].iter().any(|later| {
                                                        matches!(
                                                            later.sender_kind,
                                                            ChatSenderKind::User
                                                                | ChatSenderKind::External
                                                        )
                                                    });
                                                if matches!(
                                                    msg.sender_kind,
                                                    ChatSenderKind::User | ChatSenderKind::External
                                                ) {
                                                    let joined = msg
                                                        .parts
                                                        .iter()
                                                        .filter_map(|p| match p {
                                                            ChatContentPart::Text { text }
                                                                if !text.trim().is_empty() =>
                                                            {
                                                                Some(text.trim())
                                                            }
                                                            _ => None,
                                                        })
                                                        .collect::<Vec<_>>()
                                                        .join("\n\n");
                                                    if !joined.is_empty() {
                                                        last_user_prompt = Some(joined);
                                                    }
                                                }
                                                // 4-Tier Rule Case 1: omit superseded Interrupted
                                                // ghost assistant rows with zero visible content.
                                                if msg.sender_kind != ChatSenderKind::User
                                                    && msg.status == ChatMessageStatus::Interrupted
                                                    && has_subsequent_user_turn
                                                    && !mobile_message_has_visible_content(msg)
                                                {
                                                    continue;
                                                }
                                                let retry_prompt = if msg.sender_kind
                                                    != ChatSenderKind::User
                                                    && matches!(
                                                        msg.status,
                                                        ChatMessageStatus::Failed
                                                            | ChatMessageStatus::Interrupted
                                                    ) {
                                                    last_user_prompt.clone()
                                                } else {
                                                    None
                                                };
                                                filtered.push((
                                                    msg.clone(),
                                                    has_subsequent_user_turn,
                                                    retry_prompt,
                                                ));
                                            }
                                            let len = filtered.len();
                                            let mut out = Vec::with_capacity(len);
                                            for i in 0..len {
                                                let cur_speaker = (
                                                    filtered[i].0.sender_kind,
                                                    filtered[i].0.sender_id.as_str(),
                                                );
                                                let is_first_in_group = i == 0
                                                    || (
                                                        filtered[i - 1].0.sender_kind,
                                                        filtered[i - 1].0.sender_id.as_str(),
                                                    ) != cur_speaker;
                                                let is_last_in_group = i + 1 == len
                                                    || (
                                                        filtered[i + 1].0.sender_kind,
                                                        filtered[i + 1].0.sender_id.as_str(),
                                                    ) != cur_speaker;
                                                let (msg, has_sub_user, retry_prompt) =
                                                    filtered[i].clone();
                                                out.push(MobileVisibleMsgItem {
                                                    msg,
                                                    is_first_in_group,
                                                    is_last_in_group,
                                                    has_subsequent_user_turn: has_sub_user,
                                                    retry_prompt,
                                                });
                                            }
                                            out
                                        })
                                    },
                                    |item: &MobileVisibleMsgItem| item.msg.id.clone(),
                                    move |item_sig, idx_sig| {
                                        let retry_cb = retry_for_list.clone();
                                        view()
                                            .w_full()
                                            .min_w(px(0.))
                                            .style_with(move |s| {
                                                if idx_sig.get() == 0 {
                                                    s
                                                } else {
                                                    let (first_in_group, is_user) =
                                                        item_sig.with(|it| {
                                                            (
                                                                it.is_first_in_group,
                                                                it.msg.sender_kind
                                                                    == ChatSenderKind::User,
                                                            )
                                                        });
                                                    if first_in_group {
                                                        s.pt_5()
                                                    } else if is_user {
                                                        s.pt_1()
                                                    } else {
                                                        s.pt_2()
                                                    }
                                                }
                                            })
                                            .child(dynamic(move || {
                                                let item = item_sig.get();
                                                let env = msg_env.get();
                                                if item.msg.status == ChatMessageStatus::Streaming {
                                                    let _ = elapsed_tick.get();
                                                }
                                                let msg_ctx = MobileMessageCtx {
                                                    ui,
                                                    state,
                                                    now_ms: ui.now_ms(),
                                                    expanded_tools,
                                                    is_first_in_group: item.is_first_in_group,
                                                    is_last_in_group: item.is_last_in_group,
                                                    has_subsequent_user_turn: item
                                                        .has_subsequent_user_turn,
                                                    retry_prompt: item.retry_prompt,
                                                    on_retry: Some(retry_cb.clone()),
                                                };
                                                render_mobile_message(
                                                    msg_ctx,
                                                    &item.msg,
                                                    item.is_first_in_group,
                                                    &env,
                                                )
                                            }))
                                    },
                                ))
                                .child(when(
                                    move || {
                                        hydrated.get()
                                            && !loading.get()
                                            && messages.with(Vec::is_empty)
                                            && msg_env.with(|env| env.action_map.is_empty())
                                    },
                                    move || {
                                        if has_top_slot {
                                            return view()
                                                .w_full()
                                                .py_3()
                                                .items_center()
                                                .child(mobile_footnote("No messages"))
                                                .into_element();
                                        }
                                        let is_main_enabled =
                                            model.with(|m| m.is_main && m.bot_enabled);
                                        if is_main_enabled {
                                            let starters =
                                                ["Summarize board", "What needs me?", "Open PRs"];
                                            let mut chips = view()
                                                .flex_row()
                                                .flex_wrap()
                                                .items_center()
                                                .justify_center()
                                                .gap_2()
                                                .pt_2();
                                            for prompt in starters {
                                                let send_chip = starter_sender.clone();
                                                chips = chips.child(
                                                    press_target()
                                                        .app_class(motion::CONTROL_TRANSITION)
                                                        .min_h(px(40.))
                                                        .px_3p5()
                                                        .rounded_full()
                                                        .bg(SURFACE)
                                                        .border_1()
                                                        .border_color(BORDER)
                                                        .items_center()
                                                        .justify_center()
                                                        .active(|s| s.opacity(0.82).scale(0.96))
                                                        .child(
                                                            text(prompt)
                                                                .text_size(px(13.))
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .text_color(TEXT),
                                                        )
                                                        .on_press(move |_: &()| {
                                                            trigger_haptic(Haptic::Selection);
                                                            send_chip(prompt.to_owned());
                                                        }),
                                                );
                                            }
                                            return empty_state(
                                                Icon::MessageSquare,
                                                Tone::Neutral,
                                                "No messages",
                                                "",
                                                Some(chips.into_element()),
                                            )
                                            .into_element();
                                        }
                                        empty_state(
                                            Icon::MessageSquare,
                                            Tone::Neutral,
                                            "No messages",
                                            "",
                                            None,
                                        )
                                        .into_element()
                                    },
                                ))
                                .child(when(
                                    move || is_streaming.get() && !has_streaming_msg.get(),
                                    move || {
                                        view()
                                            .w_full()
                                            .min_w(px(0.))
                                            .overflow_hidden()
                                            .pt_4()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .child(pulsing_dots())
                                            .child(
                                                text(move || streaming_phase_memo.get())
                                                    .app_class("canban-text-shimmer")
                                                    .text_size(px(13.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(MUTED)
                                                    .flex_1()
                                                    .min_w(px(0.))
                                                    .truncate(),
                                            )
                                            .child(
                                                text(move || {
                                                    let _ = elapsed_tick.get();
                                                    format_mobile_elapsed_short(
                                                        streaming_started_ms.get(),
                                                        ui.now_ms(),
                                                    )
                                                })
                                                .text_size(px(12.))
                                                .text_color(MUTED)
                                                .tabular_nums()
                                                .flex_shrink_0(),
                                            )
                                    },
                                )),
                        ),
                )
                .child(when(
                    move || jump_presence.mounted.get(),
                    move || {
                        view()
                            .element_ref(&jump_presence.region)
                            .bind_opacity(&jump_presence.opacity)
                            .absolute()
                            .right_4()
                            .bottom_3()
                            .child(dynamic(move || {
                                let count = unseen_below.get();
                                let mut pill = press_target()
                                    .app_class(format!(
                                        "{} canban-fab-elevated",
                                        motion::CONTROL_TRANSITION
                                    ))
                                    .min_h(px(44.))
                                    .min_w(px(44.))
                                    .rounded_full()
                                    .bg(ELEVATED)
                                    .border_1()
                                    .border_color(BORDER)
                                    .flex_row()
                                    .items_center()
                                    .justify_center()
                                    .gap_1()
                                    .active(|s| s.opacity(0.82).scale(0.96))
                                    .accessibility_label(Some(SharedString::from(if count > 0 {
                                        format!("Jump to bottom, {count} new")
                                    } else {
                                        "Jump to bottom".to_owned()
                                    })))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        unseen_below.set(0);
                                        follow.set(true);
                                        scroll_ref.scroll_to_end(!motion::reduced());
                                    });
                                if count > 0 {
                                    pill = pill
                                        .px_3()
                                        .child(
                                            icon_tinted(Icon::ArrowDown, ACCENT)
                                                .w(px(15.))
                                                .h(px(15.)),
                                        )
                                        .child(
                                            text(format!("{count}"))
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(ACCENT)
                                                .tabular_nums(),
                                        );
                                } else {
                                    pill = pill.child(
                                        icon_tinted(Icon::ArrowDown, TEXT).w(px(18.)).h(px(18.)),
                                    );
                                }
                                pill.into_element()
                            }))
                    },
                ))
        })
        .child(dynamic({
            let steer_bar = steer_now.clone();
            let tid_q = thread_id.clone();
            move || {
                let items = turn_engine::queued_messages_for_thread(ui, &tid_q);
                if items.is_empty() {
                    return view().into_element();
                }
                let count = items.len();
                let first_item = items.first().cloned();
                let preview = first_item
                    .as_ref()
                    .map(|q| {
                        if !q.text.trim().is_empty() {
                            crate::chats::parts::normalize_inline_text(&q.text)
                        } else {
                            format!("{} image(s)", q.images.len())
                        }
                    })
                    .unwrap_or_default();
                let first_id = first_item
                    .as_ref()
                    .map(|q| q.id.clone())
                    .unwrap_or_default();
                let tid_rm = tid_q.clone();
                let tid_edit = tid_q.clone();
                let tid_steer_dis = tid_q.clone();
                let first_id_edit = first_id.clone();
                let steer_btn = steer_bar.clone();
                let steer_disabled = move || {
                    ui.is_entity_pending(&tid_steer_dis)
                        || turn_engine::is_thread_stopping_reactive(ui, &tid_steer_dis)
                        || model.with(|m| !m.bot_enabled || m.host_offline)
                        || is_web_offline()
                };
                let mut prefix_row = view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .flex_shrink_0()
                    .child(status_pill("Queued", Tone::Info));
                if count > 1 {
                    prefix_row = prefix_row.child(
                        text(format!("+{}", count - 1))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(MUTED)
                            .tabular_nums()
                            .flex_shrink_0(),
                    );
                }
                view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .px_3()
                    .py_1p5()
                    .border_t_1()
                    .border_color(BORDER)
                    .bg(INSET)
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(prefix_row)
                            .child(
                                text(preview)
                                    .text_size(px(13.))
                                    .line_height(px(18.))
                                    .text_color(TEXT)
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate(),
                            ),
                    )
                    .child(
                        view()
                            .flex_shrink_0()
                            .flex_row()
                            .items_center()
                            .gap_0p5()
                            .child(
                                press_target()
                                    .app_class(motion::CONTROL_TRANSITION)
                                    .w(px(44.))
                                    .h(px(44.))
                                    .min_w(px(44.))
                                    .min_h(px(44.))
                                    .rounded(px(8.))
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.opacity(0.82).scale(0.96))
                                    .accessibility_label(Some(SharedString::from(
                                        "Edit queued message",
                                    )))
                                    .child(icon_tinted(Icon::Edit, MUTED).w(px(16.)).h(px(16.)))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        let popped = turn_engine::pop_queued_message_by_id(
                                            ui,
                                            &tid_edit,
                                            &first_id_edit,
                                        );
                                        if let Some(item) = popped {
                                            let cur = draft.get_untracked();
                                            let next_text = if cur.trim().is_empty() {
                                                item.text
                                            } else if item.text.trim().is_empty() {
                                                cur
                                            } else {
                                                format!("{}\n{}", item.text, cur)
                                            };
                                            draft.set(next_text.clone());
                                            ui.chats.composer.drafts_by_thread.update(|m| {
                                                if next_text.is_empty() {
                                                    m.remove(&tid_edit);
                                                } else {
                                                    m.insert(tid_edit.clone(), next_text);
                                                }
                                            });
                                            if !item.images.is_empty() {
                                                let restored = from_chat_images(item.images);
                                                attached_images.update(|imgs| {
                                                    imgs.extend(restored);
                                                });
                                            }
                                            composer_input_ref.focus();
                                        }
                                    }),
                            )
                            .child(
                                press_target()
                                    .app_class(motion::CONTROL_TRANSITION)
                                    .w(px(44.))
                                    .h(px(44.))
                                    .min_w(px(44.))
                                    .min_h(px(44.))
                                    .rounded(px(8.))
                                    .bg(SELECTED)
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.opacity(0.82).scale(0.96))
                                    .disabled(steer_disabled)
                                    .disabled_style(|s| s.opacity(0.4))
                                    .accessibility_label(Some(SharedString::from("Steer now")))
                                    .child(icon_tinted(Icon::Zap, ACCENT).w(px(16.)).h(px(16.)))
                                    .on_press(move |_: &()| {
                                        steer_btn();
                                    }),
                            )
                            .child(
                                press_target()
                                    .app_class(motion::CONTROL_TRANSITION)
                                    .w(px(44.))
                                    .h(px(44.))
                                    .min_w(px(44.))
                                    .min_h(px(44.))
                                    .rounded(px(8.))
                                    .bg(CLEAR)
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.opacity(0.82).scale(0.96))
                                    .accessibility_label(Some(SharedString::from(
                                        "Remove queued message",
                                    )))
                                    .child(icon_tinted(Icon::Close, MUTED).w(px(16.)).h(px(16.)))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        turn_engine::remove_queued_message_by_id(
                                            ui, &tid_rm, &first_id,
                                        );
                                    }),
                            ),
                    )
                    .into_element()
            }
        }))
        .child(dynamic(move || {
            let imgs = attached_images.get();
            if imgs.is_empty() {
                return view().into_element();
            }
            let mut row = view()
                .w_full()
                .px_3()
                .py_1p5()
                .border_t_1()
                .border_color(BORDER)
                .bg(BACKGROUND)
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1p5();
            for (idx, img) in imgs.into_iter().enumerate() {
                let chip_name = if img.name.trim().is_empty() {
                    "image".to_owned()
                } else {
                    img.name.clone()
                };
                let preview = crate::image_preview::ImagePreview {
                    name: chip_name.clone(),
                    mime_type: img.mime_type,
                    data_base64: img.data_base64,
                    width: None,
                    height: None,
                };
                row = row.child(
                    view()
                        .max_w_full()
                        .min_h(px(44.))
                        .rounded_full()
                        .bg(SURFACE)
                        .flex_row()
                        .items_center()
                        .child(
                            press_target()
                                .min_w(px(0.))
                                .flex_shrink(1.)
                                .min_h(px(44.))
                                .pl_3()
                                .pr_1()
                                .rounded_full()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .active(|s| s.opacity(0.72))
                                .accessibility_label(Some(SharedString::from(format!(
                                    "Preview {chip_name}"
                                ))))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    state.open_sheet(MobileSheet::ImagePreview(preview.clone()));
                                })
                                .child(icon_tinted(Icon::Paperclip, ACCENT).w(px(13.)).h(px(13.)))
                                .child(
                                    text(chip_name)
                                        .text_size(px(12.5))
                                        .text_color(TEXT)
                                        .truncate(),
                                ),
                        )
                        .child(
                            press_target()
                                .w(px(44.))
                                .h(px(44.))
                                .min_w(px(44.))
                                .min_h(px(44.))
                                .rounded_full()
                                .items_center()
                                .justify_center()
                                .active(|s| s.opacity(0.72))
                                .accessibility_label(Some(SharedString::from("Remove image")))
                                .child(icon_tinted(Icon::Close, MUTED).w(px(13.)).h(px(13.)))
                                .on_press(move |_: &()| {
                                    attached_images.update(|list| {
                                        if idx < list.len() {
                                            list.remove(idx);
                                        }
                                    });
                                }),
                        ),
                );
            }
            row.into_element()
        }))
        .child({
            let composer_trigger: Memo<Option<ComposerTrigger>> = computed(move || {
                let text_val = draft.get();
                detect_composer_trigger(&text_val)
            });
            let composer_picker_enabled = computed(move || {
                let m = model.get();
                m.bot_enabled && m.has_acp_runtime
            });
            let tid_picker = thread_id.clone();
            dynamic(move || {
                let Some(trigger) = composer_trigger.get() else {
                    return view().into_element();
                };
                if !composer_picker_enabled.get() {
                    return view().into_element();
                }
                let mut list = view().w_full().gap_0();
                let mut count = 0usize;
                match trigger.kind {
                    ComposerTriggerKind::Slash => {
                        let matches: Vec<BotCommandInfo> = bot_commands.with(|cmds| {
                            chat_commands::filter_commands(
                                cmds,
                                &trigger.query,
                                chat_commands::MOBILE_MAX_VISIBLE_COMMANDS,
                            )
                            .into_iter()
                            .cloned()
                            .collect()
                        });
                        for (idx, cmd) in matches.into_iter().enumerate() {
                            count += 1;
                            let cmd_name = cmd.name.clone();
                            let tid_cmd = tid_picker.clone();
                            let is_project_skill = chat_commands::is_project_skill(&cmd);
                            let is_skill = cmd.kind.as_deref() == Some("skill");
                            let hint = cmd
                                .input_hint
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned);
                            let mut row = press_target()
                                .w_full()
                                .min_h(px(44.))
                                .px_3()
                                .py_2()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .active(|s| s.bg(INSET).opacity(0.72))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    let cur = draft.get_untracked();
                                    if let Some(active_trigger) =
                                        chat_commands::detect_slash_trigger(&cur, None)
                                    {
                                        let updated = chat_commands::apply_slash_completion(
                                            &cur,
                                            &active_trigger,
                                            &cmd_name,
                                        );
                                        draft.set(updated.clone());
                                        ui.chats.composer.drafts_by_thread.update(|m| {
                                            if updated.is_empty() {
                                                m.remove(&tid_cmd);
                                            } else {
                                                m.insert(tid_cmd.clone(), updated);
                                            }
                                        });
                                    }
                                });
                            if idx > 0 {
                                row = row.border_t_1().border_color(BORDER);
                            }
                            row = row.child(
                                text(format!("/{}", cmd.name))
                                    .font_family(MONO_FONT)
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(TEXT)
                                    .flex_shrink_0(),
                            );
                            if let Some(h) = hint {
                                row = row.child(
                                    text(h)
                                        .font_family(MONO_FONT)
                                        .text_size(px(12.))
                                        .text_color(MUTED)
                                        .flex_shrink_0(),
                                );
                            }
                            if is_skill {
                                row = row.child(
                                    view()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(INSET)
                                        .flex_shrink_0()
                                        .child(
                                            text(if is_project_skill {
                                                "project skill"
                                            } else {
                                                "skill"
                                            })
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(MUTED),
                                        ),
                                );
                            }
                            if !cmd.description.trim().is_empty() {
                                row = row.child(
                                    text(cmd.description)
                                        .text_size(px(12.5))
                                        .text_color(MUTED)
                                        .truncate()
                                        .min_w(px(0.))
                                        .flex_1(),
                                );
                            }
                            list = list.child(row);
                        }
                    }
                    ComposerTriggerKind::Task => {
                        let (scope_id, host_id) =
                            model.with_untracked(|m| (m.scope_id.clone(), m.host_id.clone()));
                        let matches = collect_task_candidates(
                            ui,
                            scope_id.as_deref(),
                            &host_id,
                            &trigger.query,
                            chat_commands::MOBILE_MAX_VISIBLE_COMMANDS,
                        );
                        for (idx, card) in matches.into_iter().enumerate() {
                            count += 1;
                            let num_str = card.number.to_string();
                            let tid_task = tid_picker.clone();
                            let mut row = press_target()
                                .w_full()
                                .min_h(px(44.))
                                .px_3()
                                .py_2()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .active(|s| s.bg(INSET).opacity(0.72))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    let cur = draft.get_untracked();
                                    if let Some(active_trigger) = detect_composer_trigger(&cur)
                                        && active_trigger.kind == ComposerTriggerKind::Task
                                    {
                                        let updated = apply_composer_completion(
                                            &cur,
                                            &active_trigger,
                                            '#',
                                            &num_str,
                                        );
                                        draft.set(updated.clone());
                                        ui.chats.composer.drafts_by_thread.update(|m| {
                                            if updated.is_empty() {
                                                m.remove(&tid_task);
                                            } else {
                                                m.insert(tid_task.clone(), updated);
                                            }
                                        });
                                    }
                                });
                            if idx > 0 {
                                row = row.border_t_1().border_color(BORDER);
                            }
                            row = row
                                .child(
                                    text(format!("#{}", card.number))
                                        .font_family(MONO_FONT)
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(ACCENT)
                                        .tabular_nums()
                                        .flex_shrink_0(),
                                )
                                .child(
                                    text(card.title)
                                        .text_size(px(13.))
                                        .text_color(TEXT)
                                        .truncate()
                                        .min_w(px(0.))
                                        .flex_1(),
                                );
                            if !card.stage.trim().is_empty() {
                                row = row.child(mobile_footnote(card.stage).flex_shrink_0());
                            }
                            list = list.child(row);
                        }
                    }
                    ComposerTriggerKind::Agent => {
                        let host_id = model.with_untracked(|m| m.host_id.clone());
                        let matches = collect_agent_candidates(
                            ui,
                            &host_id,
                            &trigger.query,
                            chat_commands::MOBILE_MAX_VISIBLE_COMMANDS,
                        );
                        for (idx, agent) in matches.into_iter().enumerate() {
                            count += 1;
                            let handle_insert = agent.handle.clone();
                            let tid_agent = tid_picker.clone();
                            let mut row = press_target()
                                .w_full()
                                .min_h(px(44.))
                                .px_3()
                                .py_2()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .active(|s| s.bg(INSET).opacity(0.72))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    let cur = draft.get_untracked();
                                    if let Some(active_trigger) = detect_composer_trigger(&cur)
                                        && active_trigger.kind == ComposerTriggerKind::Agent
                                    {
                                        let updated = apply_composer_completion(
                                            &cur,
                                            &active_trigger,
                                            '@',
                                            &handle_insert,
                                        );
                                        draft.set(updated.clone());
                                        ui.chats.composer.drafts_by_thread.update(|m| {
                                            if updated.is_empty() {
                                                m.remove(&tid_agent);
                                            } else {
                                                m.insert(tid_agent.clone(), updated);
                                            }
                                        });
                                    }
                                });
                            if idx > 0 {
                                row = row.border_t_1().border_color(BORDER);
                            }
                            row = row
                                .child(
                                    text(format!("@{}", agent.handle))
                                        .font_family(MONO_FONT)
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(TEXT)
                                        .flex_shrink_0(),
                                )
                                .child(
                                    view()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(INSET)
                                        .flex_shrink_0()
                                        .child(
                                            text(agent.tag)
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(MUTED),
                                        ),
                                );
                            if !agent.label.eq_ignore_ascii_case(&agent.handle) {
                                row = row.child(
                                    text(agent.label)
                                        .text_size(px(12.5))
                                        .text_color(MUTED)
                                        .truncate()
                                        .min_w(px(0.))
                                        .flex_1(),
                                );
                            }
                            list = list.child(row);
                        }
                    }
                }
                if count == 0 {
                    return view().into_element();
                }
                view()
                    .w_full()
                    .border_t_1()
                    .border_color(BORDER)
                    .bg(SURFACE)
                    .child(
                        scroll()
                            .w_full()
                            .max_h(move || {
                                px(
                                    if effective_keyboard_height() > 0.0 || composer_focused.get() {
                                        160.
                                    } else {
                                        220.
                                    },
                                )
                            })
                            .child(list),
                    )
                    .into_element()
            })
        })
        .child({
            let send_submit = send_or_queue.clone();
            let tid_for_stop = thread_id.clone();
            let composer_mode = computed(move || {
                let m = model.get();
                (m.bot_enabled, m.has_acp_runtime, m.supports_image, m.bot_id)
            });
            dynamic(move || {
                let (bot_enabled, has_acp, supports_image, bot_id) = composer_mode.get();
                let bottom_pad = move || px(composer_bottom_pad());

                if !bot_enabled {
                    let bid = bot_id.unwrap_or_else(|| MAIN_BOT_ID.to_owned());
                    let bid_dis = bid.clone();
                    return view()
                        .w_full()
                        .px_4()
                        .pt_2p5()
                        .pb(bottom_pad)
                        .border_t_1()
                        .border_color(BORDER)
                        .bg(BACKGROUND)
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(status_pill("Disabled", Tone::Neutral))
                        .child(
                            mobile_inline_button("Enable", Variant::Primary, move |_| {
                                trigger_haptic(Haptic::Selection);
                                chat_state::enable_bot(ui, bid.clone());
                            })
                            .disabled(move || ui.is_entity_pending(&bid_dis)),
                        )
                        .into_element();
                }

                if !has_acp {
                    return view()
                        .w_full()
                        .px_4()
                        .pt_2p5()
                        .pb(bottom_pad)
                        .border_t_1()
                        .border_color(BORDER)
                        .bg(BACKGROUND)
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(mobile_footnote("No Agent Runtime detected"))
                        .child(mobile_inline_button(
                            "Agent Runtimes",
                            Variant::Primary,
                            move |_| {
                                trigger_haptic(Haptic::Selection);
                                state.select_tab(MobileTab::Settings);
                            },
                        ))
                        .into_element();
                }

                let send_btn = send_submit.clone();
                let send_mod_enter = send_submit.clone();
                effect(move || {
                    if !composer_focused.get() {
                        return;
                    }
                    let send = send_mod_enter.clone();
                    on_key_with(
                        "mod+enter",
                        KeyOptions {
                            when: nsh_core::keymap::When::Always,
                            over_focused: nsh_core::keymap::OverFocused::Always,
                            ..Default::default()
                        },
                        move |_| send(),
                    );
                });
                let tid_cancel = tid_for_stop.clone();
                let tid_draft = tid_for_stop.clone();
                let attach_btn = supports_image.then(|| {
                    press_target()
                        .app_class(motion::CONTROL_TRANSITION)
                        .w(px(44.))
                        .h(px(44.))
                        .min_w(px(44.))
                        .min_h(px(44.))
                        .rounded_full()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .active(|s| s.opacity(0.82).scale(0.96))
                        .accessibility_label(Some(SharedString::from("Attach images")))
                        .child(icon_tinted(Icon::Paperclip, MUTED).w(px(18.)).h(px(18.)))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            pick_mobile_images(ui, attached_images);
                        })
                });
                let trailing_action = dynamic(move || {
                    let send_cb = send_btn.clone();
                    let tid_stop = tid_cancel.clone();
                    let (stopping, queued_stop) =
                        turn_engine::thread_stop_flags_reactive(ui, &tid_stop);
                    let compact_stop = |disabled: bool, on_stop: Rc<dyn Fn()>| {
                        press_target()
                            .app_class(motion::CONTROL_TRANSITION)
                            .w(px(44.))
                            .h(px(44.))
                            .min_w(px(44.))
                            .min_h(px(44.))
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .active(|s| s.opacity(0.82).scale(0.96))
                            .disabled(move || disabled)
                            .disabled_style(|s| s.opacity(0.4))
                            .accessibility_label(Some(SharedString::from(if disabled {
                                "Stopping"
                            } else {
                                "Stop"
                            })))
                            .child(
                                view()
                                    .w(px(36.))
                                    .h(px(36.))
                                    .rounded_full()
                                    .bg(DANGER_FILL)
                                    .items_center()
                                    .justify_center()
                                    .pointer_events(PointerEvents::None)
                                    .child(
                                        icon_tinted(Icon::Stop, ON_ACCENT).w(px(14.)).h(px(14.)),
                                    ),
                            )
                            .on_press(move |_: &()| on_stop())
                    };
                    let make_queue_btn = move |send_q: Rc<dyn Fn()>| {
                        press_target()
                            .app_class(format!("{} canban-keep-focus", motion::CONTROL_TRANSITION))
                            .w(px(44.))
                            .h(px(44.))
                            .min_w(px(44.))
                            .min_h(px(44.))
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .active(|s| s.opacity(0.82).scale(0.96))
                            .accessibility_label(Some(SharedString::from("Queue")))
                            .child(
                                view()
                                    .w(px(36.))
                                    .h(px(36.))
                                    .rounded_full()
                                    .bg(INSET)
                                    .items_center()
                                    .justify_center()
                                    .pointer_events(PointerEvents::None)
                                    .child(icon_tinted(Icon::ArrowUp, TEXT).w(px(16.)).h(px(16.))),
                            )
                            .on_press(move |_: &()| {
                                let keep_focus = composer_focused.get_untracked();
                                send_q();
                                if keep_focus {
                                    composer_input_ref.focus();
                                }
                            })
                    };
                    let has_draft = move || {
                        !draft.with(|d| d.trim().is_empty()) || !attached_images.with(Vec::is_empty)
                    };
                    if queued_stop || stopping {
                        if has_draft() {
                            return make_queue_btn(Rc::new(send_cb)).into_element();
                        }
                        return compact_stop(true, Rc::new(|| {})).into_element();
                    }
                    if is_streaming.get() {
                        return view()
                            .flex_row()
                            .items_center()
                            .gap_0p5()
                            .flex_shrink_0()
                            .child(when(has_draft, move || {
                                let send_q = send_cb.clone();
                                make_queue_btn(Rc::new(send_q))
                            }))
                            .child(compact_stop(
                                false,
                                Rc::new(move || {
                                    trigger_haptic(Haptic::Selection);
                                    chat_state::cancel_streaming(ui, tid_stop.clone());
                                }),
                            ))
                            .into_element();
                    }
                    let can_send = move || {
                        !draft.with(|d| d.trim().is_empty()) || !attached_images.with(Vec::is_empty)
                    };
                    press_target()
                        .app_class(format!("{} canban-keep-focus", motion::CONTROL_TRANSITION))
                        .w(px(44.))
                        .h(px(44.))
                        .min_w(px(44.))
                        .min_h(px(44.))
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .active(|s| s.opacity(0.82).scale(0.96))
                        .disabled(move || !can_send())
                        .accessibility_label(Some(SharedString::from("Send")))
                        .child(
                            view()
                                .app_class(motion::COLOR_TRANSITION)
                                .w(px(36.))
                                .h(px(36.))
                                .rounded_full()
                                .bg(move || {
                                    if can_send() {
                                        ACCENT_FILL.resolve()
                                    } else {
                                        INSET.resolve()
                                    }
                                })
                                .items_center()
                                .justify_center()
                                .pointer_events(PointerEvents::None)
                                .child(dynamic(move || {
                                    icon_tinted(
                                        Icon::ArrowUp,
                                        if can_send() { ON_ACCENT } else { MUTED },
                                    )
                                    .w(px(17.))
                                    .h(px(17.))
                                    .into_element()
                                })),
                        )
                        .on_press(move |_: &()| {
                            let keep_focus = composer_focused.get_untracked();
                            send_cb();
                            if keep_focus {
                                composer_input_ref.focus();
                            }
                        })
                        .into_element()
                });
                let input_wrap = view()
                    .flex_1()
                    .min_w(px(0.))
                    .min_h(px(44.))
                    .justify_center()
                    .style_with(move |s| {
                        if supports_image {
                            s.pl_0p5()
                        } else {
                            s.pl_3p5()
                        }
                    })
                    .child(
                        nsh_base::input()
                            .element_ref(&composer_input_ref)
                            .app_class("canban-composer-ta")
                            .value(move || draft.get())
                            .on_change(move |v: &str| {
                                let owned = v.to_owned();
                                draft.set(owned.clone());
                                ui.chats.composer.drafts_by_thread.update(|m| {
                                    if owned.is_empty() {
                                        m.remove(&tid_draft);
                                    } else {
                                        m.insert(tid_draft.clone(), owned);
                                    }
                                });
                            })
                            .on_focus(move |_: &()| composer_focused.set(true))
                            .on_blur(move |_: &()| composer_focused.set(false))
                            .multiline(true)
                            .auto_fill(nsh_core::AutoFill::Off)
                            .submit_behavior(SubmitBehavior::Newline)
                            .placeholder(move || composer_placeholder.get())
                            .w_full()
                            .min_w(px(0.))
                            .min_h(px(44.))
                            .max_h(px(110.))
                            .py_0()
                            .text_size(px(MOBILE_BODY))
                            .line_height(px(21.))
                            .text_color(TEXT),
                    );
                let composer_model_pill = {
                    let pill_state = computed(move || {
                        model.with(|m| {
                            (
                                m.external_channel.is_some(),
                                m.session.agent.clone(),
                                m.acp_label.clone(),
                            )
                        })
                    });
                    dynamic(move || {
                        let (is_external, agent, acp_label) = pill_state.get();
                        if is_external || acp_label.trim().is_empty() {
                            return view().hidden().into_element();
                        }
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .flex_row()
                            .items_center()
                            .justify_start()
                            .child(
                                press_target()
                                    .app_class(motion::CONTROL_TRANSITION)
                                    .min_h(px(44.))
                                    .max_w(Percentage(1.0))
                                    .min_w(px(0.))
                                    .flex_row()
                                    .items_center()
                                    .justify_start()
                                    .cursor_pointer()
                                    .active(|s| s.opacity(0.72).scale(0.98))
                                    .accessibility_label(Some(SharedString::from(
                                        "Quick switch model",
                                    )))
                                    .child(
                                        view()
                                            .h(px(30.))
                                            .max_w(Percentage(1.0))
                                            .min_w(px(0.))
                                            .px_2p5()
                                            .rounded_full()
                                            .bg(SURFACE)
                                            .overflow_hidden()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .pointer_events(PointerEvents::None)
                                            .child(
                                                icon_tinted(
                                                    crate::runtimes::agent_icon(&agent),
                                                    MUTED,
                                                )
                                                .w(px(13.))
                                                .h(px(13.))
                                                .flex_shrink_0(),
                                            )
                                            .child(
                                                text(acp_label)
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(TEXT)
                                                    .truncate()
                                                    .min_w(px(0.)),
                                            )
                                            .child(
                                                icon_tinted(Icon::ChevronDown, MUTED)
                                                    .w(px(12.))
                                                    .h(px(12.))
                                                    .flex_shrink_0(),
                                            ),
                                    )
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        let host_id = model.with_untracked(|m| m.host_id.clone());
                                        open_quick_model_picker(
                                            ui,
                                            &host_id,
                                            quick_model_picker_open,
                                        );
                                    }),
                            )
                            .into_element()
                    })
                };
                view()
                    .app_class("canban-mobile-bottom-safe")
                    .label("Chat composer")
                    .w_full()
                    .flex_shrink_0()
                    .px_3()
                    .pt_0p5()
                    .pb(bottom_pad)
                    .bg(BACKGROUND)
                    .gap_0p5()
                    .child(composer_model_pill)
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .min_h(px(46.))
                            .rounded(px(24.))
                            .bg(SURFACE)
                            .border_1()
                            .app_class(motion::COLOR_TRANSITION)
                            .border_color(move || {
                                if composer_focused.get() {
                                    ACCENT.resolve()
                                } else {
                                    BORDER.resolve()
                                }
                            })
                            .overflow_hidden()
                            .pl_1()
                            .pr_1()
                            .flex_row()
                            .items_end()
                            .gap_0p5()
                            .children(attach_btn)
                            .child(input_wrap)
                            .child(trailing_action),
                    )
                    .into_element()
            })
        })
        .child(dynamic(move || {
            if quick_model_picker_open.get() {
                let close_cb: Rc<dyn Fn()> = Rc::new(move || {
                    let _ = quick_model_picker_open.try_set(false);
                });
                mobile_sheet(
                    "Model".to_owned(),
                    true,
                    close_cb,
                    quick_model_picker_sheet_body(ui, model, quick_model_picker_open),
                )
                .into_element()
            } else {
                view().hidden().into_element()
            }
        }))
        .child(dynamic(move || {
            if bot_settings_open.get() {
                let m = model.get_untracked();
                if m.is_conversation || m.is_task_thread {
                    let close_cb: Rc<dyn Fn()> = Rc::new(move || {
                        let _ = bot_settings_open.try_set(false);
                        let _ = ui.chats.drawer_open.try_set(false);
                    });
                    let title = if m.is_task_thread {
                        "Task Engine & Model".to_owned()
                    } else {
                        "Conversation Settings".to_owned()
                    };
                    mobile_sheet(
                        title,
                        false,
                        close_cb,
                        thread_settings_sheet_body(ui, state, m, bot_settings_open),
                    )
                    .into_element()
                } else {
                    view().hidden().into_element()
                }
            } else {
                view().hidden().into_element()
            }
        }))
}

fn chat_actions_sheet_body(
    ui: Ui,
    state: MobileState,
    m: ChatThreadViewModel,
    bot_settings_open: Signal<bool>,
    actions_sheet_open: Signal<bool>,
) -> View {
    let mut actions: Vec<(&'static str, &'static str, Icon, bool)> = Vec::new();
    if !m.is_conversation {
        actions.push(("bot_settings", "Bot Settings", Icon::Settings, false));
    }
    if m.is_conversation {
        actions.push(("rename", "Rename", Icon::Edit, false));
        actions.push(("archive", "Archive", Icon::Archive, false));
        actions.push(("delete", "Delete", Icon::Close, true));
    }
    actions.push(("copy_link", "Copy Link", Icon::Copy, false));
    actions.push(("board", "Board", Icon::Board, false));
    if thread_diff_card_id(ui, &m).is_some() {
        actions.push(("diff", "Diff", Icon::Compare, false));
    }
    #[cfg(not(target_arch = "wasm32"))]
    actions.push(("shell", "Shell", Icon::Terminal, false));

    let rows: Vec<AnyElement> = actions
        .into_iter()
        .map(|(action_id, label_text, ic, destructive)| {
            let m_row = m.clone();
            let fg = if destructive { DANGER } else { TEXT };
            let ic_color = if destructive { DANGER } else { MUTED };
            press_target()
                .w_full()
                .min_h(px(48.))
                .px_4()
                .py_3()
                .flex_row()
                .items_center()
                .gap_3()
                .active(|s| s.bg(INSET).opacity(0.8))
                .accessibility_label(Some(SharedString::from(label_text)))
                .child(
                    icon_tinted(ic, ic_color)
                        .w(px(18.))
                        .h(px(18.))
                        .flex_shrink_0(),
                )
                .child(
                    text(label_text)
                        .text_size(px(MOBILE_BODY))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .flex_1()
                        .min_w(px(0.)),
                )
                .on_press(move |_: &()| {
                    let _ = actions_sheet_open.try_set(false);
                    handle_workbench_action(ui, state, &m_row, action_id, bot_settings_open);
                })
                .into_element()
        })
        .collect();

    view().w_full().child(hairline_list(rows))
}

fn pushed_page_shell(
    ui: Ui,
    state: MobileState,
    thread_id: String,
    model: Memo<ChatThreadViewModel>,
    bot_settings_open: Signal<bool>,
    quick_model_picker_open: Signal<bool>,
    body: View,
) -> impl IntoElement {
    let actions_sheet_open = signal(false);
    let scope_host_id =
        Some(model.with_untracked(|m| m.host_id.clone())).filter(|s| !s.trim().is_empty());
    let page_body = view()
        .size_full()
        .relative()
        .flex_col()
        .min_h(px(0.))
        .child(mobile_connection_alert_strip(
            ui,
            state,
            scope_host_id.clone(),
        ))
        .child(body)
        .child(dynamic(move || {
            if !actions_sheet_open.get() {
                return view().hidden().into_element();
            }
            let m = model.get();
            let close_cb: Rc<dyn Fn()> = Rc::new(move || {
                let _ = actions_sheet_open.try_set(false);
            });
            mobile_sheet(
                "Actions".to_owned(),
                true,
                close_cb,
                chat_actions_sheet_body(ui, state, m, bot_settings_open, actions_sheet_open),
            )
            .into_element()
        }));

    let mut page = nav_page()
        .key(format!("chat:{thread_id}"))
        .header_visible(true)
        .header_large_title(false)
        .header_shadow_visible(false)
        .hides_bottom_bar_when_pushed(true)
        .header_style_with(|s| s.text_color(TEXT).tint_color(ACCENT))
        .title(move || {
            let m = model.get();
            let base = if let Some(ref ext) = m.external_channel {
                external_channel_header_lines(ext, &m.title).0
            } else {
                m.title
            };
            if m.is_multi_host
                && !m.is_conversation
                && !m.is_task_thread
                && !m.host_name.trim().is_empty()
            {
                format!("{base} · {}", m.host_name)
            } else {
                base
            }
        })
        .on_dismiss(move |_: &()| state.pop())
        .child(page_body);

    if is_ios() {
        let scope_ios = scope_host_id.clone();
        page = page.header_right_items(move || {
            let m = model.get();
            let host_scope = if m.host_id.trim().is_empty() {
                scope_ios.as_deref()
            } else {
                Some(m.host_id.as_str())
            };
            if let Some(ext) = m.external_channel {
                let bound_bot_id = m.bot_id.clone().unwrap_or_else(|| {
                    ui.snapshot.with_untracked(|s| {
                        qualify_bot_id_for_host(s, &m.host_id, &ext.bound_bot_id)
                    })
                });
                let mut header_items = vec![
                    HeaderItem::symbol("gearshape")
                        .key("chat-bot-settings")
                        .label("Bot Settings")
                        .on_press(move || {
                            trigger_haptic(Haptic::Selection);
                            state.open_sheet(MobileSheet::BotSettings(bound_bot_id.clone()));
                        }),
                ];
                if let Some(item) = ios_header_reconnect_item(ui, state, host_scope) {
                    header_items.push(item);
                }
                return header_items;
            }
            let is_conv = m.is_conversation;
            let mut items: Vec<MenuItem> = Vec::new();
            if !is_conv {
                let m_bot = m.clone();
                items.push(MenuItem::new("Bot Settings").symbol("gearshape").on_select(
                    move || {
                        handle_workbench_action(
                            ui,
                            state,
                            &m_bot,
                            "bot_settings",
                            bot_settings_open,
                        )
                    },
                ));
            }
            if is_conv {
                let m_ren = m.clone();
                let m_arc = m.clone();
                let m_del = m.clone();
                items.push(MenuItem::new("Rename").symbol("pencil").on_select(move || {
                    handle_workbench_action(ui, state, &m_ren, "rename", bot_settings_open)
                }));
                items.push(
                    MenuItem::new("Archive")
                        .symbol("archivebox")
                        .on_select(move || {
                            handle_workbench_action(ui, state, &m_arc, "archive", bot_settings_open)
                        }),
                );
                items.push(MenuItem::new("Delete").symbol("trash").on_select(move || {
                    handle_workbench_action(ui, state, &m_del, "delete", bot_settings_open)
                }));
            }
            let m_link = m.clone();
            items.push(
                MenuItem::new("Copy Link")
                    .symbol("link")
                    .on_select(move || {
                        handle_workbench_action(ui, state, &m_link, "copy_link", bot_settings_open)
                    }),
            );
            let m_board = m.clone();
            items.push(
                MenuItem::new("Board")
                    .symbol("rectangle.3.group")
                    .on_select(move || {
                        handle_workbench_action(ui, state, &m_board, "board", bot_settings_open)
                    }),
            );
            if thread_diff_card_id(ui, &m).is_some() {
                let m_diff = m.clone();
                items.push(
                    MenuItem::new("Diff")
                        .symbol("arrow.left.arrow.right")
                        .on_select(move || {
                            handle_workbench_action(ui, state, &m_diff, "diff", bot_settings_open)
                        }),
                );
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                let m_shell = m.clone();
                items.push(
                    MenuItem::new("Shell")
                        .symbol("terminal")
                        .on_select(move || {
                            handle_workbench_action(ui, state, &m_shell, "shell", bot_settings_open)
                        }),
                );
            }
            let mut header_items = vec![
                HeaderItem::symbol("ellipsis.circle")
                    .key("chat-workbench-menu")
                    .label("Actions")
                    .menu(items),
            ];
            if let Some(item) = ios_header_reconnect_item(ui, state, host_scope) {
                header_items.push(item);
            }
            header_items
        });
    } else {
        let center = dynamic(move || {
            let m = model.get();
            let show_bot_host = m.is_multi_host
                && !m.is_conversation
                && !m.is_task_thread
                && !m.host_name.trim().is_empty();
            let is_external = m.external_channel.is_some();
            let (line1, line2, ext_icon) = if let Some(ref ext) = m.external_channel {
                let (l1, l2) = external_channel_header_lines(ext, &m.title);
                (
                    l1,
                    Some(l2),
                    Some(super::bots::channel_platform_icon_str(&ext.platform)),
                )
            } else {
                let compact_sub = match m
                    .subtitle
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(sub) if !m.acp_label.trim().is_empty() => {
                        Some(format!("{sub} · {}", m.acp_label))
                    }
                    Some(sub) => Some(sub.to_owned()),
                    None if !m.acp_label.trim().is_empty() => Some(m.acp_label.clone()),
                    None => None,
                };
                (m.title, compact_sub, None)
            };
            let title_row = view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .justify_center()
                .gap_1()
                .child(
                    text(line1)
                        .text_size(px(16.))
                        .letter_spacing(px(-0.2))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(TEXT)
                        .truncate()
                        .flex_shrink(1.0)
                        .min_w(px(0.))
                        .overflow_hidden(),
                )
                .children(show_bot_host.then(|| {
                    let mut host_el = view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink(0.5)
                        .min_w(px(0.))
                        .max_w(px(120.))
                        .overflow_hidden();
                    if m.host_offline {
                        host_el = host_el.child(
                            view()
                                .w(px(5.))
                                .h(px(5.))
                                .rounded_full()
                                .bg(MUTED)
                                .flex_shrink_0(),
                        );
                    }
                    host_el.child(
                        text(format!("· {}", m.host_name))
                            .text_size(px(12.5))
                            .text_color(MUTED)
                            .truncate()
                            .flex_shrink(1.0)
                            .min_w(px(0.))
                            .overflow_hidden(),
                    )
                }));
            let subtitle_row = line2.map(|sub| {
                view()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .children(
                        ext_icon
                            .map(|ic| icon_tinted(ic, MUTED).w(px(12.)).h(px(12.)).flex_shrink_0()),
                    )
                    .child(
                        text(sub)
                            .text_size(px(11.5))
                            .text_color(MUTED)
                            .truncate()
                            .min_w(px(0.)),
                    )
                    .children((!is_external).then(|| {
                        icon_tinted(Icon::ChevronDown, MUTED)
                            .w(px(11.))
                            .h(px(11.))
                            .flex_shrink_0()
                    }))
            });
            if is_external {
                view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .items_center()
                    .child(title_row)
                    .children(subtitle_row)
                    .into_element()
            } else {
                press_target()
                    .w_full()
                    .min_w(px(0.))
                    .min_h(px(44.))
                    .px_1p5()
                    .rounded(px(8.))
                    .overflow_hidden()
                    .items_center()
                    .justify_center()
                    .active(|s| s.opacity(0.72))
                    .accessibility_label(Some(SharedString::from("Switch Engine or Model")))
                    .child(title_row)
                    .children(subtitle_row)
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        let host_id = model.with_untracked(|m| m.host_id.clone());
                        open_quick_model_picker(ui, &host_id, quick_model_picker_open);
                    })
                    .into_element()
            }
        });
        let trailing = dynamic(move || {
            let m = model.get();
            if let Some(ext) = m.external_channel {
                let bound_bot_id = m.bot_id.clone().unwrap_or_else(|| {
                    ui.snapshot.with_untracked(|s| {
                        qualify_bot_id_for_host(s, &m.host_id, &ext.bound_bot_id)
                    })
                });
                return press_target()
                    .w(px(44.))
                    .h(px(44.))
                    .min_w(px(44.))
                    .min_h(px(44.))
                    .rounded_full()
                    .items_center()
                    .justify_center()
                    .active(|s| s.opacity(0.72))
                    .accessibility_label(Some(SharedString::from("Bot Settings")))
                    .child(icon_tinted(Icon::Settings, ACCENT).w(px(19.)).h(px(19.)))
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        state.open_sheet(MobileSheet::BotSettings(bound_bot_id.clone()));
                    })
                    .into_element();
            }
            press_target()
                .w(px(44.))
                .h(px(44.))
                .min_w(px(44.))
                .min_h(px(44.))
                .rounded_full()
                .items_center()
                .justify_center()
                .active(|s| s.bg(INSET).opacity(0.72))
                .accessibility_label(Some(SharedString::from("Chat actions")))
                .child(icon_tinted(Icon::More, ACCENT).w(px(20.)).h(px(20.)))
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    actions_sheet_open.set(true);
                })
                .into_element()
        })
        .into_element();
        page = page.header(mobile_pushed_header(
            ui,
            state,
            scope_host_id,
            move || SharedString::from(state.back_label()),
            move || state.pop(),
            center,
            Some(trailing),
        ));
    }

    page
}
