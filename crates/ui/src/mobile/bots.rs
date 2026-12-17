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
    self as chat_state, AcpRuntimesState, ThreadMessagesState, bot_acp_pill_label,
    bot_effective_acp_agent, is_main_bot, is_main_bot_id, is_main_thread_id, strip_host_prefix,
};
use crate::presenter::Ui;
use canban_types::{
    AcpSessionState, Bot, ChannelAccountStatus, ChannelAccountSummary, ChannelBinding,
    ChannelPlatform, ChannelPolicyConfig, ChatThread, ChatThreadSummary, DmPolicy, DmScope,
    GroupPolicy, GroupSenderPolicy, GroupTrigger, MAIN_BOT_ID, MAIN_THREAD_ID,
    ORCHESTRATOR_MODEL_ID, OrchestratorConfig, PairingRequest, PairingStatus, PermissionMode,
    PermissionPolicy, Snapshot, ThreadOwner, bot_thread_id, is_orchestrator_model_id,
    legacy_agy_orchestrator_preset,
};
use canban_ui_kit::{tokens::*, *};
use nsh_core::{Haptic, prelude::*};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// Compact external channel badge rendered on a Bot row (status dot + platform icon).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BotChannelBadge {
    pub platform: ChannelPlatform,
    pub status: ChannelAccountStatus,
}

/// Nested external Group/DM thread rendered directly under its bound Bot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NestedExternalThreadRow {
    pub thread_id: String,
    pub title: String,
    pub platform: String,
    pub unread: u64,
    pub needs_you: usize,
    pub last_message_at: u64,
    pub active_state: Option<AcpSessionState>,
    pub active_orchestration: Option<canban_types::ThreadOrchestrationBadge>,
}

/// Unified row model for the pinned default `Bot` and all user-created Bots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BotListRow {
    pub bot_id: String,
    pub thread_id: String,
    pub name: String,
    pub builtin: bool,
    pub acp_agent: String,
    pub acp_label: String,
    pub badges: Vec<BotChannelBadge>,
    pub needs_you: usize,
    pub unread: u64,
    pub preview: Option<String>,
    pub last_message_at: u64,
    pub active_state: Option<AcpSessionState>,
    pub active_orchestration: Option<canban_types::ThreadOrchestrationBadge>,
    pub nested_threads: Vec<NestedExternalThreadRow>,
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

fn badges_for_bot(s: &Snapshot, bot_id: &str) -> Vec<BotChannelBadge> {
    let mut seen_accounts = BTreeSet::new();
    let mut out = Vec::new();
    for binding in &s.channel_bindings {
        if !binding.enabled || !bot_matches_id(&binding.bot_id, bot_id) {
            continue;
        }
        if let Some(acc) = s
            .channel_accounts
            .iter()
            .find(|a| bot_matches_id(&a.id, &binding.account_id))
            && seen_accounts.insert(acc.id.clone())
        {
            out.push(BotChannelBadge {
                platform: acc.platform,
                status: acc.status,
            });
        }
    }
    for acc in &s.channel_accounts {
        if !acc.enabled || !bot_matches_id(&acc.default_bot_id, bot_id) {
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
    operating_host: &str,
    bot_id: &str,
    primary_thread_id: &str,
) -> Vec<NestedExternalThreadRow> {
    let mut nested: Vec<NestedExternalThreadRow> = s
        .chat_threads
        .iter()
        .filter(|t| {
            !t.archived
                && t.id != primary_thread_id
                && t.external_channel
                    .as_ref()
                    .is_some_and(|ext| bot_matches_id(&ext.bound_bot_id, bot_id))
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
                    chat_state::is_visible_pending_action_for_host(s, operating_host, a)
                        && a.thread_id == t.id
                })
                .count();
            NestedExternalThreadRow {
                thread_id: t.id.clone(),
                title,
                platform: ext.platform.clone(),
                unread: t.unread_count,
                needs_you,
                last_message_at: t.last_message_at,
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

/// Build the ordered `BOTS` list (pinned default `Bot` first, then custom Bots, each with nested external threads).
pub(crate) fn build_bots_list(
    s: &Snapshot,
    runtimes: &AcpRuntimesState,
    operating_host: &str,
    query: &str,
) -> Vec<BotListRow> {
    let default_agent = if runtimes.default_acp_agent.trim().is_empty() {
        "agy".to_owned()
    } else {
        runtimes.default_acp_agent.clone()
    };
    let total_open_actions = chat_state::needs_you_count_for_host(s, operating_host);

    // Collect bots: deduplicate main bot (preferring operating_host) and sort builtin first, then by name.
    let main_bot = s
        .bots
        .iter()
        .find(|b| is_main_bot(b) && s.host_of(&b.id) == operating_host)
        .or_else(|| s.bots.iter().find(|b| is_main_bot(b)));

    let mut ordered_bots: Vec<Option<&Bot>> = Vec::new();
    ordered_bots.push(main_bot);

    let mut custom_bots: Vec<&Bot> = s
        .bots
        .iter()
        .filter(|b| !b.builtin && !is_main_bot(b))
        .collect();
    custom_bots.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.created_at.cmp(&b.created_at))
    });
    for b in custom_bots {
        ordered_bots.push(Some(b));
    }

    let q_lower = query.trim().to_ascii_lowercase();
    let search_active = !q_lower.is_empty();
    let mut rows = Vec::new();

    for (idx, bot_opt) in ordered_bots.into_iter().enumerate() {
        let is_default_main = idx == 0;
        let (bot_id, name, builtin, acp_agent, acp_label) = if let Some(b) = bot_opt {
            let is_builtin = b.builtin || is_main_bot(b);
            (
                b.id.clone(),
                format_bot_display_name(&b.name, is_builtin),
                is_builtin,
                bot_effective_acp_agent(b, runtimes),
                bot_acp_pill_label(b, runtimes),
            )
        } else {
            (
                MAIN_BOT_ID.to_owned(),
                "Bot".to_owned(),
                true,
                default_agent.clone(),
                default_agent.clone(),
            )
        };

        let primary_thread = if is_default_main {
            s.chat_threads
                .iter()
                .find(|t| {
                    t.external_channel.is_none()
                        && s.host_of(&t.id) == operating_host
                        && (is_main_thread_id(&t.id)
                            || t.bot_id.as_deref().is_some_and(is_main_bot_id))
                })
                .or_else(|| {
                    s.chat_threads
                        .iter()
                        .find(|t| t.external_channel.is_none() && is_main_thread_id(&t.id))
                })
        } else {
            let expected_tid = bot_thread_id(&bot_id);
            s.chat_threads.iter().find(|t| {
                t.external_channel.is_none()
                    && (t.id == expected_tid
                        || strip_host_prefix(&t.id) == strip_host_prefix(&expected_tid)
                        || matches!(&t.owner, ThreadOwner::Bot { bot_id: bid } if bot_matches_id(bid, &bot_id)))
            })
        };

        let thread_id = primary_thread.map(|t| t.id.clone()).unwrap_or_else(|| {
            if is_default_main {
                let found = chat_state::find_main_thread_id(s);
                if found.trim().is_empty() {
                    MAIN_THREAD_ID.to_owned()
                } else {
                    found
                }
            } else {
                bot_thread_id(&bot_id)
            }
        });

        let active_state = s
            .acp_sessions
            .iter()
            .find(|a| a.thread_id == thread_id && a.state.is_active())
            .map(|a| a.state)
            .or_else(|| primary_thread.and_then(|t| t.active_acp_state));

        let needs_you = if is_default_main {
            total_open_actions
        } else {
            s.pending_actions
                .iter()
                .filter(|a| {
                    chat_state::is_visible_pending_action_for_host(s, operating_host, a)
                        && (a.thread_id == thread_id
                            || a.bot_id
                                .as_deref()
                                .is_some_and(|bid| bot_matches_id(bid, &bot_id)))
                })
                .count()
        };

        let badges = badges_for_bot(s, &bot_id);
        let mut nested_threads = nested_threads_for_bot(s, operating_host, &bot_id, &thread_id);
        let preview = primary_thread.and_then(|t| t.last_preview.clone());

        if search_active {
            let bot_hit = name.to_ascii_lowercase().contains(&q_lower)
                || acp_label.to_ascii_lowercase().contains(&q_lower)
                || preview
                    .as_deref()
                    .is_some_and(|p| p.to_ascii_lowercase().contains(&q_lower));
            if !bot_hit {
                nested_threads.retain(|n| {
                    n.title.to_ascii_lowercase().contains(&q_lower)
                        || n.platform.to_ascii_lowercase().contains(&q_lower)
                });
                if nested_threads.is_empty() {
                    continue;
                }
            }
        }

        rows.push(BotListRow {
            bot_id,
            thread_id,
            name,
            builtin,
            acp_agent,
            acp_label,
            badges,
            needs_you,
            unread: primary_thread.map(|t| t.unread_count).unwrap_or(0),
            preview,
            last_message_at: primary_thread.map(|t| t.last_message_at).unwrap_or(0),
            active_state,
            active_orchestration: primary_thread.and_then(|t| t.active_orchestration.clone()),
            nested_threads,
        });
    }

    rows
}

fn channel_badge_pill(badge: &BotChannelBadge) -> View {
    let dot_color = account_status_color(badge.status);
    view()
        .px_1p5()
        .py_0p5()
        .rounded(px(5.))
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

fn render_bot_row(row: BotListRow, now_ms: u64, state: MobileState) -> AnyElement {
    let tid = row.thread_id.clone();
    let is_active = row.active_state.is_some_and(|st| st.is_active());
    let preview_text = row
        .preview
        .as_deref()
        .map(|raw| format_plain_preview(raw, 68))
        .filter(|s| !s.is_empty());
    let provider_icon = crate::runtimes::agent_icon(&row.acp_agent);
    let age_text = (row.last_message_at > 0).then(|| compact_age(now_ms, row.last_message_at));
    let title_color = if row.builtin { ACCENT } else { TEXT };

    let secondary_row: Option<AnyElement> = if let Some(preview) = preview_text {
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

    press_target()
        .w_full()
        .min_w(px(0.))
        .min_h(px(56.))
        .px_4()
        .py_2p5()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2p5()
        .active(|s| s.bg(INSET).opacity(0.72))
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
                        .children({
                            let waiting_perm = row
                                .active_orchestration
                                .as_ref()
                                .is_some_and(|b| b.waiting_permission_count > 0);
                            let orch_active = row
                                .active_orchestration
                                .as_ref()
                                .is_some_and(|b| b.active_subagents > 0 || b.swarm_working > 0);
                            if waiting_perm {
                                Some(status_dot(ATTENTION))
                            } else if is_active || orch_active {
                                Some(super::chrome::mobile_live_dot(ACCENT))
                            } else {
                                None
                            }
                        })
                        .children(
                            crate::chats::orchestration::format_thread_orchestration_counter(
                                row.active_orchestration.as_ref(),
                            )
                            .map(|c| {
                                text(c)
                                    .font_family(MONO_FONT)
                                    .text_size(px(11.))
                                    .text_color(MUTED)
                                    .tabular_nums()
                                    .flex_shrink_0()
                            }),
                        )
                        .child(
                            icon_tinted(provider_icon, title_color)
                                .w(px(15.))
                                .h(px(15.))
                                .flex_shrink_0(),
                        )
                        .child(
                            mobile_title(row.name)
                                .text_color(title_color)
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        )
                        .children(badges_el)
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
                .children((row.needs_you > 0).then(|| {
                    view().px_2().py_0p5().rounded_full().bg(ACCENT_FILL).child(
                        text(row.needs_you.to_string())
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ON_ACCENT)
                            .tabular_nums(),
                    )
                }))
                .children((row.needs_you == 0 && row.unread > 0).then(|| {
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
        })
        .into_element()
}

fn render_nested_external_row(
    row: NestedExternalThreadRow,
    now_ms: u64,
    state: MobileState,
) -> AnyElement {
    let tid = row.thread_id.clone();
    let is_active = row.active_state.is_some_and(|st| st.is_active());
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
                .children(is_active.then(|| super::chrome::mobile_live_dot(ACCENT)))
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
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(TEXT)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                )
                .child(
                    view()
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(4.))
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
                .children((row.needs_you > 0).then(|| {
                    view()
                        .px_1p5()
                        .py_0p5()
                        .rounded_full()
                        .bg(ACCENT_FILL)
                        .child(
                            text(row.needs_you.to_string())
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(ON_ACCENT)
                                .tabular_nums(),
                        )
                }))
                .children((row.needs_you == 0 && row.unread > 0).then(|| {
                    view().px_1p5().py_0p5().rounded_full().bg(INSET).child(
                        text(row.unread.to_string())
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(TEXT)
                            .tabular_nums(),
                    )
                }))
                .children(age_text.map(|age| mobile_footnote(age).tabular_nums()))
                .child(icon_tinted(Icon::Forward, MUTED).w(px(13.)).h(px(13.))),
        )
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            state.push_chat(tid.clone());
        })
        .into_element()
}

/// Render the `BOTS [+]` section for Mobile `Chats` list.
pub(crate) fn render_bots_section(
    _ui: Ui,
    state: MobileState,
    bots: Vec<BotListRow>,
    now_ms: u64,
) -> View {
    let add_bot_btn = press_target()
        .w(px(44.))
        .h(px(44.))
        .min_w(px(44.))
        .min_h(px(44.))
        .rounded(px(8.))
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

    let mut list_col = view().w_full().min_w(px(0.));
    let bot_count = bots.len();
    for (idx, mut bot_row) in bots.into_iter().enumerate() {
        let nested = std::mem::take(&mut bot_row.nested_threads);
        list_col = list_col.child(render_bot_row(bot_row, now_ms, state));
        for ext_row in nested {
            list_col = list_col
                .child(hairline_divider_inset(28.0))
                .child(render_nested_external_row(ext_row, now_ms, state));
        }
        if idx + 1 < bot_count {
            list_col = list_col.child(hairline_divider_inset(16.0));
        }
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
    if policy.dispatch == PermissionMode::AutoApprove
        && policy.decision == PermissionMode::AutoApprove
        && policy.config == PermissionMode::AutoApprove
    {
        2
    } else if policy.dispatch == PermissionMode::AutoApprove {
        1
    } else {
        0
    }
}

fn permission_policy_for_tier(tier: usize) -> PermissionPolicy {
    match tier {
        2 => PermissionPolicy::auto(),
        1 => PermissionPolicy {
            read: PermissionMode::AutoApprove,
            memory: PermissionMode::AutoApprove,
            dispatch: PermissionMode::AutoApprove,
            decision: PermissionMode::RequireApproval,
            config: PermissionMode::RequireApproval,
        },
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
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "max" => Some("xhigh"),
        _ => None,
    }
}

fn effort_display_label(raw: &str, _labels: &BTreeMap<String, String>) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => "Low".to_owned(),
        "medium" | "med" => "Med".to_owned(),
        "high" => "High".to_owned(),
        "max" => "Max".to_owned(),
        "xhigh" => "XHigh".to_owned(),
        other => other.to_owned(),
    }
}

pub(crate) fn runtime_supports_orchestrator(rt_state: &AcpRuntimesState, agent: &str) -> bool {
    rt_state
        .runtime(agent)
        .is_some_and(|r| r.supports_orchestrator)
}

pub(crate) fn effective_model_for_agent<'a>(
    rt_state: &'a AcpRuntimesState,
    agent: &str,
    model: Option<&'a str>,
) -> Option<&'a str> {
    model.map(str::trim).filter(|s| !s.is_empty()).or_else(|| {
        rt_state
            .runtime(agent)
            .and_then(|r| r.capabilities.as_ref())
            .and_then(|c| c.current_model_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
}

pub(crate) fn is_orchestrator_mode(
    rt_state: &AcpRuntimesState,
    agent: &str,
    model: Option<&str>,
) -> bool {
    runtime_supports_orchestrator(rt_state, agent)
        && effective_model_for_agent(rt_state, agent, model).is_some_and(is_orchestrator_model_id)
}

/// Returns `(canonical_value, display_label)` effort options supported by `(agent, model)`.
/// Falls back to `caps.current_model_id` when `model` is `None`.
/// Returns an empty `Vec` when the effective model is an orchestrator or declares no efforts.
pub(crate) fn supported_effort_options_for_model(
    rt_state: &AcpRuntimesState,
    agent: &str,
    model: Option<&str>,
) -> Vec<(String, String)> {
    let Some(caps) = rt_state
        .runtime(agent)
        .and_then(|r| r.capabilities.as_ref())
    else {
        return Vec::new();
    };
    let Some(eff_model) = effective_model_for_agent(rt_state, agent, model) else {
        return Vec::new();
    };
    if is_orchestrator_model_id(eff_model) {
        return Vec::new();
    }
    let target_base = split_model_effort_suffix(eff_model)
        .map(|(b, _)| b)
        .unwrap_or(eff_model);
    let matched = caps
        .models
        .iter()
        .find(|m| m.id.trim().eq_ignore_ascii_case(eff_model))
        .or_else(|| {
            caps.models.iter().find(|m| {
                let mid = m.id.trim();
                mid.eq_ignore_ascii_case(target_base)
                    || split_model_effort_suffix(mid)
                        .is_some_and(|(b, _)| b.eq_ignore_ascii_case(target_base))
            })
        });
    let Some(opt) = matched else {
        return Vec::new();
    };
    if opt.supported_efforts.is_empty() {
        return Vec::new();
    }
    const ORDER: &[&str] = &["low", "medium", "high", "xhigh"];
    let mut out: Vec<(String, String)> = Vec::new();
    for raw in &opt.supported_efforts {
        let Some(canon) = normalize_effort_value(raw) else {
            continue;
        };
        if out.iter().any(|(c, _)| c == canon) {
            continue;
        }
        let label = effort_display_label(raw, &opt.effort_labels);
        out.push((canon.to_owned(), label));
    }
    out.sort_by_key(|(canon, _)| {
        ORDER
            .iter()
            .position(|candidate| candidate == canon)
            .unwrap_or(usize::MAX)
    });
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

pub(crate) fn reconcile_effort_signal(
    ui: Ui,
    agent: &str,
    model: &str,
    effort_sig: Signal<Option<String>>,
) {
    let cur = effort_sig.get_untracked();
    if cur.is_none() {
        return;
    }
    let valid = ui.chats.acp_runtimes.with_untracked(|raw_rt| {
        let rt_state = effective_acp_runtimes(raw_rt);
        let model_opt = (!model.trim().is_empty()).then_some(model.trim());
        validated_effort_for_model(&rt_state, agent, model_opt, cur.as_deref())
    });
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
        (!t.is_empty() && !is_orchestrator_model_id(t)).then(|| t.to_owned())
    };
    let w_model = {
        let t = worker_model.trim();
        (!t.is_empty() && !is_orchestrator_model_id(t)).then(|| t.to_owned())
    };
    let p_effort = validated_effort_for_model(rt_state, agent, p_model.as_deref(), planner_effort);
    let w_effort = validated_effort_for_model(rt_state, agent, w_model.as_deref(), worker_effort);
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

pub(crate) fn dynamic_effort_control(
    ui: Ui,
    selected_agent: Signal<String>,
    selected_model: Signal<String>,
    selected_effort: Signal<Option<String>>,
    label: &'static str,
    use_section_header: bool,
) -> View {
    let efforts_memo = computed(move || {
        let cur_agent = selected_agent.get();
        let cur_model = selected_model.get();
        let raw_rt = ui.chats.acp_runtimes.get();
        let rt_state = effective_acp_runtimes(&raw_rt);
        let model_opt = (!cur_model.trim().is_empty()).then_some(cur_model.trim());
        supported_effort_options_for_model(&rt_state, &cur_agent, model_opt)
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
                .rounded(px(10.))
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
                    .rounded(px(8.))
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
                        .rounded(px(8.))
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

#[allow(clippy::too_many_arguments)]
pub(crate) fn model_effort_or_orchestrator_section(
    ui: Ui,
    selected_agent: Signal<String>,
    selected_model: Signal<String>,
    selected_effort: Signal<Option<String>>,
    planner_model: Signal<String>,
    planner_effort: Signal<Option<String>>,
    worker_model: Signal<String>,
    worker_effort: Signal<Option<String>>,
    use_section_headers: bool,
) -> View {
    let is_orch_memo = computed(move || {
        let cur_agent = selected_agent.get();
        let cur_model = selected_model.get();
        let raw_rt = ui.chats.acp_runtimes.get();
        let rt_state = effective_acp_runtimes(&raw_rt);
        let model_opt = (!cur_model.trim().is_empty()).then_some(cur_model.trim());
        is_orchestrator_mode(&rt_state, &cur_agent, model_opt)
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
                            .child(searchable_model_dropdown(
                                ui,
                                selected_agent,
                                planner_model,
                                planner_effort,
                                true,
                            ))
                            .child(dynamic_effort_control(
                                ui,
                                selected_agent,
                                planner_model,
                                planner_effort,
                                planner_effort_lbl,
                                use_section_headers,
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
                            .child(searchable_model_dropdown(
                                ui,
                                selected_agent,
                                worker_model,
                                worker_effort,
                                true,
                            ))
                            .child(dynamic_effort_control(
                                ui,
                                selected_agent,
                                worker_model,
                                worker_effort,
                                worker_effort_lbl,
                                use_section_headers,
                            )),
                    )
            },
        ))
        .child(when(
            move || !is_orch_memo.get(),
            move || {
                dynamic_effort_control(
                    ui,
                    selected_agent,
                    selected_model,
                    selected_effort,
                    effort_lbl,
                    use_section_headers,
                )
            },
        ))
}

fn form_label(label_text: &'static str) -> Text {
    text(label_text)
        .text_size(px(12.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(MUTED)
}

#[allow(clippy::too_many_arguments)]
fn engine_selector(
    ui: Ui,
    selected_agent: Signal<String>,
    selected_model: Signal<String>,
    selected_effort: Signal<Option<String>>,
    planner_model: Signal<String>,
    planner_effort: Signal<Option<String>>,
    worker_model: Signal<String>,
    worker_effort: Signal<Option<String>>,
) -> View {
    let engines_memo = computed(move || {
        let rt = ui.chats.acp_runtimes.get();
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
                        .rounded(px(10.))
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
                            if selected_agent.get_untracked() != id_click {
                                selected_agent.set(id_click.clone());
                                selected_model.set(String::new());
                                reconcile_effort_signal(ui, &id_click, "", selected_effort);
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
/// or `/low`..`/max`) from an ACP model ID, returning `(base_id, canonical_effort)`.
pub(crate) fn split_model_effort_suffix(model_id: &str) -> Option<(&str, &'static str)> {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    const SUFFIXES: &[(&str, &str)] = &[
        ("-xhigh", "xhigh"),
        ("/xhigh", "xhigh"),
        ("-max", "xhigh"),
        ("/max", "xhigh"),
        ("-medium", "medium"),
        ("/medium", "medium"),
        ("-high", "high"),
        ("/high", "high"),
        ("-low", "low"),
        ("/low", "low"),
    ];
    for &(suffix, effort) in SUFFIXES {
        if lower.ends_with(suffix) {
            let base = &trimmed[..trimmed.len() - suffix.len()];
            if !base.is_empty() {
                return Some((base, effort));
            }
        }
    }
    None
}

fn strip_label_effort_suffix(label: &str) -> String {
    let trimmed = label.trim();
    let lower = trimmed.to_ascii_lowercase();
    const TAGS: &[&str] = &[
        "(xhigh)", "(x-high)", "(max)", "(medium)", "(med)", "(high)", "(low)",
    ];
    for tag in TAGS {
        if lower.ends_with(tag) {
            let stripped = trimmed[..trimmed.len() - tag.len()].trim_end();
            if !stripped.is_empty() {
                return stripped.to_owned();
            }
        }
    }
    trimmed.to_owned()
}

/// Collapse multi-variant effort-suffixed ACP models (`>= 2` effort variants or base + variant)
/// into one clean base entry `(base_id, clean_label)`, while keeping single fixed-tier models
/// standalone.
pub(crate) fn collapse_mobile_acp_models(
    models: &[chat_state::AcpChoiceOption],
) -> Vec<(String, String)> {
    struct FamilyInfo {
        has_base: bool,
        variants: usize,
        base_entry: Option<(String, String)>,
    }

    let mut families: BTreeMap<String, FamilyInfo> = BTreeMap::new();
    for m in models {
        let raw_id = m.id.trim();
        if raw_id.is_empty() {
            continue;
        }
        let raw_label = m.name.trim();
        if let Some((base, _)) = split_model_effort_suffix(raw_id) {
            let key = base.to_ascii_lowercase();
            let entry = families.entry(key).or_insert(FamilyInfo {
                has_base: false,
                variants: 0,
                base_entry: None,
            });
            entry.variants += 1;
        } else {
            let key = raw_id.to_ascii_lowercase();
            let label = if raw_label.is_empty() {
                raw_id.to_owned()
            } else {
                raw_label.to_owned()
            };
            let entry = families.entry(key).or_insert(FamilyInfo {
                has_base: false,
                variants: 0,
                base_entry: None,
            });
            entry.has_base = true;
            if entry.base_entry.is_none() {
                entry.base_entry = Some((raw_id.to_owned(), label));
            }
        }
    }

    let mut emitted = BTreeSet::new();
    let mut out = Vec::new();
    for m in models {
        let raw_id = m.id.trim();
        if raw_id.is_empty() {
            continue;
        }
        let raw_label = m.name.trim();
        if let Some((base, _)) = split_model_effort_suffix(raw_id) {
            let key = base.to_ascii_lowercase();
            let collapsible = families
                .get(&key)
                .is_some_and(|f| f.variants >= 2 || (f.has_base && f.variants >= 1));
            if collapsible {
                if emitted.insert(key.clone()) {
                    if let Some((base_id, base_label)) =
                        families.get(&key).and_then(|f| f.base_entry.clone())
                    {
                        out.push((base_id, base_label));
                    } else {
                        let clean_label =
                            if raw_label.is_empty() || raw_label.eq_ignore_ascii_case(raw_id) {
                                base.to_owned()
                            } else {
                                let stripped = strip_label_effort_suffix(raw_label);
                                if stripped.is_empty() || stripped.eq_ignore_ascii_case(raw_id) {
                                    base.to_owned()
                                } else {
                                    stripped
                                }
                            };
                        out.push((base.to_owned(), clean_label));
                    }
                }
            } else if emitted.insert(raw_id.to_ascii_lowercase()) {
                let label = if raw_label.is_empty() {
                    raw_id.to_owned()
                } else {
                    raw_label.to_owned()
                };
                out.push((raw_id.to_owned(), label));
            }
        } else {
            let key = raw_id.to_ascii_lowercase();
            if emitted.insert(key) {
                let label = if raw_label.is_empty() {
                    raw_id.to_owned()
                } else {
                    raw_label.to_owned()
                };
                out.push((raw_id.to_owned(), label));
            }
        }
    }
    out
}

fn collapsed_models_for_agent(rt_state: &AcpRuntimesState, agent: &str) -> Vec<(String, String)> {
    rt_state
        .runtime(agent)
        .and_then(|r| r.capabilities.as_ref())
        .map(|c| collapse_mobile_acp_models(&c.models))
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

fn matches_collapsed_model(cur: &str, candidate_id: &str, models: &[(String, String)]) -> bool {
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
    selected_agent: Signal<String>,
    selected_model: Signal<String>,
    selected_effort: Signal<Option<String>>,
    exclude_orchestrator: bool,
) -> View {
    let dropdown_open = signal(false);
    let filter_query = signal(String::new());

    let models_memo = computed(move || {
        let cur_agent = selected_agent.get();
        let raw_rt = ui.chats.acp_runtimes.get();
        let rt_state = effective_acp_runtimes(&raw_rt);
        let mut models = collapsed_models_for_agent(&rt_state, &cur_agent);
        if exclude_orchestrator {
            models.retain(|(id, _)| !is_orchestrator_model_id(id));
        } else if runtime_supports_orchestrator(&rt_state, &cur_agent)
            && !models.iter().any(|(id, _)| is_orchestrator_model_id(id))
        {
            models.push((ORCHESTRATOR_MODEL_ID.to_owned(), "Orchestrator".to_owned()));
        }
        models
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
                .rounded(px(12.))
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
                        text("Default")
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
                    .rounded(px(12.))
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

                                let show_default =
                                    q_lower.is_empty() || "default".contains(&q_lower);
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
                                            .rounded(px(8.))
                                            .bg(if active { SURFACE } else { CLEAR })
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .active(|s| s.opacity(0.72))
                                            .child(
                                                text("Default")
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
                                                let cur_agent = selected_agent.get_untracked();
                                                reconcile_effort_signal(
                                                    ui,
                                                    &cur_agent,
                                                    "",
                                                    selected_effort,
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
                                            .rounded(px(8.))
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
                                                let cur_agent = selected_agent.get_untracked();
                                                reconcile_effort_signal(
                                                    ui,
                                                    &cur_agent,
                                                    &id_click,
                                                    selected_effort,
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
                                        && is_orchestrator_model_id(q_trimmed))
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
                                            .rounded(px(8.))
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
                                                let cur_agent = selected_agent.get_untracked();
                                                reconcile_effort_signal(
                                                    ui,
                                                    &cur_agent,
                                                    &custom_id,
                                                    selected_effort,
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

pub(crate) fn create_bot_sheet_body(ui: Ui, state: MobileState) -> impl IntoElement {
    let default_agent = ui.chats.acp_runtimes.with_untracked(|rt| {
        if rt.default_acp_agent.trim().is_empty() {
            "agy".to_owned()
        } else {
            rt.default_acp_agent.clone()
        }
    });

    let name = signal(String::new());
    let acp_agent = signal(default_agent);
    let model = signal(String::new());
    let effort: Signal<Option<String>> = signal(None);
    let planner_model = signal(String::new());
    let planner_effort: Signal<Option<String>> = signal(None);
    let worker_model = signal(String::new());
    let worker_effort: Signal<Option<String>> = signal(None);
    let instruction = signal(String::new());
    let perm_tier = signal(2usize);
    let saving = signal(false);
    let error = signal(String::new());

    let submit = move |_: &()| {
        if saving.get_untracked() {
            return;
        }
        let trimmed_name = name.get_untracked().trim().to_owned();
        if trimmed_name.is_empty() {
            error.set("Bot name is required".to_owned());
            return;
        }
        saving.set(true);
        error.set(String::new());

        let policy = permission_policy_for_tier(perm_tier.get_untracked());
        let hosts = ui.hosts.get_untracked();
        let target_host = ui
            .snapshot
            .with_untracked(|s| chat_state::operating_host_id(&hosts, s));
        let mut params = json!({
            "name": trimmed_name,
            "scope": "specialist",
            "role_instruction": instruction.get_untracked(),
            "permission_policy": serde_json::to_value(&policy).unwrap_or_default(),
        });
        if !target_host.is_empty() {
            params["host_id"] = json!(&target_host);
        }
        let agent = acp_agent.get_untracked().trim().to_owned();
        if !agent.is_empty() {
            params["acp_agent"] = json!(agent);
        }
        let mdl = model.get_untracked().trim().to_owned();
        if !mdl.is_empty() {
            params["model"] = json!(mdl);
        }
        let rt_state = ui.chats.acp_runtimes.with_untracked(effective_acp_runtimes);
        let mdl_opt = (!mdl.is_empty()).then_some(mdl.as_str());
        if is_orchestrator_mode(&rt_state, &agent, mdl_opt) {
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
            let res = crate::backend::call_routed_async("bot.create", params, None).await;
            let _ = saving.try_set(false);
            match res {
                Ok(val) => {
                    ui.record_committed_write("bot.create", &val, &target_host);
                    let created_bot = serde_json::from_value::<Bot>(val["bot"].clone()).ok();
                    let created_thread =
                        serde_json::from_value::<ChatThread>(val["thread"].clone()).ok();
                    let new_bid = created_bot
                        .as_ref()
                        .map(|b| b.id.clone())
                        .or_else(|| val["bot"]["id"].as_str().map(str::to_owned));
                    let new_tid = created_thread
                        .as_ref()
                        .map(|t| t.id.clone())
                        .or_else(|| val["thread"]["id"].as_str().map(str::to_owned));
                    if (created_bot.is_some() || created_thread.is_some())
                        && let Some(mut snap) = ui.snapshot.try_get()
                    {
                        if let Some(bot) = created_bot {
                            if !target_host.is_empty() {
                                snap.entity_hosts
                                    .entry(bot.id.clone())
                                    .or_insert_with(|| target_host.clone());
                            }
                            if !snap.bots.iter().any(|b| b.id == bot.id) {
                                snap.bots.push(bot);
                            }
                        }
                        if let Some(th) = created_thread {
                            if !target_host.is_empty() {
                                snap.entity_hosts
                                    .entry(th.id.clone())
                                    .or_insert_with(|| target_host.clone());
                            }
                            if !snap.chat_threads.iter().any(|t| t.id == th.id) {
                                snap.chat_threads.push(ChatThreadSummary {
                                    id: th.id,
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
                                });
                            }
                        }
                        let _ = ui.snapshot.try_set(snap);
                    }
                    if let Some(ref tid) = new_tid {
                        ui.chats.threads.update(|map| {
                            map.entry(tid.clone())
                                .or_insert_with(|| ThreadMessagesState {
                                    messages: Vec::new(),
                                    loading: false,
                                    initialized: true,
                                    highwater_sequence: 0,
                                    error: String::new(),
                                });
                        });
                        #[cfg(target_arch = "wasm32")]
                        {
                            crate::backend_web::init_chat_cache();
                            crate::backend_web::store_chat_full_page(tid, Vec::new());
                        }
                    }
                    crate::presenter::refresh(ui);
                    if let Some(tid) = new_tid {
                        state.push_chat(tid);
                    }
                    if let Some(bid) = new_bid {
                        state.open_sheet(MobileSheet::BotSettings(bid));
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
                .child(engine_selector(
                    ui,
                    acp_agent,
                    model,
                    effort,
                    planner_model,
                    planner_effort,
                    worker_model,
                    worker_effort,
                )),
        )
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(form_label("Model"))
                .child(searchable_model_dropdown(
                    ui, acp_agent, model, effort, false,
                )),
        )
        .child(model_effort_or_orchestrator_section(
            ui,
            acp_agent,
            model,
            effort,
            planner_model,
            planner_effort,
            worker_model,
            worker_effort,
            false,
        ))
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
                        .rounded(px(12.))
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
            && let Some(h) = s.entity_hosts.get(eid)
            && !h.is_empty()
        {
            return h.clone();
        }
        if let Some(eid) = entity_id
            && let Some((host, _)) = canban_types::split_qualified_host_id(eid)
            && !host.is_empty()
        {
            return host.to_owned();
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
            .find(|b| bot_matches_id(&b.id, &bot_id))
            .cloned()
    });
    let default_agent = ui.chats.acp_runtimes.with_untracked(|rt| {
        if rt.default_acp_agent.trim().is_empty() {
            "agy".to_owned()
        } else {
            rt.default_acp_agent.clone()
        }
    });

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
    ) = ui.chats.acp_runtimes.with_untracked(|raw_rt| {
        let rt_state = effective_acp_runtimes(raw_rt);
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
    });

    let name = signal(
        initial_bot
            .as_ref()
            .map(|b| format_bot_display_name(&b.name, b.builtin || b.is_main()))
            .unwrap_or_else(|| "Bot".to_owned()),
    );
    let acp_agent = signal(initial_agent);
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
    let saving = signal(false);
    let deleting = signal(false);
    let busy_ids: Signal<BTreeSet<String>> = signal(BTreeSet::new());
    let error = signal(String::new());

    let bot_id_memo = bot_id.clone();
    let live_model = computed(move || {
        ui.snapshot.with(|s| {
            let bot = s.bots.iter().find(|b| bot_matches_id(&b.id, &bot_id_memo));
            let is_builtin = bot.is_none_or(|b| b.builtin || b.is_main());
            let mut bindings = Vec::new();
            let mut linked_account_ids = BTreeSet::new();

            for b in &s.channel_bindings {
                if !bot_matches_id(&b.bot_id, &bot_id_memo) {
                    continue;
                }
                let acc = s
                    .channel_accounts
                    .iter()
                    .find(|a| bot_matches_id(&a.id, &b.account_id))
                    .cloned();
                linked_account_ids.insert(b.account_id.clone());
                bindings.push((b.clone(), acc));
            }
            for acc in &s.channel_accounts {
                if bot_matches_id(&acc.default_bot_id, &bot_id_memo) {
                    linked_account_ids.insert(acc.id.clone());
                }
            }

            let pending_pairings = s
                .channel_pairings
                .iter()
                .filter(|p| {
                    p.status == PairingStatus::Pending
                        && linked_account_ids
                            .iter()
                            .any(|aid| bot_matches_id(aid, &p.account_id))
                })
                .map(|p| {
                    let handle = s
                        .channel_accounts
                        .iter()
                        .find(|a| bot_matches_id(&a.id, &p.account_id))
                        .and_then(|a| a.bot_username.clone());
                    (p.clone(), handle)
                })
                .collect();

            BotSettingsLiveModel {
                is_builtin,
                bindings,
                pending_pairings,
            }
        })
    });

    let bid_save = bot_id.clone();
    let on_save = move |_: &()| {
        if saving.get_untracked() {
            return;
        }
        let trimmed_name = name.get_untracked().trim().to_owned();
        if trimmed_name.is_empty() {
            error.set("Bot name is required".to_owned());
            return;
        }
        saving.set(true);
        error.set(String::new());
        let policy = permission_policy_for_tier(perm_tier.get_untracked());
        let agent = acp_agent.get_untracked().trim().to_owned();
        let mdl = model.get_untracked().trim().to_owned();
        let rt_state = ui.chats.acp_runtimes.with_untracked(effective_acp_runtimes);
        let mdl_opt = (!mdl.is_empty()).then_some(mdl.as_str());
        let is_orch = is_orchestrator_mode(&rt_state, &agent, mdl_opt);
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
        let params = json!({
            "bot_id": bid_save,
            "name": trimmed_name,
            "acp_agent": agent,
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
        let target_host = resolve_entity_host(ui, Some(&bid_save));
        let op_id = ui.begin_in_flight(
            bid_save.clone(),
            InFlightMutationKind::BotSettingsUpdate {
                name: trimmed_name,
                role_instruction,
                acp_agent: Some(agent),
                model: Some((!mdl.is_empty()).then_some(mdl)),
                reasoning_effort: Some(effort_val),
                orchestrator: Some(orch_val),
            },
        );
        let _ = saving.try_set(false);
        state.close_sheet();
        ui.spawn(async move {
            let res = crate::backend::call_routed_async("bot.update", params, None).await;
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

    let bid_del = bot_id.clone();
    let on_delete = move |_: &()| {
        if deleting.get_untracked() {
            return;
        }
        let target_id = bid_del.clone();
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
                let target_host = resolve_entity_host(ui, Some(&target_id));
                let params = json!({ "bot_id": target_id });
                ui.spawn(async move {
                    let res = crate::backend::call_routed_async("bot.delete", params, None).await;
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

    let bid_bind = bot_id.clone();
    let bind_btn = mobile_inline_button("+ Bind", Variant::Quiet, move |_| {
        state.open_sheet(MobileSheet::BindChannel(bid_bind.clone()));
    })
    .min_h(px(44.))
    .min_w(px(44.))
    .into_element();

    view()
        .w_full()
        .min_w(px(0.))
        .gap_3p5()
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
                .child(engine_selector(
                    ui,
                    acp_agent,
                    model,
                    effort,
                    planner_model,
                    planner_effort,
                    worker_model,
                    worker_effort,
                )),
        )
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(form_label("Model"))
                .child(searchable_model_dropdown(
                    ui, acp_agent, model, effort, false,
                )),
        )
        .child(model_effort_or_orchestrator_section(
            ui,
            acp_agent,
            model,
            effort,
            planner_model,
            planner_effort,
            worker_model,
            worker_effort,
            false,
        ))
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
                        .rounded(px(12.))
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
                                    busy_ids.update(|s| {
                                        s.insert(bid.clone());
                                    });
                                    let op_id = ui.begin_in_flight(
                                        bid.clone(),
                                        InFlightMutationKind::ChannelBindingDelete,
                                    );
                                    let target_host = resolve_entity_host(ui, Some(&bid));
                                    ui.spawn(async move {
                                        let res = crate::backend::call_routed_async(
                                            "channel.binding.delete",
                                            json!({ "binding_id": bid }),
                                            None,
                                        )
                                        .await;
                                        if let Some(mut s) = busy_ids.try_get() {
                                            s.remove(&bid);
                                            let _ = busy_ids.try_set(s);
                                        }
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
                                .disabled(move || busy_ids.with(|s| s.contains(&binding_id_busy))),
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
                                    busy_ids.update(|s| {
                                        s.insert(id.clone());
                                    });
                                    let op_id = ui.begin_in_flight(
                                        id.clone(),
                                        InFlightMutationKind::PairingResolve { approved: true },
                                    );
                                    let target_host = resolve_entity_host(ui, Some(&id));
                                    ui.spawn(async move {
                                        let res = crate::backend::call_routed_async(
                                            "channel.pairing.approve",
                                            json!({ "pairing_id": id }),
                                            None,
                                        )
                                        .await;
                                        if let Some(mut s) = busy_ids.try_get() {
                                            s.remove(&id);
                                            let _ = busy_ids.try_set(s);
                                        }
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
                                .disabled(move || busy_ids.with(|s| s.contains(&pid_busy_a))),
                            )
                            .child(
                                mobile_inline_button("Reject", Variant::Danger, move |_| {
                                    let id = pid_rej.clone();
                                    if ui.is_entity_pending_untracked(&id) {
                                        return;
                                    }
                                    busy_ids.update(|s| {
                                        s.insert(id.clone());
                                    });
                                    let op_id = ui.begin_in_flight(
                                        id.clone(),
                                        InFlightMutationKind::PairingResolve { approved: false },
                                    );
                                    let target_host = resolve_entity_host(ui, Some(&id));
                                    ui.spawn(async move {
                                        let res = crate::backend::call_routed_async(
                                            "channel.pairing.reject",
                                            json!({ "pairing_id": id }),
                                            None,
                                        )
                                        .await;
                                        if let Some(mut s) = busy_ids.try_get() {
                                            s.remove(&id);
                                            let _ = busy_ids.try_set(s);
                                        }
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
                                .disabled(move || busy_ids.with(|s| s.contains(&pid_busy_r))),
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
                    .disabled(move || deleting.get() || saving.get()),
                );
            }
            footer.child(
                mobile_inline_button(
                    move || if saving.get() { "Saving…" } else { "Save" },
                    Variant::Primary,
                    save_cb,
                )
                .min_h(px(44.))
                .min_w(px(44.))
                .flex_1()
                .disabled(move || saving.get() || deleting.get()),
            )
        }))
}
