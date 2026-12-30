//! Mobile Bots list section (`BOTS [+]` with nested external Group threads)
//! and bottom-sheet flows (`CreateBot`, `BotSettings`).
use super::{
    MobileSheet, MobileState,
    chrome::{
        MOBILE_BODY, MOBILE_SUBHEAD, confirm_destructive, hairline_divider, hairline_divider_inset,
        mobile_button, mobile_field, mobile_footnote, mobile_inline_button,
        mobile_segmented_control, mobile_title, section_header, trigger_haptic,
    },
};
use crate::InFlightMutationKind;
use crate::chats::state::{
    self as chat_state, AcpRuntimesState, ProjectedBot, ThreadMessagesState, bot_acp_pill_label,
    bot_effective_acp_agent, is_main_bot, strip_host_prefix,
};
use crate::presenter::Ui;
use canban_types::{
    AcpSessionState, ChannelAccountStatus, ChannelAccountSummary, ChannelBinding, ChannelPlatform,
    ChannelPolicyConfig, DmPolicy, DmScope, GroupPolicy, GroupSenderPolicy, GroupTrigger,
    HostSummary, MAIN_BOT_ID, MAIN_THREAD_ID, OrchestratorConfig, PairingRequest, PairingStatus,
    PermissionPolicy, Snapshot, legacy_agy_orchestrator_preset,
};
use canban_ui_kit::{tokens::*, *};
use nsh_core::{Haptic, prelude::*};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// Compact external channel badge rendered on a Bot row (status dot + platform icon).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BotChannelBadge {
    pub platform: ChannelPlatform,
    pub status: ChannelAccountStatus,
}

/// Nested external Group/DM thread rendered directly under its bound Bot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NestedExternalThreadRow {
    pub thread_id: String,
    pub title: String,
    pub platform: String,
    pub unread: u64,
    pub has_unread_error: bool,
    pub needs_you: usize,
    pub last_message_at: u64,
    pub draft_preview: Option<String>,
    pub active_state: Option<AcpSessionState>,
    pub active_orchestration: Option<canban_types::ThreadOrchestrationBadge>,
}

/// Unified row model for `Main` and custom Bots across single- and multi-host workspaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BotListRow {
    pub bot_id: String,
    pub thread_id: String,
    pub name: String,
    pub builtin: bool,
    pub is_main: bool,
    pub is_operating_host: bool,
    pub host_id: String,
    pub host_name: String,
    pub host_offline: bool,
    pub acp_agent: String,
    pub acp_label: String,
    pub badges: Vec<BotChannelBadge>,
    pub needs_you: usize,
    pub unread: u64,
    pub has_unread_error: bool,
    pub preview: Option<String>,
    pub draft_preview: Option<String>,
    pub last_message_at: u64,
    pub active_state: Option<AcpSessionState>,
    pub active_orchestration: Option<canban_types::ThreadOrchestrationBadge>,
    pub nested_threads: Vec<NestedExternalThreadRow>,
}

/// Option A mobile `BOTS` projection split into directly visible (`primary`) bots
/// and collapsible idle remote default `Main` bots (`other_host_bots`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MobileBotsList {
    pub is_multi_host: bool,
    pub primary: Vec<BotListRow>,
    pub other_host_bots: Vec<BotListRow>,
}

pub(crate) fn channel_platform_icon(platform: ChannelPlatform) -> Icon {
    match platform {
        ChannelPlatform::Telegram => Icon::Telegram,
        ChannelPlatform::Discord => Icon::Discord,
        ChannelPlatform::Slack => Icon::Slack,
        ChannelPlatform::Feishu => Icon::Feishu,
    }
}

pub(crate) fn channel_platform_icon_str(raw: &str) -> Icon {
    match raw.trim().to_ascii_lowercase().as_str() {
        "telegram" | "tg" => Icon::Telegram,
        "discord" | "dc" => Icon::Discord,
        "slack" | "sl" => Icon::Slack,
        "feishu" | "lark" | "fs" => Icon::Feishu,
        _ => Icon::MessageSquare,
    }
}

pub(crate) fn account_status_color(status: ChannelAccountStatus) -> ThemeColor {
    match status {
        ChannelAccountStatus::Connected => SUCCESS,
        ChannelAccountStatus::Connecting | ChannelAccountStatus::RateLimited => ATTENTION,
        ChannelAccountStatus::AuthError => DANGER,
        ChannelAccountStatus::Disconnected => MUTED,
    }
}

fn compact_age(now_ms: u64, ts: u64) -> String {
    if ts == 0 || now_ms <= ts {
        return "now".to_owned();
    }
    let secs = (now_ms - ts) / 1000;
    if secs < 60 {
        return "now".to_owned();
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins}m");
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{hours}h");
    }
    format!("{}d", hours / 24)
}

fn format_plain_preview(raw: &str, max_chars: usize) -> String {
    let clean = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("```"))
        .unwrap_or("");
    if clean.chars().count() <= max_chars {
        clean.to_owned()
    } else {
        let mut out: String = clean.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn format_bot_display_name(name: &str, builtin: bool) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() || (builtin && trimmed.eq_ignore_ascii_case("chief")) {
        "Bot".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn bot_matches_id(a: &str, b: &str) -> bool {
    a == b || strip_host_prefix(a) == strip_host_prefix(b)
}

fn badges_for_bot(s: &Snapshot, host_id: &str, bare_bot_id: &str) -> Vec<BotChannelBadge> {
    let mut seen_accounts = BTreeSet::new();
    let mut out = Vec::new();
    for binding in &s.channel_bindings {
        if !binding.enabled
            || !chat_state::channel_binding_matches_bot(s, binding, host_id, bare_bot_id)
        {
            continue;
        }
        if let Some(acc) = s.channel_accounts.iter().find(|a| {
            chat_state::channel_account_belongs_to_host(s, a, host_id)
                && (a.id == binding.account_id
                    || strip_host_prefix(&a.id) == strip_host_prefix(&binding.account_id))
        }) && seen_accounts.insert(acc.id.clone())
        {
            out.push(BotChannelBadge {
                platform: acc.platform,
                status: acc.status,
            });
        }
    }
    for acc in &s.channel_accounts {
        if !acc.enabled || !chat_state::channel_account_matches_bot(s, acc, host_id, bare_bot_id) {
            continue;
        }
        if seen_accounts.insert(acc.id.clone()) {
            out.push(BotChannelBadge {
                platform: acc.platform,
                status: acc.status,
            });
        }
    }
    out
}

fn nested_threads_for_bot(
    s: &Snapshot,
    host_id: &str,
    bare_bot_id: &str,
    primary_thread_id: &str,
    is_main: bool,
) -> Vec<NestedExternalThreadRow> {
    let mut nested: Vec<NestedExternalThreadRow> = s
        .chat_threads
        .iter()
        .filter(|t| {
            if t.archived || t.id == primary_thread_id || t.external_channel.is_none() {
                return false;
            }
            if chat_state::external_thread_matches_bot(s, t, host_id, bare_bot_id) {
                return true;
            }
            // Attach unmatched external threads on the same host to that host's Main bot, never across hosts.
            if is_main && s.host_of(&t.id) == host_id {
                let claimed_on_host = s.bots.iter().any(|b| {
                    s.host_of(&b.id) == host_id
                        && chat_state::external_thread_matches_bot(
                            s,
                            t,
                            host_id,
                            strip_host_prefix(&b.id),
                        )
                });
                return !claimed_on_host;
            }
            false
        })
        .map(|t| {
            let ext = t.external_channel.as_ref().expect("filtered above");
            let raw_title = ext
                .chat_title
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| t.title.trim());
            let title = raw_title.trim_start_matches('#').to_owned();
            let title = if title.is_empty() {
                "group".to_owned()
            } else {
                title
            };
            let active_state = s
                .acp_sessions
                .iter()
                .find(|a| a.thread_id == t.id && a.state.is_active())
                .map(|a| a.state)
                .or(t.active_acp_state);
            let needs_you = s
                .pending_actions
                .iter()
                .filter(|a| {
                    a.status.is_open()
                        && chat_state::pending_action_host(s, a) == host_id
                        && a.thread_id == t.id
                })
                .count();
            NestedExternalThreadRow {
                thread_id: t.id.clone(),
                title,
                platform: ext.platform.clone(),
                unread: t.unread_count,
                has_unread_error: t.has_unread_error,
                needs_you,
                last_message_at: t.last_message_at,
                draft_preview: None,
                active_state,
                active_orchestration: t.active_orchestration.clone(),
            }
        })
        .collect();
    nested.sort_by(|a, b| {
        b.last_message_at
            .cmp(&a.last_message_at)
            .then_with(|| a.title.cmp(&b.title))
    });
    nested
}

fn project_bot_row(
    s: &Snapshot,
    p: &ProjectedBot,
    default_runtimes: &AcpRuntimesState,
    runtimes_by_host: &BTreeMap<String, AcpRuntimesState>,
    q_lower: &str,
) -> Option<BotListRow> {
    let empty_runtimes = AcpRuntimesState::default();
    let fallback_rt = if p.is_operating_host {
        default_runtimes
    } else {
        &empty_runtimes
    };
    let host_rt = runtimes_by_host.get(&p.host_id).unwrap_or(fallback_rt);
    let builtin = p.bot.builtin || p.is_main;
    let name = p.display_name.clone();
    let acp_agent = bot_effective_acp_agent(&p.bot, host_rt);
    let acp_label = bot_acp_pill_label(&p.bot, host_rt);
    let primary_thread = chat_state::find_bot_primary_thread(s, &p.bot);
    let thread_id = p.thread_id.clone();

    let active_state = s
        .acp_sessions
        .iter()
        .find(|a| a.thread_id == thread_id && a.state.is_active())
        .map(|a| a.state)
        .or_else(|| primary_thread.and_then(|t| t.active_acp_state));

    let needs_you = s
        .pending_actions
        .iter()
        .filter(|a| {
            chat_state::pending_action_matches_bot(
                s,
                a,
                &p.host_id,
                &p.bare_bot_id,
                &thread_id,
                p.is_main,
            )
        })
        .count();

    let badges = badges_for_bot(s, &p.host_id, &p.bare_bot_id);
    let mut nested_threads =
        nested_threads_for_bot(s, &p.host_id, &p.bare_bot_id, &thread_id, p.is_main);
    let preview = primary_thread.and_then(|t| t.last_preview.clone());

    if !q_lower.is_empty() {
        let bot_hit = name.to_ascii_lowercase().contains(q_lower)
            || p.bot.slug.to_ascii_lowercase().contains(q_lower)
            || p.host_name.to_ascii_lowercase().contains(q_lower)
            || p.host_id.to_ascii_lowercase().contains(q_lower)
            || acp_label.to_ascii_lowercase().contains(q_lower)
            || preview
                .as_deref()
                .is_some_and(|pv| pv.to_ascii_lowercase().contains(q_lower));
        if !bot_hit {
            nested_threads.retain(|n| {
                n.title.to_ascii_lowercase().contains(q_lower)
                    || n.platform.to_ascii_lowercase().contains(q_lower)
            });
            if nested_threads.is_empty() {
                return None;
            }
        }
    }

    Some(BotListRow {
        bot_id: p.bot_id.clone(),
        thread_id,
        name,
        builtin,
        is_main: p.is_main,
        is_operating_host: p.is_operating_host,
        host_id: p.host_id.clone(),
        host_name: p.host_name.clone(),
        host_offline: p.host_offline,
        acp_agent,
        acp_label,
        badges,
        needs_you,
        unread: primary_thread.map(|t| t.unread_count).unwrap_or(0),
        has_unread_error: primary_thread.is_some_and(|t| t.has_unread_error),
        preview,
        draft_preview: None,
        last_message_at: primary_thread.map(|t| t.last_message_at).unwrap_or(0),
        active_state,
        active_orchestration: primary_thread.and_then(|t| t.active_orchestration.clone()),
        nested_threads,
    })
}

/// Build the Option A mobile `BOTS` projection (`primary` + collapsible `other_host_bots`)
/// across all hosts in `s` + `hosts`.
pub fn build_bots_list(
    s: &Snapshot,
    hosts: &[HostSummary],
    runtimes: &AcpRuntimesState,
    selected_thread: &str,
    query: &str,
) -> MobileBotsList {
    build_bots_list_with_host_runtimes(s, hosts, runtimes, &BTreeMap::new(), selected_thread, query)
}

pub(crate) fn build_bots_list_with_host_runtimes(
    s: &Snapshot,
    hosts: &[HostSummary],
    default_runtimes: &AcpRuntimesState,
    runtimes_by_host: &BTreeMap<String, AcpRuntimesState>,
    selected_thread: &str,
    query: &str,
) -> MobileBotsList {
    let proj = chat_state::collect_multihost_bots(s, hosts, selected_thread);
    let q_lower = query.trim().to_ascii_lowercase();
    let search_active = !q_lower.is_empty();

    let mut primary = Vec::new();
    let mut other_host_bots = Vec::new();

    if proj.primary.is_empty() && proj.other_host_bots.is_empty() {
        // Cold-start fallback when Snapshot has not yet hydrated any Bot entries.
        let host_id = proj.operating_host.clone();
        let host_name = chat_state::resolve_host_display_name(s, hosts, &host_id);
        let host_offline = chat_state::is_host_offline(s, hosts, &host_id);
        let host_rt = runtimes_by_host.get(&host_id).unwrap_or(default_runtimes);
        let default_agent = if host_rt.default_acp_agent.trim().is_empty() {
            "agy".to_owned()
        } else {
            host_rt.default_acp_agent.clone()
        };
        let found_tid = chat_state::find_main_thread_id_for_host(s, &host_id);
        let thread_id = if found_tid.trim().is_empty() {
            MAIN_THREAD_ID.to_owned()
        } else {
            found_tid
        };
        let primary_thread = s.chat_threads.iter().find(|t| t.id == thread_id);
        let active_state = s
            .acp_sessions
            .iter()
            .find(|a| a.thread_id == thread_id && a.state.is_active())
            .map(|a| a.state)
            .or_else(|| primary_thread.and_then(|t| t.active_acp_state));
        let needs_you = s
            .pending_actions
            .iter()
            .filter(|a| {
                chat_state::pending_action_matches_bot(
                    s,
                    a,
                    &host_id,
                    MAIN_BOT_ID,
                    &thread_id,
                    true,
                )
            })
            .count();
        let badges = badges_for_bot(s, &host_id, MAIN_BOT_ID);
        let mut nested_threads = nested_threads_for_bot(s, &host_id, MAIN_BOT_ID, &thread_id, true);
        let preview = primary_thread.and_then(|t| t.last_preview.clone());

        let include = if search_active {
            let bot_hit = "bot".contains(&q_lower)
                || host_name.to_ascii_lowercase().contains(&q_lower)
                || default_agent.to_ascii_lowercase().contains(&q_lower)
                || preview
                    .as_deref()
                    .is_some_and(|pv| pv.to_ascii_lowercase().contains(&q_lower));
            if !bot_hit {
                nested_threads.retain(|n| {
                    n.title.to_ascii_lowercase().contains(&q_lower)
                        || n.platform.to_ascii_lowercase().contains(&q_lower)
                });
                !nested_threads.is_empty()
            } else {
                true
            }
        } else {
            true
        };

        if include {
            primary.push(BotListRow {
                bot_id: MAIN_BOT_ID.to_owned(),
                thread_id,
                name: "Bot".to_owned(),
                builtin: true,
                is_main: true,
                is_operating_host: true,
                host_id,
                host_name,
                host_offline,
                acp_agent: default_agent.clone(),
                acp_label: chat_state::format_acp_pill_label(
                    default_agent,
                    None,
                    None,
                    None,
                    host_rt,
                ),
                badges,
                needs_you,
                unread: primary_thread.map(|t| t.unread_count).unwrap_or(0),
                has_unread_error: primary_thread.is_some_and(|t| t.has_unread_error),
                preview,
                draft_preview: None,
                last_message_at: primary_thread.map(|t| t.last_message_at).unwrap_or(0),
                active_state,
                active_orchestration: primary_thread.and_then(|t| t.active_orchestration.clone()),
                nested_threads,
            });
        }
    } else {
        for p in &proj.primary {
            if let Some(row) = project_bot_row(s, p, default_runtimes, runtimes_by_host, &q_lower) {
                primary.push(row);
            }
        }
        for p in &proj.other_host_bots {
            if let Some(row) = project_bot_row(s, p, default_runtimes, runtimes_by_host, &q_lower) {
                if search_active {
                    // Surface matching idle remote Main bots directly during search.
                    primary.push(row);
                } else {
                    other_host_bots.push(row);
                }
            }
        }
    }

    MobileBotsList {
        is_multi_host: proj.is_multi_host,
        primary,
        other_host_bots,
    }
}

fn channel_badge_pill(badge: &BotChannelBadge) -> View {
    let dot_color = account_status_color(badge.status);
    view()
        .px_1p5()
        .py_0p5()
        .rounded(px(RADIUS_SM))
        .bg(INSET)
        .flex_row()
        .items_center()
        .gap_1()
        .flex_shrink_0()
        .child(view().w(px(6.)).h(px(6.)).rounded_full().bg(dot_color))
        .child(
            icon_tinted(channel_platform_icon(badge.platform), MUTED)
                .w(px(13.))
                .h(px(13.))
                .flex_shrink_0(),
        )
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

fn render_bot_row(
    row: BotListRow,
    is_multi_host: bool,
    now_ms: u64,
    state: MobileState,
) -> AnyElement {
    let tid = row.thread_id.clone();
    let is_thinking = matches!(
        row.active_state,
        Some(AcpSessionState::Starting | AcpSessionState::Running)
    );
    let waiting_acp_perm = row.active_state == Some(AcpSessionState::WaitingPermission);
    let draft_text = row
        .draft_preview
        .as_deref()
        .map(|raw| format_plain_preview(raw, 60))
        .filter(|s| !s.is_empty());
    let preview_text = row
        .preview
        .as_deref()
        .map(|raw| format_plain_preview(raw, 68))
        .filter(|s| !s.is_empty());
    let provider_icon = crate::runtimes::agent_icon(&row.acp_agent);
    let age_text = (row.last_message_at > 0).then(|| compact_age(now_ms, row.last_message_at));
    let title_color = if row.host_offline {
        MUTED
    } else if row.builtin {
        ACCENT
    } else {
        TEXT
    };
    let host_suffix = (is_multi_host && !row.host_name.trim().is_empty()).then(|| {
        let mut h_row = view()
            .flex_row()
            .items_center()
            .gap_1()
            .flex_shrink(0.5)
            .min_w(px(0.))
            .max_w(px(120.))
            .overflow_hidden();
        if row.host_offline {
            h_row = h_row.child(
                view()
                    .w(px(5.))
                    .h(px(5.))
                    .rounded_full()
                    .bg(MUTED)
                    .opacity(0.65)
                    .flex_shrink_0(),
            );
        }
        h_row.child(
            text(format!("· {}", row.host_name))
                .text_size(px(12.5))
                .text_color(MUTED)
                .opacity(if row.host_offline { 0.65 } else { 0.8 })
                .truncate()
                .flex_shrink(1.0)
                .min_w(px(0.))
                .overflow_hidden(),
        )
    });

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
                        .text_size(px(11.5))
                        .text_color(TEXT)
                        .opacity(0.84)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                )
                .into_element(),
        )
    } else if let Some(preview) = preview_text {
        Some(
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
                        .text_size(px(11.5))
                        .text_color(MUTED)
                        .opacity(0.78)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                )
                .into_element(),
        )
    } else if !row.acp_label.trim().is_empty() {
        Some(mobile_footnote(row.acp_label).truncate().into_element())
    } else {
        None
    };

    let badges_el = (!row.badges.is_empty()).then(|| {
        view()
            .flex_row()
            .items_center()
            .gap_1()
            .flex_shrink_0()
            .children(row.badges.iter().map(channel_badge_pill))
    });

    let mut row_btn = press_target()
        .w_full()
        .min_w(px(0.))
        .min_h(px(56.))
        .px_4()
        .py_2p5()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2p5()
        .active(|s| s.bg(INSET).opacity(0.72));
    if row.host_offline {
        row_btn = row_btn.opacity(0.72);
    }

    row_btn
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
                            icon_tinted(provider_icon, title_color)
                                .w(px(15.))
                                .h(px(15.))
                                .flex_shrink_0(),
                        )
                        .child(
                            view()
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .child(
                                    mobile_title(row.name)
                                        .font_weight(if row.unread > 0 {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(title_color)
                                        .truncate()
                                        .flex_shrink(1.0)
                                        .min_w(px(0.))
                                        .overflow_hidden(),
                                )
                                .children(host_suffix),
                        )
                        .children(badges_el),
                )
                .children(secondary_row),
        )
        .child({
            let waiting_perm = row
                .active_orchestration
                .as_ref()
                .is_some_and(|b| b.waiting_permission_count > 0);
            let needs_permission = row.needs_you > 0 || waiting_perm || waiting_acp_perm;
            let orch_counter = crate::chats::orchestration::format_thread_orchestration_counter(
                row.active_orchestration.as_ref(),
            );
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
                .child(icon_tinted(Icon::Forward, MUTED).w(px(14.)).h(px(14.)))
        })
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            state.push_chat(tid.clone());
        })
        .into_element()
}

fn render_nested_external_row(
    row: NestedExternalThreadRow,
    now_ms: u64,
    state: MobileState,
) -> AnyElement {
    let tid = row.thread_id.clone();
    let is_thinking = matches!(
        row.active_state,
        Some(AcpSessionState::Starting | AcpSessionState::Running)
    );
    let waiting_acp_perm = row.active_state == Some(AcpSessionState::WaitingPermission);
    let waiting_perm = row
        .active_orchestration
        .as_ref()
        .is_some_and(|b| b.waiting_permission_count > 0);
    let needs_permission = row.needs_you > 0 || waiting_perm || waiting_acp_perm;
    let orch_counter = crate::chats::orchestration::format_thread_orchestration_counter(
        row.active_orchestration.as_ref(),
    );
    let age_text = (row.last_message_at > 0).then(|| compact_age(now_ms, row.last_message_at));

    press_target()
        .w_full()
        .min_w(px(0.))
        .min_h(px(48.))
        .pl(px(28.))
        .pr_4()
        .py_2()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .active(|s| s.bg(INSET).opacity(0.72))
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(
                    text("#")
                        .text_size(px(14.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .font_family(MONO_FONT)
                        .text_color(MUTED)
                        .flex_shrink_0(),
                )
                .child(
                    text(row.title)
                        .text_size(px(14.5))
                        .font_weight(if row.unread > 0 {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(TEXT)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                )
                .child(
                    view()
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(RADIUS_SM))
                        .bg(INSET)
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(
                            icon_tinted(channel_platform_icon_str(&row.platform), MUTED)
                                .w(px(12.))
                                .h(px(12.))
                                .flex_shrink_0(),
                        ),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .flex_shrink_0()
                .children(
                    row.draft_preview
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty())
                        .then(draft_badge_pill),
                )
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
        })
        .into_element()
}

fn append_bot_rows(
    mut list_col: View,
    rows: Vec<BotListRow>,
    is_multi_host: bool,
    now_ms: u64,
    state: MobileState,
) -> View {
    let total = rows.len();
    for (idx, mut bot_row) in rows.into_iter().enumerate() {
        let nested = std::mem::take(&mut bot_row.nested_threads);
        list_col = list_col.child(render_bot_row(bot_row, is_multi_host, now_ms, state));
        for ext_row in nested {
            list_col = list_col
                .child(hairline_divider_inset(28.0))
                .child(render_nested_external_row(ext_row, now_ms, state));
        }
        if idx + 1 < total {
            list_col = list_col.child(hairline_divider_inset(16.0));
        }
    }
    list_col
}

/// Render the `BOTS [+]` section for Mobile `Chats` list.
pub(crate) fn render_bots_section(
    _ui: Ui,
    state: MobileState,
    bots: MobileBotsList,
    search_active: bool,
    other_hosts_expanded: Signal<bool>,
    now_ms: u64,
) -> View {
    let add_bot_btn = press_target()
        .w(px(44.))
        .h(px(44.))
        .min_w(px(44.))
        .min_h(px(44.))
        .rounded(px(RADIUS))
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .active(|s| s.bg(INSET).opacity(0.72))
        .accessibility_label(Some(SharedString::from("New Bot")))
        .child(icon_tinted(Icon::Plus, ACCENT).w(px(18.)).h(px(18.)))
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            state.open_sheet(MobileSheet::CreateBot);
        })
        .into_element();

    let is_multi_host = bots.is_multi_host;
    let has_primary = !bots.primary.is_empty();
    let other_host_bots = bots.other_host_bots;
    let show_other_toggle = is_multi_host && !other_host_bots.is_empty() && !search_active;

    let mut list_col = append_bot_rows(
        view().w_full().min_w(px(0.)),
        bots.primary,
        is_multi_host,
        now_ms,
        state,
    );

    if show_other_toggle {
        let other_count = other_host_bots.len();
        let noun = if other_count == 1 {
            "other host bot"
        } else {
            "other host bots"
        };
        if has_primary {
            list_col = list_col.child(hairline_divider_inset(16.0));
        }
        let other_rows = append_bot_rows(
            view()
                .w_full()
                .min_w(px(0.))
                .child(hairline_divider_inset(16.0)),
            other_host_bots,
            is_multi_host,
            now_ms,
            state,
        );
        let label = format!("{other_count} {noun}");
        list_col = list_col.child(
            nsh_base::collapsible()
                .open(other_hosts_expanded)
                .reveal(move || !motion::reduced())
                .child(
                    press_target()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(44.))
                        .px_4()
                        .py_2()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .active(|s| s.bg(INSET).opacity(0.72))
                        .accessibility_label(Some(SharedString::from(label.clone())))
                        .child(dynamic(move || {
                            icon_tinted(
                                if other_hosts_expanded.get() {
                                    Icon::ChevronDown
                                } else {
                                    Icon::Forward
                                },
                                MUTED,
                            )
                            .w(px(12.))
                            .h(px(12.))
                            .flex_shrink_0()
                            .into_element()
                        }))
                        .child(
                            text(label)
                                .text_size(px(13.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(MUTED)
                                .truncate()
                                .min_w(px(0.)),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            other_hosts_expanded.update(|v| *v = !*v);
                        }),
                )
                .content(other_rows),
        );
    }

    view()
        .w_full()
        .min_w(px(0.))
        .gap_1()
        .child(
            view()
                .px_3()
                .child(section_header("BOTS", Some(add_bot_btn))),
        )
        .child(hairline_divider())
        .child(list_col)
        .child(hairline_divider())
}

// ---------------------------------------------------------------------------
// Mode tier helper (Strict | Balanced | Auto) & Reasoning Effort helper
// ---------------------------------------------------------------------------

fn permission_tier_from_policy(policy: &PermissionPolicy) -> usize {
    match policy.tier() {
        canban_types::PermissionTier::Auto => 2,
        canban_types::PermissionTier::Balanced => 1,
        canban_types::PermissionTier::Strict => 0,
    }
}

fn permission_policy_for_tier(tier: usize) -> PermissionPolicy {
    match tier {
        2 => PermissionPolicy::auto(),
        1 => PermissionPolicy::balanced(),
        _ => PermissionPolicy::strict(),
    }
}

pub(crate) fn effective_acp_runtimes(raw: &AcpRuntimesState) -> AcpRuntimesState {
    if raw.loaded {
        raw.clone()
    } else {
        AcpRuntimesState::fallback_preview()
    }
}

pub(crate) fn normalize_effort_value(raw: &str) -> Option<&'static str> {
    chat_state::canonical_acp_effort_value(raw)
}

pub(crate) fn runtime_supports_orchestrator(rt_state: &AcpRuntimesState, agent: &str) -> bool {
    rt_state
        .runtime(agent)
        .is_some_and(|r| r.supports_orchestrator)
}

/// Returns `(canonical_value, display_label)` effort options supported by `(agent, model)`,
/// reusing the canonical desktop/settings `supported_efforts_for_acp_model` logic while
/// preserving `"Max"` display labels for `-max`-only models over canonical `"xhigh"` values.
pub(crate) fn supported_effort_options_for_model(
    rt_state: &AcpRuntimesState,
    agent: &str,
    model: Option<&str>,
) -> Vec<(String, String)> {
    let Some(rt) = rt_state.runtime(agent) else {
        return Vec::new();
    };
    let mut out: Vec<(String, String)> = Vec::new();
    for raw in chat_state::supported_efforts_for_acp_model(rt, model) {
        let Some(canon) = normalize_effort_value(&raw) else {
            continue;
        };
        if out.iter().any(|(c, _)| c == canon) {
            continue;
        }
        let label = chat_state::format_effort_label(&raw);
        out.push((canon.to_owned(), label));
    }
    out
}

pub(crate) fn supported_effort_options_for_orchestrator_role(
    rt_state: &AcpRuntimesState,
    agent: &str,
    is_planner: bool,
    model: Option<&str>,
) -> Vec<(String, String)> {
    let Some(rt) = rt_state.runtime(agent) else {
        return Vec::new();
    };
    let mut out: Vec<(String, String)> = Vec::new();
    for raw in chat_state::supported_efforts_for_orchestrator_role(rt, is_planner, model) {
        let Some(canon) = normalize_effort_value(&raw) else {
            continue;
        };
        if out.iter().any(|(c, _)| c == canon) {
            continue;
        }
        let label = chat_state::format_effort_label(&raw);
        out.push((canon.to_owned(), label));
    }
    out
}

pub(crate) fn validated_effort_for_model(
    rt_state: &AcpRuntimesState,
    agent: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Option<String> {
    let canon = effort.and_then(normalize_effort_value)?;
    let supported = supported_effort_options_for_model(rt_state, agent, model);
    supported
        .iter()
        .any(|(c, _)| c == canon)
        .then(|| canon.to_owned())
}

pub(crate) fn validated_effort_for_orchestrator_role(
    rt_state: &AcpRuntimesState,
    agent: &str,
    is_planner: bool,
    model: Option<&str>,
    effort: Option<&str>,
) -> Option<String> {
    let canon = effort.and_then(normalize_effort_value)?;
    let supported =
        supported_effort_options_for_orchestrator_role(rt_state, agent, is_planner, model);
    supported
        .iter()
        .any(|(c, _)| c == canon)
        .then(|| canon.to_owned())
}

pub(crate) fn reconcile_effort_signal_for_host(
    ui: Ui,
    host_id: &str,
    agent: &str,
    model: &str,
    effort_sig: Signal<Option<String>>,
) {
    reconcile_effort_signal_for_host_role(ui, host_id, agent, model, effort_sig, None);
}

fn reconcile_effort_signal_for_host_role(
    ui: Ui,
    host_id: &str,
    agent: &str,
    model: &str,
    effort_sig: Signal<Option<String>>,
    orch_role: Option<bool>,
) {
    let cur = effort_sig.get_untracked();
    if cur.is_none() {
        return;
    }
    let raw_rt = chat_state::acp_runtimes_for_host_untracked(ui, host_id);
    let rt_state = effective_acp_runtimes(&raw_rt);
    let model_opt = (!model.trim().is_empty()).then_some(model.trim());
    let valid = match orch_role {
        Some(is_planner) => validated_effort_for_orchestrator_role(
            &rt_state,
            agent,
            is_planner,
            model_opt,
            cur.as_deref(),
        ),
        None => validated_effort_for_model(&rt_state, agent, model_opt, cur.as_deref()),
    };
    if valid != cur {
        effort_sig.set(valid);
    }
}

pub(crate) fn build_orchestrator_config(
    rt_state: &AcpRuntimesState,
    agent: &str,
    planner_model: &str,
    planner_effort: Option<&str>,
    worker_model: &str,
    worker_effort: Option<&str>,
) -> Option<OrchestratorConfig> {
    let p_model = {
        let t = planner_model.trim();
        (!t.is_empty() && !chat_state::is_any_orchestrator_model_id(t)).then(|| t.to_owned())
    };
    let w_model = {
        let t = worker_model.trim();
        (!t.is_empty() && !chat_state::is_any_orchestrator_model_id(t)).then(|| t.to_owned())
    };
    let p_effort = validated_effort_for_orchestrator_role(
        rt_state,
        agent,
        true,
        p_model.as_deref(),
        planner_effort,
    );
    let w_effort = validated_effort_for_orchestrator_role(
        rt_state,
        agent,
        false,
        w_model.as_deref(),
        worker_effort,
    );
    OrchestratorConfig {
        planner_model: p_model,
        planner_effort: p_effort,
        worker_model: w_model,
        worker_effort: w_effort,
    }
    .into_non_empty()
}

fn field_heading(label: &'static str, use_section_header: bool) -> AnyElement {
    if use_section_header {
        section_header(label, None).into_element()
    } else {
        form_label(label).into_element()
    }
}

/// Cohesive signal bundle for a single ACP target/agent/model/effort selection.
#[derive(Clone, Copy)]
pub(crate) struct MobileAcpSelectionSignals {
    pub(crate) target_host: Signal<String>,
    pub(crate) agent: Signal<String>,
    pub(crate) model: Signal<String>,
    pub(crate) effort: Signal<Option<String>>,
}

/// Cohesive signal bundle for a Mobile Bot or Conversation ACP configuration form
/// (base model/effort plus Orchestrator planner & worker role overrides).
#[derive(Clone, Copy)]
pub(crate) struct MobileAcpFormSignals {
    pub(crate) base: MobileAcpSelectionSignals,
    pub(crate) planner_model: Signal<String>,
    pub(crate) planner_effort: Signal<Option<String>>,
    pub(crate) worker_model: Signal<String>,
    pub(crate) worker_effort: Signal<Option<String>>,
}

impl MobileAcpFormSignals {
    fn planner_selection(self) -> MobileAcpSelectionSignals {
        MobileAcpSelectionSignals {
            target_host: self.base.target_host,
            agent: self.base.agent,
            model: self.planner_model,
            effort: self.planner_effort,
        }
    }

    fn worker_selection(self) -> MobileAcpSelectionSignals {
        MobileAcpSelectionSignals {
            target_host: self.base.target_host,
            agent: self.base.agent,
            model: self.worker_model,
            effort: self.worker_effort,
        }
    }

    fn reconcile_for_runtimes(self, rt: &AcpRuntimesState, agent_dirty: bool) {
        if !rt.loaded {
            return;
        }
        let cur_agent = self.base.agent.get_untracked().trim().to_owned();
        let default_agent = default_agent_for_runtimes(rt);
        let agent_ok = !cur_agent.is_empty() && rt.runtime(&cur_agent).is_some_and(|r| r.installed);
        if !agent_ok || (!agent_dirty && cur_agent != default_agent) {
            self.base.agent.set(default_agent);
            self.base.model.set(String::new());
            self.base.effort.set(None);
            self.planner_model.set(String::new());
            self.planner_effort.set(None);
            self.worker_model.set(String::new());
            self.worker_effort.set(None);
            return;
        }
        let cur_model = self.base.model.get_untracked().trim().to_owned();
        if !cur_model.is_empty() {
            if chat_state::is_any_orchestrator_model_id(&cur_model) {
                if !runtime_supports_orchestrator(rt, &cur_agent) {
                    self.base.model.set(String::new());
                    self.planner_model.set(String::new());
                    self.planner_effort.set(None);
                    self.worker_model.set(String::new());
                    self.worker_effort.set(None);
                }
            } else {
                let collapsed = collapsed_models_for_agent(rt, &cur_agent);
                if !collapsed.is_empty()
                    && !collapsed
                        .iter()
                        .any(|(id, _)| matches_collapsed_model(&cur_model, id, &collapsed))
                {
                    self.base.model.set(String::new());
                }
            }
        }
        let eff_model = self.base.model.get_untracked();
        let cur_eff = self.base.effort.get_untracked();
        if cur_eff.is_some() {
            let valid = validated_effort_for_model(
                rt,
                &cur_agent,
                (!eff_model.trim().is_empty()).then_some(eff_model.trim()),
                cur_eff.as_deref(),
            );
            if valid != cur_eff {
                self.base.effort.set(valid);
            }
        }
    }
}

pub(crate) fn dynamic_effort_control(
    ui: Ui,
    selection: MobileAcpSelectionSignals,
    label: &'static str,
    use_section_header: bool,
) -> View {
    dynamic_effort_control_inner(ui, selection, label, use_section_header, None)
}

fn dynamic_effort_control_inner(
    ui: Ui,
    selection: MobileAcpSelectionSignals,
    label: &'static str,
    use_section_header: bool,
    orch_role: Option<bool>,
) -> View {
    let MobileAcpSelectionSignals {
        target_host,
        agent: selected_agent,
        model: selected_model,
        effort: selected_effort,
    } = selection;
    let efforts_memo = computed(move || {
        let cur_host = target_host.get();
        let cur_agent = selected_agent.get();
        let cur_model = selected_model.get();
        let raw_rt = chat_state::acp_runtimes_for_host(ui, &cur_host);
        let rt_state = effective_acp_runtimes(&raw_rt);
        let model_opt = (!cur_model.trim().is_empty()).then_some(cur_model.trim());
        match orch_role {
            Some(is_planner) => supported_effort_options_for_orchestrator_role(
                &rt_state, &cur_agent, is_planner, model_opt,
            ),
            None => supported_effort_options_for_model(&rt_state, &cur_agent, model_opt),
        }
    });

    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .child(dynamic(move || {
            let options = efforts_memo.get();
            if options.is_empty() {
                return view().into_element();
            }
            let cur_norm = selected_effort
                .get()
                .as_deref()
                .and_then(normalize_effort_value)
                .map(str::to_owned);

            let mut seg = view()
                .w_full()
                .min_w(px(0.))
                .min_h(px(48.))
                .p_0p5()
                .rounded(px(RADIUS))
                .bg(INSET)
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_0p5();

            let default_active = cur_norm.is_none();
            seg = seg.child(
                press_target()
                    .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                    .flex_1()
                    .min_w(px(44.))
                    .min_h(px(44.))
                    .h_full()
                    .px_1()
                    .rounded(px(RADIUS))
                    .items_center()
                    .justify_center()
                    .bg(if default_active { SURFACE } else { CLEAR })
                    .active(|s| s.opacity(0.72).scale(0.97))
                    .accessibility_label(Some(SharedString::from("Effort Default")))
                    .child(
                        text("Default")
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if default_active { TEXT } else { MUTED })
                            .truncate(),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        selected_effort.set(None);
                    }),
            );

            for (canon_val, disp_label) in options {
                let active = cur_norm.as_deref() == Some(canon_val.as_str());
                let val_click = canon_val.clone();
                let a11y = format!("Effort {disp_label}");
                seg = seg.child(
                    press_target()
                        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                        .flex_1()
                        .min_w(px(44.))
                        .min_h(px(44.))
                        .h_full()
                        .px_1()
                        .rounded(px(RADIUS))
                        .items_center()
                        .justify_center()
                        .bg(if active { SURFACE } else { CLEAR })
                        .active(|s| s.opacity(0.72).scale(0.97))
                        .accessibility_label(Some(SharedString::from(a11y)))
                        .child(
                            text(disp_label)
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if active { TEXT } else { MUTED })
                                .truncate(),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            selected_effort.set(Some(val_click.clone()));
                        }),
                );
            }

            view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .gap_1p5()
                .child(field_heading(label, use_section_header))
                .child(seg)
                .into_element()
        }))
}

pub(crate) fn model_effort_or_orchestrator_section(
    ui: Ui,
    form: MobileAcpFormSignals,
    use_section_headers: bool,
) -> View {
    let target_host = form.base.target_host;
    let selected_agent = form.base.agent;
    let selected_model = form.base.model;
    let planner_model = form.planner_model;
    let planner_effort = form.planner_effort;
    let worker_model = form.worker_model;
    let worker_effort = form.worker_effort;
    let is_orch_memo = computed(move || {
        let cur_host = target_host.get();
        let cur_agent = selected_agent.get();
        let cur_model = selected_model.get();
        let raw_rt = chat_state::acp_runtimes_for_host(ui, &cur_host);
        let rt_state = effective_acp_runtimes(&raw_rt);
        let model_opt = (!cur_model.trim().is_empty()).then_some(cur_model.trim());
        chat_state::resolve_ui_session_config_from_layers(
            canban_types::SessionConfigLayer {
                agent: Some(&cur_agent),
                model: model_opt,
                ..Default::default()
            },
            None,
            &rt_state,
        )
        .is_orchestrator
    });

    let effort_lbl = if use_section_headers {
        "EFFORT"
    } else {
        "Effort"
    };
    let planner_lbl = if use_section_headers {
        "PLANNER"
    } else {
        "Planner"
    };
    let planner_effort_lbl = if use_section_headers {
        "PLANNER EFFORT"
    } else {
        "Planner Effort"
    };
    let worker_lbl = if use_section_headers {
        "WORKER"
    } else {
        "Worker"
    };
    let worker_effort_lbl = if use_section_headers {
        "WORKER EFFORT"
    } else {
        "Worker Effort"
    };

    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .child(when(
            move || is_orch_memo.get(),
            move || {
                view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .gap_3()
                    .child(hairline_divider())
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .gap_1p5()
                            .child(field_heading(planner_lbl, use_section_headers))
                            .child(searchable_orchestrator_role_dropdown(
                                ui,
                                target_host,
                                selected_agent,
                                planner_model,
                                planner_effort,
                                true,
                            ))
                            .child(dynamic_effort_control_inner(
                                ui,
                                form.planner_selection(),
                                planner_effort_lbl,
                                use_section_headers,
                                Some(true),
                            )),
                    )
                    .child(hairline_divider())
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .gap_1p5()
                            .child(field_heading(worker_lbl, use_section_headers))
                            .child(searchable_orchestrator_role_dropdown(
                                ui,
                                target_host,
                                selected_agent,
                                worker_model,
                                worker_effort,
                                false,
                            ))
                            .child(dynamic_effort_control_inner(
                                ui,
                                form.worker_selection(),
                                worker_effort_lbl,
                                use_section_headers,
                                Some(false),
                            )),
                    )
            },
        ))
        .child(when(
            move || !is_orch_memo.get(),
            move || dynamic_effort_control(ui, form.base, effort_lbl, use_section_headers),
        ))
}

fn form_label(label_text: &'static str) -> Text {
    text(label_text)
        .text_size(px(12.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(MUTED)
}

fn engine_selector(ui: Ui, form: MobileAcpFormSignals, agent_dirty: Option<Signal<bool>>) -> View {
    let MobileAcpFormSignals {
        base:
            MobileAcpSelectionSignals {
                target_host,
                agent: selected_agent,
                model: selected_model,
                effort: selected_effort,
            },
        planner_model,
        planner_effort,
        worker_model,
        worker_effort,
    } = form;
    let engines_memo = computed(move || {
        let cur_host = target_host.get();
        let rt = chat_state::acp_runtimes_for_host(ui, &cur_host);
        let mut list: Vec<(String, String)> = rt
            .runtimes
            .iter()
            .filter(|r| r.installed)
            .map(|r| {
                let label = if r.name.trim().is_empty() {
                    r.id.clone()
                } else {
                    r.name.clone()
                };
                (r.id.clone(), label)
            })
            .collect();
        if list.is_empty() {
            list = vec![
                ("agy".to_owned(), "agy".to_owned()),
                ("codex".to_owned(), "codex".to_owned()),
                ("claude".to_owned(), "claude".to_owned()),
            ];
        }
        list
    });

    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .child(dynamic(move || {
            let engines = engines_memo.get();
            let cur_agent = selected_agent.get();

            let mut engine_chips = view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .flex_wrap()
                .gap_1p5();
            for (id, label) in engines {
                let active = id == cur_agent;
                let id_click = id.clone();
                engine_chips = engine_chips.child(
                    press_target()
                        .min_h(px(44.))
                        .min_w(px(44.))
                        .px_3()
                        .rounded(px(RADIUS))
                        .bg(if active { ACCENT_FILL } else { INSET })
                        .items_center()
                        .justify_center()
                        .active(|s| s.opacity(0.72))
                        .child(
                            text(label)
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if active { ON_ACCENT } else { TEXT }),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            if let Some(dirty) = agent_dirty {
                                dirty.set(true);
                            }
                            if selected_agent.get_untracked() != id_click {
                                let host_now = target_host.get_untracked();
                                selected_agent.set(id_click.clone());
                                selected_model.set(String::new());
                                reconcile_effort_signal_for_host(
                                    ui,
                                    &host_now,
                                    &id_click,
                                    "",
                                    selected_effort,
                                );
                                planner_model.set(String::new());
                                planner_effort.set(None);
                                worker_model.set(String::new());
                                worker_effort.set(None);
                            }
                        }),
                );
            }
            engine_chips
        }))
}

/// Split a trailing effort suffix (`-low`, `-medium`, `-high`, `-xhigh`, `-max`,
/// or `/low`..`/max`) from an ACP model ID, delegating to the unified desktop/settings helper.
pub(crate) fn split_model_effort_suffix(model_id: &str) -> Option<(&str, &'static str)> {
    chat_state::split_model_effort_suffix(model_id)
}

pub(crate) fn collapsed_models_for_agent(
    rt_state: &AcpRuntimesState,
    agent: &str,
) -> Vec<(String, String)> {
    rt_state
        .runtime(agent)
        .map(|rt| {
            chat_state::acp_model_options_for_runtime(rt)
                .into_iter()
                .map(|opt| {
                    let label = if opt.name.trim().is_empty() {
                        opt.id.clone()
                    } else {
                        opt.name
                    };
                    (opt.id, label)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Candidate models for an AGY Orchestrator role (Planner or Worker), preferred-first while
/// preserving ALL non-orchestrator discovered models (including `gemini-helium`).
pub(crate) fn orchestrator_role_models_for_agent(
    rt_state: &AcpRuntimesState,
    agent: &str,
    is_planner: bool,
) -> Vec<(String, String)> {
    rt_state
        .runtime(agent)
        .map(|rt| {
            chat_state::acp_orchestrator_role_models(rt, is_planner)
                .into_iter()
                .map(|opt| {
                    let label = if opt.name.trim().is_empty() {
                        opt.id.clone()
                    } else {
                        opt.name
                    };
                    (opt.id, label)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Normalize a legacy saved effort-suffixed model ID on display/edit:
/// matches its collapsed base family when available and extracts the effort
/// tier if `reasoning_effort` is `None`.
pub(crate) fn normalize_legacy_model_and_effort(
    raw_model: Option<&str>,
    raw_effort: Option<&str>,
    rt_state: &AcpRuntimesState,
    agent: &str,
) -> (String, Option<String>) {
    let trimmed_model = raw_model.map(str::trim).unwrap_or("");
    let existing_effort = raw_effort
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if trimmed_model.is_empty() {
        return (String::new(), existing_effort);
    }
    let collapsed = collapsed_models_for_agent(rt_state, agent);
    if collapsed
        .iter()
        .any(|(id, _)| id.eq_ignore_ascii_case(trimmed_model))
    {
        return (trimmed_model.to_owned(), existing_effort);
    }
    if let Some((base, suffix_effort)) = split_model_effort_suffix(trimmed_model) {
        if let Some((canonical_base, _)) = collapsed
            .iter()
            .find(|(id, _)| id.eq_ignore_ascii_case(base))
        {
            return (
                canonical_base.clone(),
                existing_effort.or_else(|| Some(suffix_effort.to_owned())),
            );
        }
        if collapsed.is_empty() {
            return (
                base.to_owned(),
                existing_effort.or_else(|| Some(suffix_effort.to_owned())),
            );
        }
    }
    (trimmed_model.to_owned(), existing_effort)
}

pub(crate) fn matches_collapsed_model(
    cur: &str,
    candidate_id: &str,
    models: &[(String, String)],
) -> bool {
    let cur = cur.trim();
    if cur.is_empty() {
        return false;
    }
    if cur.eq_ignore_ascii_case(candidate_id) {
        return true;
    }
    if models.iter().any(|(id, _)| id.eq_ignore_ascii_case(cur)) {
        return false;
    }
    split_model_effort_suffix(cur).is_some_and(|(base, _)| base.eq_ignore_ascii_case(candidate_id))
}

/// Inline searchable model dropdown (`>= 44px` trigger + filter input + scrollable filtered list).
pub(crate) fn searchable_model_dropdown(
    ui: Ui,
    target_host: Signal<String>,
    selected_agent: Signal<String>,
    selected_model: Signal<String>,
    selected_effort: Signal<Option<String>>,
    exclude_orchestrator: bool,
) -> View {
    searchable_model_dropdown_inner(
        ui,
        target_host,
        selected_agent,
        selected_model,
        selected_effort,
        exclude_orchestrator,
        None,
    )
}

fn searchable_orchestrator_role_dropdown(
    ui: Ui,
    target_host: Signal<String>,
    selected_agent: Signal<String>,
    selected_model: Signal<String>,
    selected_effort: Signal<Option<String>>,
    is_planner: bool,
) -> View {
    searchable_model_dropdown_inner(
        ui,
        target_host,
        selected_agent,
        selected_model,
        selected_effort,
        true,
        Some(is_planner),
    )
}

fn searchable_model_dropdown_inner(
    ui: Ui,
    target_host: Signal<String>,
    selected_agent: Signal<String>,
    selected_model: Signal<String>,
    selected_effort: Signal<Option<String>>,
    exclude_orchestrator: bool,
    orch_role: Option<bool>,
) -> View {
    let dropdown_open = signal(false);
    let filter_query = signal(String::new());

    let models_memo = computed(move || {
        let cur_host = target_host.get();
        let cur_agent = selected_agent.get();
        let raw_rt = chat_state::acp_runtimes_for_host(ui, &cur_host);
        let rt_state = effective_acp_runtimes(&raw_rt);
        if let Some(is_planner) = orch_role {
            orchestrator_role_models_for_agent(&rt_state, &cur_agent, is_planner)
        } else {
            let mut models = collapsed_models_for_agent(&rt_state, &cur_agent);
            if exclude_orchestrator {
                models.retain(|(id, _)| !chat_state::is_any_orchestrator_model_id(id));
            }
            models
        }
    });

    let default_label_memo = computed(move || {
        let cur_host = target_host.get();
        let cur_agent = selected_agent.get();
        let raw_rt = chat_state::acp_runtimes_for_host(ui, &cur_host);
        let rt_state = effective_acp_runtimes(&raw_rt);
        let rt = rt_state.runtime(&cur_agent);
        let Some(is_planner) = orch_role else {
            return rt
                .and_then(|r| r.effective_default_model())
                .map(|dm| chat_state::acp_model_display_name(rt, dm))
                .filter(|s| !s.is_empty())
                .map(|disp| format!("Default ({disp})"))
                .unwrap_or_else(|| "Default".to_owned());
        };
        let rt_orch = rt.and_then(|r| r.effective_default_orchestrator());
        let def_id = rt_orch
            .as_ref()
            .and_then(|o| {
                if is_planner {
                    o.planner_model.as_deref()
                } else {
                    o.worker_model.as_deref()
                }
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| chat_state::default_orchestrator_role_model(is_planner));
        let disp = chat_state::acp_model_display_name(rt, def_id);
        format!("Default ({disp})")
    });

    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .gap_1p5()
        .child(
            press_target()
                .w_full()
                .min_w(px(0.))
                .min_h(px(44.))
                .px_3p5()
                .py_2()
                .rounded(px(RADIUS))
                .bg(INSET)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .active(|s| s.opacity(0.72))
                .accessibility_label(Some(SharedString::from("Select model")))
                .child(dynamic(move || {
                    let cur = selected_model.get();
                    let cur_trimmed = cur.trim();
                    if cur_trimmed.is_empty() {
                        text(default_label_memo.get())
                            .text_size(px(MOBILE_BODY))
                            .text_color(MUTED)
                            .truncate()
                            .flex_1()
                            .min_w(px(0.))
                            .into_element()
                    } else {
                        let models = models_memo.get();
                        let display = models
                            .iter()
                            .find(|(id, _)| matches_collapsed_model(cur_trimmed, id, &models))
                            .map(|(_, lbl)| lbl.clone())
                            .unwrap_or_else(|| cur_trimmed.to_owned());
                        text(display)
                            .text_size(px(MOBILE_BODY))
                            .font_family(MONO_FONT)
                            .text_color(TEXT)
                            .truncate()
                            .flex_1()
                            .min_w(px(0.))
                            .into_element()
                    }
                }))
                .child(
                    icon_tinted(Icon::ChevronsUpDown, MUTED)
                        .w(px(16.))
                        .h(px(16.))
                        .flex_shrink_0(),
                )
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    let next = !dropdown_open.get_untracked();
                    dropdown_open.set(next);
                    if !next {
                        filter_query.set(String::new());
                    }
                }),
        )
        .child(when(
            move || dropdown_open.get(),
            move || {
                view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .rounded(px(RADIUS))
                    .bg(INSET)
                    .px_2()
                    .pb_2()
                    .gap_1p5()
                    .child(
                        nsh_base::input()
                            .value(move || filter_query.get())
                            .on_change(move |v: &str| filter_query.set(v.to_owned()))
                            .placeholder("Filter models…")
                            .w_full()
                            .min_w(px(0.))
                            .min_h(px(44.))
                            .px_2p5()
                            .py_0()
                            .bg(CLEAR)
                            .border_b_1()
                            .border_color(BORDER)
                            .text_size(px(MOBILE_BODY))
                            .text_color(TEXT)
                            .focus(|s| s.border_color(ACCENT)),
                    )
                    .child(
                        scroll()
                            .w_full()
                            .min_w(px(0.))
                            .max_h(px(220.))
                            .child(dynamic(move || {
                                let models = models_memo.get();
                                let cur = selected_model.get();
                                let q_raw = filter_query.get();
                                let q_trimmed = q_raw.trim();
                                let q_lower = q_trimmed.to_ascii_lowercase();

                                let def_label = default_label_memo.get();
                                let show_default = q_lower.is_empty()
                                    || "default".contains(&q_lower)
                                    || def_label.to_ascii_lowercase().contains(&q_lower);
                                let filtered: Vec<(String, String)> = models
                                    .iter()
                                    .filter(|(id, label)| {
                                        q_lower.is_empty()
                                            || id.to_ascii_lowercase().contains(&q_lower)
                                            || label.to_ascii_lowercase().contains(&q_lower)
                                    })
                                    .cloned()
                                    .collect();
                                let exact_match = !q_trimmed.is_empty()
                                    && filtered
                                        .iter()
                                        .any(|(id, _)| id.eq_ignore_ascii_case(q_trimmed));

                                let mut rows: Vec<AnyElement> = Vec::new();
                                if show_default {
                                    let active = cur.trim().is_empty();
                                    rows.push(
                                        press_target()
                                            .w_full()
                                            .min_w(px(0.))
                                            .min_h(px(44.))
                                            .px_2p5()
                                            .py_1p5()
                                            .rounded(px(RADIUS))
                                            .bg(if active { SURFACE } else { CLEAR })
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .active(|s| s.opacity(0.72))
                                            .child(
                                                text(def_label)
                                                    .text_size(px(MOBILE_SUBHEAD))
                                                    .font_weight(if active {
                                                        FontWeight::SEMIBOLD
                                                    } else {
                                                        FontWeight::MEDIUM
                                                    })
                                                    .text_color(TEXT)
                                                    .truncate()
                                                    .flex_1()
                                                    .min_w(px(0.)),
                                            )
                                            .children(active.then(|| {
                                                icon_tinted(Icon::Check, ACCENT)
                                                    .w(px(16.))
                                                    .h(px(16.))
                                                    .flex_shrink_0()
                                            }))
                                            .on_press(move |_: &()| {
                                                trigger_haptic(Haptic::Selection);
                                                selected_model.set(String::new());
                                                let cur_host = target_host.get_untracked();
                                                let cur_agent = selected_agent.get_untracked();
                                                reconcile_effort_signal_for_host_role(
                                                    ui,
                                                    &cur_host,
                                                    &cur_agent,
                                                    "",
                                                    selected_effort,
                                                    orch_role,
                                                );
                                                dropdown_open.set(false);
                                                filter_query.set(String::new());
                                            })
                                            .into_element(),
                                    );
                                }

                                for (id, label) in filtered {
                                    let active = matches_collapsed_model(&cur, &id, &models);
                                    let id_click = id.clone();
                                    let show_id_sub = label != id;
                                    rows.push(
                                        press_target()
                                            .w_full()
                                            .min_w(px(0.))
                                            .min_h(px(44.))
                                            .px_2p5()
                                            .py_1p5()
                                            .rounded(px(RADIUS))
                                            .bg(if active { SURFACE } else { CLEAR })
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .active(|s| s.opacity(0.72))
                                            .child(
                                                view()
                                                    .flex_1()
                                                    .min_w(px(0.))
                                                    .overflow_hidden()
                                                    .child(
                                                        text(label)
                                                            .text_size(px(MOBILE_SUBHEAD))
                                                            .font_weight(if active {
                                                                FontWeight::SEMIBOLD
                                                            } else {
                                                                FontWeight::MEDIUM
                                                            })
                                                            .font_family(MONO_FONT)
                                                            .text_color(TEXT)
                                                            .truncate()
                                                            .min_w(px(0.)),
                                                    )
                                                    .children(show_id_sub.then(|| {
                                                        mobile_footnote(id)
                                                            .font_family(MONO_FONT)
                                                            .truncate()
                                                            .min_w(px(0.))
                                                    })),
                                            )
                                            .children(active.then(|| {
                                                icon_tinted(Icon::Check, ACCENT)
                                                    .w(px(16.))
                                                    .h(px(16.))
                                                    .flex_shrink_0()
                                            }))
                                            .on_press(move |_: &()| {
                                                trigger_haptic(Haptic::Selection);
                                                selected_model.set(id_click.clone());
                                                let cur_host = target_host.get_untracked();
                                                let cur_agent = selected_agent.get_untracked();
                                                reconcile_effort_signal_for_host_role(
                                                    ui,
                                                    &cur_host,
                                                    &cur_agent,
                                                    &id_click,
                                                    selected_effort,
                                                    orch_role,
                                                );
                                                dropdown_open.set(false);
                                                filter_query.set(String::new());
                                            })
                                            .into_element(),
                                    );
                                }

                                if !q_trimmed.is_empty()
                                    && !exact_match
                                    && !(exclude_orchestrator
                                        && chat_state::is_any_orchestrator_model_id(q_trimmed))
                                {
                                    let custom_id = q_trimmed.to_owned();
                                    let custom_label = format!("Use \"{custom_id}\"");
                                    rows.push(
                                        press_target()
                                            .w_full()
                                            .min_w(px(0.))
                                            .min_h(px(44.))
                                            .px_2p5()
                                            .py_1p5()
                                            .rounded(px(RADIUS))
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .active(|s| s.opacity(0.72))
                                            .child(
                                                text(custom_label)
                                                    .text_size(px(MOBILE_SUBHEAD))
                                                    .font_family(MONO_FONT)
                                                    .text_color(ACCENT)
                                                    .truncate()
                                                    .flex_1()
                                                    .min_w(px(0.)),
                                            )
                                            .on_press(move |_: &()| {
                                                trigger_haptic(Haptic::Selection);
                                                selected_model.set(custom_id.clone());
                                                let cur_host = target_host.get_untracked();
                                                let cur_agent = selected_agent.get_untracked();
                                                reconcile_effort_signal_for_host_role(
                                                    ui,
                                                    &cur_host,
                                                    &cur_agent,
                                                    &custom_id,
                                                    selected_effort,
                                                    orch_role,
                                                );
                                                dropdown_open.set(false);
                                                filter_query.set(String::new());
                                            })
                                            .into_element(),
                                    );
                                }

                                if rows.is_empty() {
                                    return view()
                                        .w_full()
                                        .px_2p5()
                                        .py_2()
                                        .child(mobile_footnote("No matching models"))
                                        .into_element();
                                }

                                let total = rows.len();
                                let mut list = view().w_full().min_w(px(0.));
                                for (idx, row) in rows.into_iter().enumerate() {
                                    list = list.child(row);
                                    if idx + 1 < total {
                                        list = list.child(hairline_divider());
                                    }
                                }
                                list.into_element()
                            })),
                    )
            },
        ))
}

fn format_policy_summary(policy: &ChannelPolicyConfig) -> String {
    let scope = match policy.dm_scope {
        DmScope::UnifiedMain => "Unified",
        DmScope::PerPeer => "Isolated",
    };
    let dm = match policy.dm_policy {
        DmPolicy::Pairing => "Pairing",
        DmPolicy::Allowlist => "Allowlist",
        DmPolicy::Open => "Open",
        DmPolicy::Disabled => "Owner",
    };
    let group = match policy.group_policy {
        GroupPolicy::Allowlist => "Allowlist",
        GroupPolicy::Open => "Open",
    };
    let trigger = match policy.group_trigger {
        GroupTrigger::MentionOnly => "Mention only",
        GroupTrigger::Always => "Always",
    };
    let sender = match policy.group_sender_policy {
        GroupSenderPolicy::OwnerOnly => "Owner",
        GroupSenderPolicy::Allowlist => "Allowlist",
        GroupSenderPolicy::EveryoneUntrusted => "Approval",
    };
    format!("{scope} · {dm} · {group} · {trigger} · {sender}")
}

// ---------------------------------------------------------------------------
// Sheet 1: Create Bot (`MobileSheet::CreateBot`)
// ---------------------------------------------------------------------------

fn default_mobile_create_bot_host(ui: Ui) -> String {
    let hosts = ui.hosts.get_untracked();
    let preferred = ui.chats.bot_editor.last_created_host.get_untracked();
    ui.snapshot.with_untracked(|s| {
        let ordered = chat_state::ordered_target_hosts(s, &hosts);
        if let Some(ref pref) = preferred
            && !pref.trim().is_empty()
            && ordered
                .iter()
                .any(|h| h.id == *pref && !chat_state::is_host_offline(s, &hosts, &h.id))
        {
            return pref.clone();
        }
        let op = chat_state::operating_host_id(&hosts, s);
        if !op.is_empty()
            && ordered
                .iter()
                .any(|h| h.id == op && !chat_state::is_host_offline(s, &hosts, &h.id))
        {
            return op;
        }
        if let Some(online) = ordered
            .iter()
            .find(|h| !chat_state::is_host_offline(s, &hosts, &h.id))
        {
            return online.id.clone();
        }
        if !op.is_empty() {
            op
        } else {
            "local".to_owned()
        }
    })
}

fn default_agent_for_runtimes(rt: &AcpRuntimesState) -> String {
    let def = rt.default_acp_agent.trim();
    if !def.is_empty() && rt.runtime(def).is_none_or(|r| r.installed) {
        return def.to_owned();
    }
    if let Some(r) = rt.runtimes.iter().find(|r| r.installed) {
        return r.id.clone();
    }
    if !def.is_empty() {
        def.to_owned()
    } else {
        "agy".to_owned()
    }
}

pub(crate) fn create_bot_sheet_body(ui: Ui, state: MobileState) -> impl IntoElement {
    let initial_host = default_mobile_create_bot_host(ui);
    chat_state::ensure_acp_runtimes_for_host(ui, &initial_host);
    let initial_rt = chat_state::acp_runtimes_for_host_untracked(ui, &initial_host);
    let default_agent = default_agent_for_runtimes(&initial_rt);

    let target_host = signal(initial_host);
    let name = signal(String::new());
    let acp_agent = signal(default_agent);
    let agent_dirty = signal(false);
    let model = signal(String::new());
    let effort: Signal<Option<String>> = signal(None);
    let planner_model = signal(String::new());
    let planner_effort: Signal<Option<String>> = signal(None);
    let worker_model = signal(String::new());
    let worker_effort: Signal<Option<String>> = signal(None);
    let acp_form = MobileAcpFormSignals {
        base: MobileAcpSelectionSignals {
            target_host,
            agent: acp_agent,
            model,
            effort,
        },
        planner_model,
        planner_effort,
        worker_model,
        worker_effort,
    };
    let instruction = signal(String::new());
    let perm_tier = signal(2usize);
    let saving = signal(false);
    let error = signal(String::new());

    // Retry loading ACP runtimes when target host changes or reconnects, and auto-reconcile form.
    effect(move || {
        let host_id = target_host.get();
        let hosts = ui.hosts.get();
        let offline = ui
            .snapshot
            .with(|s| chat_state::is_host_offline(s, &hosts, &host_id));
        if !offline {
            chat_state::ensure_acp_runtimes_for_host(ui, &host_id);
        }
        let rt = chat_state::acp_runtimes_for_host(ui, &host_id);
        acp_form.reconcile_for_runtimes(&rt, agent_dirty.get_untracked());
    });

    let target_hosts_memo = computed(move || {
        let hosts = ui.hosts.get();
        ui.snapshot.with(|s| {
            let is_multi = chat_state::is_multi_host_workspace(s, &hosts);
            let ordered = if is_multi {
                chat_state::ordered_target_hosts(s, &hosts)
                    .into_iter()
                    .map(|h| {
                        let offline = chat_state::is_host_offline(s, &hosts, &h.id);
                        let label = chat_state::resolve_host_display_name(s, &hosts, &h.id);
                        (h.id, label, offline)
                    })
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            (is_multi, ordered)
        })
    });

    let submit = move |_: &()| {
        if saving.get_untracked() {
            return;
        }
        let trimmed_name = name.get_untracked().trim().to_owned();
        if trimmed_name.is_empty() {
            error.set("Bot name is required".to_owned());
            return;
        }
        let target_host_id = target_host.get_untracked().trim().to_owned();
        saving.set(true);
        error.set(String::new());

        let policy = permission_policy_for_tier(perm_tier.get_untracked());
        let mut params = json!({
            "name": trimmed_name,
            "scope": "specialist",
            "role_instruction": instruction.get_untracked(),
            "permission_policy": serde_json::to_value(&policy).unwrap_or_default(),
        });
        if !target_host_id.is_empty() {
            params["host_id"] = json!(&target_host_id);
        }
        let agent = acp_agent.get_untracked().trim().to_owned();
        if !agent.is_empty() {
            params["acp_agent"] = json!(agent);
        }
        let mdl = model.get_untracked().trim().to_owned();
        if !mdl.is_empty() {
            params["model"] = json!(mdl);
        }
        let raw_rt = chat_state::acp_runtimes_for_host_untracked(ui, &target_host_id);
        let rt_state = effective_acp_runtimes(&raw_rt);
        let mdl_opt = (!mdl.is_empty()).then_some(mdl.as_str());
        if chat_state::resolve_ui_session_config_from_layers(
            canban_types::SessionConfigLayer {
                agent: Some(&agent),
                model: mdl_opt,
                ..Default::default()
            },
            None,
            &rt_state,
        )
        .is_orchestrator
        {
            if let Some(cfg) = build_orchestrator_config(
                &rt_state,
                &agent,
                &planner_model.get_untracked(),
                planner_effort.get_untracked().as_deref(),
                &worker_model.get_untracked(),
                worker_effort.get_untracked().as_deref(),
            ) {
                params["orchestrator"] =
                    serde_json::to_value(&cfg).unwrap_or(serde_json::Value::Null);
            }
        } else if let Some(eff) = validated_effort_for_model(
            &rt_state,
            &agent,
            mdl_opt,
            effort.get_untracked().as_deref(),
        ) {
            params["reasoning_effort"] = json!(eff);
        }

        ui.spawn(async move {
            let route_host = (!target_host_id.is_empty()).then_some(target_host_id.as_str());
            let res = ui.call_routed_async("bot.create", params, route_host).await;
            let _ = saving.try_set(false);
            match res {
                Ok(val) => {
                    if !target_host_id.is_empty() {
                        let _ = ui
                            .chats
                            .bot_editor
                            .last_created_host
                            .try_set(Some(target_host_id.clone()));
                    }
                    let (new_bid, new_tid) =
                        chat_state::hydrate_and_record_created_bot(ui, &val, &target_host_id);
                    if !new_tid.is_empty() {
                        ui.chats.threads.update(|map| {
                            map.entry(new_tid.clone())
                                .or_insert_with(|| ThreadMessagesState {
                                    initialized: true,
                                    ..Default::default()
                                });
                        });
                    }
                    crate::presenter::refresh(ui);
                    if !new_tid.is_empty() {
                        state.push_chat(new_tid);
                    }
                    if !new_bid.is_empty() {
                        state.open_sheet(MobileSheet::BotSettings(new_bid));
                    } else {
                        state.close_sheet();
                    }
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    let _ = error.try_set(msg.clone());
                    ui.notify_error(format!("Failed to create Bot: {msg}"));
                }
            }
        });
    };

    view()
        .w_full()
        .min_w(px(0.))
        .gap_3p5()
        .child(dynamic(move || {
            let (is_multi, hosts) = target_hosts_memo.get();
            if !is_multi || hosts.is_empty() {
                return view().into_element();
            }
            let cur_host = target_host.get();
            let cur_offline = hosts
                .iter()
                .any(|(hid, _, offline)| hid == &cur_host && *offline);
            let mut chips = view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .flex_wrap()
                .gap_1p5();
            for (hid, label, offline) in hosts {
                let active = hid == cur_host;
                let hid_click = hid.clone();
                let mut chip = press_target()
                    .min_h(px(44.))
                    .min_w(px(44.))
                    .px_3()
                    .rounded(px(RADIUS))
                    .bg(if active { ACCENT_FILL } else { INSET })
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .active(|s| s.opacity(0.72))
                    .child(
                        view()
                            .w(px(6.))
                            .h(px(6.))
                            .rounded_full()
                            .bg(if offline {
                                MUTED
                            } else if active {
                                ON_ACCENT
                            } else {
                                SUCCESS
                            })
                            .flex_shrink_0(),
                    )
                    .child(
                        text(label)
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if active {
                                ON_ACCENT
                            } else if offline {
                                MUTED
                            } else {
                                TEXT
                            }),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        if target_host.get_untracked() != hid_click {
                            agent_dirty.set(false);
                            target_host.set(hid_click.clone());
                            error.set(String::new());
                            chat_state::ensure_acp_runtimes_for_host(ui, &hid_click);
                            let next_rt =
                                chat_state::acp_runtimes_for_host_untracked(ui, &hid_click);
                            acp_form.reconcile_for_runtimes(&next_rt, false);
                        }
                    });
                if offline {
                    chip = chip.opacity(0.72);
                }
                chips = chips.child(chip);
            }
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(
                    view()
                        .w_full()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(form_label("Machine"))
                        .children(cur_offline.then(|| status("Offline", Tone::Attention))),
                )
                .child(chips)
                .into_element()
        }))
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(form_label("Name"))
                .child(mobile_field(name, "Ops Bot").w_full().min_w(px(0.))),
        )
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(form_label("Engine"))
                .child(engine_selector(ui, acp_form, Some(agent_dirty))),
        )
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(form_label("Model"))
                .child(searchable_model_dropdown(
                    ui,
                    target_host,
                    acp_agent,
                    model,
                    effort,
                    false,
                )),
        )
        .child(model_effort_or_orchestrator_section(ui, acp_form, false))
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(form_label("Instruction"))
                .child(
                    nsh_base::input()
                        .value(move || instruction.get())
                        .on_change(move |v: &str| instruction.set(v.to_owned()))
                        .multiline(true)
                        .placeholder("Role instructions…")
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(84.))
                        .px_3p5()
                        .py_2p5()
                        .rounded(px(RADIUS))
                        .bg(INSET)
                        .border_1()
                        .border_color(BORDER)
                        .text_size(px(MOBILE_BODY))
                        .text_color(TEXT)
                        .focus(|s| s.border_color(ACCENT)),
                ),
        )
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(form_label("Mode"))
                .child(mobile_segmented_control(
                    &["Strict", "Balanced", "Auto"],
                    move || perm_tier.get(),
                    move |idx| perm_tier.set(idx),
                )),
        )
        .child(when(
            move || !error.with(|e| e.is_empty()),
            move || {
                text(move || error.get())
                    .text_size(px(13.))
                    .text_color(DANGER)
            },
        ))
        .child(
            mobile_button(
                move || {
                    if saving.get() {
                        "Creating…"
                    } else {
                        "Create Bot"
                    }
                },
                Variant::Primary,
                submit,
            )
            .min_h(px(44.))
            .disabled(move || saving.get()),
        )
}

// ---------------------------------------------------------------------------
// Sheet 2: Bot Settings (`MobileSheet::BotSettings(bot_id)`)
// ---------------------------------------------------------------------------

fn resolve_entity_host(ui: Ui, entity_id: Option<&str>) -> String {
    let hosts = ui.hosts.get_untracked();
    ui.snapshot.with_untracked(|s| {
        if let Some(eid) = entity_id
            && !eid.trim().is_empty()
        {
            if let Some(direct) = s.client.resolve_host(eid) {
                return direct.to_owned();
            }
            if let Some((host, _)) = canban_types::split_qualified_host_id(eid)
                && !host.is_empty()
            {
                return host.to_owned();
            }
        }
        let op = chat_state::operating_host_id(&hosts, s);
        if op.is_empty() {
            "local".to_owned()
        } else {
            op
        }
    })
}

#[derive(Clone, PartialEq)]
struct BotSettingsLiveModel {
    is_builtin: bool,
    is_multi_host: bool,
    host_name: String,
    host_offline: bool,
    bindings: Vec<(ChannelBinding, Option<ChannelAccountSummary>)>,
    pending_pairings: Vec<(PairingRequest, Option<String>)>,
}

pub(crate) fn bot_settings_sheet_body(
    ui: Ui,
    state: MobileState,
    bot_id: String,
) -> impl IntoElement {
    let initial_bot = ui.snapshot.with_untracked(|s| {
        s.bots
            .iter()
            .find(|b| b.id == bot_id)
            .or_else(|| s.bots.iter().find(|b| bot_matches_id(&b.id, &bot_id)))
            .cloned()
    });
    let resolved_bot_id = initial_bot
        .as_ref()
        .map(|b| b.id.clone())
        .unwrap_or_else(|| bot_id.clone());
    let bot_host = resolve_entity_host(ui, Some(&resolved_bot_id));
    chat_state::ensure_acp_runtimes_for_host(ui, &bot_host);
    let target_host = signal(bot_host.clone());

    let initial_rt = chat_state::acp_runtimes_for_host_untracked(ui, &bot_host);
    let default_agent = default_agent_for_runtimes(&initial_rt);
    let initial_agent_empty = initial_bot
        .as_ref()
        .is_none_or(|b| b.acp_agent.trim().is_empty());

    let initial_agent = initial_bot
        .as_ref()
        .map(|b| b.acp_agent.clone())
        .filter(|a| !a.trim().is_empty())
        .unwrap_or(default_agent);
    let (
        initial_model,
        initial_effort,
        init_planner_model,
        init_planner_effort,
        init_worker_model,
        init_worker_effort,
    ) = {
        let rt_state = effective_acp_runtimes(&initial_rt);
        let (norm_model, norm_effort) = normalize_legacy_model_and_effort(
            initial_bot.as_ref().and_then(|b| b.model.as_deref()),
            initial_bot
                .as_ref()
                .and_then(|b| b.reasoning_effort.as_deref()),
            &rt_state,
            &initial_agent,
        );
        let valid_effort = validated_effort_for_model(
            &rt_state,
            &initial_agent,
            (!norm_model.is_empty()).then_some(norm_model.as_str()),
            norm_effort.as_deref(),
        );
        let initial_orch = initial_bot
            .as_ref()
            .and_then(|b| b.orchestrator.clone())
            .or_else(|| {
                initial_bot
                    .as_ref()
                    .and_then(|b| b.model.as_deref())
                    .and_then(legacy_agy_orchestrator_preset)
            });
        let (pm, pe_raw) = normalize_legacy_model_and_effort(
            initial_orch
                .as_ref()
                .and_then(|o| o.planner_model.as_deref()),
            initial_orch
                .as_ref()
                .and_then(|o| o.planner_effort.as_deref()),
            &rt_state,
            &initial_agent,
        );
        let pe = validated_effort_for_model(
            &rt_state,
            &initial_agent,
            (!pm.is_empty()).then_some(pm.as_str()),
            pe_raw.as_deref(),
        );
        let (wm, we_raw) = normalize_legacy_model_and_effort(
            initial_orch
                .as_ref()
                .and_then(|o| o.worker_model.as_deref()),
            initial_orch
                .as_ref()
                .and_then(|o| o.worker_effort.as_deref()),
            &rt_state,
            &initial_agent,
        );
        let we = validated_effort_for_model(
            &rt_state,
            &initial_agent,
            (!wm.is_empty()).then_some(wm.as_str()),
            we_raw.as_deref(),
        );
        (norm_model, valid_effort, pm, pe, wm, we)
    };

    let name = signal(
        initial_bot
            .as_ref()
            .map(|b| format_bot_display_name(&b.name, b.builtin || is_main_bot(b)))
            .unwrap_or_else(|| "Bot".to_owned()),
    );
    let acp_agent = signal(initial_agent);
    let agent_dirty = signal(false);
    let model = signal(initial_model);
    let effort: Signal<Option<String>> = signal(initial_effort);
    let planner_model = signal(init_planner_model);
    let planner_effort: Signal<Option<String>> = signal(init_planner_effort);
    let worker_model = signal(init_worker_model);
    let worker_effort: Signal<Option<String>> = signal(init_worker_effort);
    let instruction = signal(
        initial_bot
            .as_ref()
            .map(|b| b.role_instruction.clone())
            .unwrap_or_default(),
    );
    let perm_tier = signal(
        initial_bot
            .as_ref()
            .map(|b| permission_tier_from_policy(&b.permission_policy))
            .unwrap_or(2),
    );
    let deleting = signal(false);
    let error = signal(String::new());

    // Retry loading ACP runtimes when the owning host reconnects, and reconcile inherited
    // default engine once runtimes arrive if the user has not explicitly picked an engine.
    let bot_host_eff = bot_host.clone();
    effect(move || {
        let hosts = ui.hosts.get();
        let offline = ui
            .snapshot
            .with(|s| chat_state::is_host_offline(s, &hosts, &bot_host_eff));
        if !offline {
            chat_state::ensure_acp_runtimes_for_host(ui, &bot_host_eff);
        }
        let rt = chat_state::acp_runtimes_for_host(ui, &bot_host_eff);
        if rt.loaded && initial_agent_empty && !agent_dirty.get_untracked() {
            let next_default = default_agent_for_runtimes(&rt);
            if acp_agent.get_untracked() != next_default {
                acp_agent.set(next_default);
            }
        }
    });

    let bot_id_memo = resolved_bot_id.clone();
    let bot_host_memo = bot_host.clone();
    let live_model = computed(move || {
        let hosts = ui.hosts.get();
        ui.snapshot.with(|s| {
            let bare_bot_id = strip_host_prefix(&bot_id_memo);
            let bot = s.bots.iter().find(|b| b.id == bot_id_memo).or_else(|| {
                s.bots.iter().find(|b| {
                    s.host_of(&b.id) == bot_host_memo && strip_host_prefix(&b.id) == bare_bot_id
                })
            });
            let is_builtin = bot.is_none_or(|b| b.builtin || is_main_bot(b));
            let is_multi_host = chat_state::is_multi_host_workspace(s, &hosts);
            let host_name = chat_state::resolve_host_display_name(s, &hosts, &bot_host_memo);
            let host_offline = chat_state::is_host_offline(s, &hosts, &bot_host_memo);

            let host_accounts =
                crate::chats::channel_state::channel_accounts_for_host(s, &bot_host_memo);
            let host_bindings = crate::chats::channel_state::channel_bindings_for_bot(
                s,
                &bot_host_memo,
                &bot_id_memo,
            );
            let mut bindings = Vec::new();
            let mut linked_account_ids = BTreeSet::new();

            for b in host_bindings {
                let acc = host_accounts
                    .iter()
                    .find(|a| {
                        a.id == b.account_id
                            || strip_host_prefix(&a.id) == strip_host_prefix(&b.account_id)
                    })
                    .cloned();
                linked_account_ids.insert(b.account_id.clone());
                if let Some(ref a) = acc {
                    linked_account_ids.insert(a.id.clone());
                }
                bindings.push((b, acc));
            }
            for acc in &host_accounts {
                if chat_state::channel_account_matches_bot(s, acc, &bot_host_memo, bare_bot_id) {
                    linked_account_ids.insert(acc.id.clone());
                }
            }

            let pending_pairings = crate::chats::channel_state::channel_pairings_for_host(
                s,
                &bot_host_memo,
                Some(&linked_account_ids),
            )
            .into_iter()
            .filter(|p| p.status == PairingStatus::Pending)
            .map(|p| {
                let handle = host_accounts
                    .iter()
                    .find(|a| {
                        a.id == p.account_id
                            || strip_host_prefix(&a.id) == strip_host_prefix(&p.account_id)
                    })
                    .and_then(|a| a.bot_username.clone());
                (p, handle)
            })
            .collect();

            BotSettingsLiveModel {
                is_builtin,
                is_multi_host,
                host_name,
                host_offline,
                bindings,
                pending_pairings,
            }
        })
    });

    let bid_save = resolved_bot_id.clone();
    let bot_host_save = bot_host.clone();
    let on_save = move |_: &()| {
        let trimmed_name = name.get_untracked().trim().to_owned();
        if trimmed_name.is_empty() {
            error.set("Bot name is required".to_owned());
            return;
        }
        error.set(String::new());
        let policy = permission_policy_for_tier(perm_tier.get_untracked());
        let agent = acp_agent.get_untracked().trim().to_owned();
        let mdl = model.get_untracked().trim().to_owned();
        let raw_rt = chat_state::acp_runtimes_for_host_untracked(ui, &bot_host_save);
        let rt_state = effective_acp_runtimes(&raw_rt);
        let mdl_opt = (!mdl.is_empty()).then_some(mdl.as_str());
        let is_orch = chat_state::resolve_ui_session_config_from_layers(
            canban_types::SessionConfigLayer {
                agent: Some(&agent),
                model: mdl_opt,
                ..Default::default()
            },
            None,
            &rt_state,
        )
        .is_orchestrator;
        let effort_val = if is_orch {
            None
        } else {
            validated_effort_for_model(
                &rt_state,
                &agent,
                mdl_opt,
                effort.get_untracked().as_deref(),
            )
        };
        let orch_val = if is_orch {
            build_orchestrator_config(
                &rt_state,
                &agent,
                &planner_model.get_untracked(),
                planner_effort.get_untracked().as_deref(),
                &worker_model.get_untracked(),
                worker_effort.get_untracked().as_deref(),
            )
        } else {
            None
        };
        let role_instruction = instruction.get_untracked();
        let send_agent = !initial_agent_empty || agent_dirty.get_untracked();
        let target_host = bot_host_save.clone();
        let mut params = json!({
            "bot_id": bid_save,
            "name": trimmed_name,
            "model": if mdl.is_empty() { serde_json::Value::Null } else { json!(mdl) },
            "reasoning_effort": match effort_val {
                Some(ref v) => json!(v),
                None => serde_json::Value::Null,
            },
            "orchestrator": match orch_val {
                Some(ref cfg) => serde_json::to_value(cfg).unwrap_or(serde_json::Value::Null),
                None => serde_json::Value::Null,
            },
            "role_instruction": role_instruction,
            "permission_policy": serde_json::to_value(&policy).unwrap_or_default(),
        });
        if send_agent {
            params["acp_agent"] = json!(&agent);
        }
        if !target_host.is_empty() {
            params["host_id"] = json!(&target_host);
        }
        let op_id = ui.begin_in_flight(
            bid_save.clone(),
            InFlightMutationKind::BotSettingsUpdate {
                name: trimmed_name,
                role_instruction,
                acp_agent: send_agent.then_some(agent),
                model: Some((!mdl.is_empty()).then_some(mdl)),
                reasoning_effort: Some(effort_val),
                orchestrator: Some(orch_val),
            },
        );
        state.close_sheet();
        ui.spawn(async move {
            let route_host = (!target_host.is_empty()).then_some(target_host.as_str());
            let res = ui.call_routed_async("bot.update", params, route_host).await;
            match res {
                Ok(val) => {
                    ui.record_committed_write("bot.update", &val, &target_host);
                    ui.finish_in_flight(op_id, true, None);
                    crate::presenter::refresh(ui);
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    ui.finish_in_flight(op_id, false, Some(format!("Failed to update Bot: {msg}")));
                }
            }
        });
    };

    let bid_del = resolved_bot_id.clone();
    let bot_host_del = bot_host.clone();
    let on_delete = move |_: &()| {
        if deleting.get_untracked() {
            return;
        }
        let target_id = bid_del.clone();
        let target_host = bot_host_del.clone();
        let display = name.get_untracked();
        confirm_destructive(
            ui,
            format!("Delete {display}"),
            "This removes the bot and its bindings.",
            "Delete",
            move || {
                if ui.is_entity_pending_untracked(&target_id) {
                    return;
                }
                deleting.set(true);
                error.set(String::new());
                let op_id = ui.begin_in_flight(target_id.clone(), InFlightMutationKind::BotDelete);
                state.close_sheet();
                state.pop();
                let target_host = target_host.clone();
                let mut params = json!({ "bot_id": target_id });
                if !target_host.is_empty() {
                    params["host_id"] = json!(&target_host);
                }
                ui.spawn(async move {
                    let route_host = (!target_host.is_empty()).then_some(target_host.as_str());
                    let res = ui.call_routed_async("bot.delete", params, route_host).await;
                    let _ = deleting.try_set(false);
                    match res {
                        Ok(val) => {
                            ui.record_committed_write("bot.delete", &val, &target_host);
                            ui.finish_in_flight(op_id, true, None);
                            crate::presenter::refresh(ui);
                            ui.notify("Bot deleted");
                        }
                        Err(err) => {
                            let msg = format!("{err:#}");
                            let _ = error.try_set(msg.clone());
                            ui.finish_in_flight(
                                op_id,
                                false,
                                Some(format!("Failed to delete Bot: {msg}")),
                            );
                        }
                    }
                });
            },
        );
    };

    let bid_bind = resolved_bot_id.clone();
    let bind_btn = mobile_inline_button("+ Bind", Variant::Quiet, move |_| {
        state.open_sheet(MobileSheet::BindChannel(bid_bind.clone()));
    })
    .min_h(px(44.))
    .min_w(px(44.))
    .into_element();

    let bot_host_unbind = bot_host.clone();
    let bot_host_pair = bot_host;
    let acp_form = MobileAcpFormSignals {
        base: MobileAcpSelectionSignals {
            target_host,
            agent: acp_agent,
            model,
            effort,
        },
        planner_model,
        planner_effort,
        worker_model,
        worker_effort,
    };

    view()
        .w_full()
        .min_w(px(0.))
        .gap_3p5()
        .child(dynamic(move || {
            let live = live_model.get();
            if !live.is_multi_host {
                return view().into_element();
            }
            view()
                .w_full()
                .min_w(px(0.))
                .py_1()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(form_label("Machine"))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .min_w(px(0.))
                        .child(
                            view()
                                .w(px(6.))
                                .h(px(6.))
                                .rounded_full()
                                .bg(if live.host_offline { MUTED } else { SUCCESS })
                                .flex_shrink_0(),
                        )
                        .child(
                            text(live.host_name)
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if live.host_offline { MUTED } else { TEXT })
                                .truncate(),
                        )
                        .children(live.host_offline.then(|| mobile_footnote("Offline"))),
                )
                .into_element()
        }))
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(form_label("Name"))
                .child(mobile_field(name, "Bot name").w_full().min_w(px(0.))),
        )
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(form_label("Engine"))
                .child(engine_selector(ui, acp_form, Some(agent_dirty))),
        )
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(form_label("Model"))
                .child(searchable_model_dropdown(
                    ui,
                    target_host,
                    acp_agent,
                    model,
                    effort,
                    false,
                )),
        )
        .child(model_effort_or_orchestrator_section(ui, acp_form, false))
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(form_label("Instruction"))
                .child(
                    nsh_base::input()
                        .value(move || instruction.get())
                        .on_change(move |v: &str| instruction.set(v.to_owned()))
                        .multiline(true)
                        .placeholder("Role instructions…")
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(76.))
                        .px_3p5()
                        .py_2p5()
                        .rounded(px(RADIUS))
                        .bg(INSET)
                        .border_1()
                        .border_color(BORDER)
                        .text_size(px(MOBILE_BODY))
                        .text_color(TEXT)
                        .focus(|s| s.border_color(ACCENT)),
                ),
        )
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(form_label("Mode"))
                .child(mobile_segmented_control(
                    &["Strict", "Balanced", "Auto"],
                    move || perm_tier.get(),
                    move |idx| perm_tier.set(idx),
                )),
        )
        .child(hairline_divider())
        // CHANNEL BINDINGS
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1()
                .child(section_header("CHANNEL BINDINGS", Some(bind_btn)))
                .child(dynamic(move || {
                    let live = live_model.get();
                    if live.bindings.is_empty() {
                        return view()
                            .w_full()
                            .py_2()
                            .child(mobile_footnote("No channel bindings"))
                            .into_element();
                    }
                    let mut col = view().w_full().min_w(px(0.));
                    let total = live.bindings.len();
                    for (idx, (binding, acc_opt)) in live.bindings.into_iter().enumerate() {
                        let status = acc_opt
                            .as_ref()
                            .map(|a| a.status)
                            .unwrap_or(ChannelAccountStatus::Disconnected);
                        let platform_icon = acc_opt
                            .as_ref()
                            .map(|a| channel_platform_icon(a.platform))
                            .unwrap_or(Icon::MessageSquare);
                        let handle_label = acc_opt
                            .as_ref()
                            .and_then(|a| a.bot_username.as_deref())
                            .map(|u| format!("@{}", u.trim_start_matches('@')))
                            .or_else(|| acc_opt.as_ref().map(|a| a.name.clone()))
                            .unwrap_or_else(|| binding.account_id.clone());
                        let policy_ref = binding
                            .policy_override
                            .as_ref()
                            .or_else(|| acc_opt.as_ref().map(|a| &a.policy));
                        let policy_line = policy_ref.map(format_policy_summary);

                        let binding_id = binding.id.clone();
                        let binding_id_busy = binding.id.clone();
                        let unbind_host = bot_host_unbind.clone();
                        let row = view()
                            .w_full()
                            .min_w(px(0.))
                            .min_h(px(52.))
                            .py_2()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                view()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .gap_0p5()
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .min_w(px(0.))
                                            .child(
                                                view()
                                                    .w(px(6.))
                                                    .h(px(6.))
                                                    .rounded_full()
                                                    .bg(account_status_color(status))
                                                    .flex_shrink_0(),
                                            )
                                            .child(
                                                icon_tinted(platform_icon, TEXT)
                                                    .w(px(15.))
                                                    .h(px(15.))
                                                    .flex_shrink_0(),
                                            )
                                            .child(
                                                text(handle_label)
                                                    .text_size(px(MOBILE_SUBHEAD))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(TEXT)
                                                    .truncate()
                                                    .min_w(px(0.)),
                                            ),
                                    )
                                    .children(policy_line.map(|line| {
                                        mobile_footnote(line).truncate().min_w(px(0.))
                                    })),
                            )
                            .child(
                                mobile_inline_button("Unbind", Variant::Danger, move |_| {
                                    let bid = binding_id.clone();
                                    if ui.is_entity_pending_untracked(&bid) {
                                        return;
                                    }
                                    let op_id = ui.begin_in_flight(
                                        bid.clone(),
                                        InFlightMutationKind::ChannelBindingDelete,
                                    );
                                    let target_host = if unbind_host.is_empty() {
                                        resolve_entity_host(ui, Some(&bid))
                                    } else {
                                        unbind_host.clone()
                                    };
                                    let mut params = json!({ "binding_id": bid });
                                    if !target_host.is_empty() {
                                        params["host_id"] = json!(&target_host);
                                    }
                                    ui.spawn(async move {
                                        let route_host = (!target_host.is_empty())
                                            .then_some(target_host.as_str());
                                        let res = ui
                                            .call_routed_async(
                                                "channel.binding.delete",
                                                params,
                                                route_host,
                                            )
                                            .await;
                                        match res {
                                            Ok(val) => {
                                                ui.record_committed_write(
                                                    "channel.binding.delete",
                                                    &val,
                                                    &target_host,
                                                );
                                                ui.finish_in_flight(op_id, true, None);
                                                crate::presenter::refresh(ui);
                                            }
                                            Err(err) => {
                                                let msg = format!("{err:#}");
                                                let _ = error.try_set(msg.clone());
                                                ui.finish_in_flight(
                                                    op_id,
                                                    false,
                                                    Some(format!(
                                                        "Failed to unbind channel: {msg}"
                                                    )),
                                                );
                                            }
                                        }
                                    });
                                })
                                .min_h(px(44.))
                                .min_w(px(44.))
                                .flex_shrink_0()
                                .disabled(move || ui.is_entity_pending(&binding_id_busy)),
                            );
                        col = col.child(row);
                        if idx + 1 < total {
                            col = col.child(hairline_divider());
                        }
                    }
                    col.into_element()
                })),
        )
        // PENDING PAIRINGS
        .child(dynamic(move || {
            let live = live_model.get();
            if live.pending_pairings.is_empty() {
                return view().into_element();
            }
            let mut col = view()
                .w_full()
                .min_w(px(0.))
                .gap_1()
                .child(hairline_divider())
                .child(section_header("PENDING PAIRINGS", None));
            let total = live.pending_pairings.len();
            for (idx, (pairing, _handle)) in live.pending_pairings.into_iter().enumerate() {
                let peer = pairing
                    .peer_username
                    .as_deref()
                    .map(|u| format!("@{}", u.trim_start_matches('@')))
                    .or_else(|| pairing.peer_display_name.clone())
                    .unwrap_or_else(|| pairing.peer_user_id.clone());
                let pid_app = pairing.id.clone();
                let pid_rej = pairing.id.clone();
                let pid_busy_a = pairing.id.clone();
                let pid_busy_r = pairing.id.clone();
                let pair_host_a = bot_host_pair.clone();
                let pair_host_r = bot_host_pair.clone();

                let row = view()
                    .w_full()
                    .min_w(px(0.))
                    .py_2()
                    .gap_2()
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(
                                icon_tinted(channel_platform_icon(pairing.platform), MUTED)
                                    .w(px(15.))
                                    .h(px(15.))
                                    .flex_shrink_0(),
                            )
                            .child(
                                text(format!("{peer} · {}", pairing.code))
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(MONO_FONT)
                                    .text_color(TEXT)
                                    .truncate()
                                    .flex_1()
                                    .min_w(px(0.)),
                            ),
                    )
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .flex_row()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                mobile_inline_button("Approve", Variant::Primary, move |_| {
                                    let id = pid_app.clone();
                                    if ui.is_entity_pending_untracked(&id) {
                                        return;
                                    }
                                    let op_id = ui.begin_in_flight(
                                        id.clone(),
                                        InFlightMutationKind::PairingResolve { approved: true },
                                    );
                                    let target_host = if pair_host_a.is_empty() {
                                        resolve_entity_host(ui, Some(&id))
                                    } else {
                                        pair_host_a.clone()
                                    };
                                    let mut params = json!({ "pairing_id": id });
                                    if !target_host.is_empty() {
                                        params["host_id"] = json!(&target_host);
                                    }
                                    ui.spawn(async move {
                                        let route_host = (!target_host.is_empty())
                                            .then_some(target_host.as_str());
                                        let res = ui
                                            .call_routed_async(
                                                "channel.pairing.approve",
                                                params,
                                                route_host,
                                            )
                                            .await;
                                        match res {
                                            Ok(val) => {
                                                ui.record_committed_write(
                                                    "channel.pairing.approve",
                                                    &val,
                                                    &target_host,
                                                );
                                                ui.finish_in_flight(op_id, true, None);
                                                crate::presenter::refresh(ui);
                                            }
                                            Err(err) => {
                                                let msg = format!("{err:#}");
                                                let _ = error.try_set(msg.clone());
                                                ui.finish_in_flight(
                                                    op_id,
                                                    false,
                                                    Some(format!(
                                                        "Failed to approve pairing: {msg}"
                                                    )),
                                                );
                                            }
                                        }
                                    });
                                })
                                .min_h(px(44.))
                                .min_w(px(44.))
                                .flex_1()
                                .disabled(move || ui.is_entity_pending(&pid_busy_a)),
                            )
                            .child(
                                mobile_inline_button("Reject", Variant::Danger, move |_| {
                                    let id = pid_rej.clone();
                                    if ui.is_entity_pending_untracked(&id) {
                                        return;
                                    }
                                    let op_id = ui.begin_in_flight(
                                        id.clone(),
                                        InFlightMutationKind::PairingResolve { approved: false },
                                    );
                                    let target_host = if pair_host_r.is_empty() {
                                        resolve_entity_host(ui, Some(&id))
                                    } else {
                                        pair_host_r.clone()
                                    };
                                    let mut params = json!({ "pairing_id": id });
                                    if !target_host.is_empty() {
                                        params["host_id"] = json!(&target_host);
                                    }
                                    ui.spawn(async move {
                                        let route_host = (!target_host.is_empty())
                                            .then_some(target_host.as_str());
                                        let res = ui
                                            .call_routed_async(
                                                "channel.pairing.reject",
                                                params,
                                                route_host,
                                            )
                                            .await;
                                        match res {
                                            Ok(val) => {
                                                ui.record_committed_write(
                                                    "channel.pairing.reject",
                                                    &val,
                                                    &target_host,
                                                );
                                                ui.finish_in_flight(op_id, true, None);
                                                crate::presenter::refresh(ui);
                                            }
                                            Err(err) => {
                                                let msg = format!("{err:#}");
                                                let _ = error.try_set(msg.clone());
                                                ui.finish_in_flight(
                                                    op_id,
                                                    false,
                                                    Some(format!(
                                                        "Failed to reject pairing: {msg}"
                                                    )),
                                                );
                                            }
                                        }
                                    });
                                })
                                .min_h(px(44.))
                                .min_w(px(44.))
                                .flex_1()
                                .disabled(move || ui.is_entity_pending(&pid_busy_r)),
                            ),
                    );
                col = col.child(row);
                if idx + 1 < total {
                    col = col.child(hairline_divider());
                }
            }
            col.into_element()
        }))
        .child(when(
            move || !error.with(|e| e.is_empty()),
            move || {
                text(move || error.get())
                    .text_size(px(13.))
                    .text_color(DANGER)
            },
        ))
        .child(hairline_divider())
        .child(dynamic(move || {
            let is_builtin = live_model.get().is_builtin;
            let save_cb = on_save.clone();
            let del_cb = on_delete.clone();
            let mut footer = view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .gap_2();
            if !is_builtin {
                footer = footer.child(
                    mobile_inline_button(
                        move || {
                            if deleting.get() {
                                "Deleting…"
                            } else {
                                "Delete"
                            }
                        },
                        Variant::Danger,
                        del_cb,
                    )
                    .min_h(px(44.))
                    .min_w(px(44.))
                    .flex_1()
                    .disabled(move || deleting.get()),
                );
            }
            footer.child(
                mobile_inline_button("Save", Variant::Primary, save_cb)
                    .min_h(px(44.))
                    .min_w(px(44.))
                    .flex_1()
                    .disabled(move || deleting.get()),
            )
        }))
}
