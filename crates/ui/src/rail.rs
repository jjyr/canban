//! Unified 240px single workspace sidebar, shared by desktop shell and Gallery.
//!
//! Replaces the legacy 56pt icon rail + 224pt inner chats sidebar with one persistent,
//! collapsible (`⌘\`) workspace sidebar:
//! - Top: Unified `[🔍 Search…  ⌘K]` bar (opens Quick Open)
//! - Body: `BOTS [+]` (default `Bot` + user Bots + platform badges + nested `#group` threads),
//!   `GENERAL [▦] [+]`, and `Machine -> Projects [▦] [⑂] [+]` + nested conversations
//! - Footer (36pt): `Schedules (N)` + `Archive` + `Insights` + `Updates` + `Settings`

use crate::chats::state::{self, MachineProjectGroup};
use crate::presenter::*;
use canban_types::{
    AcpSessionState, ChannelAccountStatus, ChannelPlatform, GLOBAL_PROJECT_ID, HostConnectionState,
    MAIN_THREAD_ID, bot_thread_id,
};
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;
use std::collections::BTreeMap;

pub const WORKSPACE_SIDEBAR_WIDTH: f32 = 240.;

#[cfg(target_os = "macos")]
const SIDEBAR_TOGGLE_KEY: &str = "mod+\\";
#[cfg(not(target_os = "macos"))]
const SIDEBAR_TOGGLE_KEY: &str = "ctrl+\\";

#[derive(Clone, PartialEq, Eq)]
struct PlatformBadge {
    platform: ChannelPlatform,
    status: ChannelAccountStatus,
}

#[derive(Clone, PartialEq, Eq)]
struct ExternalGroupRow {
    thread_id: String,
    title: String,
    unread_count: usize,
    streaming: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct BotRow {
    bot_id: String,
    thread_id: String,
    display_name: String,
    acp_agent: String,
    is_main: bool,
    enabled: bool,
    streaming: bool,
    badge_count: usize,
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
    attention_tooltip: Option<String>,
    unread_count: usize,
    streaming: bool,
    created_at: u64,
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
struct ProjectRow {
    project_id: String,
    name: String,
    repo_backed: bool,
    pending_review_count: usize,
    creating: bool,
    conversations: Vec<ConversationRow>,
}

#[derive(Clone, PartialEq, Eq)]
struct WorkspaceSidebarModel {
    bots: Vec<BotRow>,
    creating_general: bool,
    general_conversations: Vec<ConversationRow>,
    machines: Vec<MachineProjectGroup<ProjectRow>>,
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

fn build_workspace_sidebar_model(ui: Ui) -> WorkspaceSidebarModel {
    let pane = ui.focused_pane();
    let active_page = pane.page.get();
    let active_project = pane.project.get();
    let selected_thread = pane.chats.selected_thread.get();
    let hosts = ui.hosts.get();
    let runtimes = ui.chats.acp_runtimes.get();
    let creating_scopes = state::creating_conversation_scopes(ui);
    let st_review = pane.review_state;
    let _draft_rev = st_review.draft_store_revision.get();
    let active_draft_scope = st_review.active_draft_scope.get();
    let active_draft_len = st_review.pending_comments.with(Vec::len);

    ui.snapshot.with(|snap| {
        let operating_host = state::operating_host_id(&hosts, snap);
        let needs_you = state::needs_you_count(snap);

        // Group external channel threads (`external_channel.is_some()`) by bound bot_id.
        let mut ext_groups_by_bot: BTreeMap<String, Vec<ExternalGroupRow>> = BTreeMap::new();
        for t in &snap.chat_threads {
            if t.archived {
                continue;
            }
            let Some(ext) = t.external_channel.as_ref() else {
                continue;
            };
            let title = ext
                .chat_title
                .as_deref()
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
            let key = state::strip_host_prefix(&ext.bound_bot_id).to_owned();
            ext_groups_by_bot
                .entry(key)
                .or_default()
                .push(ExternalGroupRow {
                    thread_id: t.id.clone(),
                    title,
                    unread_count: t.unread_count as usize,
                    streaming: t.active_acp_state.is_some_and(AcpSessionState::is_active),
                });
        }

        // Collect all visible bots: operating-host main bot pinned first, then user-created bots.
        let mut bots_list: Vec<&canban_types::Bot> = Vec::new();
        if let Some(main_bot) = snap
            .bots
            .iter()
            .find(|b| state::is_operating_host_main_bot(snap, &operating_host, b))
        {
            bots_list.push(main_bot);
        }
        let mut custom_bots: Vec<&canban_types::Bot> = snap
            .bots
            .iter()
            .filter(|b| {
                !b.builtin && !state::is_main_bot(b) && snap.host_of(&b.id) == operating_host
            })
            .collect();
        custom_bots.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        bots_list.extend(custom_bots);

        let mut bots = Vec::with_capacity(bots_list.len().max(1));
        for b in bots_list {
            let is_main = b.builtin || state::is_main_bot(b);
            let bare_id = state::strip_host_prefix(&b.id).to_owned();
            let thread_id = if is_main {
                state::find_main_thread_id(snap)
            } else {
                snap.chat_threads
                    .iter()
                    .find(|t| {
                        !t.archived
                            && t.external_channel.is_none()
                            && (t.bot_id.as_deref() == Some(b.id.as_str())
                                || state::strip_host_prefix(&t.id) == bot_thread_id(&bare_id))
                    })
                    .map(|t| t.id.clone())
                    .unwrap_or_else(|| bot_thread_id(&b.id))
            };
            let thread = snap.chat_threads.iter().find(|t| t.id == thread_id);
            let streaming = thread
                .and_then(|t| t.active_acp_state)
                .is_some_and(AcpSessionState::is_active);
            let unread = thread.map(|t| t.unread_count as usize).unwrap_or(0);
            let badge_count = if is_main {
                needs_you.max(unread)
            } else {
                let bot_actions = snap
                    .pending_actions
                    .iter()
                    .filter(|a| {
                        state::is_visible_pending_action(snap, a) && a.thread_id == thread_id
                    })
                    .count();
                bot_actions.max(unread)
            };

            // Platform status badges from bound channel accounts or default_bot_id.
            let mut seen_acc = std::collections::BTreeSet::new();
            let mut platforms = Vec::new();
            for bind in &snap.channel_bindings {
                if !bind.enabled {
                    continue;
                }
                if (bind.bot_id == b.id || state::strip_host_prefix(&bind.bot_id) == bare_id)
                    && seen_acc.insert(bind.account_id.clone())
                    && let Some(acc) = snap
                        .channel_accounts
                        .iter()
                        .find(|a| a.id == bind.account_id)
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
                if (acc.default_bot_id == b.id
                    || state::strip_host_prefix(&acc.default_bot_id) == bare_id)
                    && seen_acc.insert(acc.id.clone())
                {
                    platforms.push(PlatformBadge {
                        platform: acc.platform,
                        status: acc.status,
                    });
                }
            }

            let groups = ext_groups_by_bot.remove(&bare_id).unwrap_or_default();
            bots.push(BotRow {
                bot_id: b.id.clone(),
                thread_id,
                display_name: state::bot_display_name(b),
                acp_agent: state::bot_effective_acp_agent(b, &runtimes),
                is_main,
                enabled: b.enabled,
                streaming,
                badge_count,
                platforms,
                groups,
            });
        }

        if bots.is_empty() {
            bots.push(BotRow {
                bot_id: "main".to_owned(),
                thread_id: MAIN_THREAD_ID.to_owned(),
                display_name: "Bot".to_owned(),
                acp_agent: if runtimes.default_acp_agent.trim().is_empty() {
                    "agy".to_owned()
                } else {
                    runtimes.default_acp_agent.clone()
                },
                is_main: true,
                enabled: true,
                streaming: false,
                badge_count: needs_you,
                platforms: Vec::new(),
                groups: Vec::new(),
            });
        }
        // Attach any leftover unmatched external groups under the first (main) bot.
        if !ext_groups_by_bot.is_empty()
            && let Some(first) = bots.first_mut()
        {
            for list in ext_groups_by_bot.into_values() {
                first.groups.extend(list);
            }
        }

        // Collect General & Project conversations alongside active non-archived Task conversations.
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
                convs_by_project
                    .entry(pid)
                    .or_default()
                    .push(ConversationRow {
                        thread_id: t.id.clone(),
                        title,
                        card_id: None,
                        card_number: None,
                        is_merge_batch: false,
                        attention_tooltip: None,
                        unread_count: t.unread_count as usize,
                        streaming: t.active_acp_state.is_some_and(AcpSessionState::is_active),
                        created_at: t.created_at,
                    });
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
                let pid = batch_opt
                    .map(|b| b.project_id.clone())
                    .or_else(|| match &t.owner {
                        canban_types::ThreadOwner::Resource(r) => r.scope_id.clone(),
                        _ => None,
                    })
                    .or_else(|| t.scope_id.clone())
                    .filter(|s| !s.trim().is_empty() && !state::is_global_project(s))
                    .unwrap_or_else(|| GLOBAL_PROJECT_ID.to_owned());
                let streaming = t.active_acp_state.is_some_and(AcpSessionState::is_active)
                    || snap
                        .acp_sessions
                        .iter()
                        .any(|s| s.thread_id == t.id && s.state.is_active())
                    || batch_opt.is_some_and(|b| matches!(b.state.as_str(), "queued" | "running"));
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
                convs_by_project
                    .entry(pid)
                    .or_default()
                    .push(ConversationRow {
                        thread_id: t.id.clone(),
                        title,
                        card_id: None,
                        card_number: None,
                        is_merge_batch: true,
                        attention_tooltip,
                        unread_count: t.unread_count as usize,
                        streaming,
                        created_at: t.created_at,
                    });
                continue;
            }

            let is_card_thread = matches!(
                &t.owner,
                canban_types::ThreadOwner::Resource(r) if r.kind == "card"
            ) || state::strip_host_prefix(&t.id).starts_with("thread:card:");
            if !is_card_thread {
                continue;
            }
            let streaming = t.active_acp_state.is_some_and(AcpSessionState::is_active)
                || snap
                    .acp_sessions
                    .iter()
                    .any(|s| s.thread_id == t.id && s.state.is_active());
            if !(streaming || t.unread_count > 0 || t.last_message_at > 0) {
                continue;
            }
            let Some(card) = state::card_for_thread(snap, &t.id) else {
                continue;
            };
            if card.archived_at.is_some() || card.removed_at.is_some() {
                continue;
            }
            let pid = if card.project_id.trim().is_empty()
                || state::is_global_project(&card.project_id)
            {
                GLOBAL_PROJECT_ID.to_owned()
            } else {
                card.project_id.clone()
            };
            let title = if !card.title.trim().is_empty() {
                card.title.clone()
            } else if !t.title.trim().is_empty() {
                t.title.clone()
            } else {
                format!("Task #{}", card.number)
            };
            convs_by_project
                .entry(pid)
                .or_default()
                .push(ConversationRow {
                    thread_id: t.id.clone(),
                    title,
                    card_id: Some(card.id.clone()),
                    card_number: Some(card.number),
                    is_merge_batch: false,
                    attention_tooltip: crate::components::activity::task_needs_attention(
                        snap, card,
                    ),
                    unread_count: t.unread_count as usize,
                    streaming,
                    created_at: t.created_at,
                });
        }
        for list in convs_by_project.values_mut() {
            list.sort_by(compare_conversation_rows);
        }

        let general_conversations = convs_by_project
            .remove(GLOBAL_PROJECT_ID)
            .unwrap_or_default();

        let machines = state::group_projects_by_machine(snap, &hosts, |project, _machine_name| {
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
            Some(ProjectRow {
                project_id: project.id.clone(),
                name: project.name.clone(),
                repo_backed,
                pending_review_count,
                creating: creating_scopes.contains(&project.id),
                conversations: convs,
            })
        });

        WorkspaceSidebarModel {
            bots,
            creating_general: creating_scopes.contains(GLOBAL_PROJECT_ID),
            general_conversations,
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
        let active = !ui.quick_open.get()
            && ui.utility_popup.get().is_empty()
            && !ui.chats.rename_conv_open.get();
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

    when(
        move || !ui.chats.sidebar_collapsed.get(),
        move || sidebar_body(ui),
    )
}

fn sidebar_body(ui: Ui) -> impl IntoElement {
    let model = computed(move || build_workspace_sidebar_model(ui));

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
                .rounded(px(6.))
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
                .rounded(px(6.))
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

            for bot in m.bots {
                let selected = on_chats
                    && (m.selected_thread == bot.thread_id
                        || (bot.is_main && state::is_main_thread_id(&m.selected_thread)));
                let tid = bot.thread_id.clone();
                let bid = bot.bot_id.clone();
                col = col.child(bot_row_item(
                    bot.clone(),
                    selected,
                    move || {
                        state::open_thread(ui.focused_pane(), tid.clone());
                    },
                    move || {
                        state::open_edit_bot_drawer(ui.focused_pane(), bid.clone());
                    },
                ));
                for grp in bot.groups {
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
                                grp.unread_count,
                                grp.streaming,
                                move || state::open_thread(ui.focused_pane(), gtid.clone()),
                            )),
                    );
                }
            }

            // 2. GENERAL [▦] [+]
            let general_board_active =
                on_board && (m.active_project.is_empty() || m.active_project == GLOBAL_PROJECT_ID);
            col = col.child(section_heading_row(
                "GENERAL",
                true,
                view()
                    .flex_row()
                    .items_center()
                    .gap_0p5()
                    .child(mini_icon_btn(
                        Icon::Board,
                        "Open All-Projects Board",
                        general_board_active,
                        move || {
                            let pane = ui.focused_pane();
                            pane.project.set(GLOBAL_PROJECT_ID.to_owned());
                            pane.open_board();
                        },
                    ))
                    .child(mini_create_conv_btn(
                        "New General conversation",
                        "Creating General conversation…",
                        m.creating_general,
                        move || {
                            state::create_conversation(
                                ui.focused_pane(),
                                GLOBAL_PROJECT_ID.to_owned(),
                            );
                        },
                    )),
            ));

            if m.creating_general {
                col = col.child(creating_conversation_item());
            }

            for conv in m.general_conversations {
                let selected = on_chats && m.selected_thread == conv.thread_id;
                let tid = conv.thread_id.clone();
                if let (Some(card_id), Some(card_number)) =
                    (conv.card_id.as_deref(), conv.card_number)
                {
                    let cid_archive = card_id.to_owned();
                    col = col.child(task_conversation_item(
                        ui,
                        card_id.to_owned(),
                        card_number,
                        conv.title,
                        conv.attention_tooltip,
                        selected,
                        conv.unread_count,
                        conv.streaming,
                        move || state::open_thread(ui.focused_pane(), tid.clone()),
                        move || archive_task_conversation(ui, &cid_archive),
                    ));
                } else if conv.is_merge_batch {
                    let tid_archive = conv.thread_id.clone();
                    col = col.child(merge_batch_conversation_item(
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
                    ));
                } else {
                    let tid_rename = conv.thread_id.clone();
                    let title_rename = conv.title.clone();
                    let tid_archive = conv.thread_id.clone();
                    col = col.child(conversation_item(
                        ui,
                        conv,
                        selected,
                        move || state::open_thread(ui.focused_pane(), tid.clone()),
                        move || {
                            let pane = ui.focused_pane();
                            if pane.page.get_untracked() != "chats" {
                                pane.navigate("chats");
                            }
                            state::open_rename_conversation(
                                pane,
                                tid_rename.clone(),
                                title_rename.clone(),
                            );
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
                    ));
                }
            }

            // 3. Machine -> Projects [▦] [⑂] [+]
            for machine in m.machines {
                col = col.child(machine_heading(
                    ui,
                    machine.host_id,
                    machine.machine_name,
                    machine.offline,
                    machine.offline_connection,
                    machine.next_retry_at,
                ));
                for project in machine.projects {
                    let pid_board = project.project_id.clone();
                    let pid_diff = project.project_id.clone();
                    let pid_conv = project.project_id.clone();
                    let proj_board_active = on_board && m.active_project == project.project_id;
                    let proj_diff_active = on_review && m.active_project == project.project_id;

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
                        let pending = project.pending_review_count;
                        actions = actions.child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_0p5()
                                .child(mini_icon_btn(
                                    Icon::Compare,
                                    format!("Open {} Git Diff", project.name),
                                    proj_diff_active,
                                    move || {
                                        let pane = ui.focused_pane();
                                        pane.project.set(pid_diff.clone());
                                        crate::review::open_compare(pane);
                                    },
                                ))
                                .children(
                                    (pending > 0)
                                        .then(|| status(pending.to_string(), Tone::Attention)),
                                ),
                        );
                    }
                    actions = actions.child(mini_create_conv_btn(
                        format!("New {} conversation", project.name),
                        format!("Creating {} conversation…", project.name),
                        project.creating,
                        move || {
                            state::create_conversation(ui.focused_pane(), pid_conv.clone());
                        },
                    ));

                    col = col.child(project_heading_row(
                        project.name,
                        proj_board_active || proj_diff_active,
                        actions,
                    ));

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
                        let tid = conv.thread_id.clone();
                        let row_el = if let (Some(card_id), Some(card_number)) =
                            (conv.card_id.as_deref(), conv.card_number)
                        {
                            let cid_archive = card_id.to_owned();
                            task_conversation_item(
                                ui,
                                card_id.to_owned(),
                                card_number,
                                conv.title,
                                conv.attention_tooltip,
                                selected,
                                conv.unread_count,
                                conv.streaming,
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
                                    state::open_rename_conversation(
                                        pane,
                                        tid_rename.clone(),
                                        title_rename.clone(),
                                    );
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
                        };
                        col = col.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .pl_3()
                                .child(row_el),
                        );
                    }
                }
            }

            col.into_element()
        })))
        .child(footer)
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
            .rounded(px(6.))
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
    let tip: SharedString = tooltip_text.into();
    view().tooltip(hint_tooltip(tip.clone())).child(
        press_target()
            .w(px(20.))
            .h(px(20.))
            .rounded(px(4.))
            .items_center()
            .justify_center()
            .bg(if active { INSET } else { CLEAR })
            .hover(|s| s.bg(INSET))
            .focus(|s| s.border_1().border_color(ACCENT))
            .accessibility_label(tip)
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
            .rounded(px(4.))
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
        .rounded(px(6.))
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
        );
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
                    .rounded(px(4.))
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

    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .mt_2()
        .pt_2p5()
        .pb_1()
        .px_2()
        .border_t_1()
        .border_color(BORDER)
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
        .children(offline_trailing)
}

fn project_heading_row(
    title: String,
    highlighted: bool,
    actions: impl IntoElement,
) -> impl IntoElement {
    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .pt_1p5()
        .pb_0p5()
        .pl_2p5()
        .pr_1()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1()
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .tooltip(hint_tooltip(title.clone()).placement(Placement::Right))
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
                .flex_shrink_0()
                .child(actions),
        )
}

fn bot_row_item(
    bot: BotRow,
    selected: bool,
    on_click: impl Fn() + 'static,
    on_settings: impl Fn() + Clone + 'static,
) -> impl IntoElement {
    let icon_kind = crate::runtimes::agent_icon(&bot.acp_agent.trim().to_ascii_lowercase());
    let hovered = signal(false);
    let display_name = bot.display_name;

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
    if !bot.enabled {
        right = right.child(status("Off", Tone::Neutral));
    } else if bot.streaming {
        right = right.child(live_dot(ACCENT));
    }
    if bot.enabled && bot.badge_count > 0 {
        right = right.child(status(
            bot.badge_count.to_string(),
            if bot.is_main {
                Tone::Attention
            } else {
                Tone::Info
            },
        ));
    }

    view()
        .relative()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(28.))
        .rounded(px(6.))
        .flex_row()
        .items_center()
        .bg(move || {
            if selected || hovered.get() {
                INSET
            } else {
                CLEAR
            }
        })
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
        .child(
            press_target()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .min_h(px(28.))
                .px_2()
                .py_1()
                .rounded(px(6.))
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1p5()
                .focus(|s| s.border_1().border_color(ACCENT))
                .tooltip(hint_tooltip(display_name.clone()).placement(Placement::Right))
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
                            icon_tinted(
                                icon_kind,
                                if !bot.enabled {
                                    MUTED
                                } else if selected || bot.is_main {
                                    ACCENT
                                } else {
                                    MUTED
                                },
                            )
                            .w(px(13.))
                            .h(px(13.))
                            .flex_shrink_0(),
                        )
                        .child(
                            label(display_name)
                                .text_size(px(12.5))
                                .text_color(if bot.enabled { TEXT } else { MUTED })
                                .font_weight(if selected || bot.is_main {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .flex_1()
                                .min_w(px(0.))
                                .truncate(),
                        ),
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
    unread_count: usize,
    streaming: bool,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    let mut row = press_target()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(26.))
        .px_2()
        .py_0p5()
        .rounded(px(6.))
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .bg(if selected { INSET } else { CLEAR })
        .hover(|s| s.bg(INSET))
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
                        .font_weight(if selected {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        );
    if streaming {
        row = row.child(view().flex_shrink_0().child(live_dot(ACCENT)));
    }
    if unread_count > 0 {
        row = row.child(
            view()
                .flex_shrink_0()
                .child(status(unread_count.to_string(), Tone::Info)),
        );
    }
    row
}

#[allow(clippy::too_many_arguments)]
fn task_conversation_item(
    ui: Ui,
    card_id: String,
    card_number: u64,
    title: String,
    attention_tooltip: Option<String>,
    selected: bool,
    unread_count: usize,
    streaming: bool,
    on_click: impl Fn() + 'static,
    on_archive: impl Fn() + 'static,
) -> impl IntoElement {
    let tooltip_text = format!("#{card_number} {title}");
    let hovered = signal(false);
    let pending = computed(move || ui.is_entity_pending(&card_id));
    let mut main_row = press_target()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(26.))
        .px_2()
        .py_0p5()
        .rounded(px(6.))
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .focus(|s| s.border_1().border_color(ACCENT))
        .tooltip(hint_tooltip(tooltip_text).placement(Placement::Right))
        .disabled(move || pending.get())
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
                        .font_weight(if selected {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        );
    if let Some(tip) = attention_tooltip {
        main_row = main_row.child(
            crate::components::activity::task_attention_icon_with_placement(
                tip,
                12.5,
                Placement::Right,
            )
            .key("task-attention"),
        );
    }
    if streaming {
        main_row = main_row.child(view().flex_shrink_0().child(live_dot(ACCENT)));
    } else {
        main_row = main_row.child(when(
            move || pending.get(),
            || view().flex_shrink_0().child(live_dot(MUTED)),
        ));
    }
    if unread_count > 0 {
        main_row = main_row.child(
            view()
                .flex_shrink_0()
                .child(status(unread_count.to_string(), Tone::Info)),
        );
    }

    view()
        .relative()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(26.))
        .rounded(px(6.))
        .flex_row()
        .items_center()
        .opacity(move || if pending.get() { 0.65_f32 } else { 1.0_f32 })
        .bg(move || {
            if selected || hovered.get() {
                INSET
            } else {
                CLEAR
            }
        })
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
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
                .opacity(move || {
                    if !pending.get() && hovered.get() {
                        1.0_f32
                    } else {
                        0.0_f32
                    }
                })
                .pointer_events(move || {
                    if !pending.get() && hovered.get() {
                        PointerEvents::Auto
                    } else {
                        PointerEvents::None
                    }
                })
                .child(mini_icon_btn(
                    Icon::Archive,
                    "Archive task",
                    false,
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
        unread_count,
        streaming,
        ..
    } = conv;
    let hovered = signal(false);
    let pending = computed(move || ui.is_entity_pending(&thread_id));
    let mut main_row = press_target()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(26.))
        .px_2()
        .py_0p5()
        .rounded(px(6.))
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .focus(|s| s.border_1().border_color(ACCENT))
        .tooltip(hint_tooltip(title.clone()).placement(Placement::Right))
        .disabled(move || pending.get())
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
                        .font_weight(if selected {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        );
    if streaming {
        main_row = main_row.child(view().flex_shrink_0().child(live_dot(ACCENT)));
    } else {
        main_row = main_row.child(when(
            move || pending.get(),
            || view().flex_shrink_0().child(live_dot(MUTED)),
        ));
    }
    if unread_count > 0 {
        main_row = main_row.child(
            view()
                .flex_shrink_0()
                .child(status(unread_count.to_string(), Tone::Info)),
        );
    }

    view()
        .relative()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(26.))
        .rounded(px(6.))
        .flex_row()
        .items_center()
        .opacity(move || if pending.get() { 0.65_f32 } else { 1.0_f32 })
        .bg(move || {
            if selected || hovered.get() {
                INSET
            } else {
                CLEAR
            }
        })
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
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
                .opacity(move || {
                    if !pending.get() && hovered.get() {
                        1.0_f32
                    } else {
                        0.0_f32
                    }
                })
                .pointer_events(move || {
                    if !pending.get() && hovered.get() {
                        PointerEvents::Auto
                    } else {
                        PointerEvents::None
                    }
                })
                .child(mini_icon_btn(
                    Icon::Edit,
                    "Rename conversation",
                    false,
                    on_rename,
                ))
                .child(mini_icon_btn(
                    Icon::Archive,
                    "Archive conversation",
                    false,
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
        attention_tooltip,
        unread_count,
        streaming,
        ..
    } = conv;
    let hovered = signal(false);
    let pending = computed(move || ui.is_entity_pending(&thread_id));
    let mut main_row = press_target()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(26.))
        .px_2()
        .py_0p5()
        .rounded(px(6.))
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .focus(|s| s.border_1().border_color(ACCENT))
        .tooltip(hint_tooltip(title.clone()).placement(Placement::Right))
        .disabled(move || pending.get())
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
                        .font_weight(if selected {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        );
    if let Some(tip) = attention_tooltip {
        main_row = main_row.child(
            crate::components::activity::task_attention_icon_with_placement(
                tip,
                12.5,
                Placement::Right,
            )
            .key("merge-batch-attention"),
        );
    }
    if streaming {
        main_row = main_row.child(view().flex_shrink_0().child(live_dot(ACCENT)));
    } else {
        main_row = main_row.child(when(
            move || pending.get(),
            || view().flex_shrink_0().child(live_dot(MUTED)),
        ));
    }
    if unread_count > 0 {
        main_row = main_row.child(
            view()
                .flex_shrink_0()
                .child(status(unread_count.to_string(), Tone::Info)),
        );
    }

    view()
        .relative()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .min_h(px(26.))
        .rounded(px(6.))
        .flex_row()
        .items_center()
        .opacity(move || if pending.get() { 0.65_f32 } else { 1.0_f32 })
        .bg(move || {
            if selected || hovered.get() {
                INSET
            } else {
                CLEAR
            }
        })
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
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
                .opacity(move || {
                    if !pending.get() && hovered.get() {
                        1.0_f32
                    } else {
                        0.0_f32
                    }
                })
                .pointer_events(move || {
                    if !pending.get() && hovered.get() {
                        PointerEvents::Auto
                    } else {
                        PointerEvents::None
                    }
                })
                .child(mini_icon_btn(
                    Icon::Archive,
                    "Archive merge batch",
                    false,
                    on_archive,
                )),
        )
}
