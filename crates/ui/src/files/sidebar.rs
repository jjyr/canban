//! Unified window-owned collapsible right workbench: `[Board | Diff | Files | >_]`.
//!
//! Owns the single `canban_ui_kit::split::horizontal_group` split and deterministic `Cmd+J`
//! focus handoff between the active chat composer (`sidebar_focused = false`) and the pure
//! human auxiliary shell PTY (`sidebar_focused = true`).
use super::*;
use crate::presenter::dispatch_complete;
use nsh_core::element::desktop::{MenuItem, popup_menu};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkbenchTab {
    Board,
    Diff,
    #[default]
    Files,
    Shell,
}

impl WorkbenchTab {
    pub const ALL: [Self; 4] = [Self::Board, Self::Diff, Self::Files, Self::Shell];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Board => "Tasks",
            Self::Diff => "Diff",
            Self::Files => "Files",
            Self::Shell => ">_",
        }
    }
}

pub fn is_open(ui: Ui) -> bool {
    ui.files.sidebar_open.get_untracked()
}

pub fn active_tab(ui: Ui) -> WorkbenchTab {
    ui.files.workbench_tab.get_untracked()
}

pub fn active_worktree_path(ui: Ui) -> Option<String> {
    ui.files
        .workbench_worktree
        .get_untracked()
        .map(|wt| wt.worktree_path)
}

pub fn pending_diff_file(ui: Ui) -> Option<String> {
    ui.files.workbench_diff_file.get_untracked()
}

pub fn toggle(ui: Ui) {
    let open = !ui.files.sidebar_open.get_untracked();
    if open {
        let pane = ui.focused_pane();
        let on_card_chat = pane.page.get_untracked() == "chats" && {
            let tid = pane.chats.selected_thread.get_untracked();
            ui.snapshot.with_untracked(|s| {
                let Some(card) = crate::chats::state::card_for_thread(s, &tid) else {
                    return false;
                };
                if let Some(opt) = card_worktree_option_in_snapshot(s, &card.project_id, &card.id) {
                    let _ = ui
                        .files
                        .workbench_worktree
                        .try_set(Some(WorkbenchWorktreeTarget {
                            project_id: opt.project_id,
                            worktree_path: opt.worktree_path,
                            branch: opt.branch,
                        }));
                }
                true
            })
        };
        if on_card_chat {
            open_tab(ui, WorkbenchTab::Board);
        } else {
            open_tab(ui, ui.files.workbench_tab.get_untracked());
        }
    } else {
        close(ui);
    }
}

pub fn open_tab(ui: Ui, tab: WorkbenchTab) {
    batch(move || {
        // Mutual exclusion: opening right Workbench closes Bot Drawer.
        ui.chats.drawer_open.set(false);
        ui.focused_pane().chats.drawer_open.set(false);
        ui.chats.orchestration.close();
        ui.focused_pane().chats.orchestration.close();
        if tab == WorkbenchTab::Diff {
            ui.files.workbench_diff_file.set(None);
        }
        ui.files.workbench_tab.set(tab);
        ui.files.sidebar_open.set(true);
        ui.files.sidebar_focused.set(true);
        if tab == WorkbenchTab::Shell {
            ui.terminal_focus.update(|n| *n = n.wrapping_add(1));
        }
    });
}

pub fn open_diff_file(ui: Ui, path: String) {
    batch(move || {
        open_tab(ui, WorkbenchTab::Diff);
        ui.files.workbench_diff_file.set(Some(path));
    });
}

pub fn open_worktree_tab(ui: Ui, target: WorkbenchWorktreeTarget, tab: WorkbenchTab) {
    let target_project = target.project_id;
    batch(move || {
        ui.chats.drawer_open.set(false);
        ui.focused_pane().chats.drawer_open.set(false);
        ui.chats.orchestration.close();
        ui.focused_pane().chats.orchestration.close();
        if !target_project.is_empty() {
            ui.files.workbench_project.set(Some(target_project));
        }
        // Keep Files | Diff | >_ Shell consistently Project-level (never bound to Card worktrees).
        ui.files.workbench_worktree.set(None);
        ui.files.workbench_tab.set(tab);
        ui.files.sidebar_open.set(true);
        ui.files.sidebar_focused.set(true);
        if tab == WorkbenchTab::Shell {
            ui.terminal_focus.update(|n| *n = n.wrapping_add(1));
        }
    });
}

pub fn close(ui: Ui) {
    batch(move || {
        ui.files.sidebar_open.set(false);
        ui.files.sidebar_focused.set(false);
        ui.files.open_epoch.update(|epoch| *epoch += 1);
        let focused = ui.focused_pane();
        match focused.page.get_untracked().as_str() {
            "chats" => {
                focused
                    .chats
                    .composer_focus
                    .update(|n| *n = n.wrapping_add(1));
            }
            "card" => {
                focused.editor_focus.update(|n| *n = n.wrapping_add(1));
            }
            _ => {}
        }
    });
}

/// Deterministic `Cmd+J` toggle for the auxiliary shell `[>_]` tab:
/// - Opening focuses the shell (`sidebar_focused = true`, bumps `terminal_focus`).
/// - Closing restores focus to the active chat composer (`sidebar_focused = false`).
pub(crate) fn toggle_shell(ui: Ui) {
    let open = ui.files.sidebar_open.get_untracked();
    let tab = ui.files.workbench_tab.get_untracked();
    if open && tab == WorkbenchTab::Shell {
        close(ui);
    } else {
        open_tab(ui, WorkbenchTab::Shell);
    }
}

pub(crate) fn button(ui: Ui) -> impl IntoElement {
    chrome_button(
        Icon::Sidebar,
        format!(
            "Toggle Workbench · {}",
            crate::commands::shortcuts::CARD_TERMINAL_DISPLAY
        ),
        move |_| toggle(ui),
    )
}

pub(super) fn picker(ui: Ui) {
    let target = ui.focused_pane();
    show_picker(target);
    if let Some(pid) = resolved_project_id_untracked(ui)
        && let Some((host, dir, name)) = ui.snapshot.with_untracked(|s| {
            s.projects.iter().find(|p| p.id == pid).map(|p| {
                (
                    s.project_host(&p.id).to_owned(),
                    p.directory.clone(),
                    p.name.clone(),
                )
            })
        })
    {
        if let Some(wt) = active_worktree_for_project_untracked(ui, &pid) {
            let scope_label = if wt.branch.is_empty() {
                format!("{name} · Worktree")
            } else {
                format!("{name} · {}", wt.branch)
            };
            target
                .files
                .scope
                .set(Some(make_scope(host, wt.worktree_path, scope_label)));
        } else {
            target.files.scope.set(Some(make_scope(host, dir, name)));
        }
        return;
    }
    if let Some(scope) = ui.files.selected.with_untracked(|key| {
        ui.files.docs.with_untracked(|docs| {
            key.as_ref()
                .and_then(|key| docs.get(key))
                .map(|doc| doc.scope.clone())
        })
    }) {
        target.files.scope.set(Some(scope));
    }
}

pub(crate) fn workspace(ui: Ui, main: impl IntoElement) -> impl IntoElement {
    const MIN_WORKBENCH: f32 = 280.;
    let total = signal(0_f32);
    let preferred = signal(None::<f32>);
    let open = ui.files.sidebar_open;
    let mounted = signal(false);
    effect(move || {
        if open.get() && total.get() > 0. && preferred.get_untracked().is_none() {
            mounted.set(true);
            preferred.set(Some((total.get() / 3.).max(360.)));
        } else if open.get() && !mounted.get_untracked() {
            mounted.set(true);
        }
    });
    let min_workbench = move || {
        if open.get() {
            MIN_WORKBENCH.min(total.get() / 2.)
        } else {
            0.
        }
    };
    let max_workbench = move || {
        if !open.get() {
            return 0.;
        }
        let min_main = 376.;
        (total.get() - min_main).max(min_workbench())
    };
    let width = move || {
        px(preferred
            .get()
            .unwrap_or(380.)
            .clamp(min_workbench(), max_workbench()))
    };
    let workbench_ref = element_ref();
    workbench_ref.on_focus_in(move || ui.files.sidebar_focused.set(true));
    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .overflow_hidden()
        .on_layout(move |bounds: &Bounds<Points>| {
            let next = bounds.size.width.0;
            if (total.get_untracked() - next).abs() > 0.5 {
                total.set(next);
            }
        })
        .child(
            canban_ui_kit::split::horizontal_group("Resize Workbench")
                .disabled(move || !open.get())
                .handle_class(move || {
                    Some(SharedString::from(if open.get() {
                        canban_ui_kit::split::HANDLE_CLASS
                    } else {
                        "w-0"
                    }))
                })
                .on_resize(move |sizes: &Vec<Points>| {
                    if open.get_untracked()
                        && let Some(size) = sizes.last()
                    {
                        preferred.set(Some(size.0));
                    }
                })
                .child(
                    nsh_base::resizable_panel()
                        .size(move || px(total.get()) - width())
                        .min_size(move || px(total.get() - max_workbench()))
                        .child(
                            view()
                                .flex_1()
                                .min_w(px(0.))
                                .min_h(px(0.))
                                .overflow_hidden()
                                .child(main),
                        ),
                )
                .child(
                    nsh_base::resizable_panel()
                        .size(width)
                        .min_size(move || px(min_workbench()))
                        .max_size(move || px(max_workbench()))
                        .fixed(move || !open.get())
                        .child(
                            view()
                                .element_ref(&workbench_ref)
                                .flex_1()
                                .min_w(px(0.))
                                .min_h(px(0.))
                                .overflow_hidden()
                                .style_when(move || !open.get(), |s| s.hidden())
                                .accessibility_elements_hidden(move || !open.get())
                                .on_press_down(move || ui.files.sidebar_focused.set(true))
                                .bg(BACKGROUND)
                                .child(when(move || mounted.get(), move || workbench_panel(ui))),
                        ),
                ),
        )
}

pub fn workbench_panel(ui: Ui) -> impl IntoElement {
    let drilled_chat_card = signal(None::<String>);
    let chat_list_override = signal(false);
    let last_chat_thread = stored(ui.focused_pane().chats.selected_thread.get_untracked());
    effect(move || {
        let pane = ui.focused_pane();
        let tid = pane.chats.selected_thread.get();
        let prev = last_chat_thread.replace(tid.clone());
        if prev != tid {
            drilled_chat_card.set(None);
            chat_list_override.set(false);
        }
    });

    let focused_task = computed(move || {
        let pane = ui.focused_pane();
        let page = pane.page.get();
        let candidate = if page == "chats" {
            if let Some(drilled) = drilled_chat_card.get() {
                Some(drilled)
            } else if chat_list_override.get() {
                None
            } else {
                let tid = pane.chats.selected_thread.get();
                ui.snapshot
                    .with(|s| crate::chats::state::card_for_thread(s, &tid).map(|c| c.id.clone()))
            }
        } else {
            let cid = pane.card.get();
            (!cid.is_empty()).then_some(cid)
        };
        candidate.filter(|cid| {
            ui.snapshot.with(|s| {
                s.cards
                    .iter()
                    .any(|c| c.id == *cid && c.removed_at.is_none())
            })
        })
    });

    let last_chat_worktree_thread = stored(String::new());
    effect(move || {
        let pane = ui.focused_pane();
        let page = pane.page.get();
        let active_card_id = active_context_card_id(ui);
        let active_pid = if page == "chats" {
            let tid = pane.chats.selected_thread.get();
            let scoped = ui
                .snapshot
                .with(|s| crate::chats::state::thread_scope_project_id(s, &tid));
            if scoped.is_some() && ui.files.workbench_project.get_untracked().is_some() {
                let _ = ui.files.workbench_project.try_set(None);
            }
            if last_chat_worktree_thread.replace(tid.clone()) != tid
                && let (Some(pid), Some(cid)) = (scoped.as_deref(), active_card_id.as_deref())
            {
                let wt = ui.snapshot.with_untracked(|s| {
                    card_worktree_option_in_snapshot(s, pid, cid).map(|opt| {
                        WorkbenchWorktreeTarget {
                            project_id: opt.project_id,
                            worktree_path: opt.worktree_path,
                            branch: opt.branch,
                        }
                    })
                });
                if wt.is_some() {
                    let _ = ui.files.workbench_worktree.try_set(wt);
                }
            }
            scoped.or_else(|| ui.files.workbench_project.get())
        } else {
            last_chat_worktree_thread.replace(String::new());
            let active = pane.project.get();
            (!active.is_empty()).then_some(active)
        };
        if let Some(wt) = ui.files.workbench_worktree.get() {
            let still_valid = active_card_id.as_deref().is_some_and(|cid| {
                active_pid.as_deref() == Some(wt.project_id.as_str())
                    && ui.snapshot.with(|s| {
                        card_worktree_option_in_snapshot(s, &wt.project_id, cid)
                            .is_some_and(|opt| opt.worktree_path == wt.worktree_path)
                    })
            });
            if !still_valid {
                let _ = ui.files.workbench_worktree.try_set(None);
            }
        }
    });

    let tab = computed(move || ui.files.workbench_tab.get());
    let on_chats = computed(move || ui.focused_pane().page.get() == "chats");
    let has_focused_task = computed(move || focused_task.get().is_some());
    let active_checkout = computed(move || resolve_workbench_checkout(ui));
    let git_status = signal(None::<(String, WorkbenchGitStatus)>);
    let git_fetch_ticket = signal(0_u64);

    let timeline_loaded_for = stored(String::new());
    effect(move || {
        let open = ui.files.sidebar_open.get();
        let cur_tab = tab.get();
        if !open || cur_tab != WorkbenchTab::Board {
            return;
        }
        if let Some(cid) = focused_task.get()
            && timeline_loaded_for.replace(cid.clone()) != cid
        {
            ui.focused_pane().ensure_card_timeline(cid);
        }
    });

    effect(move || {
        let open = ui.files.sidebar_open.get();
        let cur_tab = tab.get();
        let chats_mode = on_chats.get();
        let task_focused = has_focused_task.get();
        let _rev = ui.files.workbench_git_revision.get();
        let _summary_rev = ui.review_state.summary_revision.get();
        let checkout = active_checkout.get();
        let ticket = git_fetch_ticket.get_untracked().wrapping_add(1);
        git_fetch_ticket.set(ticket);
        if !open || (cur_tab == WorkbenchTab::Board && (chats_mode || task_focused)) {
            return;
        }
        let Some(target) = checkout else {
            let _ = git_status.try_set(None);
            return;
        };
        fetch_checkout_git_status(ui, target, git_status, git_fetch_ticket, ticket);
    });

    let tabs = dynamic(move || {
        let task_focused = has_focused_task.get();
        let mut row = view().flex_row().items_center().gap_1();
        for item in WorkbenchTab::ALL {
            let title = if item == WorkbenchTab::Board {
                if task_focused { "Task" } else { "Tasks" }
            } else {
                item.label()
            };
            row = row.child(compact_segment(
                title,
                None,
                move || tab.get() == item,
                move |_| open_tab(ui, item),
            ));
        }
        row.into_element()
    });

    let shell_mounted = signal(tab.get_untracked() == WorkbenchTab::Shell);
    effect(move || {
        if tab.get() == WorkbenchTab::Shell && !shell_mounted.get_untracked() {
            shell_mounted.set(true);
        }
    });

    view()
        .flex_1()
        .w_full()
        .min_w(px(0.))
        .min_h(px(0.))
        .overflow_hidden()
        .flex_col()
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .h(px(42.))
                .px_2()
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .border_b_1()
                .border_color(BORDER)
                .child(tabs)
                .child(chrome_button(Icon::Close, "Close Workbench", move |_| {
                    close(ui)
                })),
        )
        .child(workbench_context_and_git_header(
            ui,
            active_checkout,
            git_status,
            tab,
            on_chats,
            has_focused_task,
        ))
        .child(
            view()
                .flex_1()
                .w_full()
                .min_w(px(0.))
                .min_h(px(0.))
                .overflow_hidden()
                .flex_col()
                .style_when(move || tab.get() == WorkbenchTab::Shell, |s| s.hidden())
                .accessibility_elements_hidden(move || tab.get() == WorkbenchTab::Shell)
                .child(dynamic(move || match tab.get() {
                    WorkbenchTab::Board => {
                        workbench_board(ui, focused_task, drilled_chat_card, chat_list_override)
                            .into_element()
                    }
                    WorkbenchTab::Diff => workbench_diff(ui).into_element(),
                    WorkbenchTab::Files => workbench_files(ui).into_element(),
                    WorkbenchTab::Shell => view().into_element(),
                })),
        )
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .flex_col()
                .style_when(move || tab.get() != WorkbenchTab::Shell, |s| s.hidden())
                .accessibility_elements_hidden(move || tab.get() != WorkbenchTab::Shell)
                .child(when(
                    move || shell_mounted.get(),
                    move || workbench_shell(ui),
                )),
        )
}

#[derive(Clone, PartialEq, Eq)]
enum WorkbenchProjectContext {
    Locked {
        project_id: String,
        project_name: String,
    },
    Selected {
        project_id: String,
        project_name: String,
    },
    Unselected,
}

impl WorkbenchProjectContext {
    fn is_selected_override(&self) -> bool {
        matches!(self, Self::Selected { .. })
    }
}

pub(super) fn resolved_project_id_untracked(ui: Ui) -> Option<String> {
    let pane = ui.focused_pane();
    let page = pane.page.get_untracked();
    if page == "chats" {
        let tid = pane.chats.selected_thread.get_untracked();
        let scoped = ui
            .snapshot
            .with_untracked(|s| crate::chats::state::thread_scope_project_id(s, &tid));
        if let Some(pid) = scoped {
            return ui
                .snapshot
                .with_untracked(|s| s.projects.iter().any(|p| p.id == pid))
                .then_some(pid);
        }
        return ui.files.workbench_project.get_untracked().filter(|pid| {
            ui.snapshot
                .with_untracked(|s| s.projects.iter().any(|p| p.id == *pid))
        });
    }
    let active = pane.project.get_untracked();
    if !active.is_empty()
        && ui
            .snapshot
            .with_untracked(|s| s.projects.iter().any(|p| p.id == active))
    {
        Some(active)
    } else {
        None
    }
}

fn resolve_workbench_project(ui: Ui) -> WorkbenchProjectContext {
    let pane = ui.focused_pane();
    let page = pane.page.get();
    if page == "chats" {
        let tid = pane.chats.selected_thread.get();
        let scoped = ui
            .snapshot
            .with(|s| crate::chats::state::thread_scope_project_id(s, &tid));
        if let Some(pid) = scoped {
            let found = ui.snapshot.with(|s| {
                s.projects
                    .iter()
                    .any(|p| p.id == pid)
                    .then(|| s.project_display_name(&pid))
            });
            if let Some(project_name) = found {
                return WorkbenchProjectContext::Locked {
                    project_id: pid,
                    project_name,
                };
            }
            return WorkbenchProjectContext::Unselected;
        }
        if let Some(pid) = ui.files.workbench_project.get() {
            let found = ui.snapshot.with(|s| {
                s.projects
                    .iter()
                    .any(|p| p.id == pid)
                    .then(|| s.project_display_name(&pid))
            });
            if let Some(project_name) = found {
                return WorkbenchProjectContext::Selected {
                    project_id: pid,
                    project_name,
                };
            }
        }
        return WorkbenchProjectContext::Unselected;
    }
    let active = pane.project.get();
    if !active.is_empty() {
        let found = ui.snapshot.with(|s| {
            s.projects
                .iter()
                .any(|p| p.id == active)
                .then(|| s.project_display_name(&active))
        });
        if let Some(project_name) = found {
            return WorkbenchProjectContext::Locked {
                project_id: active,
                project_name,
            };
        }
    }
    WorkbenchProjectContext::Unselected
}

fn workbench_project_picker(ui: Ui) -> impl IntoElement {
    let projects = computed(move || {
        ui.snapshot.with(|s| {
            s.projects
                .iter()
                .map(|p| (p.id.clone(), s.project_display_name(&p.id)))
                .collect::<Vec<(String, String)>>()
        })
    });

    view()
        .flex_1()
        .w_full()
        .min_h(px(0.))
        .min_w(px(0.))
        .overflow_hidden()
        .flex_col()
        .child(
            view()
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(BORDER)
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    label("Projects")
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(12.5)),
                ),
        )
        .child(scroll().flex_1().min_h(px(0.)).child(dynamic(move || {
            let list = projects.get();
            if list.is_empty() {
                return view()
                    .p_5()
                    .items_center()
                    .child(muted("No projects").text_size(px(12.5)))
                    .into_element();
            }
            let mut col = view().px_2().py_1().gap_0();
            for (pid, name) in list {
                let pid_press = pid.clone();
                col = col.child(
                    press_target()
                        .w_full()
                        .px_2()
                        .py_2()
                        .border_b_1()
                        .border_color(BORDER)
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .on_press(move || {
                            let pid_next = pid_press.clone();
                            batch(move || {
                                let _ = ui.files.workbench_worktree.try_set(None);
                                let _ = ui.files.workbench_project.try_set(Some(pid_next));
                            });
                        })
                        .child(
                            icon_tinted(Icon::Folder, MUTED)
                                .w(px(13.))
                                .h(px(13.))
                                .flex_shrink_0(),
                        )
                        .child(label(name).text_size(px(12.5)).truncate().min_w(px(0.))),
                );
            }
            col.into_element()
        })))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskStatusTone {
    Accent,
    Success,
    Attention,
    Danger,
    Highlight,
    Muted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TaskStatusIcon {
    pub(crate) icon: Icon,
    pub(crate) tone: TaskStatusTone,
    pub(crate) tooltip: String,
}

fn active_task_bot_state(
    s: &canban_types::Snapshot,
    card_id: &str,
) -> Option<canban_types::AcpSessionState> {
    let expected = canban_types::resource_thread_id("card", card_id);
    let ctid = s
        .chat_threads
        .iter()
        .find(|t| {
            t.id == expected || (t.owner.owner_kind() == "card" && t.owner.owner_id() == card_id)
        })
        .map(|t| t.id.as_str())
        .unwrap_or(expected.as_str());
    s.acp_sessions
        .iter()
        .find(|a| a.thread_id == ctid && a.state.is_active())
        .map(|a| a.state)
        .or_else(|| {
            s.chat_threads
                .iter()
                .find(|t| t.id == ctid)
                .and_then(|t| t.active_acp_state)
                .filter(|st| st.is_active())
        })
}

pub(crate) fn task_status_icon(
    s: &canban_types::Snapshot,
    card: &canban_types::Card,
    ui_merging: bool,
) -> Option<TaskStatusIcon> {
    if card.resolved() {
        return Some(TaskStatusIcon {
            icon: Icon::Check,
            tone: TaskStatusTone::Success,
            tooltip: "Resolved".into(),
        });
    }

    // 1. Conflict / Merge failed / Workflow failed / Agent failed
    if let Some(att) = card
        .attention
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
    {
        let lower = att.to_ascii_lowercase();
        let is_failure = lower.contains("conflict")
            || lower.contains("fail")
            || lower.contains("error")
            || lower.contains("merge");
        if is_failure {
            return Some(TaskStatusIcon {
                icon: Icon::TriangleAlert,
                tone: TaskStatusTone::Danger,
                tooltip: att.to_owned(),
            });
        }
    }
    if s.workflow_runs
        .iter()
        .any(|r| r.card_id.as_deref() == Some(card.id.as_str()) && r.state == "failed")
    {
        return Some(TaskStatusIcon {
            icon: Icon::TriangleAlert,
            tone: TaskStatusTone::Danger,
            tooltip: "Workflow failed".into(),
        });
    }
    let mut latest_agents = std::collections::BTreeMap::new();
    for attempt in s
        .terminals
        .iter()
        .filter_map(|t| t.agent.as_ref())
        .filter(|a| a.card_id == card.id && a.stage == card.stage)
    {
        let prev: Option<&&canban_types::AgentRun> = latest_agents.get(&attempt.profile.id);
        if prev.is_none_or(|a| a.updated_at <= attempt.updated_at) {
            latest_agents.insert(attempt.profile.id.clone(), attempt);
        }
    }
    if let Some(failed) = latest_agents.values().find(|a| a.state == "failed") {
        return Some(TaskStatusIcon {
            icon: Icon::TriangleAlert,
            tone: TaskStatusTone::Danger,
            tooltip: format!("@{} failed", failed.profile.id),
        });
    }

    // 2. Blocked / Needs approval / Needs attention
    let tb_state = active_task_bot_state(s, &card.id);
    if matches!(
        tb_state,
        Some(canban_types::AcpSessionState::WaitingPermission)
    ) {
        return Some(TaskStatusIcon {
            icon: Icon::ShieldAlert,
            tone: TaskStatusTone::Attention,
            tooltip: "Blocked · Needs approval".into(),
        });
    }
    let live_terminals = crate::components::activity::running_agents(s, card);
    if live_terminals
        .iter()
        .any(|t| matches!(t.herdr_status(), canban_types::HerdrStatus::Blocked))
    {
        return Some(TaskStatusIcon {
            icon: Icon::ShieldAlert,
            tone: TaskStatusTone::Attention,
            tooltip: "Blocked".into(),
        });
    }
    if let Some(ref gate) = card.human_gate {
        let is_review = card.stage == "review";
        let tip = if !gate.reason.trim().is_empty() {
            if is_review {
                format!("Review · {}", gate.reason.trim())
            } else {
                format!("Blocked · {}", gate.reason.trim())
            }
        } else if is_review {
            "Needs review".into()
        } else {
            "Blocked · Needs attention".into()
        };
        return Some(TaskStatusIcon {
            icon: if is_review {
                Icon::Eye
            } else {
                Icon::ShieldAlert
            },
            tone: TaskStatusTone::Attention,
            tooltip: tip,
        });
    }
    if let Some(att) = card
        .attention
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
    {
        return Some(TaskStatusIcon {
            icon: Icon::TriangleAlert,
            tone: TaskStatusTone::Attention,
            tooltip: att.to_owned(),
        });
    }

    // 3. Running (Merging / Active Task Bot / Running script / Active Agent)
    let queue = s.merge_queue_status(&card.id);
    if card.active()
        && let Some((batch, _, _)) = s.active_merge_batch_for_card(&card.id)
    {
        let (icon, tip) = match batch.state.as_str() {
            "queued" => (Icon::Clock, "Batch queued".to_owned()),
            "testing" => (Icon::GitMerge, "Testing merge batch".to_owned()),
            "running" => (Icon::GitMerge, format!("Merging (@{})", batch.profile_id)),
            _ => (Icon::GitMerge, "Merging".to_owned()),
        };
        return Some(TaskStatusIcon {
            icon,
            tone: TaskStatusTone::Accent,
            tooltip: tip,
        });
    }
    let merging = ui_merging
        || queue.is_some_and(|(pos, _, head)| {
            pos == 1 && head.state == "waiting_delivery" && head.queue_pause_reason().is_none()
        })
        || s.workflow_runs.iter().any(|r| {
            r.card_id.as_deref() == Some(card.id.as_str())
                && r.state == "waiting_delivery"
                && r.queue_pause_reason().is_none()
        });
    if card.active() && merging {
        return Some(TaskStatusIcon {
            icon: Icon::GitMerge,
            tone: TaskStatusTone::Accent,
            tooltip: "Merging".into(),
        });
    }
    if let Some(st) = tb_state {
        let tip = match st {
            canban_types::AcpSessionState::Starting => "Starting",
            _ => "Running",
        };
        return Some(TaskStatusIcon {
            icon: Icon::Zap,
            tone: TaskStatusTone::Accent,
            tooltip: tip.into(),
        });
    }
    if !live_terminals.is_empty() {
        return Some(TaskStatusIcon {
            icon: Icon::Zap,
            tone: TaskStatusTone::Accent,
            tooltip: "Running".into(),
        });
    }
    if card.active()
        && s.workflow_runs.iter().any(|r| {
            r.card_id.as_deref() == Some(card.id.as_str())
                && r.active()
                && r.state == "waiting_script"
        })
    {
        return Some(TaskStatusIcon {
            icon: Icon::Zap,
            tone: TaskStatusTone::Accent,
            tooltip: "Running script".into(),
        });
    }

    // 4. Waiting / Queued
    if card.active()
        && !card.hold_auto_merge
        && let Some((pos, _, head)) = queue
    {
        if pos == 1 && head.state == "waiting_delivery" && head.queue_pause_reason().is_some() {
            return Some(TaskStatusIcon {
                icon: Icon::Clock,
                tone: TaskStatusTone::Attention,
                tooltip: "Queue waiting".into(),
            });
        } else if pos > 1 {
            return Some(TaskStatusIcon {
                icon: Icon::Clock,
                tone: TaskStatusTone::Muted,
                tooltip: format!("Queued (#{pos})"),
            });
        }
    }
    if card.hold_auto_merge {
        return Some(TaskStatusIcon {
            icon: Icon::CirclePause,
            tone: TaskStatusTone::Muted,
            tooltip: "Merge held".into(),
        });
    }
    if card.active()
        && s.workflow_runs
            .iter()
            .any(|r| r.card_id.as_deref() == Some(card.id.as_str()) && r.active())
    {
        return Some(TaskStatusIcon {
            icon: Icon::Clock,
            tone: TaskStatusTone::Muted,
            tooltip: "Waiting".into(),
        });
    }

    // 5. Review stage
    if card.stage == "review" {
        return Some(TaskStatusIcon {
            icon: Icon::Eye,
            tone: TaskStatusTone::Highlight,
            tooltip: "In review".into(),
        });
    }

    None
}

pub(crate) fn render_task_status_icon(status: TaskStatusIcon) -> View {
    let tip = status.tooltip.clone();
    let a11y = status.tooltip;
    let color = match status.tone {
        TaskStatusTone::Accent => ACCENT,
        TaskStatusTone::Success => SUCCESS,
        TaskStatusTone::Attention => ATTENTION,
        TaskStatusTone::Danger => DANGER,
        TaskStatusTone::Highlight => HIGHLIGHT,
        TaskStatusTone::Muted => MUTED,
    };
    view()
        .w(px(18.))
        .h(px(18.))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .label(a11y)
        .tooltip(hint_tooltip(tip).placement(Placement::Bottom))
        .child(icon_tinted(status.icon, color).w(px(13.)).h(px(13.)))
}

fn compact_icon_button(ic: Icon, tip: &'static str, on_press: impl Fn() + 'static) -> View {
    view()
        .flex_shrink_0()
        .tooltip(hint_tooltip(tip).placement(Placement::Bottom))
        .child(
            press_target()
                .w(px(26.))
                .h(px(26.))
                .items_center()
                .justify_center()
                .rounded(px(5.))
                .bg(CLEAR)
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .accessibility_label(tip)
                .on_press(on_press)
                .child(icon_tinted(ic, MUTED).w(px(13.5)).h(px(13.5))),
        )
}

#[derive(Clone, PartialEq, Eq)]
struct MiniCardRow {
    id: String,
    number: u64,
    title: String,
    status_icon: Option<TaskStatusIcon>,
}

#[derive(Clone, PartialEq, Eq)]
struct MiniBoardModel {
    project_id: String,
    cards: Vec<MiniCardRow>,
}

#[derive(Clone, PartialEq, Eq)]
struct BotCardRow {
    id: String,
    project_id: String,
    project_name: String,
    number: u64,
    title: String,
    branch: Option<String>,
    pr_number: Option<u64>,
    task_bot_active: bool,
    status_icon: Option<TaskStatusIcon>,
}

#[derive(Clone, PartialEq, Eq)]
struct BotCardsModel {
    bot_name: String,
    project_id: Option<String>,
    cards: Vec<BotCardRow>,
}

fn workbench_bot_cards(ui: Ui, on_select_task: std::rc::Rc<dyn Fn(String)>) -> impl IntoElement {
    let model = computed(move || {
        let pane = ui.focused_pane();
        let tid = pane.chats.selected_thread.get();
        let linked_card_ids: std::collections::BTreeSet<String> =
            pane.chats.threads.with(|threads| {
                threads
                    .get(&tid)
                    .map(|st| {
                        st.messages
                            .iter()
                            .flat_map(|m| m.parts.iter())
                            .filter_map(|p| match p {
                                canban_types::ChatContentPart::RichEmbed(e) => e
                                    .resource_ref
                                    .as_ref()
                                    .filter(|r| r.kind == "card")
                                    .map(|r| r.id.clone())
                                    .or_else(|| {
                                        e.payload["card_id"]
                                            .as_str()
                                            .filter(|s| !s.is_empty())
                                            .map(str::to_owned)
                                    }),
                                canban_types::ChatContentPart::ActionCard(a) => a
                                    .resource_ref
                                    .as_ref()
                                    .filter(|r| r.kind == "card")
                                    .map(|r| r.id.clone()),
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            });
        ui.snapshot.with(|s| {
            let bot = s
                .chat_threads
                .iter()
                .find(|t| t.id == tid)
                .and_then(|t| match &t.owner {
                    canban_types::ThreadOwner::Bot { bot_id } => {
                        s.bots.iter().find(|b| b.id == *bot_id)
                    }
                    _ => None,
                });
            let bot_name = bot
                .map(|b| {
                    if b.name.trim().is_empty() {
                        format!("@{}", b.slug)
                    } else {
                        b.name.clone()
                    }
                })
                .unwrap_or_default();
            let scoped_pid = crate::chats::state::thread_scope_project_id(s, &tid);
            let bot_id = bot.map(|b| b.id.as_str()).unwrap_or("");
            let bot_slug = bot.map(|b| b.slug.as_str()).unwrap_or("");
            let is_main = bot.is_none_or(crate::chats::state::is_main_bot);

            let matches_bot =
                |c: &canban_types::Card, tb_state: Option<canban_types::AcpSessionState>| -> bool {
                    if let Some(ref pid) = scoped_pid
                        && c.project_id != *pid
                    {
                        return false;
                    }
                    if linked_card_ids.contains(&c.id) {
                        return true;
                    }
                    if !bot_id.is_empty()
                        && (c.created_by == bot_id
                            || c.created_by == bot_slug
                            || c.created_by == format!("bot:{bot_id}")
                            || c.created_by == format!("@{bot_slug}")
                            || c.assignee.as_deref() == Some(bot_slug)
                            || c.assignee.as_deref() == Some(bot_id))
                    {
                        return true;
                    }
                    (is_main || scoped_pid.is_some()) && tb_state.is_some()
                };

            let mut rows: Vec<BotCardRow> = s
                .cards
                .iter()
                .filter(|c| c.removed_at.is_none() && c.archived_at.is_none())
                .filter_map(|c| {
                    let tb = active_task_bot_state(s, &c.id);
                    if !matches_bot(c, tb) {
                        return None;
                    }
                    let ui_merging = ui.merging_cards.with(|ids| ids.contains(&c.id));
                    let status_icon = task_status_icon(s, c, ui_merging);
                    let branch = c
                        .branch
                        .clone()
                        .filter(|b| !b.trim().is_empty())
                        .or_else(|| {
                            c.workspace
                                .as_ref()
                                .and_then(|w| w.branch.clone())
                                .filter(|b| !b.trim().is_empty())
                        });
                    Some(BotCardRow {
                        id: c.id.clone(),
                        project_id: c.project_id.clone(),
                        project_name: s.project_display_name(&c.project_id),
                        number: c.number,
                        title: c.title.clone(),
                        branch,
                        pr_number: c.pull_request.as_ref().map(|pr| pr.number),
                        task_bot_active: tb.is_some(),
                        status_icon,
                    })
                })
                .collect();

            // Sort actively executing Task Bots first, then newest card number.
            rows.sort_by(|a, b| {
                b.task_bot_active
                    .cmp(&a.task_bot_active)
                    .then_with(|| b.number.cmp(&a.number))
            });
            rows.truncate(40);

            BotCardsModel {
                bot_name,
                project_id: scoped_pid,
                cards: rows,
            }
        })
    });

    view()
        .flex_1()
        .w_full()
        .min_h(px(0.))
        .min_w(px(0.))
        .overflow_hidden()
        .flex_col()
        .child(dynamic(move || {
            let m = model.get();
            let pid_open = m.project_id.clone();
            let header_title = if m.bot_name.is_empty() {
                "Tasks".to_owned()
            } else {
                format!("{} · Tasks", m.bot_name)
            };
            view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(BORDER)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    label(header_title)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(12.5))
                        .flex_1()
                        .truncate()
                        .min_w(px(0.)),
                )
                .children(pid_open.map(|pid| {
                    compact_icon_button(Icon::Board, "Open full board", move || {
                        let pane = ui.focused_pane();
                        pane.project.set(pid.clone());
                        pane.open_board();
                    })
                }))
                .into_element()
        }))
        .child(
            scroll()
                .flex_1()
                .w_full()
                .min_h(px(0.))
                .min_w(px(0.))
                .child(dynamic(move || {
                    let m = model.get();
                    if m.cards.is_empty() {
                        return view()
                            .w_full()
                            .min_w(px(0.))
                            .p_5()
                            .items_center()
                            .child(muted("No tasks").text_size(px(12.5)))
                            .into_element();
                    }
                    let show_project = m.project_id.is_none();
                    let mut list = view()
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .px_2()
                        .py_1()
                        .gap_0();
                    for card in m.cards {
                        let cid_open = card.id.clone();
                        let cid_btn = card.id.clone();
                        let cid_diff = card.id.clone();
                        let pid_diff = card.project_id.clone();
                        let has_changes = card.branch.is_some() || card.pr_number.is_some();

                        let mut meta_row = view()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .flex_row()
                            .items_center()
                            .gap_1p5();
                        if show_project && !card.project_name.is_empty() {
                            meta_row = meta_row.child(
                                muted(card.project_name)
                                    .text_size(px(11.))
                                    .truncate()
                                    .min_w(px(0.))
                                    .max_w(px(110.))
                                    .flex_shrink_0(),
                            );
                        }
                        if let Some(branch) = card.branch {
                            let branch_tip = branch.clone();
                            meta_row = meta_row.child(
                                muted(format!("⎇ {branch}"))
                                    .text_size(px(11.))
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .tooltip(hint_tooltip(branch_tip)),
                            );
                        }
                        if let Some(pr) = card.pr_number {
                            meta_row = meta_row.child(
                                muted(format!("PR #{pr}"))
                                    .text_size(px(11.))
                                    .flex_shrink_0(),
                            );
                        }

                        let status_icon_el = card.status_icon.map(render_task_status_icon);

                        let mut actions = view().flex_row().items_center().gap_1().flex_shrink_0();
                        if has_changes {
                            actions =
                                actions.child(compact_action("Diff", Variant::Quiet, move |_| {
                                    let pane = ui.focused_pane();
                                    pane.project.set(pid_diff.clone());
                                    crate::review::open_card(pane, &cid_diff);
                                }));
                        }
                        let on_select_btn = on_select_task.clone();
                        actions =
                            actions.child(compact_action("Task ↗", Variant::Quiet, move |_| {
                                on_select_btn(cid_btn.clone());
                            }));

                        let title_tip = card.title.clone();
                        let on_select_row = on_select_task.clone();
                        list = list.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .px_2()
                                .py_2()
                                .border_b_1()
                                .border_color(BORDER)
                                .gap_1()
                                .child(
                                    press_target()
                                        .w_full()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .rounded(px(4.))
                                        .hover(|s| s.bg(INSET))
                                        .focus(|s| s.border_1().border_color(ACCENT))
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .tooltip(hint_tooltip(title_tip))
                                        .on_press(move || {
                                            on_select_row(cid_open.clone());
                                        })
                                        .child(
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .min_w(px(0.))
                                                .flex_1()
                                                .overflow_hidden()
                                                .child(
                                                    muted(format!("#{}", card.number))
                                                        .text_size(px(11.5))
                                                        .tabular_nums()
                                                        .flex_shrink_0(),
                                                )
                                                .child(
                                                    label(card.title)
                                                        .text_size(px(12.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .flex_1()
                                                        .truncate()
                                                        .min_w(px(0.)),
                                                ),
                                        )
                                        .children(status_icon_el),
                                )
                                .child(
                                    view()
                                        .w_full()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(meta_row)
                                        .child(actions),
                                ),
                        );
                    }
                    list.into_element()
                })),
        )
}

fn workbench_board(
    ui: Ui,
    focused_task: Memo<Option<String>>,
    drilled_chat_card: Signal<Option<String>>,
    chat_list_override: Signal<bool>,
) -> impl IntoElement {
    let on_chats = computed(move || ui.focused_pane().page.get() == "chats");
    let ctx = computed(move || resolve_workbench_project(ui));

    view()
        .flex_1()
        .w_full()
        .min_h(px(0.))
        .min_w(px(0.))
        .overflow_hidden()
        .flex_col()
        .child(dynamic(move || {
            if let Some(cid) = focused_task.get() {
                let cid_expand = cid.clone();
                let on_back: std::rc::Rc<dyn Fn()> = std::rc::Rc::new(move || {
                    let pane = ui.focused_pane();
                    if pane.page.get_untracked() == "chats" {
                        batch(move || {
                            drilled_chat_card.set(None);
                            chat_list_override.set(true);
                        });
                    } else {
                        pane.card.set(String::new());
                    }
                });
                let on_expand: std::rc::Rc<dyn Fn()> = std::rc::Rc::new(move || {
                    let pane = ui.focused_pane();
                    let project_id = ui.snapshot.with_untracked(|s| {
                        s.cards
                            .iter()
                            .find(|c| c.id == cid_expand)
                            .map(|c| c.project_id.clone())
                    });
                    let cid_timeline = cid_expand.clone();
                    let cid_set = cid_expand.clone();
                    batch(move || {
                        if let Some(pid) = project_id {
                            pane.project.set(pid);
                        }
                        pane.card.set(cid_set);
                        pane.card_standalone.set(true);
                        pane.page.set("card".into());
                        close(ui);
                    });
                    pane.ensure_card_timeline(cid_timeline);
                });
                return untracked(|| {
                    crate::card::embedded_task_panel(ui, cid, Some(on_back), on_expand)
                        .into_element()
                });
            }
            if on_chats.get() {
                let on_select_task: std::rc::Rc<dyn Fn(String)> = std::rc::Rc::new(move |cid| {
                    let cid_timeline = cid.clone();
                    batch(move || {
                        chat_list_override.set(false);
                        drilled_chat_card.set(Some(cid));
                    });
                    ui.focused_pane().ensure_card_timeline(cid_timeline);
                });
                return workbench_bot_cards(ui, on_select_task).into_element();
            }
            match ctx.get() {
                WorkbenchProjectContext::Unselected => workbench_project_picker(ui).into_element(),
                c @ (WorkbenchProjectContext::Locked { .. }
                | WorkbenchProjectContext::Selected { .. }) => {
                    let pid = match c {
                        WorkbenchProjectContext::Locked { project_id, .. }
                        | WorkbenchProjectContext::Selected { project_id, .. } => project_id,
                        WorkbenchProjectContext::Unselected => unreachable!(),
                    };
                    let pid_for_cards = pid.clone();
                    let model = computed(move || {
                        let cards = ui.snapshot.with(|s| {
                            s.cards
                                .iter()
                                .filter(|c| {
                                    c.project_id == pid_for_cards
                                        && c.removed_at.is_none()
                                        && c.archived_at.is_none()
                                })
                                .take(40)
                                .map(|c| {
                                    let ui_merging =
                                        ui.merging_cards.with(|ids| ids.contains(&c.id));
                                    MiniCardRow {
                                        id: c.id.clone(),
                                        number: c.number,
                                        title: c.title.clone(),
                                        status_icon: task_status_icon(s, c, ui_merging),
                                    }
                                })
                                .collect()
                        });
                        MiniBoardModel {
                            project_id: pid_for_cards.clone(),
                            cards,
                        }
                    });
                    view()
                        .flex_1()
                        .w_full()
                        .min_h(px(0.))
                        .min_w(px(0.))
                        .overflow_hidden()
                        .flex_col()
                        .child(
                            scroll()
                                .flex_1()
                                .w_full()
                                .min_h(px(0.))
                                .min_w(px(0.))
                                .child(dynamic(move || {
                                    let m = model.get();
                                    let _ = &m.project_id;
                                    if m.cards.is_empty() {
                                        return view()
                                            .w_full()
                                            .min_w(px(0.))
                                            .p_5()
                                            .items_center()
                                            .child(muted("No tasks").text_size(px(12.5)))
                                            .into_element();
                                    }
                                    let mut list = view()
                                        .w_full()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .px_2()
                                        .py_1()
                                        .gap_0();
                                    for card in m.cards {
                                        let cid = card.id.clone();
                                        let title_tip = card.title.clone();
                                        list = list.child(
                                            press_target()
                                                .w_full()
                                                .min_w(px(0.))
                                                .overflow_hidden()
                                                .px_2()
                                                .py_2()
                                                .border_b_1()
                                                .border_color(BORDER)
                                                .hover(|s| s.bg(INSET))
                                                .focus(|s| s.border_1().border_color(ACCENT))
                                                .flex_row()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .tooltip(hint_tooltip(title_tip))
                                                .on_press(move || {
                                                    let pane = ui.focused_pane();
                                                    pane.card.set(cid.clone());
                                                    pane.ensure_card_timeline(cid.clone());
                                                })
                                                .child(
                                                    view()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap_1p5()
                                                        .min_w(px(0.))
                                                        .flex_1()
                                                        .overflow_hidden()
                                                        .child(
                                                            muted(format!("#{}", card.number))
                                                                .text_size(px(11.5))
                                                                .tabular_nums()
                                                                .flex_shrink_0(),
                                                        )
                                                        .child(
                                                            label(card.title)
                                                                .text_size(px(12.5))
                                                                .flex_1()
                                                                .truncate()
                                                                .min_w(px(0.)),
                                                        ),
                                                )
                                                .children(
                                                    card.status_icon.map(render_task_status_icon),
                                                ),
                                        );
                                    }
                                    list.into_element()
                                })),
                        )
                        .into_element()
                }
            }
        }))
}

fn normalize_dir_for_cmp(path: &str) -> &str {
    let trimmed = path.trim();
    if trimmed.len() > 1 {
        trimmed.trim_end_matches('/')
    } else {
        trimmed
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CardWorktreeOption {
    pub(crate) card_id: String,
    pub(crate) card_number: u64,
    pub(crate) project_id: String,
    pub(crate) worktree_path: String,
    pub(crate) branch: String,
}

fn card_worktree_option_in_snapshot(
    s: &canban_types::Snapshot,
    project_id: &str,
    card_id: &str,
) -> Option<CardWorktreeOption> {
    if project_id.is_empty() || card_id.is_empty() {
        return None;
    }
    let project = s.projects.iter().find(|p| p.id == project_id)?;
    let card = s
        .cards
        .iter()
        .find(|c| c.id == card_id && c.project_id == project_id && c.removed_at.is_none())?;
    let wt_path = card
        .worktree
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .or_else(|| {
            card.workspace
                .as_ref()
                .map(|w| w.path.trim())
                .filter(|p| !p.is_empty())
        })?;
    if normalize_dir_for_cmp(wt_path) == normalize_dir_for_cmp(&project.directory) {
        return None;
    }
    let branch = card
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .or_else(|| {
            card.workspace
                .as_ref()
                .and_then(|w| w.branch.as_deref())
                .map(str::trim)
                .filter(|b| !b.is_empty())
        })
        .unwrap_or_default()
        .to_owned();
    Some(CardWorktreeOption {
        card_id: card.id.clone(),
        card_number: card.number,
        project_id: card.project_id.clone(),
        worktree_path: wt_path.to_owned(),
        branch,
    })
}

fn active_context_card_id(ui: Ui) -> Option<String> {
    let pane = ui.focused_pane();
    if pane.page.get() == "chats" {
        let tid = pane.chats.selected_thread.get();
        return ui
            .snapshot
            .with(|s| crate::chats::state::card_for_thread(s, &tid).map(|c| c.id.clone()));
    }
    let cid = pane.card.get();
    if cid.is_empty() {
        None
    } else {
        ui.snapshot.with(|s| {
            s.cards
                .iter()
                .any(|c| c.id == cid && c.removed_at.is_none())
                .then_some(cid)
        })
    }
}

fn active_context_card_id_untracked(ui: Ui) -> Option<String> {
    let pane = ui.focused_pane();
    if pane.page.get_untracked() == "chats" {
        let tid = pane.chats.selected_thread.get_untracked();
        return ui.snapshot.with_untracked(|s| {
            crate::chats::state::card_for_thread(s, &tid).map(|c| c.id.clone())
        });
    }
    let cid = pane.card.get_untracked();
    if cid.is_empty() {
        None
    } else {
        ui.snapshot.with_untracked(|s| {
            s.cards
                .iter()
                .any(|c| c.id == cid && c.removed_at.is_none())
                .then_some(cid)
        })
    }
}

fn focused_card_worktree(ui: Ui, project_id: &str) -> Option<CardWorktreeOption> {
    let card_id = active_context_card_id(ui)?;
    ui.snapshot
        .with(|s| card_worktree_option_in_snapshot(s, project_id, &card_id))
}

fn focused_card_worktree_untracked(ui: Ui, project_id: &str) -> Option<CardWorktreeOption> {
    let card_id = active_context_card_id_untracked(ui)?;
    ui.snapshot
        .with_untracked(|s| card_worktree_option_in_snapshot(s, project_id, &card_id))
}

fn active_worktree_for_project(ui: Ui, project_id: &str) -> Option<WorkbenchWorktreeTarget> {
    let wt = ui.files.workbench_worktree.get()?;
    if wt.project_id != project_id || wt.worktree_path.trim().is_empty() {
        return None;
    }
    let card_opt = focused_card_worktree(ui, project_id)?;
    (card_opt.worktree_path == wt.worktree_path).then_some(wt)
}

pub(super) fn active_worktree_for_project_untracked(
    ui: Ui,
    project_id: &str,
) -> Option<WorkbenchWorktreeTarget> {
    let wt = ui.files.workbench_worktree.get_untracked()?;
    if wt.project_id != project_id || wt.worktree_path.trim().is_empty() {
        return None;
    }
    let card_opt = focused_card_worktree_untracked(ui, project_id)?;
    (card_opt.worktree_path == wt.worktree_path).then_some(wt)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorkbenchCheckoutTarget {
    pub(crate) host_id: String,
    pub(crate) host_offline: bool,
    pub(crate) project_id: String,
    pub(crate) project_name: String,
    pub(crate) is_override: bool,
    pub(crate) cwd: String,
    pub(crate) card_worktree: Option<CardWorktreeOption>,
    pub(crate) using_card_worktree: bool,
}

impl WorkbenchCheckoutTarget {
    pub(crate) fn checkout_key(&self) -> String {
        format!("{}:{}", self.host_id, self.cwd)
    }
}

/// Resolve the git checkout target for the currently selected chat thread when it is a
/// Task Conversation (`#N`) or a Project Conversation. Returns `None` for General
/// conversations, Bot main chats, and External chats without an associated project/worktree.
pub(crate) fn resolve_chat_checkout_target(ui: Ui) -> Option<WorkbenchCheckoutTarget> {
    let tid = ui.chats.selected_thread.get();
    ui.snapshot.with(|s| {
        if let Some(card) = crate::chats::state::card_for_thread(s, &tid) {
            let project = s.projects.iter().find(|p| p.id == card.project_id)?;
            let host_id = s.project_host(&project.id).to_owned();
            let host_offline = s.is_host_offline(&host_id);
            let card_worktree = card_worktree_option_in_snapshot(s, &project.id, &card.id);
            let (cwd, using_card_worktree) = match &card_worktree {
                Some(opt) if !opt.worktree_path.trim().is_empty() => {
                    (opt.worktree_path.clone(), true)
                }
                _ => (project.directory.clone(), false),
            };
            if cwd.trim().is_empty() {
                return None;
            }
            return Some(WorkbenchCheckoutTarget {
                host_id,
                host_offline,
                project_id: project.id.clone(),
                project_name: s.project_display_name(&project.id),
                is_override: false,
                cwd,
                card_worktree,
                using_card_worktree,
            });
        }
        let thread = s.chat_threads.iter().find(|t| t.id == tid)?;
        if thread.external_channel.is_some() || !thread.owner.is_conversation() {
            return None;
        }
        let pid = crate::chats::state::conversation_project_id(thread)?;
        if crate::chats::state::is_global_project(&pid) {
            return None;
        }
        let project = s.projects.iter().find(|p| p.id == pid)?;
        if project.directory.trim().is_empty() {
            return None;
        }
        let host_id = s.project_host(&project.id).to_owned();
        let host_offline = s.is_host_offline(&host_id);
        Some(WorkbenchCheckoutTarget {
            host_id,
            host_offline,
            project_id: project.id.clone(),
            project_name: s.project_display_name(&project.id),
            is_override: false,
            cwd: project.directory.clone(),
            card_worktree: None,
            using_card_worktree: false,
        })
    })
}

pub(crate) fn fetch_checkout_git_status(
    ui: Ui,
    target: WorkbenchCheckoutTarget,
    git_status: Signal<Option<(String, WorkbenchGitStatus)>>,
    git_fetch_ticket: Signal<u64>,
    ticket: u64,
) {
    if target.cwd.trim().is_empty() {
        let _ = git_status.try_set(None);
        return;
    }
    let key = target.checkout_key();
    let offline = target.host_offline;
    let seeded = ui
        .snapshot
        .with_untracked(|s| seed_git_status_from_terminals(s, &target.host_id, &target.cwd));
    if !ui.has_rpc_dispatcher() {
        let preview = seeded.or_else(|| {
            let fallback_branch = if target.using_card_worktree {
                target
                    .card_worktree
                    .as_ref()
                    .map(|c| c.branch.clone())
                    .filter(|b| !b.is_empty())
            } else {
                ui.snapshot.with_untracked(|s| {
                    s.projects
                        .iter()
                        .find(|p| p.id == target.project_id)
                        .and_then(|p| p.target_branch.clone())
                        .filter(|b| !b.is_empty())
                })
            };
            fallback_branch.map(|branch| WorkbenchGitStatus {
                is_git: true,
                branch,
                detached: false,
                has_commits: true,
                has_remote: true,
                dirty: false,
                dirty_count: 0,
                ahead: 0,
                behind: 0,
            })
        });
        let _ = git_status.try_set(preview.map(|st| (key, st)));
        return;
    }
    if let Some(seed) = seeded
        && git_status.with_untracked(|cur| cur.as_ref().is_none_or(|(k, _)| k != &key))
    {
        let _ = git_status.try_set(Some((key.clone(), seed)));
    }
    if offline {
        return;
    }
    let mut params = json!({
        "host_id": target.host_id,
        "project_id": target.project_id,
        "cwd": target.cwd,
    });
    if target.using_card_worktree
        && let Some(ref card_opt) = target.card_worktree
    {
        params["card_id"] = json!(card_opt.card_id);
    }
    let project_id = target.project_id.clone();
    let host_id_check = target.host_id.clone();
    ui.spawn(async move {
        let res = ui.call_in_window("git.refs", params, project_id).await;
        if git_fetch_ticket.try_get() != Some(ticket) {
            return;
        }
        match res {
            Ok(val) => {
                let _ = git_status.try_set(Some((key, parse_git_refs_status(&val))));
            }
            Err(_) => {
                let is_now_offline = ui
                    .snapshot
                    .with_untracked(|s| s.is_host_offline(&host_id_check));
                let has_same_key =
                    git_status.with_untracked(|cur| cur.as_ref().is_some_and(|(k, _)| k == &key));
                if !(is_now_offline && has_same_key) {
                    let _ = git_status.try_set(Some((key, WorkbenchGitStatus::default())));
                }
            }
        }
    });
}

fn resolve_workbench_checkout(ui: Ui) -> Option<WorkbenchCheckoutTarget> {
    let ctx = resolve_workbench_project(ui);
    let is_override = ctx.is_selected_override();
    let (project_id, project_name) = match ctx {
        WorkbenchProjectContext::Locked {
            project_id,
            project_name,
        }
        | WorkbenchProjectContext::Selected {
            project_id,
            project_name,
        } => (project_id, project_name),
        WorkbenchProjectContext::Unselected => return None,
    };
    let (host_id, host_offline, project_dir) = ui.snapshot.with(|s| {
        s.projects.iter().find(|p| p.id == project_id).map(|p| {
            let host = s.project_host(&p.id).to_owned();
            let offline = s.is_host_offline(&host);
            (host, offline, p.directory.clone())
        })
    })?;
    let card_worktree = focused_card_worktree(ui, &project_id);
    let selected_wt = active_worktree_for_project(ui, &project_id);
    let (cwd, using_card_worktree) = match selected_wt {
        Some(wt) => (wt.worktree_path, true),
        None => (project_dir, false),
    };
    Some(WorkbenchCheckoutTarget {
        host_id,
        host_offline,
        project_id,
        project_name,
        is_override,
        cwd,
        card_worktree,
        using_card_worktree,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WorkbenchGitStatus {
    pub(crate) is_git: bool,
    pub(crate) branch: String,
    pub(crate) detached: bool,
    pub(crate) has_commits: bool,
    pub(crate) has_remote: bool,
    pub(crate) dirty: bool,
    pub(crate) dirty_count: u64,
    pub(crate) ahead: u64,
    pub(crate) behind: u64,
}

impl WorkbenchGitStatus {
    pub(crate) fn unavailable_reason(&self) -> Option<&'static str> {
        if self.detached {
            Some("Git sync unavailable: detached HEAD")
        } else if !self.has_commits {
            Some("Git sync unavailable: no commits")
        } else if !self.has_remote {
            Some("Git sync unavailable: no remote configured")
        } else {
            None
        }
    }
}

pub(crate) fn parse_git_refs_status(v: &Value) -> WorkbenchGitStatus {
    let current_branch = v["current_branch"].as_str().unwrap_or("").trim();
    let head_sha = v["head_sha"].as_str().unwrap_or("").trim();
    let is_git = !current_branch.is_empty() || !head_sha.is_empty();
    if !is_git {
        return WorkbenchGitStatus::default();
    }
    let detached = current_branch.is_empty();
    let branch = if detached {
        "HEAD".to_owned()
    } else {
        current_branch.to_owned()
    };
    let dirty_count = v["dirty_count"].as_u64().unwrap_or(0);
    let dirty = v["dirty"].as_bool().unwrap_or(false) || dirty_count > 0;
    let ahead = v["ahead"].as_u64().unwrap_or(0);
    let behind = v["behind"].as_u64().unwrap_or(0);
    let has_remote = v["has_sync_remote"].as_bool().unwrap_or(false)
        || v["has_remote"].as_bool().unwrap_or(false);
    WorkbenchGitStatus {
        is_git: true,
        branch,
        detached,
        has_commits: !head_sha.is_empty(),
        has_remote,
        dirty,
        dirty_count,
        ahead,
        behind,
    }
}

pub(crate) fn seed_git_status_from_terminals(
    s: &canban_types::Snapshot,
    host_id: &str,
    cwd: &str,
) -> Option<WorkbenchGitStatus> {
    let target_norm = normalize_dir_for_cmp(cwd);
    for ctx in &s.terminal_contexts {
        if s.terminal_host(&ctx.terminal_id) != host_id {
            continue;
        }
        let path_match = ctx
            .directory_root
            .as_deref()
            .is_some_and(|p| normalize_dir_for_cmp(p) == target_norm)
            || ctx
                .cwd
                .as_deref()
                .is_some_and(|p| normalize_dir_for_cmp(p) == target_norm);
        if !path_match {
            continue;
        }
        let git = ctx.git.as_ref()?;
        let branch = ctx
            .branch
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .unwrap_or("HEAD")
            .to_owned();
        let detached = matches!(git.sync, canban_types::TerminalGitSync::Detached);
        let has_commits = !matches!(git.sync, canban_types::TerminalGitSync::NoCommits);
        let has_remote = !matches!(git.sync, canban_types::TerminalGitSync::NoRemote);
        return Some(WorkbenchGitStatus {
            is_git: true,
            branch,
            detached,
            has_commits,
            has_remote,
            dirty: ctx.dirty,
            dirty_count: if ctx.dirty { 1 } else { 0 },
            ahead: u64::from(ctx.ahead),
            behind: u64::from(ctx.behind),
        });
    }
    None
}

pub(crate) fn sync_workbench_git(
    ui: Ui,
    target: WorkbenchCheckoutTarget,
    status: WorkbenchGitStatus,
) {
    if let Some(reason) = status.unavailable_reason() {
        ui.notify(reason);
        return;
    }
    let offline = ui
        .snapshot
        .with_untracked(|s| s.is_host_offline(&target.host_id));
    if offline {
        ui.notify(format!(
            "Sync Git branch {} unavailable: host is offline",
            status.branch
        ));
        return;
    }
    if ui
        .pending_methods
        .with_untracked(|s| s.contains("git.sync"))
    {
        return;
    }
    if !ui.has_rpc_dispatcher() {
        ui.notify(format!(
            "{} is already up to date (Gallery preview)",
            status.branch
        ));
        return;
    }

    let card_id = if target.using_card_worktree {
        target.card_worktree.as_ref().map(|c| c.card_id.clone())
    } else {
        None
    };

    ui.pending_methods.update(|s| {
        s.insert("git.sync");
    });
    ui.status
        .set(format!("Syncing Git branch {}…", status.branch));
    ui.operation_error.set(String::new());
    ui.review_state.read_cache.with(|cache| {
        cache.invalidate_checkout(
            &target.host_id,
            &target.project_id,
            &target.cwd,
            card_id.as_deref(),
        );
    });

    let mut params = json!({
        "host_id": target.host_id,
        "project_id": target.project_id,
        "cwd": target.cwd,
        "request_key": ui.next_request_key(),
    });
    if !status.branch.is_empty() && !status.detached {
        params["expected_branch"] = json!(status.branch);
    }
    if let Some(ref cid) = card_id {
        params["card_id"] = json!(cid);
    }
    let project_for_route = target.project_id.clone();

    ui.spawn(async move {
        let result = ui
            .call_in_window("git.sync", params, project_for_route)
            .await;
        if let Some(mut s) = ui.pending_methods.try_get() {
            s.remove("git.sync");
            let _ = ui.pending_methods.try_set(s);
        }
        let _ = ui.review_state.read_cache.try_with(|cache| {
            cache.invalidate_checkout(
                &target.host_id,
                &target.project_id,
                &target.cwd,
                card_id.as_deref(),
            );
        });
        if let Some(n) = ui.files.workbench_git_revision.try_get() {
            let _ = ui.files.workbench_git_revision.try_set(n.wrapping_add(1));
        }

        match result {
            Ok(val) => {
                ui.notify(crate::terminals::worktrees::format_git_sync_summary(
                    &val,
                    &status.branch,
                ));
                let focused = ui.focused_pane();
                if focused.page.try_get() == Some("review".into())
                    && crate::review::git_scope(focused)
                        == (target.host_id.clone(), target.project_id.clone())
                    && focused.review_state.checkout_cwd.try_get().as_deref()
                        == Some(target.cwd.as_str())
                {
                    crate::review::load_refs(focused);
                    let branch = focused.review_state.log_branch.get_untracked();
                    crate::review::git_ops::load_branch_log(focused, branch, false);
                    crate::review::refresh_active_diff(focused, false);
                }
            }
            Err(e) => {
                let err = format!("Git sync ({}): {e:#}", status.branch);
                let _ = ui.status.try_set(err.clone());
                let _ = ui.operation_error.try_set(err);
            }
        }
    });
}

fn workbench_context_and_git_header(
    ui: Ui,
    active_checkout: Memo<Option<WorkbenchCheckoutTarget>>,
    git_status: Signal<Option<(String, WorkbenchGitStatus)>>,
    tab: Memo<WorkbenchTab>,
    on_chats: Memo<bool>,
    has_focused_task: Memo<bool>,
) -> impl IntoElement {
    let syncing_memo = computed(move || ui.is_method_pending("git.sync"));
    dynamic(move || {
        let cur_tab = tab.get();
        let chats_mode = on_chats.get();
        if cur_tab == WorkbenchTab::Board && (chats_mode || has_focused_task.get()) {
            return view().into_element();
        }
        let Some(target) = active_checkout.get() else {
            return view().into_element();
        };

        let left_context = if let Some(card_opt) = target.card_worktree.clone() {
            let project_label = format!("{} (Project)", target.project_name);
            let card_label = format!("Task #{} (Worktree)", card_opt.card_number);
            let active_label = if target.using_card_worktree {
                card_label.clone()
            } else {
                project_label.clone()
            };
            let is_card = target.using_card_worktree;
            let wt_target = WorkbenchWorktreeTarget {
                project_id: card_opt.project_id.clone(),
                worktree_path: card_opt.worktree_path.clone(),
                branch: card_opt.branch.clone(),
            };
            press_target()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .px_1()
                .py_0p5()
                .rounded(px(4.))
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .flex_row()
                .items_center()
                .gap_1()
                .tooltip(hint_tooltip(target.cwd.clone()))
                .on_press(move || {
                    let project_item = MenuItem::new(project_label.clone())
                        .checked(!is_card)
                        .on_select(move || {
                            let _ = ui.files.workbench_worktree.try_set(None);
                        });
                    let wt_next = wt_target.clone();
                    let card_item = MenuItem::new(card_label.clone())
                        .checked(is_card)
                        .on_select(move || {
                            let _ = ui.files.workbench_worktree.try_set(Some(wt_next.clone()));
                        });
                    ui.spawn(async move {
                        popup_menu(vec![project_item, card_item]).await;
                    });
                })
                .child(
                    icon_tinted(if is_card { Icon::Branch } else { Icon::Folder }, MUTED)
                        .w(px(12.))
                        .h(px(12.))
                        .flex_shrink_0(),
                )
                .child(
                    label(active_label)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(12.))
                        .truncate()
                        .min_w(px(0.))
                        .flex_1(),
                )
                .child(
                    icon_tinted(Icon::ChevronDown, MUTED)
                        .w(px(11.))
                        .h(px(11.))
                        .flex_shrink_0(),
                )
                .into_element()
        } else {
            label(target.project_name.clone())
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(12.5))
                .truncate()
                .min_w(px(0.))
                .flex_1()
                .into_element()
        };

        let mut right_actions = view().flex_row().items_center().gap_1().flex_shrink_0();
        if target.is_override {
            right_actions =
                right_actions.child(compact_action("Change", Variant::Quiet, move |_| {
                    batch(move || {
                        let _ = ui.files.workbench_worktree.try_set(None);
                        let _ = ui.files.workbench_project.try_set(None);
                    });
                }));
        }
        match cur_tab {
            WorkbenchTab::Board => {
                let pid_open = target.project_id.clone();
                right_actions = right_actions.child(compact_icon_button(
                    Icon::Board,
                    "Open full board",
                    move || {
                        let pane = ui.focused_pane();
                        pane.project.set(pid_open.clone());
                        pane.open_board();
                    },
                ));
            }
            WorkbenchTab::Diff => {
                let pid_open = target.project_id.clone();
                let wt_cwd = target.using_card_worktree.then(|| target.cwd.clone());
                right_actions = right_actions.child(compact_icon_button(
                    Icon::Expand,
                    "Open full Git view",
                    move || {
                        let pane = ui.focused_pane();
                        pane.project.set(pid_open.clone());
                        if let Some(ref cwd) = wt_cwd {
                            crate::review::git_ops::select_checkout(pane, cwd.clone());
                            pane.navigate("review");
                        } else {
                            crate::review::open_compare(pane);
                        }
                    },
                ));
            }
            WorkbenchTab::Files | WorkbenchTab::Shell => {}
        }

        let context_row = view()
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(BORDER)
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(left_context)
            .child(right_actions);

        let expected_key = target.checkout_key();
        let current_git = git_status.with(|entry| {
            entry
                .as_ref()
                .filter(|(k, st)| k == &expected_key && st.is_git)
                .map(|(_, st)| st.clone())
        });

        let mut header = view()
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
            .flex_shrink_0()
            .flex_col()
            .child(context_row);

        if let Some(st) = current_git {
            let offline = target.host_offline;
            let syncing = syncing_memo.get();
            let unavailable = st.unavailable_reason();
            let sync_disabled = syncing || offline || unavailable.is_some();
            let has_diff = st.ahead > 0 || st.behind > 0;
            let sync_hint = if let Some(reason) = unavailable {
                reason.to_owned()
            } else if has_diff || syncing || offline {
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

            let mut left_git = view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .child(
                    icon_tinted(Icon::Branch, MUTED)
                        .w(px(11.5))
                        .h(px(11.5))
                        .flex_shrink_0(),
                )
                .child(
                    label(st.branch.clone())
                        .font_family(MONO_FONT)
                        .text_size(px(11.5))
                        .truncate()
                        .min_w(px(0.))
                        .flex_1()
                        .tooltip(hint_tooltip(format!("{} · {}", st.branch, target.cwd))),
                );

            if st.dirty {
                let dirty_hint = if st.dirty_count > 0 {
                    format!("{} uncommitted changes — open Diff", st.dirty_count)
                } else {
                    "Uncommitted changes — open Diff".to_owned()
                };
                left_git = left_git.child(
                    press_target()
                        .px_1()
                        .rounded(px(3.))
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .flex_shrink_0()
                        .tooltip(hint_tooltip(dirty_hint))
                        .on_press(move || open_tab(ui, WorkbenchTab::Diff))
                        .child(
                            label("*")
                                .font_family(MONO_FONT)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(12.))
                                .text_color(ATTENTION),
                        ),
                );
            }

            let target_sync = target.clone();
            let st_sync = st.clone();
            let a11y_label = sync_hint.clone();
            let icon_color = if !sync_disabled && has_diff {
                ACCENT
            } else {
                MUTED
            };
            let mut sync_btn = press_target()
                .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                .min_w(px(26.))
                .min_h(px(26.))
                .px_1p5()
                .rounded(px(5.))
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
                    sync_workbench_git(ui, target_sync.clone(), st_sync.clone());
                })
                .child(
                    icon_tinted(Icon::Refresh, icon_color)
                        .w(px(12.5))
                        .h(px(12.5))
                        .flex_shrink_0(),
                );

            if !syncing && has_diff {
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
                sync_btn = sync_btn.child(
                    text(counts)
                        .font_family(MONO_FONT)
                        .tabular_nums()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if sync_disabled { MUTED } else { TEXT })
                        .flex_shrink_0(),
                );
            }

            header = header.child(
                view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .px_3()
                    .py_1()
                    .border_b_1()
                    .border_color(BORDER)
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(left_git)
                    .child(sync_btn),
            );
        }

        header.into_element()
    })
}

fn workbench_diff(ui: Ui) -> impl IntoElement {
    let ctx = computed(move || resolve_workbench_project(ui));
    let diff_project = signal(String::new());
    let diff_card = signal(String::new());
    let diff_review_state = crate::review::State::new();
    diff_review_state.compact.set(true);
    diff_review_state.sidebar_open.set(false);
    let diff_ui = Ui {
        project: diff_project,
        card: diff_card,
        review_state: diff_review_state,
        ..ui
    };

    effect(move || {
        let next_pid = match ctx.get() {
            WorkbenchProjectContext::Locked { project_id, .. }
            | WorkbenchProjectContext::Selected { project_id, .. } => project_id,
            WorkbenchProjectContext::Unselected => String::new(),
        };
        let next_cwd = if next_pid.is_empty() {
            String::new()
        } else {
            active_worktree_for_project(ui, &next_pid)
                .map(|wt| wt.worktree_path)
                .unwrap_or_default()
        };
        let next_card = String::new();
        let cwd_changed = diff_ui.review_state.checkout_cwd.get_untracked() != next_cwd;
        let proj_changed =
            diff_project.get_untracked() != next_pid || diff_card.get_untracked() != next_card;
        if proj_changed || cwd_changed {
            batch(move || {
                let _ = diff_project.try_set(next_pid);
                let _ = diff_card.try_set(next_card);
                if proj_changed {
                    diff_ui.review_state.read_context.with(String::clear);
                    let _ = diff_ui.review_state.active_draft_scope.try_set(None);
                }
                let _ = diff_ui.review_state.checkout_cwd.try_set(next_cwd);
                let _ = diff_ui.review_state.review_card_id.try_set(String::new());
                let _ = diff_ui.review_state.mode.try_set("git".to_owned());
                let _ = diff_ui.review_state.base_ref.try_set(String::new());
                let _ = diff_ui.review_state.compare_ref.try_set(String::new());
                let _ = diff_ui.review_state.three_dot.try_set(false);
                let _ = diff_ui.review_state.log_branch.try_set(String::new());
                let _ = diff_ui.review_state.selected_file.try_set(String::new());
                let _ = diff_ui.review_state.active_line.try_set(None);
                let _ = diff_ui.review_state.error.try_set(String::new());
            });
            if cwd_changed && !proj_changed && diff_ui.has_rpc_dispatcher() {
                crate::review::invalidate_reads(diff_ui);
                crate::review::load_refs_and_compare(diff_ui, true);
            }
        }
    });

    let last_git_rev = stored(ui.files.workbench_git_revision.get_untracked());
    effect(move || {
        if let Some(path) = ui.files.workbench_diff_file.get() {
            let _ = ui.files.workbench_diff_file.try_set(None);
            crate::review::focus_file(diff_ui, path);
        }
    });
    effect(move || {
        let rev = ui.files.workbench_git_revision.get();
        if last_git_rev.with(|prev| *prev != rev) {
            last_git_rev.replace(rev);
            if ui.files.sidebar_open.get_untracked()
                && ui.files.workbench_tab.get_untracked() == WorkbenchTab::Diff
                && diff_ui.has_rpc_dispatcher()
                && !diff_project.get_untracked().is_empty()
            {
                crate::review::invalidate_reads(diff_ui);
                crate::review::load_refs_and_compare(diff_ui, false);
            }
        }
    });

    view()
        .flex_1()
        .w_full()
        .min_h(px(0.))
        .min_w(px(0.))
        .overflow_hidden()
        .flex_col()
        .child(dynamic(move || match ctx.get() {
            WorkbenchProjectContext::Unselected => workbench_project_picker(ui).into_element(),
            WorkbenchProjectContext::Locked { .. } | WorkbenchProjectContext::Selected { .. } => {
                crate::review::screen(diff_ui).into_element()
            }
        }))
}

pub(super) fn active_project_file_scope_untracked(ui: Ui) -> Option<ProjectFileScope> {
    let pid = resolved_project_id_untracked(ui)?;
    let selected_wt = active_worktree_for_project_untracked(ui, &pid);
    ui.snapshot.with_untracked(|s| {
        s.projects.iter().find(|p| p.id == pid).map(|p| {
            let dir = selected_wt
                .as_ref()
                .map(|wt| wt.worktree_path.clone())
                .unwrap_or_else(|| p.directory.clone());
            ProjectFileScope {
                project_id: pid.clone(),
                host: s.project_host(&p.id).to_owned(),
                directory: dir,
            }
        })
    })
}

fn workbench_files(ui: Ui) -> impl IntoElement {
    let resolved_target = computed(move || {
        let pid = match resolve_workbench_project(ui) {
            WorkbenchProjectContext::Unselected => return None,
            WorkbenchProjectContext::Locked { project_id, .. }
            | WorkbenchProjectContext::Selected { project_id, .. } => project_id,
        };
        let selected_wt = active_worktree_for_project(ui, &pid);
        let project_filter = ui.snapshot.with(|s| {
            s.projects.iter().find(|p| p.id == pid).map(|p| {
                let dir = selected_wt
                    .as_ref()
                    .map(|wt| wt.worktree_path.clone())
                    .unwrap_or_else(|| p.directory.clone());
                ProjectFileScope {
                    project_id: pid.clone(),
                    host: s.project_host(&p.id).to_owned(),
                    directory: dir,
                }
            })
        });
        Some((pid, project_filter))
    });

    // `None` => show project picker (unselected project context and no open files).
    // `Some(filter)` => show Files chrome + editor (`filter = None` for unscoped threads).
    let view_filter = computed(move || match resolved_target.get() {
        Some((_pid, project_filter)) => Some(project_filter),
        None => {
            let has_open_files = ui.files.tabs.with(|tabs| {
                ui.files
                    .docs
                    .with(|docs| tabs.iter().any(|k| docs.contains_key(k)))
            });
            has_open_files.then_some(None)
        }
    });

    view()
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .flex_col()
        .child(dynamic(move || match view_filter.get() {
            None => untracked(|| workbench_project_picker(ui).into_element()),
            Some(project_filter) => untracked(|| {
                let filter_for_tabs = project_filter.clone();
                let has_open_tabs = computed(move || {
                    let all_keys = ui.files.tabs.get();
                    if let Some(ref scope) = filter_for_tabs {
                        ui.files.pinned_in_project.with(|pinned| {
                            let extra = pinned.get(&scope.project_id);
                            ui.files.docs.with(|docs| {
                                all_keys.iter().any(|k| {
                                    docs.get(k).is_some_and(|doc| {
                                        doc_visible_in_scope(k, doc, scope, extra)
                                    })
                                })
                            })
                        })
                    } else {
                        !all_keys.is_empty()
                    }
                });
                let chrome_filter = project_filter.clone();
                view()
                    .flex_1()
                    .min_w(px(0.))
                    .min_h(px(0.))
                    .flex_col()
                    .child(when(
                        move || has_open_tabs.get(),
                        move || {
                            view()
                                .h(px(36.))
                                .flex_shrink_0()
                                .flex_row()
                                .items_center()
                                .border_b_1()
                                .border_color(BORDER)
                                .child(chrome_scoped(ui, chrome_filter.clone()))
                        },
                    ))
                    .child(screen_scoped(ui, project_filter))
                    .into_element()
            }),
        }))
}

#[derive(Clone, PartialEq, Eq)]
struct ShellTabRow {
    id: String,
    title: String,
    command_exit_code: Option<Option<i32>>,
    command_label: Option<String>,
}

fn shell_matches_checkout(
    e: &crate::terminals::Entry,
    target: &WorkbenchCheckoutTarget,
    preferred_id: &str,
) -> bool {
    if e.host_id != target.host_id {
        return false;
    }
    let target_norm = normalize_dir_for_cmp(&target.cwd);
    if let Some(loc) = e.location.as_ref()
        && let Some(dir) = loc.directory_root.as_deref().or(loc.cwd.as_deref())
    {
        return normalize_dir_for_cmp(dir) == target_norm;
    }
    // Before initial location discovery arrives, keep a freshly spawned shell visible
    // if it matches the active project/selection.
    if e.saved.id == preferred_id {
        return e
            .project_id
            .as_deref()
            .is_none_or(|p| p == target.project_id);
    }
    !target.using_card_worktree
        && e.project_id.as_deref() == Some(target.project_id.as_str())
        && e.saved.origin_card_id.is_none()
}

fn resolve_workbench_checkout_untracked(ui: Ui) -> Option<WorkbenchCheckoutTarget> {
    let project_id = resolved_project_id_untracked(ui)?;
    let (host_id, host_offline, project_dir, project_name) = ui.snapshot.with_untracked(|s| {
        s.projects.iter().find(|p| p.id == project_id).map(|p| {
            let host = s.project_host(&p.id).to_owned();
            let offline = s.is_host_offline(&host);
            (
                host,
                offline,
                p.directory.clone(),
                s.project_display_name(&p.id),
            )
        })
    })?;
    let card_worktree = focused_card_worktree_untracked(ui, &project_id);
    let selected_wt = active_worktree_for_project_untracked(ui, &project_id);
    let (cwd, using_card_worktree) = match selected_wt {
        Some(wt) => (wt.worktree_path, true),
        None => (project_dir, false),
    };
    Some(WorkbenchCheckoutTarget {
        host_id,
        host_offline,
        project_id,
        project_name,
        is_override: false,
        cwd,
        card_worktree,
        using_card_worktree,
    })
}

fn workbench_shell_ids_untracked(ui: Ui) -> Vec<String> {
    let checkout = resolve_workbench_checkout_untracked(ui);
    let preferred = ui.files.shell_terminal_id.get_untracked();
    ui.closing_terminals.with_untracked(|closing| {
        ui.terminal_entries.with_untracked(|entries| {
            entries
                .iter()
                .filter(|e| {
                    e.listed()
                        && e.saved.agent.is_none()
                        && !closing.contains(&e.saved.id)
                        && checkout
                            .as_ref()
                            .filter(|t| !t.cwd.trim().is_empty())
                            .is_none_or(|t| shell_matches_checkout(e, t, &preferred))
                })
                .map(|e| e.saved.id.clone())
                .collect()
        })
    })
}

pub(crate) fn is_shell_focused_untracked(ui: Ui) -> bool {
    ui.files.sidebar_open.get_untracked()
        && ui.files.sidebar_focused.get_untracked()
        && ui.files.workbench_tab.get_untracked() == WorkbenchTab::Shell
}

pub(crate) fn close_active_shell(ui: Ui) {
    let list = workbench_shell_ids_untracked(ui);
    if list.is_empty() {
        return;
    }
    let preferred = ui.files.shell_terminal_id.get_untracked();
    let pos = list.iter().position(|id| *id == preferred).unwrap_or(0);
    let active_id = list[pos].clone();
    let next = if pos > 0 {
        list[pos - 1].clone()
    } else if pos + 1 < list.len() {
        list[pos + 1].clone()
    } else {
        String::new()
    };
    ui.files.shell_terminal_id.set(next);
    crate::terminals::close_entry_confirmed(ui, &active_id);
}

pub(crate) fn cycle_shell(ui: Ui, forward: bool) {
    let list = workbench_shell_ids_untracked(ui);
    if list.is_empty() {
        return;
    }
    let preferred = ui.files.shell_terminal_id.get_untracked();
    let old = list.iter().position(|id| *id == preferred).unwrap_or(0);
    let next = if forward {
        (old + 1) % list.len()
    } else {
        (old + list.len() - 1) % list.len()
    };
    let next_id = list[next].clone();
    batch(move || {
        ui.files.shell_terminal_id.set(next_id);
        ui.files.sidebar_focused.set(true);
        ui.terminal_focus.update(|n| *n = n.wrapping_add(1));
    });
}

pub(crate) fn select_shell_index(ui: Ui, index: usize) {
    let list = workbench_shell_ids_untracked(ui);
    if let Some(target) = list.get(index) {
        let target_id = target.clone();
        batch(move || {
            ui.files.shell_terminal_id.set(target_id);
            ui.files.sidebar_focused.set(true);
            ui.terminal_focus.update(|n| *n = n.wrapping_add(1));
        });
    }
}

pub(crate) fn create_auxiliary_shell(ui: Ui) {
    let project_id = resolved_project_id_untracked(ui).unwrap_or_default();
    let cwd = if !project_id.is_empty() {
        if let Some(wt) = active_worktree_for_project_untracked(ui, &project_id) {
            wt.worktree_path
        } else {
            ui.snapshot.with_untracked(|s| {
                s.projects
                    .iter()
                    .find(|p| p.id == project_id)
                    .map(|p| p.directory.clone())
                    .unwrap_or_default()
            })
        }
    } else {
        String::new()
    };
    let mut params = json!({});
    if !project_id.is_empty() {
        params["project_id"] = json!(project_id);
    }
    if !cwd.is_empty() {
        params["cwd"] = json!(cwd);
    }
    dispatch_complete(ui, "terminal.create", params, move |res| {
        if let Ok(val) = res
            && let Some(id) = val["terminal"]["id"]
                .as_str()
                .or_else(|| val["id"].as_str())
        {
            let _ = ui.files.shell_terminal_id.try_set(id.to_owned());
            if let Some(n) = ui.terminal_focus.try_get() {
                let _ = ui.terminal_focus.try_set(n.wrapping_add(1));
            }
        }
    });
}

fn workbench_shell(ui: Ui) -> impl IntoElement {
    let active_checkout = computed(move || resolve_workbench_checkout(ui));
    let shells = computed(move || {
        let checkout = active_checkout.get();
        let preferred = ui.files.shell_terminal_id.get_untracked();
        ui.terminal_entries.with(|entries| {
            entries
                .iter()
                .filter(|e| {
                    e.listed()
                        && e.saved.agent.is_none()
                        && !ui.closing_terminals.with(|c| c.contains(&e.saved.id))
                        && checkout
                            .as_ref()
                            .filter(|t| !t.cwd.trim().is_empty())
                            .is_none_or(|t| shell_matches_checkout(e, t, &preferred))
                })
                .map(|e| {
                    let cmd = e.saved.shell_command();
                    ShellTabRow {
                        id: e.saved.id.clone(),
                        title: {
                            let t = e.saved.title();
                            if t.trim().is_empty() {
                                "Shell".to_owned()
                            } else {
                                t.to_owned()
                            }
                        },
                        command_exit_code: cmd.map(|c| c.exit_code),
                        command_label: cmd.filter(|c| !c.label.is_empty()).map(|c| c.label.clone()),
                    }
                })
                .collect::<Vec<_>>()
        })
    });

    let selected_id = computed(move || {
        let preferred = ui.files.shell_terminal_id.get();
        let list = shells.get();
        if !preferred.is_empty() && list.iter().any(|s| s.id == preferred) {
            preferred
        } else {
            list.first().map(|s| s.id.clone()).unwrap_or_default()
        }
    });

    let active_entry = computed(move || {
        let id = selected_id.get();
        if id.is_empty() {
            return None;
        }
        ui.terminal_entries
            .with(|rows| rows.iter().find(|e| e.saved.id == id).cloned())
    });

    let target = computed(move || {
        active_entry.get().and_then(|e| {
            let b = e.binding()?;
            Some((
                b["id"].as_str().unwrap_or("").to_owned(),
                b["core_id"].as_str().unwrap_or("").to_owned(),
                b["terminal"].as_str().unwrap_or("").to_owned(),
                b["read_only"] == true,
                b["input_status"].as_str().unwrap_or("").to_owned(),
                e.canvas_notice_status().to_owned(),
            ))
        })
    });

    let binding_key = computed(move || {
        target.with(|t| {
            t.as_ref().map(|(entry_id, core_id, terminal, _, _, _)| {
                (entry_id.clone(), core_id.clone(), terminal.clone())
            })
        })
    });
    let has_live_target = computed(move || binding_key.with(Option::is_some));

    #[cfg(feature = "native-client")]
    let focus_req = move || canban_terminal::FocusRequest {
        ticket: ui.terminal_focus.get(),
        enabled: ui.files.sidebar_open.get()
            && ui.files.sidebar_focused.get()
            && ui.files.workbench_tab.get() == WorkbenchTab::Shell
            && has_live_target.get()
            && !ui.quick_open.get()
            && ui.utility_popup.get().is_empty()
            && !ui.native_modal.get(),
    };
    let status_fn = move || {
        target.with(|t| {
            t.as_ref()
                .map(|(_, _, _, _, status, _)| status.clone())
                .unwrap_or_default()
        })
    };
    let notice_fn = move || {
        target.with(|t| {
            t.as_ref()
                .map(|(_, _, _, _, _, notice)| notice.clone())
                .unwrap_or_default()
        })
    };

    #[cfg(not(feature = "native-client"))]
    let terminal_el = {
        let _ = (
            &binding_key,
            &active_entry,
            &has_live_target,
            &target,
            &status_fn,
            &notice_fn,
        );
        view().size_full()
    };
    #[cfg(feature = "native-client")]
    let terminal_el = if !crate::backend::is_connected() {
        canban_terminal::TerminalView::preview(
            "Auxiliary shell preview\r\n".to_owned(),
            crate::utilities::terminal_theme,
            move || crate::utilities::terminal_font(ui),
            focus_req,
        )
        .ui_command_keys(["k", "o", "n", "/", "i", "j", "t", "w", "[", "]", "{", "}"])
        .read_only(|| true)
        .input_status(status_fn)
        .notice_status(notice_fn)
        .hidden(move || !has_live_target.get())
    } else {
        canban_terminal::TerminalView::live(
            move || {
                binding_key.with(|t| {
                    t.as_ref().map(|(entry_id, core_id, terminal)| {
                        let host_id = ui
                            .snapshot
                            .with_untracked(|s| s.terminal_host(entry_id).to_owned());
                        canban_terminal::LiveBinding {
                            session_epoch: crate::terminals::host_connect_epoch(ui, &host_id),
                            host_id: host_id.clone(),
                            config: crate::config_for_host(&host_id),
                            core_id: core_id.clone(),
                            terminal: terminal.clone(),
                            transport: crate::backend::terminal_transport(&host_id),
                        }
                    })
                })
            },
            crate::utilities::terminal_theme,
            move || crate::utilities::terminal_font(ui),
            focus_req,
        )
        .ui_command_keys(["k", "o", "n", "/", "i", "j", "t", "w", "[", "]", "{", "}"])
        .on_focus(move || ui.files.sidebar_focused.set(true))
        .on_file_link(move |link| {
            if let Some(entry) = active_entry.get_untracked() {
                crate::files::open_terminal_link(ui, crate::files::entry_scope(&entry, true), link);
            }
        })
        .read_only(move || target.with(|t| t.as_ref().is_none_or(|(_, _, _, ro, _, _)| *ro)))
        .input_status(status_fn)
        .notice_status(notice_fn)
        .hidden(move || !has_live_target.get())
    };

    view()
        .flex_1()
        .w_full()
        .min_h(px(0.))
        .min_w(px(0.))
        .overflow_hidden()
        .flex_col()
        .child(
            view()
                .h(px(36.))
                .px_2p5()
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .border_b_1()
                .border_color(BORDER)
                .child(
                    scroll()
                        .horizontal()
                        .scrollbar(false)
                        .flex_1()
                        .min_w(px(0.))
                        .child(dynamic(move || {
                            let list = shells.get();
                            let active = selected_id.get();
                            let mut row = view().flex_row().items_center().gap_1();
                            for item in list {
                                let id = item.id.clone();
                                let close_id = item.id.clone();
                                let is_sel = active == item.id;
                                row = row.child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .rounded(px(6.))
                                        .bg(if is_sel { INSET } else { CLEAR })
                                        .hover(|s| s.bg(INSET))
                                        .tooltip(hint_tooltip(move || {
                                            let suffix = item
                                                .command_label
                                                .as_deref()
                                                .map(|l| format!(" — {l}"))
                                                .unwrap_or_default();
                                            match item.command_exit_code {
                                                Some(None) => format!("Running{suffix}"),
                                                Some(Some(0)) => format!("Exit 0{suffix}"),
                                                Some(Some(code)) => format!("Exit {code}{suffix}"),
                                                None => String::new(),
                                            }
                                        }))
                                        .child(
                                            press_target()
                                                .pl_2()
                                                .pr_1()
                                                .py_1()
                                                .rounded(px(4.))
                                                .focus(|s| s.border_1().border_color(ACCENT))
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .on_press(move |_: &()| {
                                                    let next_id = id.clone();
                                                    batch(move || {
                                                        ui.files.shell_terminal_id.set(next_id);
                                                        ui.files.sidebar_focused.set(true);
                                                        ui.terminal_focus
                                                            .update(|n| *n = n.wrapping_add(1));
                                                    });
                                                })
                                                .children(item.command_exit_code.map(|exit| {
                                                    match exit {
                                                        None => status_dot(ACCENT).into_element(),
                                                        Some(0) => {
                                                            icon_tinted(Icon::Check, SUCCESS)
                                                                .w(px(12.))
                                                                .h(px(12.))
                                                                .flex_shrink_0()
                                                                .into_element()
                                                        }
                                                        Some(_) => {
                                                            icon_tinted(Icon::TriangleAlert, DANGER)
                                                                .w(px(12.))
                                                                .h(px(12.))
                                                                .flex_shrink_0()
                                                                .into_element()
                                                        }
                                                    }
                                                }))
                                                .child(
                                                    label(item.title)
                                                        .text_size(px(12.))
                                                        .font_weight(if is_sel {
                                                            FontWeight::MEDIUM
                                                        } else {
                                                            FontWeight::NORMAL
                                                        })
                                                        .text_color(if is_sel {
                                                            TEXT
                                                        } else {
                                                            MUTED
                                                        }),
                                                )
                                                .children(
                                                    item.command_exit_code
                                                        .and_then(|c| c)
                                                        .filter(|code| *code != 0)
                                                        .map(|code| {
                                                            label(format!("{code}"))
                                                                .text_size(px(10.5))
                                                                .text_color(DANGER)
                                                        }),
                                                ),
                                        )
                                        .child(
                                            press_target()
                                                .px_1()
                                                .py_1()
                                                .rounded(px(4.))
                                                .focus(|s| s.border_1().border_color(ACCENT))
                                                .accessibility_label("Close shell tab")
                                                .tooltip(hint_tooltip("Close shell tab"))
                                                .on_press(move |_: &()| {
                                                    if ui.files.shell_terminal_id.get_untracked()
                                                        == close_id
                                                    {
                                                        ui.files
                                                            .shell_terminal_id
                                                            .set(String::new());
                                                    }
                                                    crate::terminals::close_entry_confirmed(
                                                        ui, &close_id,
                                                    );
                                                })
                                                .child(
                                                    icon(Icon::Close)
                                                        .size(px(11.))
                                                        .text_color(MUTED),
                                                ),
                                        ),
                                );
                            }
                            row.into_element()
                        })),
                )
                .child(
                    compact_action("+ Shell", Variant::Quiet, move |_| {
                        create_auxiliary_shell(ui);
                    })
                    .disabled(move || ui.is_method_pending("terminal.create")),
                ),
        )
        .child(
            view()
                .relative()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .bg(crate::utilities::terminal_bg_color)
                .child(terminal_el)
                .child(when(
                    move || !has_live_target.get(),
                    move || {
                        view()
                            .absolute()
                            .inset_0()
                            .bg(crate::utilities::terminal_bg_color)
                            .p_5()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .child(compact_action("New Shell", Variant::Secondary, move |_| {
                                create_auxiliary_shell(ui);
                            }))
                    },
                )),
        )
}
