//! Desktop Chats workspace shell, top chrome header, Needs-You attention strip,
//! conversation actions menu, and rename modal.
//!
//! Owns top-level layout composition (`chrome_bar`, `screen`) and delegates the streaming
//! message feed to `super::message_view` and the interactive composer + runtime/model pickers
//! to `super::composer_view`. Internal helpers consumed by sibling modules (`bot_drawer`,
//! `orchestration`) are re-exported with `pub(super)` visibility.
use super::state::{self, DrawerTab, channel_platform_icon};
use crate::files::sidebar::WorkbenchTab;
use crate::presenter::Ui;
use canban_types::{
    ActionCardOption, ChannelPlatform, ExternalChannelMeta, PendingAction, PendingActionStatus,
};
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;
use std::collections::BTreeSet;

pub(super) use super::composer_view::{
    acp_agent_selector_list, acp_effort_selector, acp_model_combobox, acp_orchestrator_sections,
};
pub(super) use super::message_view::{
    chat_rich_reader_pub, is_grouped_with_prev, render_transcript_message,
};

pub(super) const FEED_MAX_WIDTH: f32 = 760.;

#[derive(Clone, PartialEq, Eq)]
struct TaskHeaderContext {
    card_id: String,
    card_number: u64,
    stage_name: String,
    pr_number: Option<u64>,
    attention_tooltip: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct HeaderModel {
    thread_id: String,
    host_id: String,
    host_name: Option<String>,
    host_offline: bool,
    title: String,
    conv_title: String,
    has_bot: bool,
    is_conversation: bool,
    autopilot_project_id: Option<String>,
    task_context: Option<TaskHeaderContext>,
    external_channel: Option<ExternalChannelMeta>,
    bound_bot_label: Option<String>,
    drawer_open: bool,
}

fn build_header_model(ui: Ui) -> HeaderModel {
    let thread_id = ui.chats.selected_thread.get();
    let drawer_open = ui.chats.drawer_open.get();
    let hosts = ui.hosts.get();
    let host_id = ui.snapshot.with(|snap| {
        if let Some(b) = state::bot_for_thread(snap, &thread_id) {
            snap.host_of(&b.id).to_owned()
        } else if !thread_id.is_empty() {
            snap.host_of(&thread_id).to_owned()
        } else {
            state::operating_host_id(&hosts, snap)
        }
    });
    ui.snapshot.with(|snap| {
        let thread = snap.chat_threads.iter().find(|t| t.id == thread_id);
        let task_card = state::card_for_thread(snap, &thread_id);
        let is_task_thread =
            task_card.is_some() || state::card_id_for_thread(snap, &thread_id).is_some();
        let task_context = task_card.map(|card| {
            let stage_name = snap
                .projects
                .iter()
                .find(|p| p.id == card.project_id)
                .and_then(|p| p.workflow.stages.iter().find(|st| st.id == card.stage))
                .map(|st| st.name.clone())
                .unwrap_or_else(|| card.stage.clone());
            TaskHeaderContext {
                card_id: card.id.clone(),
                card_number: card.number,
                stage_name,
                pr_number: card.pull_request.as_ref().map(|pr| pr.number),
                attention_tooltip: crate::components::activity::task_needs_attention(snap, card),
            }
        });
        let is_autopilot_thread =
            crate::autopilot::is_autopilot_thread(&thread_id, thread.map(|t| &t.owner));
        let autopilot_project_id = is_autopilot_thread
            .then(|| {
                thread.and_then(|t| t.scope_id.clone()).or_else(|| {
                    crate::autopilot::autopilot_project_id_for_thread(
                        &thread_id,
                        thread.map(|t| &t.owner),
                    )
                    .map(str::to_owned)
                })
            })
            .flatten();
        let is_conversation = !is_task_thread
            && !is_autopilot_thread
            && (thread.is_some_and(|t| t.owner.is_conversation())
                || state::strip_host_prefix(&thread_id).starts_with("thread:conv-"));
        let external_channel = thread.and_then(|t| t.external_channel.clone());
        let bot = state::bot_for_thread(snap, &thread_id);
        let is_main = !is_conversation
            && !is_task_thread
            && !is_autopilot_thread
            && external_channel.is_none()
            && (state::is_main_thread_id(&thread_id)
                || bot.as_ref().is_some_and(state::is_main_bot));
        let has_bot = !is_conversation
            && !is_task_thread
            && !is_autopilot_thread
            && (is_main || bot.is_some());
        let is_multi_host = state::is_multi_host_workspace(snap, &hosts);
        let host_offline = state::is_host_offline(snap, &hosts, &host_id);
        let show_host_badge = host_offline
            || (is_multi_host
                && !is_conversation
                && !is_task_thread
                && (has_bot || external_channel.is_some()));
        let host_name = show_host_badge
            .then(|| state::resolve_host_display_name(snap, &hosts, &host_id))
            .filter(|s| !s.trim().is_empty());

        let bound_bot_label = external_channel.as_ref().map(|ext| {
            if let Some(handle) = ext
                .account_handle
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                format!("@{}", handle.trim_start_matches('@'))
            } else if let Some(b) = &bot {
                state::bot_display_name(b)
            } else {
                ext.bound_bot_id.clone()
            }
        });

        let (title, conv_title) = if let Some(ref ap_pid) = autopilot_project_id {
            let proj_name = snap.project_display_name(ap_pid);
            (format!("{proj_name} / Autopilot"), "Autopilot".to_owned())
        } else if let Some(card) = task_card {
            let task_title = if !card.title.trim().is_empty() {
                card.title.clone()
            } else if let Some(t) = thread.filter(|t| !t.title.trim().is_empty()) {
                t.title.clone()
            } else {
                format!("Task #{}", card.number)
            };
            (task_title.clone(), task_title)
        } else if let Some(ext) = &external_channel {
            let chat_name = ext
                .chat_title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    thread
                        .map(|t| t.title.trim().to_owned())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| "External chat".to_owned());
            (chat_name.clone(), chat_name)
        } else if is_conversation {
            if let Some(t) = thread {
                let raw_title = if t.title.trim().is_empty() {
                    "New conversation".to_owned()
                } else {
                    t.title.clone()
                };
                let group_label = match state::conversation_project_id(t) {
                    Some(ref pid) if state::is_global_project(pid) => {
                        state::general_display_name(snap, snap.host_of(&t.id))
                    }
                    Some(ref pid) => snap.project_display_name(pid),
                    None => state::general_display_name(snap, snap.host_of(&t.id)),
                };
                (format!("{group_label} / {raw_title}"), raw_title)
            } else {
                ("Conversation".to_owned(), "Conversation".to_owned())
            }
        } else if is_main {
            let name = bot
                .as_ref()
                .map(state::bot_display_name)
                .or_else(|| {
                    snap.bots
                        .iter()
                        .find(|b| state::is_main_bot(b) && snap.host_of(&b.id) == host_id)
                        .map(state::bot_display_name)
                })
                .unwrap_or_else(|| "Bot".to_owned());
            (name, String::new())
        } else if let Some(b) = &bot {
            (state::bot_display_name(b), String::new())
        } else if let Some(t) = thread {
            (t.title.clone(), t.title.clone())
        } else {
            ("Chats".to_owned(), String::new())
        };

        HeaderModel {
            thread_id,
            host_id,
            host_name,
            host_offline,
            title,
            conv_title,
            has_bot,
            is_conversation,
            autopilot_project_id,
            task_context,
            external_channel,
            bound_bot_label,
            drawer_open,
        }
    })
}

fn conversation_menu_button(ui: Ui, thread_id: String, conv_title: String) -> impl IntoElement {
    let open = ui.chats.popovers.conv_menu_open;
    let trigger = press_target()
        .w(px(26.))
        .h(px(26.))
        .rounded(px(RADIUS_MD))
        .items_center()
        .justify_center()
        .hover(|s| s.bg(INSET))
        .focus(|s| s.border_1().border_color(ACCENT))
        .accessibility_label("Conversation actions")
        .child(icon_tinted(Icon::More, MUTED).w(px(14.)).h(px(14.)));

    let tid_body = thread_id.clone();
    let title_body = conv_title.clone();

    nsh_base::popover()
        .open(move || Some(open.get()))
        .placement(Placement::Bottom)
        .align(Align::End)
        .offset(px(6.))
        .margin(px(8.))
        .popup_class(motion::POPUP_CLASS)
        .popup_starting_class(motion::POPUP_STARTING_CLASS)
        .popup_ending_class(motion::POPUP_ENDING_CLASS)
        .on_open_change(move |e: &nsh_base::PopoverEvent| {
            if let nsh_base::PopoverEvent::OpenChange(next, _) = e {
                if *next {
                    let _ = ui.chats.popovers.branch_picker_open.try_set(false);
                }
                open.set(*next);
            }
        })
        .trigger(trigger)
        .child(when(
            move || open.get(),
            move || {
                let tid_rename = tid_body.clone();
                let title_rename = title_body.clone();
                let tid_archive = tid_body.clone();
                let tid_delete = tid_body.clone();
                let confirm_delete = signal(false);
                view()
                    .w(px(164.))
                    .p_1p5()
                    .bg(ELEVATED)
                    .border_1()
                    .border_color(BORDER)
                    .shadow_lg()
                    .rounded(px(RADIUS))
                    .gap_0p5()
                    .child(
                        press_target()
                            .w_full()
                            .px_2()
                            .py_1p5()
                            .rounded(px(RADIUS_SM))
                            .hover(|s| s.bg(INSET))
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .on_press(move || {
                                state::open_rename_conversation(
                                    ui,
                                    tid_rename.clone(),
                                    title_rename.clone(),
                                );
                            })
                            .child(icon_tinted(Icon::Edit, MUTED).w(px(13.)).h(px(13.)))
                            .child(label("Rename").text_size(px(12.5))),
                    )
                    .child(
                        press_target()
                            .w_full()
                            .px_2()
                            .py_1p5()
                            .rounded(px(RADIUS_SM))
                            .hover(|s| s.bg(INSET))
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .on_press(move || {
                                open.set(false);
                                state::update_conversation(
                                    ui,
                                    tid_archive.clone(),
                                    None,
                                    Some(true),
                                    None,
                                    None,
                                );
                            })
                            .child(icon_tinted(Icon::Archive, MUTED).w(px(13.)).h(px(13.)))
                            .child(label("Archive").text_size(px(12.5))),
                    )
                    .child(view().my_0p5().border_t_1().border_color(BORDER))
                    .child(dynamic(move || {
                        let tid_del = tid_delete.clone();
                        if confirm_delete.get() {
                            view()
                                .gap_0p5()
                                .child(
                                    press_target()
                                        .w_full()
                                        .px_2()
                                        .py_1p5()
                                        .rounded(px(RADIUS_SM))
                                        .bg(DANGER_SURFACE)
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .on_press(move || {
                                            confirm_delete.set(false);
                                            open.set(false);
                                            state::delete_conversation(ui, tid_del.clone());
                                        })
                                        .child(
                                            icon_tinted(Icon::Close, DANGER).w(px(13.)).h(px(13.)),
                                        )
                                        .child(
                                            label("Confirm Delete")
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(DANGER),
                                        ),
                                )
                                .child(
                                    press_target()
                                        .w_full()
                                        .px_2()
                                        .py_1p5()
                                        .rounded(px(RADIUS_SM))
                                        .hover(|s| s.bg(INSET))
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .on_press(move || confirm_delete.set(false))
                                        .child(muted("Cancel").text_size(px(12.5))),
                                )
                                .into_element()
                        } else {
                            press_target()
                                .w_full()
                                .px_2()
                                .py_1p5()
                                .rounded(px(RADIUS_SM))
                                .hover(|s| s.bg(DANGER_SURFACE))
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .on_press(move || confirm_delete.set(true))
                                .child(icon_tinted(Icon::Close, DANGER).w(px(13.)).h(px(13.)))
                                .child(label("Delete").text_size(px(12.5)).text_color(DANGER))
                                .into_element()
                        }
                    }))
            },
        ))
}

fn chrome_title_label(title: String) -> View {
    view()
        .flex_shrink(1.0)
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .tooltip(hint_tooltip(title.clone()).placement(Placement::Bottom))
        .child(
            label(title)
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(13.5))
                .flex_shrink(1.0)
                .min_w(px(0.))
                .truncate(),
        )
}

fn chrome_host_badge(host_name: String, host_offline: bool) -> View {
    let tip = if host_offline {
        format!("{host_name} (Offline)")
    } else {
        host_name.clone()
    };
    view()
        .flex_row()
        .items_center()
        .gap_1()
        .flex_shrink_0()
        .tooltip(hint_tooltip(tip).placement(Placement::Bottom))
        .child(muted("·").text_size(px(12.)).flex_shrink_0())
        .child(status_dot(if host_offline { MUTED } else { SUCCESS }))
        .child(
            muted(host_name)
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .max_w(px(128.))
                .truncate(),
        )
}

fn chrome_context_branch_pill(
    ui: Ui,
    checkout: Memo<Option<crate::files::sidebar::WorkbenchCheckoutTarget>>,
    git_status: Signal<Option<(String, crate::files::sidebar::WorkbenchGitStatus)>>,
) -> impl IntoElement {
    let open = ui.chats.popovers.branch_picker_open;
    let project_target_branch = computed(move || {
        let target = checkout.get()?;
        ui.snapshot.with(|s| {
            s.projects
                .iter()
                .find(|p| p.id == target.project_id)
                .and_then(|p| p.target_branch.clone())
                .filter(|b| !b.trim().is_empty())
        })
    });
    dynamic(move || {
        let Some(target) = checkout.get() else {
            return view().into_element();
        };
        let expected_key = target.checkout_key();
        let current_git = git_status.with(|entry| {
            entry
                .as_ref()
                .filter(|(k, st)| k == &expected_key && st.is_git)
                .map(|(_, st)| st.clone())
        });
        let pill_label = if let Some(ref wt_lbl) = target.selected_worktree_label {
            wt_lbl.clone()
        } else if let Some(ref st) = current_git
            && !st.branch.is_empty()
        {
            st.branch.clone()
        } else if target.using_card_worktree {
            target
                .cwd
                .rsplit('/')
                .find(|s| !s.is_empty())
                .unwrap_or(&target.cwd)
                .to_owned()
        } else {
            project_target_branch
                .get()
                .unwrap_or_else(|| target.project_name.clone())
        };
        let is_wt = target.using_card_worktree;
        let is_dirty = current_git.as_ref().is_some_and(|st| st.dirty);
        let tip = format!("{pill_label} · {}", target.cwd);
        let a11y_label = format!("Switch branch ({pill_label})");
        let trigger = press_target()
            .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
            .h(px(26.))
            .px_2()
            .rounded(px(RADIUS_SM))
            .bg(INSET)
            .hover(|s| s.bg(CARD_HOVER))
            .focus(|s| s.bg(CARD_HOVER))
            .flex_row()
            .items_center()
            .gap_1()
            .flex_shrink_0()
            .max_w(px(200.))
            .overflow_hidden()
            .accessibility_label(a11y_label)
            .tooltip(hint_tooltip(tip).placement(Placement::Bottom))
            .child(
                icon_tinted(Icon::Branch, if is_wt { ACCENT } else { MUTED })
                    .w(px(11.5))
                    .h(px(11.5))
                    .flex_shrink_0(),
            )
            .child(
                text(pill_label)
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(TEXT)
                    .flex_shrink(1.0)
                    .min_w(px(0.))
                    .max_w(px(160.))
                    .truncate(),
            )
            .child(when(move || is_dirty, move || status_dot(ATTENTION)))
            .child(
                icon_tinted(Icon::ChevronDown, MUTED)
                    .w(px(10.))
                    .h(px(10.))
                    .flex_shrink_0(),
            );

        let target_pop = target.clone();
        let current_git_pop = current_git.clone();
        nsh_base::popover()
            .open(move || Some(open.get()))
            .placement(Placement::Bottom)
            .align(Align::End)
            .offset(px(6.))
            .margin(px(8.))
            .popup_class(motion::POPUP_CLASS)
            .popup_starting_class(motion::POPUP_STARTING_CLASS)
            .popup_ending_class(motion::POPUP_ENDING_CLASS)
            .on_open_change(move |e: &nsh_base::PopoverEvent| {
                if let nsh_base::PopoverEvent::OpenChange(next, _) = e {
                    if *next {
                        let _ = ui.chats.popovers.conv_menu_open.try_set(false);
                    }
                    open.set(*next);
                }
            })
            .trigger(trigger)
            .child(when(
                move || open.get(),
                move || {
                    let thread_id = ui.chats.selected_thread.get_untracked();
                    let cur_norm =
                        crate::files::sidebar::normalize_dir_for_cmp(&target_pop.cwd).to_owned();
                    let host_offline = target_pop.host_offline;
                    let discovery = ui
                        .files
                        .discovered_checkouts
                        .with(|m| m.get(&target_pop.project_id).cloned());
                    let (project_dir, project_branch, checkouts, card_numbers) =
                        ui.snapshot.with_untracked(|s| {
                            let (pdir, pbr) = s
                                .projects
                                .iter()
                                .find(|p| p.id == target_pop.project_id)
                                .map(|p| (p.directory.clone(), p.target_branch.clone()))
                                .unwrap_or_default();
                            let list = crate::files::sidebar::collect_project_checkouts(
                                s,
                                &target_pop.project_id,
                                discovery.as_ref(),
                            );
                            let card_nums: std::collections::BTreeMap<String, u64> = s
                                .cards
                                .iter()
                                .filter(|c| {
                                    c.project_id == target_pop.project_id && c.removed_at.is_none()
                                })
                                .map(|c| (c.id.clone(), c.number))
                                .collect();
                            (pdir, pbr, list, card_nums)
                        });
                    let main_git = if !target_pop.using_card_worktree {
                        current_git_pop.clone()
                    } else {
                        ui.snapshot.with_untracked(|s| {
                            crate::files::sidebar::seed_git_status_from_terminals(
                                s,
                                &target_pop.host_id,
                                &project_dir,
                            )
                        })
                    };
                    let main_checkout_branch = checkouts
                        .iter()
                        .find(|co| co.kind == canban_types::ProjectCheckoutKind::Project)
                        .and_then(|co| co.branch.clone())
                        .filter(|b| !b.trim().is_empty());
                    let main_branch = main_git
                        .as_ref()
                        .map(|g| g.branch.clone())
                        .filter(|b| !b.is_empty())
                        .or(main_checkout_branch)
                        .or_else(|| project_branch.clone().filter(|b| !b.trim().is_empty()))
                        .unwrap_or_else(|| target_pop.project_name.clone());
                    let is_main_active = !target_pop.using_card_worktree
                        || crate::files::sidebar::normalize_dir_for_cmp(&project_dir) == cur_norm;
                    let main_next_path = target_pop
                        .card_worktree
                        .is_some()
                        .then(|| project_dir.clone())
                        .filter(|p| !p.trim().is_empty());
                    let main_counts = main_git.as_ref().and_then(|st| {
                        let mut counts = String::new();
                        if st.ahead > 0 {
                            counts.push_str(&format!("↑{}", st.ahead));
                        }
                        if st.behind > 0 {
                            if !counts.is_empty() {
                                counts.push(' ');
                            }
                            counts.push_str(&format!("↓{}", st.behind));
                        }
                        (!counts.is_empty()).then_some(counts)
                    });
                    let main_dirty = main_git.as_ref().is_some_and(|st| st.dirty);

                    let tid_main = thread_id.clone();
                    let mut main_row = press_target()
                        .w_full()
                        .px_2()
                        .py_1p5()
                        .rounded(px(RADIUS_SM))
                        .hover(|s| s.bg(INSET))
                        .disabled_style(|s| s.opacity(0.45))
                        .disabled(move || host_offline)
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .overflow_hidden()
                        .on_press(move |_: &()| {
                            open.set(false);
                            crate::files::sidebar::select_thread_checkout(
                                ui,
                                tid_main.clone(),
                                host_offline,
                                main_next_path.clone(),
                            );
                        })
                        .child(
                            icon_tinted(Icon::Folder, MUTED)
                                .w(px(12.5))
                                .h(px(12.5))
                                .flex_shrink_0(),
                        )
                        .child(
                            text(main_branch)
                                .font_family(MONO_FONT)
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(TEXT)
                                .flex_shrink(1.0)
                                .min_w(px(0.))
                                .truncate(),
                        )
                        .child(muted("Main").text_size(px(10.5)).flex_shrink_0());
                    if let Some(counts) = main_counts {
                        main_row = main_row.child(
                            muted(counts)
                                .font_family(MONO_FONT)
                                .tabular_nums()
                                .text_size(px(10.5))
                                .flex_shrink_0(),
                        );
                    }
                    if main_dirty {
                        main_row = main_row.child(status_dot(ATTENTION));
                    }
                    main_row = main_row.child(view().flex_1().min_w(px(0.)));
                    if is_main_active {
                        main_row = main_row.child(
                            icon_tinted(Icon::Check, ACCENT)
                                .w(px(12.))
                                .h(px(12.))
                                .flex_shrink_0(),
                        );
                    }

                    let mut list = panel()
                        .w(px(260.))
                        .p_1p5()
                        .gap_0p5()
                        .bg(ELEVATED)
                        .shadow_lg()
                        .child(main_row);

                    let worktree_checkouts: Vec<_> = checkouts
                        .into_iter()
                        .filter(|co| co.kind != canban_types::ProjectCheckoutKind::Project)
                        .take(30)
                        .collect();

                    if !worktree_checkouts.is_empty() {
                        list = list.child(view().my_0p5().border_t_1().border_color(BORDER));
                        let mut wt_rows = view().w_full().flex_col().gap_0p5();
                        for co in worktree_checkouts {
                            let is_active =
                                crate::files::sidebar::normalize_dir_for_cmp(&co.path) == cur_norm;
                            let tid_row = thread_id.clone();
                            let path_row = co.path.clone();
                            let branch = co.branch.unwrap_or_default();
                            let mut row = press_target()
                                .w_full()
                                .px_2()
                                .py_1p5()
                                .rounded(px(RADIUS_SM))
                                .hover(|s| s.bg(INSET))
                                .disabled_style(|s| s.opacity(0.45))
                                .disabled(move || host_offline)
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .overflow_hidden()
                                .on_press(move |_: &()| {
                                    open.set(false);
                                    crate::files::sidebar::select_thread_checkout(
                                        ui,
                                        tid_row.clone(),
                                        host_offline,
                                        Some(path_row.clone()),
                                    );
                                });
                            if let Some(num) = co
                                .card_id
                                .as_deref()
                                .and_then(|cid| card_numbers.get(cid).copied())
                            {
                                row = row.child(
                                    text(format!("#{num}"))
                                        .font_family(MONO_FONT)
                                        .tabular_nums()
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(ACCENT)
                                        .flex_shrink_0(),
                                );
                                if !branch.trim().is_empty() {
                                    row = row.child(
                                        text(branch.trim().to_owned())
                                            .font_family(MONO_FONT)
                                            .text_size(px(12.))
                                            .text_color(TEXT)
                                            .flex_shrink(1.0)
                                            .min_w(px(0.))
                                            .truncate(),
                                    );
                                }
                            } else {
                                let display_lbl = if branch.trim().is_empty() {
                                    co.path.rsplit('/').next().unwrap_or(&co.path).to_owned()
                                } else {
                                    branch.trim().to_owned()
                                };
                                row = row
                                    .child(
                                        icon_tinted(Icon::Branch, MUTED)
                                            .w(px(12.))
                                            .h(px(12.))
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        text(display_lbl)
                                            .font_family(MONO_FONT)
                                            .text_size(px(12.))
                                            .text_color(TEXT)
                                            .flex_shrink(1.0)
                                            .min_w(px(0.))
                                            .truncate(),
                                    );
                            }
                            row = row.child(view().flex_1().min_w(px(0.)));
                            if is_active {
                                row = row.child(
                                    icon_tinted(Icon::Check, ACCENT)
                                        .w(px(12.))
                                        .h(px(12.))
                                        .flex_shrink_0(),
                                );
                            }
                            wt_rows = wt_rows.child(row);
                        }
                        list = list.child(scroll().w_full().max_h(px(320.)).child(wt_rows));
                    }

                    list
                },
            ))
            .into_element()
    })
}

fn chrome_quick_git_sync_button(
    ui: Ui,
    checkout: Memo<Option<crate::files::sidebar::WorkbenchCheckoutTarget>>,
    git_status: Signal<Option<(String, crate::files::sidebar::WorkbenchGitStatus)>>,
    syncing_memo: Memo<bool>,
) -> impl IntoElement {
    dynamic(move || {
        let Some(target) = checkout.get() else {
            return view().into_element();
        };
        let expected_key = target.checkout_key();
        let current_git = git_status.with(|entry| {
            entry
                .as_ref()
                .filter(|(k, st)| k == &expected_key && st.is_git)
                .map(|(_, st)| st.clone())
        });
        let Some(st) = current_git else {
            return view().into_element();
        };

        let offline = target.host_offline;
        let syncing = syncing_memo.get();
        let unavailable = st.unavailable_reason();
        let sync_disabled = syncing || offline || unavailable.is_some();
        let has_diff = st.ahead > 0 || st.behind > 0;

        let sync_hint = if let Some(reason) = unavailable {
            reason.to_owned()
        } else if syncing || offline || has_diff {
            crate::terminals::worktrees::sync_git_button_hint(
                &st.branch,
                u32::try_from(st.ahead).unwrap_or(u32::MAX),
                u32::try_from(st.behind).unwrap_or(u32::MAX),
                syncing,
                offline,
            )
        } else {
            format!("Sync {} (up to date)", st.branch)
        };
        let a11y_label = sync_hint.clone();
        let target_sync = target.clone();
        let st_sync = st.clone();

        let icon_color = if !sync_disabled && has_diff {
            ACCENT
        } else {
            MUTED
        };

        let mut btn = press_target()
            .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
            .min_h(px(26.0))
            .px_2()
            .rounded(px(RADIUS_SM))
            .flex_row()
            .items_center()
            .justify_center()
            .gap_1()
            .flex_shrink_0()
            .bg(CLEAR)
            .border_1()
            .border_color(CLEAR)
            .hover(|s| s.bg(INSET))
            .active(|s| s.opacity(0.6))
            .focus(|s| s.border_color(ACCENT))
            .disabled_style(|s| s.opacity(0.4))
            .disabled(move || sync_disabled)
            .accessibility_label(move || Some(a11y_label.clone().into()))
            .tooltip(hint_tooltip(sync_hint).placement(Placement::Bottom))
            .on_press(move |_: &()| {
                crate::files::sidebar::sync_workbench_git(ui, target_sync.clone(), st_sync.clone());
            })
            .child(
                icon_tinted(Icon::Refresh, icon_color)
                    .w(px(12.5))
                    .h(px(12.5))
                    .flex_shrink_0(),
            );

        if syncing {
            btn = btn.child(
                text("Syncing…")
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(MUTED)
                    .flex_shrink_0(),
            );
        } else if has_diff {
            let mut counts = String::new();
            if st.ahead > 0 {
                counts.push_str(&format!("↑{}", st.ahead));
            }
            if st.behind > 0 {
                if !counts.is_empty() {
                    counts.push(' ');
                }
                counts.push_str(&format!("↓{}", st.behind));
            }
            btn = btn.child(
                text(counts)
                    .font_family(MONO_FONT)
                    .tabular_nums()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if sync_disabled { MUTED } else { TEXT })
                    .flex_shrink_0(),
            );
        }

        btn.into_element()
    })
}

pub fn chrome_bar(ui: Ui) -> impl IntoElement {
    let header = computed(move || build_header_model(ui));
    let active_host_state = computed(move || header.with(|h| (h.host_id.clone(), h.host_offline)));
    effect(move || {
        let (hid, offline) = active_host_state.get();
        if !hid.is_empty() && !offline {
            state::ensure_acp_runtimes_for_host(ui, &hid);
        }
    });
    let checkout = computed(move || crate::files::sidebar::resolve_chat_checkout_target(ui));
    let git_status = signal(None::<(String, crate::files::sidebar::WorkbenchGitStatus)>);
    let git_fetch_ticket = signal(0_u64);
    let syncing_memo = computed(move || ui.is_method_pending("git.sync"));

    effect(move || {
        let _rev = ui.files.workbench_git_revision.get();
        let _summary_rev = ui.review_state.summary_revision.get();
        let target = checkout.get();
        let ticket = git_fetch_ticket.get_untracked().wrapping_add(1);
        git_fetch_ticket.set(ticket);
        let Some(target) = target else {
            let _ = git_status.try_set(None);
            return;
        };
        crate::files::sidebar::fetch_checkout_git_status(
            ui,
            target,
            git_status,
            git_fetch_ticket,
            ticket,
        );
    });
    let thread_swarm_chip = computed(move || {
        if ui.files.sidebar_open.get() {
            return None;
        }
        let tid = ui.chats.selected_thread.get();
        ui.snapshot.with(|s| {
            let t = s.chat_threads.iter().find(|t| t.id == tid)?;
            let o = t.active_orchestration.as_ref()?;
            if o.is_empty() || (o.active_swarm_id.is_none() && o.active_subagents == 0) {
                return None;
            }
            let title = if t.title.trim().is_empty() {
                "Swarm".to_owned()
            } else {
                t.title.clone()
            };
            Some((
                t.id.clone(),
                title,
                o.active_swarm_id.clone(),
                o.swarm_working,
                o.swarm_total,
                o.active_subagents,
                o.waiting_permission_count,
            ))
        })
    });
    view()
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .overflow_hidden()
        .pl_2()
        .pr_3()
        .flex_row()
        .items_center()
        .gap_2()
        .window_drag(true)
        .child(
            view()
                .flex_shrink(1.0)
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .child(dynamic(move || {
                    let h = header.get();
                    let mut left = view()
                        .flex_shrink(1.0)
                        .min_w(px(0.))
                        .overflow_hidden()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .window_drag(false);
                    if let Some(task) = h.task_context {
                        left = left
                            .child(
                                muted(format!("#{}", task.card_number))
                                    .font_family(MONO_FONT)
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ACCENT)
                                    .flex_shrink_0(),
                            )
                            .child(chrome_title_label(h.title.clone()));
                        if !task.stage_name.is_empty() {
                            left = left.child(
                                muted(format!("· {}", task.stage_name))
                                    .text_size(px(11.5))
                                    .flex_shrink_0(),
                            );
                        }
                        if let Some(tip) = task.attention_tooltip {
                            left = left.child(
                                crate::components::activity::task_attention_icon(tip, 13.5)
                                    .key("task-attention"),
                            );
                        }
                        if let Some(pr) = task.pr_number {
                            left = left.child(
                                muted(format!("· PR #{pr}"))
                                    .font_family(MONO_FONT)
                                    .tabular_nums()
                                    .text_size(px(11.5))
                                    .flex_shrink_0(),
                            );
                        }
                        if let Some(host_name) = h.host_name {
                            left = left.child(chrome_host_badge(host_name, h.host_offline));
                        }
                    } else if let Some(ext) = h.external_channel {
                        let plat = ChannelPlatform::from_str_lossy(&ext.platform);
                        let trigger = if ext.trigger_mode.eq_ignore_ascii_case("always") {
                            "Always"
                        } else {
                            "Mention only"
                        };
                        left = left
                            .child(
                                icon_tinted(channel_platform_icon(plat), ACCENT)
                                    .w(px(14.))
                                    .h(px(14.))
                                    .flex_shrink_0(),
                            )
                            .child(chrome_title_label(h.title.clone()));
                        if let Some(host_name) = h.host_name {
                            left = left.child(chrome_host_badge(host_name, h.host_offline));
                        }
                        left = left.child(
                            muted(format!("· {trigger}"))
                                .text_size(px(11.5))
                                .flex_shrink_0(),
                        );
                        if let Some(bot_lbl) = h.bound_bot_label {
                            left = left.child(
                                muted(format!("· {bot_lbl}"))
                                    .text_size(px(11.5))
                                    .flex_shrink_0(),
                            );
                        }
                    } else {
                        left = left.child(chrome_title_label(h.title.clone()));
                        if let Some(host_name) = h.host_name {
                            left = left.child(chrome_host_badge(host_name, h.host_offline));
                        }
                    }
                    left.into_element()
                })),
        )
        .child(view().flex_shrink_0().child({
            let autopilot_pill = computed(move || {
                let pid = header.with(|h| h.autopilot_project_id.clone())?;
                let narrow = ui.narrow.get();
                ui.snapshot.with(|snap| {
                    let ap = crate::autopilot::autopilot_for_project(snap, &pid)?;
                    let tone = crate::autopilot::autopilot_tone(ap.status, ap.pause_reason);
                    let pill_text =
                        crate::autopilot::autopilot_compact_pill_label(ap, snap, narrow);
                    Some((pid, ap.status, tone, ap.revision, pill_text))
                })
            });
            dynamic(move || {
                let Some((pid, status, tone, revision, pill_text)) = autopilot_pill.get() else {
                    return view().into_element();
                };
                let fg = crate::autopilot::autopilot_fg(tone);
                let pid_board = pid.clone();
                let pid_ctrl = pid.clone();
                let pid_dis = pid;
                let rev = Some(revision);
                let mut row = view()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .flex_shrink_0()
                    .window_drag(false)
                    .child(
                        view()
                            .h(px(24.))
                            .px_2()
                            .rounded(px(RADIUS_SM))
                            .bg(INSET)
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(canban_ui_kit::status_dot(fg))
                            .child(
                                text(pill_text)
                                    .font_family(MONO_FONT)
                                    .text_size(px(CAPTION_SIZE))
                                    .text_color(TEXT)
                                    .tabular_nums(),
                            ),
                    );
                match status {
                    canban_types::AutopilotStatus::Running => {
                        row = row.child(
                            compact_action("Pause", Variant::Secondary, move |_| {
                                crate::autopilot::dispatch_autopilot_action(
                                    ui,
                                    "autopilot.pause",
                                    pid_ctrl.clone(),
                                    rev,
                                );
                            })
                            .disabled(move || crate::autopilot::is_autopilot_pending(ui, &pid_dis)),
                        );
                    }
                    canban_types::AutopilotStatus::Paused => {
                        row = row.child(
                            compact_action("Resume", Variant::Primary, move |_| {
                                crate::autopilot::dispatch_autopilot_action(
                                    ui,
                                    "autopilot.resume",
                                    pid_ctrl.clone(),
                                    rev,
                                );
                            })
                            .disabled(move || crate::autopilot::is_autopilot_pending(ui, &pid_dis)),
                        );
                    }
                    _ => {}
                }
                row = row.child(compact_action("Board ↗", Variant::Quiet, move |_| {
                    ui.project.set(pid_board.clone());
                    ui.open_board();
                }));
                row.into_element()
            })
        }))
        .child(view().flex_shrink_0().child(dynamic(move || {
            let Some((tid, title, swarm_id, working, total, subagents, wait_perm)) =
                thread_swarm_chip.get()
            else {
                return view().into_element();
            };
            let dot_color = if wait_perm > 0 {
                ATTENTION
            } else if working > 0 || subagents > 0 {
                ACCENT
            } else {
                MUTED
            };
            let chip_text = if total > 0 && working > 0 {
                format!("Swarm {working}/{total}")
            } else if total > 0 || swarm_id.is_some() {
                "Swarm · idle".to_owned()
            } else {
                format!("◉ {subagents}")
            };
            let text_color = if wait_perm > 0 {
                ATTENTION
            } else if working > 0 || subagents > 0 {
                TEXT
            } else {
                MUTED
            };
            view()
                .flex_row()
                .items_center()
                .flex_shrink_0()
                .window_drag(false)
                .child(
                    press_target()
                        .h(px(24.))
                        .px_2()
                        .rounded(px(RADIUS_SM))
                        .bg(INSET)
                        .hover(|s| s.bg(CARD_HOVER))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink_0()
                        .tooltip(hint_tooltip("Open Swarm"))
                        .on_press(move || {
                            if let Some(ref sid) = swarm_id {
                                super::orchestration::open_swarm_inspector(
                                    ui,
                                    tid.clone(),
                                    sid.clone(),
                                    title.clone(),
                                    super::orchestration::InspectorTab::Roster,
                                    None,
                                );
                            } else {
                                crate::files::sidebar::open_tab(ui, WorkbenchTab::Swarm);
                            }
                        })
                        .child(status_dot(dot_color))
                        .child(
                            text(chip_text)
                                .font_family(MONO_FONT)
                                .tabular_nums()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(text_color),
                        ),
                )
                .into_element()
        })))
        .child(view().flex_1().min_w(px(0.)).h_full().window_drag(true))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .window_drag(false)
                .child(chrome_context_branch_pill(ui, checkout, git_status))
                .child(chrome_quick_git_sync_button(
                    ui,
                    checkout,
                    git_status,
                    syncing_memo,
                ))
                .child(dynamic(move || {
                    let h = header.get();
                    if let Some(task) = h.task_context {
                        let cid = task.card_id;
                        return view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .flex_shrink_0()
                            .child(compact_action("Task ↗", Variant::Quiet, move |_| {
                                crate::files::sidebar::open_task(ui, cid.clone());
                            }))
                            .into_element();
                    }
                    if h.is_conversation {
                        return view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .flex_shrink_0()
                            .child(conversation_menu_button(ui, h.thread_id, h.conv_title))
                            .into_element();
                    }
                    if !h.has_bot {
                        return view().into_element();
                    }
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink_0()
                        .child(chrome_button(Icon::Settings, "Bot Settings", move |_| {
                            if h.drawer_open {
                                ui.chats.drawer_open.set(false);
                            } else {
                                state::open_drawer(ui, DrawerTab::General);
                            }
                        }))
                        .into_element()
                })),
        )
}

pub fn screen(ui: Ui) -> impl IntoElement {
    view()
        .relative()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .child(
            view()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .flex_row()
                .child(
                    view()
                        .flex_1()
                        .min_h(px(0.))
                        .min_w(px(0.))
                        .overflow_hidden()
                        .flex_col()
                        .bg(BACKGROUND)
                        .child(needs_you_strip(ui))
                        .child(super::message_view::message_feed(ui))
                        .child(super::composer_view::composer(ui)),
                )
                .child({
                    let open = computed(move || ui.chats.drawer_open.get());
                    let presence = canban_ui_kit::motion::Presence::new(open);
                    when(
                        move || presence.mounted.get(),
                        move || super::bot_drawer::bot_drawer(ui, presence),
                    )
                }),
        )
        .child(when(
            move || ui.chats.popovers.rename_conv_open.get(),
            move || rename_conversation_modal(ui),
        ))
}

#[derive(Clone, PartialEq)]
struct NeedsYouStripModel {
    open_actions: Vec<PendingAction>,
    resolved_actions: Vec<PendingAction>,
}

fn needs_you_strip(ui: Ui) -> impl IntoElement {
    let seen_open_ids: Stored<BTreeSet<String>> = stored(BTreeSet::new());
    let strip = computed(move || {
        let _ = ui.chats.epoch.get();
        let thread_id = ui.chats.selected_thread.get();
        ui.snapshot.with(|snap| {
            let thread_summary = snap.chat_threads.iter().find(|t| t.id == thread_id);
            let is_conversation = thread_summary.is_some_and(|t| t.owner.is_conversation());
            let is_autopilot =
                crate::autopilot::is_autopilot_thread(&thread_id, thread_summary.map(|t| &t.owner));
            let bot = state::bot_for_thread(snap, &thread_id);
            let thread_host = bot
                .as_ref()
                .map(|b| snap.host_of(&b.id))
                .unwrap_or_else(|| snap.host_of(&thread_id));
            let is_main = !is_conversation
                && !is_autopilot
                && (state::is_main_thread_id(&thread_id)
                    || bot.as_ref().is_some_and(state::is_main_bot));
            let mut open_actions = Vec::new();
            let mut resolved_actions = Vec::new();
            for act in &snap.pending_actions {
                let belongs = if is_main {
                    state::pending_action_host(snap, act) == thread_host
                } else {
                    act.thread_id == thread_id
                };
                if !belongs {
                    continue;
                }
                if state::is_visible_pending_action(snap, act) {
                    seen_open_ids.with(|s| {
                        s.insert(act.id.clone());
                    });
                    open_actions.push(act.clone());
                } else if act.status != PendingActionStatus::Open
                    && seen_open_ids.with(|s| s.contains(&act.id))
                {
                    resolved_actions.push(act.clone());
                }
            }
            NeedsYouStripModel {
                open_actions,
                resolved_actions,
            }
        })
    });

    dynamic(move || {
        let m = strip.get();
        if m.open_actions.is_empty() && m.resolved_actions.is_empty() {
            return view().into_element();
        }
        let collapsed = ui.chats.popovers.needs_you_collapsed.get();
        let open_count = m.open_actions.len();

        let header =
            view()
                .w_full()
                .max_w(px(FEED_MAX_WIDTH))
                .px_5()
                .py_1p5()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    press_target()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .on_press(move |_: &()| {
                            ui.chats.popovers.needs_you_collapsed.update(|c| *c = !*c);
                        })
                        .child(
                            muted(if collapsed { "▸" } else { "▾" })
                                .text_size(px(11.5))
                                .flex_shrink_0(),
                        )
                        .child(status_dot(if open_count > 0 { ATTENTION } else { SUCCESS }))
                        .child(
                            label(if open_count > 0 {
                                format!("Needs You ({open_count})")
                            } else {
                                "Needs You".to_owned()
                            })
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(12.))
                            .text_color(if open_count > 0 { TEXT } else { MUTED }),
                        ),
                )
                .children((open_count == 0).then(|| {
                    compact_action("×", Variant::Quiet, move |_| {
                        seen_open_ids.with(|s| s.clear());
                        ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
                    })
                    .accessibility_label(|| Some("Dismiss Needs You banner".into()))
                }));

        let mut bar = view()
            .w_full()
            .flex_shrink_0()
            .bg(SURFACE)
            .border_b_1()
            .border_color(BORDER)
            .items_center()
            .child(header);

        if !collapsed {
            let mut list = view().w_full().max_w(px(FEED_MAX_WIDTH)).px_5().pb_2();
            for act in m.open_actions {
                list = list.child(render_strip_open_action(ui, act));
            }
            for act in m.resolved_actions {
                list = list.child(render_resolved_action_line(
                    ui,
                    &act.title,
                    act.resource_ref,
                ));
            }
            bar = bar.child(list);
        }

        bar.into_element()
    })
}

fn render_strip_open_action(ui: Ui, act: PendingAction) -> impl IntoElement {
    let banner = super::presenters::build_pending_action_banner_vm(
        &act,
        ActionCardOption {
            id: "reject".into(),
            label: "Reject".into(),
            style: Some("quiet".into()),
        },
    );
    let action_id = act.id.clone();

    let mut actions_row = view().flex_row().items_center().gap_1().flex_shrink_0();
    if let Some(res) = act.resource_ref.clone() {
        actions_row = actions_row.child(compact_action("Open", Variant::Quiet, move |_| {
            state::open_resource_ref(ui, &res);
        }));
    }
    for opt in banner.options {
        let aid = action_id.clone();
        let aid_busy = action_id.clone();
        let opt_id = opt.id.clone();
        let opt_label = opt.label.clone();
        let variant = super::parts::action_option_variant(&opt);
        actions_row = actions_row.child(
            compact_action(opt.label.clone(), variant, move |_| {
                state::resolve_action(ui, aid.clone(), opt_id.clone(), opt_label.clone());
            })
            .disabled(move || {
                ui.chats
                    .actions_and_folds
                    .resolving_actions
                    .with(|s| s.contains(&aid_busy))
            }),
        );
    }

    view()
        .w_full()
        .py_1p5()
        .border_t_1()
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .min_w(px(0.))
                .flex_1()
                .overflow_hidden()
                .children(banner.pairing_platform.map(|plat| {
                    icon_tinted(channel_platform_icon(plat), ACCENT)
                        .w(px(13.))
                        .h(px(13.))
                        .flex_shrink_0()
                }))
                .child(
                    label(banner.display_title)
                        .font_weight(FontWeight::MEDIUM)
                        .text_size(px(12.5))
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                )
                .children(banner.host_offline.then(|| {
                    view()
                        .flex_shrink_0()
                        .child(status("Offline", Tone::Neutral))
                })),
        )
        .child(actions_row)
}

fn render_resolved_action_line(
    ui: Ui,
    title: &str,
    resource_ref: Option<canban_types::ResourceRef>,
) -> impl IntoElement {
    view()
        .w_full()
        .py_1()
        .border_t_1()
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .min_w(px(0.))
                .flex_1()
                .overflow_hidden()
                .child(
                    text("✓")
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(SUCCESS)
                        .flex_shrink_0(),
                )
                .child(
                    muted(crate::tool_display::clean_action_card_title(title))
                        .text_size(px(12.))
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        )
        .children(resource_ref.map(|res| {
            view()
                .flex_shrink_0()
                .child(compact_action("Open", Variant::Quiet, move |_| {
                    state::open_resource_ref(ui, &res);
                }))
        }))
}

fn rename_conversation_modal(ui: Ui) -> impl IntoElement {
    let close = move || state::close_rename_conversation(ui);
    on_key_with(
        "escape",
        KeyOptions {
            when: nsh_core::keymap::When::Always,
            over_focused: nsh_core::keymap::OverFocused::Always,
            ..Default::default()
        },
        move |_| state::close_rename_conversation(ui),
    );
    let save = move || {
        let tid = ui.chats.popovers.rename_conv_thread_id.get_untracked();
        let title = ui.chats.popovers.rename_conv_title.get_untracked();
        if !tid.is_empty() && !title.trim().is_empty() {
            state::update_conversation(ui, tid, Some(title), None, None, None);
        }
    };

    nsh_base::dialog()
        .animation(canban_ui_kit::motion::modal)
        .close_on_escape(true)
        .close_on_backdrop_press(true)
        .on_cancel(close)
        .child(
            view()
                .flex_1()
                .min_h(px(0.))
                .p_5()
                .bg(rgba(0x00000055))
                .items_center()
                .justify_center()
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .on_press(close)
                        .label("Dismiss rename conversation dialog"),
                )
                .child(
                    view()
                        .relative()
                        .w(px(380.))
                        .max_w(Percentage(0.92))
                        .bg(SURFACE)
                        .border_1()
                        .border_color(BORDER)
                        .rounded(px(RADIUS))
                        .overflow_hidden()
                        .flex_col()
                        .child(
                            view()
                                .h(px(42.))
                                .px_4()
                                .flex_shrink_0()
                                .border_b_1()
                                .border_color(BORDER)
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    label("Rename conversation")
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_size(px(13.5)),
                                )
                                .child(chrome_button(Icon::Close, "Close", move |_| {
                                    state::close_rename_conversation(ui);
                                })),
                        )
                        .child(view().p_4().gap_2().child(bound_field(
                            move || ui.chats.popovers.rename_conv_title.get(),
                            move |v| ui.chats.popovers.rename_conv_title.set(v.to_owned()),
                            "Conversation title",
                        )))
                        .child(
                            view()
                                .px_4()
                                .py_3()
                                .flex_shrink_0()
                                .border_t_1()
                                .border_color(BORDER)
                                .flex_row()
                                .items_center()
                                .justify_end()
                                .gap_2()
                                .child(compact_action("Cancel", Variant::Quiet, move |_| {
                                    state::close_rename_conversation(ui);
                                }))
                                .child(
                                    compact_action("Save", Variant::Primary, move |_| save())
                                        .disabled(move || {
                                            ui.chats
                                                .popovers
                                                .rename_conv_title
                                                .with(|t| t.trim().is_empty())
                                        }),
                                ),
                        ),
                ),
        )
}
