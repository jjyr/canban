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
    CardSegment, MobileSheet, MobileState, MobileTab,
    chrome::{
        MOBILE_BODY, empty_state, hairline_divider, hairline_list, hairline_list_inset,
        ios_header_reconnect_item, is_ios, is_web_offline, mobile_connection_alert_strip,
        mobile_footnote, mobile_pushed_header, mobile_sheet, trigger_haptic,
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
    ChatSenderKind, ExternalChannelMeta, MAIN_BOT_ID, OrchestratorConfig, PendingAction,
    PendingActionStatus, ThreadOwner, next_chat_follow_state,
};
use canban_ui_kit::{tokens::*, *};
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
    external_channel_header_lines, format_bot_title,
    message_has_visible_content as mobile_message_has_visible_content, qualify_bot_id_for_host,
    resolve_thread_host_id, streaming_phase_label,
};

pub use super::bots::{
    BotChannelBadge, BotListRow, MobileBotsList, NestedExternalThreadRow, build_bots_list,
};

use super::chat_composer::MobileComposerDock;
pub use super::chat_composer::MobileImageAttachment;
pub use super::chat_list::screen;
use super::chat_list::thread_conversation_project_id;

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

pub(super) fn remote_host_for_entity(ui: Ui, entity_id: &str) -> Option<String> {
    if let Some((host, _)) = canban_types::split_qualified_host_id(entity_id) {
        return (host != "local" && !host.is_empty()).then(|| host.to_owned());
    }
    ui.snapshot.with_untracked(|s| {
        let host = s.host_of(entity_id);
        (host != "local" && !host.is_empty()).then(|| host.to_owned())
    })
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
        let is_autopilot =
            crate::autopilot::is_autopilot_thread(thread_id, thread.map(|t| &t.owner));
        let is_main = !is_conversation
            && !is_task_thread
            && !is_autopilot
            && (is_main_thread_id(thread_id) || bot.is_some_and(is_main_bot));
        let scope_id = thread
            .and_then(|t| thread_conversation_project_id(t).map(str::to_owned))
            .or_else(|| thread.and_then(|t| t.scope_id.clone()))
            .or_else(|| chat_state::card_for_thread(s, thread_id).map(|c| c.project_id.clone()))
            .or_else(|| bot.and_then(|b| b.scope_id.clone()));
        let subtitle = if is_autopilot {
            let proj_label = scope_id
                .as_deref()
                .filter(|pid| !is_global_project(pid))
                .and_then(|pid| {
                    s.projects.iter().find(|p| {
                        p.id == pid
                            || (s.host_of(&p.id) == thread_host
                                && strip_host_prefix(&p.id) == strip_host_prefix(pid))
                    })
                })
                .map(|p| p.name.clone());
            let ap_status = scope_id
                .as_deref()
                .and_then(|pid| crate::autopilot::autopilot_for_project(s, pid))
                .map(|ap| crate::autopilot::autopilot_status_label(ap.status));
            match (proj_label, ap_status) {
                (Some(p), Some(st)) => Some(format!("{p} · {st}")),
                (Some(p), None) => Some(p),
                (None, Some(st)) => Some(st.to_owned()),
                (None, None) => None,
            }
        } else if is_conversation {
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
        let title = if is_autopilot {
            "Autopilot".to_owned()
        } else if let Some(card) = chat_state::card_for_thread(s, thread_id) {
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
    card.checkout().is_some()
        || card.branch.is_some()
        || card.is_github_pr()
        || card.pull_request.is_some()
}

fn thread_diff_target(ui: Ui, m: &ChatThreadViewModel) -> Option<super::diff::DiffTarget> {
    fn normalize(raw: &str) -> &str {
        let trimmed = raw.trim();
        if trimmed.len() > 1 {
            trimmed.trim_end_matches('/')
        } else {
            trimmed
        }
    }
    ui.snapshot.with_untracked(|s| {
        let thread = s.chat_threads.iter().find(|t| t.id == m.thread_id);
        let selected_wt = thread
            .and_then(|t| t.selected_worktree_path.as_deref())
            .map(str::trim)
            .filter(|p| !p.is_empty());

        if let Some(wt_path) = selected_wt {
            let norm_wt = normalize(wt_path);
            if let Some(matched) = s.cards.iter().find(|c| {
                c.removed_at.is_none()
                    && s.card_host(&c.id) == m.host_id
                    && c.checkout().is_some_and(|co| normalize(co.path) == norm_wt)
            }) {
                return Some(super::diff::DiffTarget::Card(matched.id.clone()));
            }
            let pid = m
                .scope_id
                .as_deref()
                .filter(|p| !is_global_project(p))
                .or_else(|| {
                    m.card_id
                        .as_deref()
                        .and_then(|cid| s.cards.iter().find(|c| c.id == cid))
                        .map(|c| c.project_id.as_str())
                });
            if let Some(pid) = pid
                && let Some(project) = s.projects.iter().find(|p| p.id == pid)
            {
                let wt_branch = s
                    .worktrees
                    .iter()
                    .find(|w| w.project_id == pid && normalize(&w.path) == norm_wt)
                    .map(|w| w.branch.clone())
                    .filter(|b| !b.trim().is_empty())
                    .or_else(|| {
                        (normalize(&project.directory) == norm_wt)
                            .then(|| project.target_branch.clone())
                            .flatten()
                    });
                let title = wt_branch.clone().unwrap_or_else(|| {
                    wt_path
                        .rsplit('/')
                        .find(|seg| !seg.is_empty())
                        .unwrap_or(&project.name)
                        .to_owned()
                });
                return Some(super::diff::DiffTarget::Checkout {
                    project_id: project.id.clone(),
                    cwd: wt_path.to_owned(),
                    branch: wt_branch,
                    title,
                });
            }
        }
        if let Some(cid) = m.card_id.as_deref()
            && let Some(card) = s
                .cards
                .iter()
                .find(|c| c.id == cid && card_has_workspace(c))
        {
            return Some(super::diff::DiffTarget::Card(card.id.clone()));
        }
        let pid = m.scope_id.as_deref().filter(|p| !is_global_project(p))?;
        let project = s
            .projects
            .iter()
            .find(|p| p.id == pid && !p.directory.trim().is_empty())?;
        Some(super::diff::DiffTarget::Checkout {
            project_id: project.id.clone(),
            cwd: project.directory.clone(),
            branch: project.target_branch.clone(),
            title: project.name.clone(),
        })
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
        "diff" => match thread_diff_target(ui, m) {
            Some(super::diff::DiffTarget::Card(cid)) => {
                state.push_card(cid, CardSegment::Diff);
            }
            Some(target) => {
                state.push_diff(target);
            }
            None => {
                ui.notify("No active diff");
            }
        },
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

fn thread_view_inner(
    ui: Ui,
    state: MobileState,
    thread_id: String,
    model: Memo<ChatThreadViewModel>,
    bot_settings_open: Signal<bool>,
    quick_model_picker_open: Signal<bool>,
    top_slot: Option<AnyElement>,
) -> View {
    // Keep `ui.chats.selected_thread` aligned with the active mobile thread so
    // `apply_chat_delta_event` (gap recovery / cold-thread hydration) and LRU eviction
    // treat this open thread as actively viewed rather than dropping tail deltas.
    {
        let prev_selected = ui.chats.selected_thread.try_get();
        let active_tid = thread_id.clone();
        let _ = ui.chats.selected_thread.try_set(active_tid.clone());
        cleanup(move || {
            if ui.chats.selected_thread.try_get().as_deref() == Some(active_tid.as_str())
                && let Some(prev) = prev_selected
            {
                let _ = ui.chats.selected_thread.try_set(prev);
            }
        });
    }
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
                        let prev_highwater = list
                            .iter()
                            .filter(|m| !chat_state::is_placeholder_message(m))
                            .map(|m| m.sequence)
                            .max()
                            .unwrap_or(0);
                        let has_sequence_gap = message.sequence != u64::MAX
                            && prev_highwater > 0
                            && message.sequence > prev_highwater.saturating_add(1);
                        let has_earlier_streaming = message.sequence != u64::MAX
                            && list.iter().any(|m| {
                                !chat_state::is_placeholder_message(m)
                                    && m.status == ChatMessageStatus::Streaming
                                    && m.sequence < message.sequence
                            });
                        if has_sequence_gap || has_earlier_streaming {
                            needs_fallback = true;
                        }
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
            let Some((cached_msgs, cached_has_more, entry_initialized, _)) =
                turn_engine::cached_thread_snapshot(ui, &tid_sync)
            else {
                return;
            };
            if entry_initialized {
                let _ = has_more_before.try_set(cached_has_more);
                if messages.with_untracked(|cur| cur != &cached_msgs) {
                    let _ = messages.try_set(cached_msgs);
                    let _ = hydrated.try_set(true);
                }
            } else if !cached_msgs.is_empty()
                && let Some(mut list) = messages.try_get()
            {
                if cached_has_more {
                    let _ = has_more_before.try_set(true);
                }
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
        let (thread_id, last_sequence, open_actions_len, active_acp_state, host_id) =
            model.with(|m| {
                (
                    m.thread_id.clone(),
                    m.last_sequence,
                    m.open_actions.len(),
                    m.active_acp_state,
                    m.host_id.clone(),
                )
            });
        let resync_epoch = ui.chats.sync_cursors.resync_epochs.with(|map| {
            let host_key = if host_id.is_empty() {
                "local"
            } else {
                host_id.as_str()
            };
            map.get(host_key)
                .copied()
                .unwrap_or(0)
                .wrapping_add(map.get("*").copied().unwrap_or(0))
        });
        (
            thread_id,
            last_sequence,
            open_actions_len,
            active_acp_state,
            chat_epoch,
            resync_epoch,
        )
    });
    let last_resync_epoch = stored(fetch_inputs.with_untracked(|t| t.5));
    let last_force_tick = stored(0u64);
    let last_actions_by_thread: Stored<BTreeMap<String, Vec<(String, PendingActionStatus)>>> =
        stored(BTreeMap::new());
    effect(move || {
        let (tid, seq, _open_actions_len, active_acp_state, _chat_epoch, resync_epoch) =
            fetch_inputs.get();
        let _r_tick = retry_tick.get();
        let r_epoch = ui.reconnect_epoch.get();
        let reconnect_bumped = last_reconnect_epoch.replace(r_epoch) != r_epoch;
        let resync_bumped = last_resync_epoch.replace(resync_epoch) != resync_epoch;
        if reconnect_bumped || resync_bumped {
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
        let must_reload =
            force_reload || has_pending_action_change || reconnect_bumped || resync_bumped;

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
            struct FetchedMobileMessagesPage {
                messages: Vec<ChatMessage>,
                has_more_before: Option<bool>,
                truncated_by_bytes: bool,
                response_last_seq: Option<u64>,
            }
            const MAX_CATCHUP_PAGES: usize = 8;
            let mut cur_after_seq = after_seq;
            let mut page_attempt = 0usize;
            loop {
                let mut req_limit = MOBILE_MESSAGES_PAGE_LIMIT;
                let mut req_max_bytes = crate::web_sync::WEB_CHAT_INITIAL_MAX_BYTES;
                let res: anyhow::Result<FetchedMobileMessagesPage> = loop {
                    let mut req_params = json!({
                        "thread_id": tid.clone(),
                        "limit": req_limit,
                        "max_bytes": req_max_bytes,
                    });
                    if let Some(after) = cur_after_seq {
                        req_params["after_sequence"] = json!(after);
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
                            let truncated_by_bytes = val
                                .get("truncated_by_bytes")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let response_last_seq = val
                                .get("thread")
                                .and_then(|t| t.get("last_sequence"))
                                .and_then(Value::as_u64);
                            break Ok(FetchedMobileMessagesPage {
                                messages: parsed,
                                has_more_before: more,
                                truncated_by_bytes,
                                response_last_seq,
                            });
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
                    Ok(FetchedMobileMessagesPage {
                        messages: parsed,
                        has_more_before: incoming_has_more,
                        truncated_by_bytes,
                        response_last_seq,
                    }) => {
                        if let Some(handle) = delta_flush_timer.borrow_mut().take() {
                            handle.cancel();
                        }
                        pending_delta_patches.borrow_mut().clear();
                        let page_mode = if cur_after_seq.is_none() {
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
                                fallback_highwater_hint: None,
                                session_usage: None,
                                local_messages: Some(messages),
                            },
                        ) else {
                            return;
                        };
                        if cur_after_seq.is_none() || outcome.has_more_before {
                            let _ = has_more_before.try_set(outcome.has_more_before);
                        }
                        let last_seq = outcome.new_highwater;
                        let _ = hydrated.try_set(true);
                        let _ = load_error.try_set(String::new());

                        let target_last_seq = response_last_seq.unwrap_or_else(|| {
                            ui.snapshot.with_untracked(|snap| {
                                snap.chat_threads
                                    .iter()
                                    .find(|t| t.id == tid)
                                    .map_or(seq, |t| t.last_sequence.max(seq))
                            })
                        });
                        if cur_after_seq.is_some()
                            && page_attempt + 1 < MAX_CATCHUP_PAGES
                            && (truncated_by_bytes || target_last_seq > outcome.new_highwater)
                        {
                            if outcome.new_highwater > outcome.prev_highwater {
                                page_attempt += 1;
                                let local_min_streaming = messages.try_get().and_then(|list| {
                                    list.iter()
                                        .filter(|m| {
                                            !chat_state::is_placeholder_message(m)
                                                && m.status == ChatMessageStatus::Streaming
                                        })
                                        .map(|m| m.sequence)
                                        .min()
                                });
                                cur_after_seq = turn_engine::compute_incremental_after_seq(
                                    ui,
                                    &tid,
                                    local_min_streaming,
                                    Some(target_last_seq),
                                    MOBILE_MESSAGES_PAGE_LIMIT,
                                );
                                continue;
                            } else if truncated_by_bytes {
                                // Single huge message prevented highwater progress: fall back
                                // to full tail page (`after_sequence: None`) so catch-up can
                                // never stall.
                                page_attempt += 1;
                                cur_after_seq = None;
                                continue;
                            }
                        }

                        let already_marked = last_marked_read.try_get().flatten().is_some_and(
                            |(marked_tid, marked_seq)| marked_tid == tid && marked_seq >= last_seq,
                        );
                        if last_seq > 0 && !already_marked {
                            let _ = last_marked_read.try_set(Some((tid.clone(), last_seq)));
                            let op_id = ui
                                .begin_in_flight(tid.clone(), InFlightMutationKind::ThreadMarkRead);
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
                        break;
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        let has_cached = messages.try_get().is_some_and(|list| !list.is_empty());
                        let _ = hydrated.try_set(true);
                        if !has_cached && !msg.contains("Chat thread not found") {
                            let _ = load_error.try_set(msg);
                        }
                        break;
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

            let saved_text = text_val.clone();
            let saved_images = images.clone();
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
                    images,
                    request_key: client_request_key,
                    saved_pending_send_key,
                    now_ms,
                    restore_queue,
                    assistant_placeholder_sender: None,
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
                    on_needs_fallback_reload: Some(Box::new(move |_| {
                        if let Some(cur) = force_reload_tick.try_get() {
                            let _ = force_reload_tick.try_set(cur.wrapping_add(1));
                        }
                    })),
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
                dispatch_drain("chat.send", item.text, item.images, false, restore);
            }
        });
    }

    let open_actions_memo = computed(move || model.with(|m| m.open_actions.clone()));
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
                                            .rounded(px(RADIUS))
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
                                                            .rounded(px(RADIUS))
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
                                                                .rounded(px(RADIUS))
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
                                            .disabled(move || loading_older.get())
                                            .w_full()
                                            .min_h(px(44.))
                                            .rounded(px(RADIUS))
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
                                                    match res {
                                                        Ok((older, more)) => {
                                                            let added = older.len();
                                                            if added == 0 {
                                                                pending_prepend_anchor.replace(None);
                                                            }
                                                            let (merged_list, effective_has_more) =
                                                                turn_engine::merge_older_messages(
                                                                    ui, &tid, older, more,
                                                                );
                                                            let _ = messages.try_set(merged_list);
                                                            let _ = has_more_before
                                                                .try_set(effective_has_more);
                                                            if let Some(cur) =
                                                                visible_limit.try_get()
                                                            {
                                                                let _ = visible_limit.try_set(
                                                                    cur.saturating_add(
                                                                        added.max(20),
                                                                    ),
                                                                );
                                                            }
                                                        }
                                                        Err(_) => {
                                                            pending_prepend_anchor.replace(None);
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
        .children(
            MobileComposerDock {
                ui,
                state,
                thread_id: thread_id.clone(),
                model,
                draft,
                attached_images,
                is_streaming,
                bot_commands,
                quick_model_picker_open,
                needs_you_expanded,
                dispatch: Rc::new(dispatch_chat),
            }
            .render(),
        )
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
    if thread_diff_target(ui, &m).is_some() {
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
            if thread_diff_target(ui, &m).is_some() {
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
                    Some(sub)
                        if !m.acp_label.trim().is_empty()
                            && !crate::autopilot::is_autopilot_thread(&m.thread_id, None) =>
                    {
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
                    .rounded(px(RADIUS))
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
