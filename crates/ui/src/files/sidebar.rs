//! Unified window-owned collapsible right workbench: `[Tasks | (Swarm) | Diff | Files | >_]`.
//!
//! Owns the single `canban_ui_kit::split::horizontal_group` split, 2-layer 70px chrome,
//! 5-tab keep-alive host, unified Checkout & Git ribbon, and deterministic focus handoff.
use super::*;
use nsh_core::element::desktop::{MenuItem, popup_menu_at};
use serde_json::Value;

pub(crate) use super::workbench_shell::{
    close_active_shell, create_auxiliary_shell, cycle_shell, is_shell_focused_untracked,
    select_shell_index,
};
pub(crate) use super::workbench_swarm::toggle_swarm;
pub(crate) use super::workbench_tasks::{open_task, render_task_status_icon, task_status_icon};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkbenchTab {
    Board,
    Swarm,
    Diff,
    #[default]
    Files,
    Shell,
}

impl WorkbenchTab {
    pub const ALL: [Self; 5] = [
        Self::Board,
        Self::Swarm,
        Self::Diff,
        Self::Files,
        Self::Shell,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Board => "Tasks",
            Self::Swarm => "Swarm",
            Self::Diff => "Diff",
            Self::Files => "Files",
            Self::Shell => ">_",
        }
    }
}

pub fn is_open(ui: Ui) -> bool {
    ui.files.sidebar_open.get_untracked()
}

pub fn is_focused(ui: Ui) -> bool {
    ui.files.sidebar_focused.get_untracked()
}

pub fn set_focused(ui: Ui, focused: bool) {
    ui.files.sidebar_focused.set(focused);
}

pub fn active_tab(ui: Ui) -> WorkbenchTab {
    ui.files.workbench_tab.get_untracked()
}

pub fn is_swarm_pinned(ui: Ui) -> bool {
    ui.files.swarm_pinned.get_untracked()
}

pub fn set_swarm_pinned(ui: Ui, pinned: bool) {
    ui.files.swarm_pinned.set(pinned);
}

pub fn active_worktree_path(ui: Ui) -> Option<String> {
    ui.files
        .workbench_worker_worktree
        .get_untracked()
        .map(|w| w.worktree_path)
        .or_else(|| {
            ui.files
                .workbench_worktree
                .get_untracked()
                .map(|wt| wt.worktree_path)
        })
}

pub fn pending_diff_file(ui: Ui) -> Option<String> {
    ui.files.workbench_diff_file.get_untracked()
}

pub(crate) fn bind_card_worktree_untracked(ui: Ui, card_id: &str) {
    let wt = ui.snapshot.with_untracked(|s| {
        let card = s
            .cards
            .iter()
            .find(|c| c.id == card_id && c.removed_at.is_none())?;
        card_worktree_option_in_snapshot(s, &card.project_id, &card.id).map(|opt| {
            WorkbenchWorktreeTarget {
                project_id: opt.project_id,
                worktree_path: opt.worktree_path,
                branch: opt.branch,
            }
        })
    });
    let _ = ui.files.workbench_worker_worktree.try_set(None);
    let _ = ui.files.workbench_worktree.try_set(wt);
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
        // Mutual exclusion ONLY with Bot Settings Drawer; Swarm persists inside Workbench.
        ui.chats.drawer_open.set(false);
        ui.focused_pane().chats.drawer_open.set(false);
        if tab == WorkbenchTab::Diff {
            ui.files.workbench_diff_file.set(None);
        }
        if tab == WorkbenchTab::Swarm
            && untracked(|| ui.focused_pane())
                .chats
                .orchestration
                .target
                .with_untracked(Option::is_none)
        {
            super::workbench_swarm::ensure_active_swarm_target_untracked(ui);
        }
        ui.files.workbench_tab.set(tab);
        ui.files.sidebar_open.set(true);
        ui.files.sidebar_focused.set(true);
        if tab == WorkbenchTab::Shell {
            ui.terminals.focus.update(|n| *n = n.wrapping_add(1));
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
    let target_project = target.project_id.clone();
    let target_path = target.worktree_path.clone();
    let bind_wt = if target.worktree_path.trim().is_empty() {
        None
    } else {
        let matches_root = ui.snapshot.with_untracked(|s| {
            s.projects
                .iter()
                .find(|p| p.id == target.project_id)
                .is_some_and(|p| {
                    normalize_dir_for_cmp(&target.worktree_path)
                        == normalize_dir_for_cmp(&p.directory)
                })
        });
        (!matches_root).then_some(target)
    };
    let active_chat_thread = if ui.focused_pane().page.get_untracked() == "chats"
        && ui.files.drilled_card.get_untracked().is_none()
    {
        let tid = ui.focused_pane().chats.selected_thread.get_untracked();
        ui.snapshot.with_untracked(|s| {
            let scoped = crate::chats::state::thread_scope_project_id(s, &tid);
            if scoped.as_deref() == Some(target_project.as_str()) {
                let offline = s.is_host_offline(s.project_host(&target_project));
                Some((tid, offline))
            } else {
                None
            }
        })
    } else {
        None
    };
    if let Some((tid, offline)) = active_chat_thread {
        let next_path = (!target_path.trim().is_empty()).then_some(target_path);
        select_thread_checkout(ui, tid, offline, next_path);
    }
    batch(move || {
        ui.chats.drawer_open.set(false);
        ui.focused_pane().chats.drawer_open.set(false);
        ui.files.workbench_worker_worktree.set(None);
        if !target_project.is_empty() {
            ui.files.workbench_project.set(Some(target_project));
        }
        ui.files.workbench_worktree.set(bind_wt);
        ui.files.workbench_tab.set(tab);
        ui.files.sidebar_open.set(true);
        ui.files.sidebar_focused.set(true);
        if tab == WorkbenchTab::Shell {
            ui.terminals.focus.update(|n| *n = n.wrapping_add(1));
        }
    });
}

pub fn open_worker_worktree_tab(ui: Ui, worker: WorkbenchWorkerWorktree, tab: WorkbenchTab) {
    let target_project = worker.project_id.clone();
    batch(move || {
        ui.chats.drawer_open.set(false);
        ui.focused_pane().chats.drawer_open.set(false);
        if !target_project.is_empty() {
            ui.files.workbench_project.set(Some(target_project));
        }
        ui.files.workbench_worker_worktree.set(Some(worker));
        ui.files.workbench_tab.set(tab);
        ui.files.sidebar_open.set(true);
        ui.files.sidebar_focused.set(true);
        if tab == WorkbenchTab::Shell {
            ui.terminals.focus.update(|n| *n = n.wrapping_add(1));
        }
    });
}

pub fn clear_worker_worktree(ui: Ui) {
    ui.files.workbench_worker_worktree.set(None);
}

pub fn close(ui: Ui) {
    let focused = ui.focused_pane();
    batch(move || {
        ui.files.sidebar_open.set(false);
        ui.files.sidebar_focused.set(false);
        ui.files.drilled_card.set(None);
        let _ = ui.files.workbench_notes_drawer_open.try_set(false);
        let _ = ui.files.workbench_send_picker_open.try_set(false);
        let _ = ui.files.workbench_file_composer.try_set(None);
        let _ = ui
            .files
            .workbench_file_composer_draft
            .try_set(String::new());
        if let Some(preview_cid) = ui.files.workbench_card_preview.get_untracked() {
            ui.files.workbench_card_preview.set(None);
            if focused.card.get_untracked() == preview_cid && focused.page.get_untracked() != "card"
            {
                focused.card.set(String::new());
            }
        }
        ui.files.open_epoch.update(|epoch| *epoch += 1);
    });
    focused.restore_active_surface_focus();
}

/// Deterministic `Ctrl+\`` / `⇧⌘J` toggle for the auxiliary shell `[>_]` tab:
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
    if let Some(worker) = ui.files.workbench_worker_worktree.get_untracked()
        && !worker.worktree_path.trim().is_empty()
    {
        let host = if !worker.host_id.is_empty() {
            worker.host_id
        } else {
            ui.snapshot
                .with_untracked(|s| s.project_host(&worker.project_id).to_owned())
        };
        let label = format!("@{}", worker.worker_name);
        target
            .files
            .scope
            .set(Some(make_scope(host, worker.worktree_path, label)));
        return;
    }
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

pub fn workspace(ui: Ui, main: impl IntoElement) -> impl IntoElement {
    const MIN_WORKBENCH: f32 = 280.;
    const MIN_MAIN: f32 = 376.;
    let total = signal(ui.window_size.get_untracked().0);
    let preferred = signal(None::<f32>);
    let saved_standard = signal(None::<f32>);
    let open = ui.files.sidebar_open;
    let wide = ui.files.workbench_wide;
    let mounted = signal(false);

    let last_wide = stored(wide.get_untracked());
    effect(move || {
        let is_open = open.get();
        let t = total.get();
        let is_wide = wide.get();
        if is_open && !mounted.get_untracked() {
            mounted.set(true);
        }
        if is_open && t > 0. && preferred.get_untracked().is_none() {
            let init = if is_wide {
                t * 0.55
            } else {
                (t / 3.).max(380.)
            };
            preferred.set(Some(init));
            if !is_wide {
                saved_standard.set(Some(init));
            }
        }
        let prev_wide = last_wide.replace(is_wide);
        if prev_wide != is_wide && t > 0. {
            let min_w = MIN_WORKBENCH.min(t / 2.);
            let max_w = (t - MIN_MAIN).max(min_w);
            if is_wide {
                if let Some(cur) = preferred.get_untracked() {
                    saved_standard.set(Some(cur));
                }
                preferred.set(Some((t * 0.55).clamp(min_w, max_w)));
            } else {
                let restore = saved_standard
                    .get_untracked()
                    .unwrap_or_else(|| (t / 3.).max(380.));
                preferred.set(Some(restore.clamp(min_w, max_w)));
            }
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
        (total.get() - MIN_MAIN).max(min_workbench())
    };
    let width = move || {
        px(preferred
            .get()
            .unwrap_or(380.)
            .clamp(min_workbench(), max_workbench()))
    };

    let main_ref = element_ref();
    let workbench_ref = element_ref();
    let toggled = stored((open.get_untracked(), wide.get_untracked()));
    effect(move || {
        let now = (open.get(), wide.get());
        if toggled.replace(now) != now {
            canban_ui_kit::motion::layout(main_ref, canban_ui_kit::motion::PANEL_IN);
            canban_ui_kit::motion::layout(workbench_ref, canban_ui_kit::motion::PANEL_IN);
        }
    });
    let focus_gen = stored(0u64);

    main_ref.on_focus_in(move || {
        focus_gen.with(|g| *g = g.wrapping_add(1));
        ui.files.sidebar_focused.set(false);
    });
    workbench_ref.on_focus_in(move || {
        focus_gen.with(|g| *g = g.wrapping_add(1));
        ui.files.sidebar_focused.set(true);
    });
    workbench_ref.on_focus_out(move || {
        let epoch = focus_gen.with(|g| *g);
        ui.spawn(async move {
            next_frame().await;
            // Preserve focus if another focus/press event superseded this focus_out.
            if focus_gen.with(|g| *g) != epoch {
                return;
            }
            if !ui.files.sidebar_open.get_untracked() {
                ui.files.sidebar_focused.set(false);
                return;
            }
            if has_any_focused_editor_untracked(ui) {
                return;
            }
            // Clear sidebar focus only when focus genuinely moved out to an overlay/modal
            // outside the workspace. Clicking non-focusable sidebar buttons, unmounting inline
            // Task/comment/annotation editors, or focusing hosted native views (like the Shell
            // PTY) can drop DOM focus-within to `None` while the user is still in the workbench;
            // clicking or focusing `main_ref` or closing the sidebar clears `sidebar_focused`
            // explicitly.
            let pane = ui.focused_pane();
            let overlay_active = pane.page.get_untracked() == "new-card"
                || pane.has_blocking_overlay()
                || !ui.utility_bar.popup.get_untracked().is_empty()
                || ui.files.has_modal_open_untracked();
            if overlay_active {
                ui.files.sidebar_focused.set(false);
            }
        });
    });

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
                        if !wide.get_untracked() {
                            saved_standard.set(Some(size.0));
                        }
                    }
                })
                .child(
                    nsh_base::resizable_panel()
                        .size(move || px(total.get()) - width())
                        .min_size(move || px(total.get() - max_workbench()))
                        .child(
                            view()
                                .element_ref(&main_ref)
                                .flex_1()
                                .min_w(px(0.))
                                .min_h(px(0.))
                                .overflow_hidden()
                                .on_press_down(move || {
                                    focus_gen.with(|g| *g = g.wrapping_add(1));
                                    ui.files.sidebar_focused.set(false);
                                })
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
                                .on_press_down(move || {
                                    focus_gen.with(|g| *g = g.wrapping_add(1));
                                    ui.files.sidebar_focused.set(true);
                                })
                                .bg(BACKGROUND)
                                .child(when(move || mounted.get(), move || workbench_panel(ui))),
                        ),
                ),
        )
}

pub fn workbench_panel(ui: Ui) -> impl IntoElement {
    let chat_list_override = signal(false);
    let last_chat_thread = stored(ui.focused_pane().chats.selected_thread.get_untracked());
    let last_page = stored(ui.focused_pane().page.get_untracked());

    // Reset drilled card when switching chat threads or navigating to non-board/non-card pages.
    effect(move || {
        let pane = ui.focused_pane();
        let page = pane.page.get();
        let tid = pane.chats.selected_thread.get();
        let prev_tid = last_chat_thread.replace(tid.clone());
        let prev_page = last_page.replace(page.clone());
        if prev_tid != tid {
            ui.files.drilled_card.set(None);
            chat_list_override.set(false);
        }
        if prev_page != page && !matches!(page.as_str(), "board" | "card" | "review") {
            if let Some(preview_cid) = ui.files.workbench_card_preview.get_untracked() {
                ui.files.workbench_card_preview.set(None);
                if pane.card.get_untracked() == preview_cid {
                    pane.card.set(String::new());
                }
            }
            if page != "chats" {
                ui.files.drilled_card.set(None);
            }
        }
    });

    let focused_task = computed(move || {
        let pane = ui.focused_pane();
        let page = pane.page.get();
        let candidate = if let Some(drilled) = ui.files.drilled_card.get() {
            Some(drilled)
        } else if page == "chats" {
            if chat_list_override.get() {
                None
            } else {
                let tid = pane.chats.selected_thread.get();
                ui.snapshot
                    .with(|s| crate::chats::state::card_for_thread(s, &tid).map(|c| c.id.clone()))
            }
        } else if matches!(page.as_str(), "board" | "card" | "review") {
            let cid = pane.card.get();
            (!cid.is_empty()).then_some(cid)
        } else {
            None
        };
        candidate.filter(|cid| {
            ui.index
                .with(|idx| idx.cards.get(cid).is_some_and(|c| c.removed_at.is_none()))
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
            if scoped.is_some()
                && ui.files.drilled_card.get_untracked().is_none()
                && ui.files.workbench_project.get_untracked().is_some()
            {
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
            match resolve_workbench_project(ui) {
                WorkbenchProjectContext::Locked { project_id, .. }
                | WorkbenchProjectContext::Selected { project_id, .. } => Some(project_id),
                WorkbenchProjectContext::Unselected => None,
            }
        };
        if let Some(wt) = ui.files.workbench_worktree.get() {
            let still_valid = !wt.worktree_path.trim().is_empty()
                && ui.snapshot.with(|s| {
                    s.projects
                        .iter()
                        .find(|p| p.id == wt.project_id)
                        .is_some_and(|p| {
                            normalize_dir_for_cmp(&wt.worktree_path)
                                != normalize_dir_for_cmp(&p.directory)
                        })
                })
                && (active_pid.as_deref() == Some(wt.project_id.as_str())
                    || ui.files.workbench_project.get_untracked().as_deref()
                        == Some(wt.project_id.as_str()));
            if !still_valid {
                let _ = ui.files.workbench_worktree.try_set(None);
            }
        }
    });

    let tab = computed(move || ui.files.workbench_tab.get());
    let has_focused_task = computed(move || focused_task.get().is_some());
    let active_checkout = computed(move || resolve_workbench_checkout(ui));
    let git_status = signal(None::<(String, WorkbenchGitStatus)>);
    let git_fetch_ticket = signal(0_u64);

    // Keep the unified Right Workbench annotation pool synchronized to the active checkout
    // across both `Diff` and `Files` tabs so switching worktrees/projects isolates notes cleanly.
    effect(move || {
        let checkout = active_checkout.get();
        let _ = ui.index.get();
        super::workbench_annotations::sync_workbench_draft_scope(ui, checkout.as_ref());
    });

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

    // Fetch git.refs ONLY when Workbench is open on Diff / Files / Shell (never on Board or Swarm).
    effect(move || {
        let open = ui.files.sidebar_open.get();
        let cur_tab = tab.get();
        let _rev = ui.files.workbench_git_revision.get();
        let _summary_rev = ui.review_state.summary_revision.get();
        let checkout = active_checkout.get();
        let ticket = git_fetch_ticket.get_untracked().wrapping_add(1);
        git_fetch_ticket.set(ticket);
        if !open || matches!(cur_tab, WorkbenchTab::Board | WorkbenchTab::Swarm) {
            return;
        }
        let Some(target) = checkout else {
            let _ = git_status.try_set(None);
            return;
        };
        fetch_checkout_git_status(ui, target, git_status, git_fetch_ticket, ticket);
    });

    // Live counters / dots for Row 1 fixed-label tabs.
    let tasks_has_attention = computed(move || {
        let checkout = active_checkout.get()?;
        Some(super::workbench_tasks::project_has_attention_tasks(
            ui,
            &checkout.project_id,
        ))
    });
    let swarm_badge = computed(move || super::workbench_swarm::swarm_tab_badge(ui));
    let active_swarm_session =
        computed(move || super::workbench_swarm::active_session_thread_id(ui));
    let active_swarm_orch = computed(move || {
        let tid = active_swarm_session.get()?;
        ui.snapshot.with(|s| {
            s.chat_threads
                .iter()
                .find(|t| crate::chats::orchestration::same_session_thread(&t.id, &tid))
                .and_then(|t| t.active_orchestration.clone())
        })
    });
    let synced_swarm_once = stored(false);
    let last_swarm_session = stored(active_swarm_session.get_untracked());
    let last_swarm_sidebar_open = stored(ui.files.sidebar_open.get_untracked());
    let last_swarm_orch = stored(active_swarm_orch.get_untracked());
    effect(move || {
        let next_session = active_swarm_session.get();
        let is_open = ui.files.sidebar_open.get();
        let next_orch = active_swarm_orch.get();
        let first_sync = !synced_swarm_once.replace(true);
        let prev_session = last_swarm_session.replace(next_session.clone());
        let prev_open = last_swarm_sidebar_open.replace(is_open);
        let prev_orch = last_swarm_orch.replace(next_orch.clone());
        let orch_changed = prev_orch != next_orch;
        if first_sync
            || prev_session != next_session
            || (!prev_open && is_open)
            || (is_open && orch_changed)
        {
            super::workbench_swarm::sync_swarm_session_untracked(
                ui,
                next_session.as_deref(),
                orch_changed,
            );
        }
    });
    effect(move || {
        let cur_tab = tab.get();
        let visible = swarm_badge.with(|b| b.visible);
        if cur_tab == WorkbenchTab::Swarm && !visible {
            ui.files.workbench_tab.set(WorkbenchTab::Board);
        }
    });
    let diff_dirty_count = computed(move || {
        let target = active_checkout.get()?;
        let key = target.checkout_key();
        git_status.with(|entry| {
            entry
                .as_ref()
                .filter(|(k, st)| k == &key && st.is_git)
                .map(|(_, st)| {
                    if st.dirty_count > 0 {
                        st.dirty_count
                    } else if st.dirty {
                        1
                    } else {
                        0
                    }
                })
        })
    });
    let files_dirty = computed(move || {
        let scope = active_checkout.get().map(|t| ProjectFileScope {
            project_id: t.project_id,
            host: t.host_id,
            directory: t.cwd,
        });
        super::has_dirty_docs_in_scope(ui, scope.as_ref())
    });
    let shell_count = computed(move || {
        let checkout = active_checkout.get();
        super::workbench_shell::active_shell_count(ui, checkout.as_ref())
    });

    // Alt+1..4 (or Alt+1..5 when Swarm is visible) switches Workbench tabs when Workbench is focused
    // (disabled on Shell tab so terminals.rs Alt+1..9 shell-tab switching stays conflict-free).
    effect(move || {
        let open = ui.files.sidebar_open.get();
        let focused = ui.files.sidebar_focused.get();
        let cur_tab = tab.get();
        let show_swarm = swarm_badge.with(|b| b.visible);
        if !open
            || !focused
            || cur_tab == WorkbenchTab::Shell
            || ui.focused_pane().overlays.quick_open.get()
            || !ui.utility_bar.popup.get().is_empty()
            || ui.overlays.native_modal.get()
            || ui.files.has_modal_open()
        {
            return;
        }
        let visible_tabs: Vec<WorkbenchTab> = WorkbenchTab::ALL
            .into_iter()
            .filter(|t| *t != WorkbenchTab::Swarm || show_swarm)
            .collect();
        for (idx, target_tab) in visible_tabs.into_iter().enumerate() {
            let key = match idx {
                0 => "alt+1",
                1 => "alt+2",
                2 => "alt+3",
                3 => "alt+4",
                4 => "alt+5",
                _ => continue,
            };
            on_key_with(
                key,
                KeyOptions {
                    when: When::Always,
                    ..Default::default()
                },
                move |_| open_tab(ui, target_tab),
            );
        }
    });

    // 5-tab lazy keep-alive signals (never destroy state when switching tabs!).
    let board_mounted = signal(tab.get_untracked() == WorkbenchTab::Board);
    let swarm_mounted = signal(tab.get_untracked() == WorkbenchTab::Swarm);
    let diff_mounted = signal(tab.get_untracked() == WorkbenchTab::Diff);
    let files_mounted = signal(tab.get_untracked() == WorkbenchTab::Files);
    let shell_mounted = signal(tab.get_untracked() == WorkbenchTab::Shell);
    effect(move || match tab.get() {
        WorkbenchTab::Board => {
            if !board_mounted.get_untracked() {
                board_mounted.set(true);
            }
        }
        WorkbenchTab::Swarm => {
            if !swarm_mounted.get_untracked() {
                swarm_mounted.set(true);
            }
        }
        WorkbenchTab::Diff => {
            if !diff_mounted.get_untracked() {
                diff_mounted.set(true);
            }
        }
        WorkbenchTab::Files => {
            if !files_mounted.get_untracked() {
                files_mounted.set(true);
            }
        }
        WorkbenchTab::Shell => {
            if !shell_mounted.get_untracked() {
                shell_mounted.set(true);
            }
        }
    });

    let tabs = scroll()
        .horizontal()
        .scrollbar(false)
        .flex_1()
        .min_w(px(0.))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_0p5()
                .child(workbench_tab_button(
                    ui,
                    WorkbenchTab::Board,
                    tab,
                    move || {
                        tasks_has_attention
                            .get()
                            .unwrap_or(false)
                            .then(|| status_dot(ATTENTION).into_element())
                    },
                ))
                .child(when(
                    move || swarm_badge.with(|b| b.visible),
                    move || {
                        workbench_tab_button(ui, WorkbenchTab::Swarm, tab, move || {
                            let b = swarm_badge.get();
                            if b.waiting_permission > 0 {
                                Some(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_0p5()
                                        .child(status_dot(ATTENTION))
                                        .child(
                                            text(format!("{}", b.waiting_permission))
                                                .font_family(MONO_FONT)
                                                .tabular_nums()
                                                .text_size(px(10.5))
                                                .text_color(ATTENTION),
                                        )
                                        .into_element(),
                                )
                            } else if b.total > 0 {
                                let dot = if b.working > 0 { ACCENT } else { MUTED };
                                Some(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_0p5()
                                        .child(status_dot(dot))
                                        .child(
                                            muted(format!("{}/{}", b.working, b.total))
                                                .font_family(MONO_FONT)
                                                .tabular_nums()
                                                .text_size(px(10.5)),
                                        )
                                        .into_element(),
                                )
                            } else if b.subagents > 0 {
                                Some(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_0p5()
                                        .child(status_dot(ACCENT))
                                        .child(
                                            muted(format!("{}", b.subagents))
                                                .font_family(MONO_FONT)
                                                .tabular_nums()
                                                .text_size(px(10.5)),
                                        )
                                        .into_element(),
                                )
                            } else {
                                None
                            }
                        })
                    },
                ))
                .child(workbench_tab_button(
                    ui,
                    WorkbenchTab::Diff,
                    tab,
                    move || {
                        let count = diff_dirty_count.get().unwrap_or(0);
                        (count > 0).then(|| {
                            muted(format!("· {count}"))
                                .font_family(MONO_FONT)
                                .tabular_nums()
                                .text_size(px(10.5))
                                .into_element()
                        })
                    },
                ))
                .child(workbench_tab_button(
                    ui,
                    WorkbenchTab::Files,
                    tab,
                    move || {
                        files_dirty
                            .get()
                            .then(|| status_dot(ATTENTION).into_element())
                    },
                ))
                .child(workbench_tab_button(
                    ui,
                    WorkbenchTab::Shell,
                    tab,
                    move || {
                        let count = shell_count.get();
                        (count > 0).then(|| {
                            muted(format!("{count}"))
                                .font_family(MONO_FONT)
                                .tabular_nums()
                                .text_size(px(10.5))
                                .into_element()
                        })
                    },
                )),
        );

    let wide = ui.files.workbench_wide;
    let width_toggle = view()
        .flex_shrink_0()
        .tooltip(
            hint_tooltip(move || {
                if wide.get() {
                    "Standard Workbench width"
                } else {
                    "Wide Workbench width"
                }
            })
            .placement(Placement::Bottom),
        )
        .child(
            press_target()
                .w(px(28.))
                .h(px(28.))
                .rounded(px(RADIUS_SM))
                .items_center()
                .justify_center()
                .bg(move || if wide.get() { SELECTED } else { CLEAR })
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .accessibility_label(move || {
                    Some(
                        if wide.get() {
                            "Standard Workbench width"
                        } else {
                            "Wide Workbench width"
                        }
                        .into(),
                    )
                })
                .on_press(move || wide.update(|w| *w = !*w))
                .child(
                    icon_tinted(
                        Icon::Sidebar,
                        move || {
                            if wide.get() { ACCENT } else { MUTED }
                        },
                    )
                    .w(px(14.))
                    .h(px(14.)),
                ),
        );

    view()
        .flex_1()
        .w_full()
        .min_w(px(0.))
        .min_h(px(0.))
        .overflow_hidden()
        .flex_col()
        // Row 1: 42px aligned with main window top chrome (reserves trailing window-control inset)
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .h(px(42.))
                .pl_2()
                .pr(move || px(crate::frame::chrome_right_padding()))
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1()
                .bg(SURFACE)
                .border_b_1()
                .border_color(BORDER)
                .window_drag(true)
                .child(tabs.window_drag(false))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_0p5()
                        .flex_shrink_0()
                        .window_drag(false)
                        .child(width_toggle)
                        .child(chrome_button(Icon::Close, "Close Workbench", move |_| {
                            close(ui)
                        })),
                ),
        )
        // Row 2: 28px Unified Context & Git Ribbon (70px total chrome)
        .child(workbench_context_and_git_ribbon(
            ui,
            active_checkout,
            git_status,
            tab,
            has_focused_task,
        ))
        // Keep-alive tab bodies (all 5 mounted lazily and toggled via .hidden())
        .child(
            view()
                .flex_1()
                .w_full()
                .min_w(px(0.))
                .min_h(px(0.))
                .overflow_hidden()
                .flex_col()
                .style_when(move || tab.get() != WorkbenchTab::Board, |s| s.hidden())
                .accessibility_elements_hidden(move || tab.get() != WorkbenchTab::Board)
                .child(when(
                    move || board_mounted.get(),
                    move || {
                        super::workbench_tasks::workbench_tasks(
                            ui,
                            focused_task,
                            chat_list_override,
                        )
                    },
                )),
        )
        .child(
            view()
                .flex_1()
                .w_full()
                .min_w(px(0.))
                .min_h(px(0.))
                .overflow_hidden()
                .flex_col()
                .style_when(move || tab.get() != WorkbenchTab::Swarm, |s| s.hidden())
                .accessibility_elements_hidden(move || tab.get() != WorkbenchTab::Swarm)
                .child(when(
                    move || swarm_mounted.get(),
                    move || super::workbench_swarm::workbench_swarm(ui),
                )),
        )
        .child(
            view()
                .flex_1()
                .w_full()
                .min_w(px(0.))
                .min_h(px(0.))
                .overflow_hidden()
                .flex_col()
                .style_when(move || tab.get() != WorkbenchTab::Diff, |s| s.hidden())
                .accessibility_elements_hidden(move || tab.get() != WorkbenchTab::Diff)
                .child(when(move || diff_mounted.get(), move || workbench_diff(ui))),
        )
        .child(
            view()
                .flex_1()
                .w_full()
                .min_w(px(0.))
                .min_h(px(0.))
                .overflow_hidden()
                .flex_col()
                .style_when(move || tab.get() != WorkbenchTab::Files, |s| s.hidden())
                .accessibility_elements_hidden(move || tab.get() != WorkbenchTab::Files)
                .child(when(
                    move || files_mounted.get(),
                    move || workbench_files(ui),
                )),
        )
        .child(
            view()
                .flex_1()
                .w_full()
                .min_w(px(0.))
                .min_h(px(0.))
                .overflow_hidden()
                .flex_col()
                .style_when(move || tab.get() != WorkbenchTab::Shell, |s| s.hidden())
                .accessibility_elements_hidden(move || tab.get() != WorkbenchTab::Shell)
                .child(when(
                    move || shell_mounted.get(),
                    move || super::workbench_shell::workbench_shell(ui),
                )),
        )
        // Unified Bottom Annotation Bar + Notes/Conversation Drawers shared across Diff & Files
        .child(super::workbench_annotations::workbench_annotation_bar(
            ui,
            active_checkout,
            tab,
        ))
}

fn workbench_tab_button(
    ui: Ui,
    item: WorkbenchTab,
    active_tab: Memo<WorkbenchTab>,
    trailing: impl Fn() -> Option<AnyElement> + 'static,
) -> impl IntoElement {
    let selected = computed(move || active_tab.get() == item);
    let lbl = item.label();
    press_target()
        .h(px(28.))
        .px_1p5()
        .rounded(px(RADIUS_MD))
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .justify_center()
        .gap_1()
        .selected(move || selected.get())
        .bg(move || if selected.get() { SELECTED } else { CLEAR })
        .hover(|s| s.bg(INSET))
        .focus(|s| s.border_1().border_color(ACCENT))
        .accessibility_label(lbl)
        .on_press(move || open_tab(ui, item))
        .child(
            text(lbl)
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(move || if selected.get() { TEXT } else { MUTED }),
        )
        .child(dynamic(trailing))
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum WorkbenchProjectContext {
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

fn is_project_locked_page(page: &str) -> bool {
    matches!(
        page,
        "board"
            | "card"
            | "new-card"
            | "review"
            | "workflows"
            | "project-location"
            | "github-repository"
    )
}

fn project_name_in_snapshot(s: &canban_types::Snapshot, project_id: &str) -> Option<String> {
    s.projects
        .iter()
        .any(|p| p.id == project_id)
        .then(|| s.project_display_name(project_id))
}

#[derive(Clone, Copy)]
enum SignalTrack {
    Tracked,
    Untracked,
}

impl SignalTrack {
    fn get<T: Clone + 'static>(self, sig: Signal<T>) -> T {
        match self {
            Self::Tracked => sig.get(),
            Self::Untracked => sig.get_untracked(),
        }
    }

    fn with<T: 'static, R>(self, sig: Signal<T>, f: impl FnOnce(&T) -> R) -> R {
        match self {
            Self::Tracked => sig.with(f),
            Self::Untracked => sig.with_untracked(f),
        }
    }

    fn with_memo<T: 'static, R>(self, memo: Memo<T>, f: impl FnOnce(&T) -> R) -> R {
        match self {
            Self::Tracked => memo.with(f),
            Self::Untracked => memo.with_untracked(f),
        }
    }
}

pub(super) fn resolved_project_id_untracked(ui: Ui) -> Option<String> {
    let project_exists = |pid: &str| {
        ui.snapshot
            .with_untracked(|s| s.projects.iter().any(|p| p.id == pid))
    };
    let pane = ui.focused_pane();
    let page = pane.page.get_untracked();
    if page == "chats" {
        let tid = pane.chats.selected_thread.get_untracked();
        let scoped = ui
            .snapshot
            .with_untracked(|s| crate::chats::state::thread_scope_project_id(s, &tid));
        if let Some(pid) = scoped {
            return project_exists(&pid).then_some(pid);
        }
        return ui
            .files
            .workbench_project
            .get_untracked()
            .filter(|pid| project_exists(pid));
    }
    let active = pane.project.get_untracked();
    if is_project_locked_page(&page) && !active.is_empty() && project_exists(&active) {
        return Some(active);
    }
    if let Some(pid) = ui
        .files
        .workbench_project
        .get_untracked()
        .filter(|pid| project_exists(pid))
    {
        return Some(pid);
    }
    (!active.is_empty() && project_exists(&active)).then_some(active)
}

pub(super) fn resolve_workbench_project(ui: Ui) -> WorkbenchProjectContext {
    let lookup_name = |pid: &str| ui.snapshot.with(|s| project_name_in_snapshot(s, pid));
    let pane = ui.focused_pane();
    let page = pane.page.get();

    // Explicit worktree or drilled card project override takes precedence so cross-project
    // Task Diff/Shell jumps work even when the main pane is locked to another project.
    let explicit_pid = ui
        .files
        .workbench_worktree
        .get()
        .map(|wt| wt.project_id)
        .filter(|pid| !pid.is_empty())
        .or_else(|| {
            ui.files.drilled_card.get().and_then(|cid| {
                ui.index
                    .with(|idx| idx.cards.get(&cid).map(|c| c.project_id.clone()))
            })
        });
    if let Some(pid) = explicit_pid
        && let Some(project_name) = lookup_name(&pid)
    {
        return WorkbenchProjectContext::Selected {
            project_id: pid,
            project_name,
        };
    }

    if page == "chats" {
        let tid = pane.chats.selected_thread.get();
        let scoped = ui
            .snapshot
            .with(|s| crate::chats::state::thread_scope_project_id(s, &tid));
        if let Some(pid) = scoped {
            return match lookup_name(&pid) {
                Some(project_name) => WorkbenchProjectContext::Locked {
                    project_id: pid,
                    project_name,
                },
                None => WorkbenchProjectContext::Unselected,
            };
        }
        if let Some(pid) = ui.files.workbench_project.get()
            && let Some(project_name) = lookup_name(&pid)
        {
            return WorkbenchProjectContext::Selected {
                project_id: pid,
                project_name,
            };
        }
        return WorkbenchProjectContext::Unselected;
    }

    let active = pane.project.get();
    if is_project_locked_page(&page)
        && !active.is_empty()
        && let Some(project_name) = lookup_name(&active)
    {
        return WorkbenchProjectContext::Locked {
            project_id: active,
            project_name,
        };
    }

    // Non-chat / non-project-locked pages (Overview, Schedules, Settings, Insights, etc.):
    // honor explicit `workbench_project` selection first, then fall back to `pane.project`
    // as a switchable `Selected` context so the project picker never dead-ends.
    if let Some(pid) = ui.files.workbench_project.get()
        && let Some(project_name) = lookup_name(&pid)
    {
        return WorkbenchProjectContext::Selected {
            project_id: pid,
            project_name,
        };
    }
    if !active.is_empty()
        && let Some(project_name) = lookup_name(&active)
    {
        return WorkbenchProjectContext::Selected {
            project_id: active,
            project_name,
        };
    }
    WorkbenchProjectContext::Unselected
}

pub(super) fn workbench_project_picker(ui: Ui) -> impl IntoElement {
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
                                let _ = ui.files.workbench_worker_worktree.try_set(None);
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

pub(super) fn compact_icon_button(
    ic: Icon,
    tip: &'static str,
    on_press: impl Fn() + 'static,
) -> View {
    view()
        .flex_shrink_0()
        .tooltip(hint_tooltip(tip).placement(Placement::Bottom))
        .child(
            press_target()
                .w(px(22.))
                .h(px(22.))
                .items_center()
                .justify_center()
                .rounded(px(RADIUS_SM))
                .bg(CLEAR)
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .accessibility_label(tip)
                .on_press(on_press)
                .child(icon_tinted(ic, MUTED).w(px(13.)).h(px(13.))),
        )
}

pub(crate) fn normalize_dir_for_cmp(path: &str) -> &str {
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

pub(super) fn card_worktree_option_in_snapshot(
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

fn card_exists_in_index(idx: &crate::index::SnapshotIndex, card_id: &str) -> bool {
    idx.cards
        .get(card_id)
        .is_some_and(|c| c.removed_at.is_none())
}

fn active_context_card_id_inner(ui: Ui, track: SignalTrack) -> Option<String> {
    if let Some(drilled) = track.get(ui.files.drilled_card)
        && track.with_memo(ui.index, |idx| card_exists_in_index(idx, &drilled))
    {
        return Some(drilled);
    }
    let pane = ui.focused_pane();
    let page = track.get(pane.page);
    if page == "chats" {
        let tid = track.get(pane.chats.selected_thread);
        return track.with(ui.snapshot, |s| {
            crate::chats::state::card_for_thread(s, &tid).map(|c| c.id.clone())
        });
    }
    if matches!(page.as_str(), "board" | "card" | "review") {
        let cid = track.get(pane.card);
        if !cid.is_empty() {
            return track
                .with_memo(ui.index, |idx| card_exists_in_index(idx, &cid))
                .then_some(cid);
        }
    }
    None
}

fn active_context_card_id(ui: Ui) -> Option<String> {
    active_context_card_id_inner(ui, SignalTrack::Tracked)
}

fn focused_card_worktree_inner(
    ui: Ui,
    project_id: &str,
    track: SignalTrack,
) -> Option<CardWorktreeOption> {
    let card_id = active_context_card_id_inner(ui, track)?;
    track.with(ui.snapshot, |s| {
        card_worktree_option_in_snapshot(s, project_id, &card_id)
    })
}

fn active_worktree_in_snapshot(
    s: &canban_types::Snapshot,
    project_id: &str,
    wt: WorkbenchWorktreeTarget,
) -> Option<WorkbenchWorktreeTarget> {
    if wt.project_id != project_id || wt.worktree_path.trim().is_empty() {
        return None;
    }
    let differs_from_root = s
        .projects
        .iter()
        .find(|p| p.id == project_id)
        .is_some_and(|p| {
            normalize_dir_for_cmp(&wt.worktree_path) != normalize_dir_for_cmp(&p.directory)
        });
    differs_from_root.then_some(wt)
}

fn active_worktree_for_project_inner(
    ui: Ui,
    project_id: &str,
    track: SignalTrack,
) -> Option<WorkbenchWorktreeTarget> {
    if let Some(worker) = track.get(ui.files.workbench_worker_worktree)
        && !worker.worktree_path.trim().is_empty()
        && (worker.project_id.is_empty() || worker.project_id == project_id)
    {
        return Some(WorkbenchWorktreeTarget {
            project_id: project_id.to_owned(),
            worktree_path: worker.worktree_path,
            branch: worker.branch,
        });
    }
    let wt = track.get(ui.files.workbench_worktree)?;
    if wt.project_id != project_id || wt.worktree_path.trim().is_empty() {
        return None;
    }
    track.with(ui.snapshot, |s| {
        active_worktree_in_snapshot(s, project_id, wt)
    })
}

pub(super) fn active_worktree_for_project_untracked(
    ui: Ui,
    project_id: &str,
) -> Option<WorkbenchWorktreeTarget> {
    active_worktree_for_project_inner(ui, project_id, SignalTrack::Untracked)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkbenchCheckoutTarget {
    pub host_id: String,
    pub host_offline: bool,
    pub project_id: String,
    pub project_name: String,
    pub is_override: bool,
    pub cwd: String,
    pub(crate) card_worktree: Option<CardWorktreeOption>,
    pub using_card_worktree: bool,
    pub selected_worktree_label: Option<String>,
    pub(crate) worker_worktree: Option<WorkbenchWorkerWorktree>,
}

impl WorkbenchCheckoutTarget {
    pub(crate) fn checkout_key(&self) -> String {
        format!("{}:{}", self.host_id, self.cwd)
    }
}

pub fn parse_git_discovery(v: &Value) -> super::ProjectGitDiscovery {
    let checkouts = v
        .get("checkouts")
        .and_then(|arr| {
            serde_json::from_value::<Vec<canban_types::ProjectCheckout>>(arr.clone()).ok()
        })
        .unwrap_or_default();
    let default_branch = v["default_branch"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let default_base_ref = v["default_base_ref"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut local_branches = Vec::new();
    let mut remote_branches = Vec::new();
    if let Some(arr) = v["branches"].as_array() {
        for item in arr {
            let Some(name) = item["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            match item["kind"].as_str() {
                Some("remote") => remote_branches.push(name.to_owned()),
                _ => local_branches.push(name.to_owned()),
            }
        }
    }
    super::ProjectGitDiscovery {
        checkouts,
        default_branch,
        default_base_ref,
        local_branches,
        remote_branches,
    }
}

pub fn set_project_git_discovery(ui: Ui, project_id: &str, next: super::ProjectGitDiscovery) {
    if project_id.trim().is_empty() {
        return;
    }
    let changed = ui
        .files
        .discovered_checkouts
        .with_untracked(|map| map.get(project_id) != Some(&next));
    if changed {
        ui.files.discovered_checkouts.update(|map| {
            map.insert(project_id.to_owned(), next);
        });
    }
}

pub(crate) fn record_project_git_discovery(ui: Ui, project_id: &str, v: &Value) {
    if project_id.trim().is_empty() {
        return;
    }
    set_project_git_discovery(ui, project_id, parse_git_discovery(v));
}

/// Canonical checkout list for a Project, merging live `git.refs` discovery with `Snapshot`
/// Project / active Card (`Card::checkout()`) / ManagedWorktree overlays.
pub fn collect_project_checkouts(
    s: &canban_types::Snapshot,
    project_id: &str,
    discovery: Option<&super::ProjectGitDiscovery>,
) -> Vec<canban_types::ProjectCheckout> {
    let project = s.projects.iter().find(|p| p.id == project_id);
    let project_dir = project.map(|p| p.directory.as_str()).unwrap_or("");
    let project_branch = project.and_then(|p| p.target_branch.clone());

    let mut live_branch_by_norm: BTreeMap<String, String> = BTreeMap::new();
    if let Some(disc) = discovery {
        for co in &disc.checkouts {
            let norm = normalize_dir_for_cmp(&co.path).to_owned();
            if let Some(br) = co
                .branch
                .as_deref()
                .map(str::trim)
                .filter(|b| !b.is_empty())
            {
                live_branch_by_norm
                    .entry(norm)
                    .or_insert_with(|| br.to_owned());
            }
        }
    }

    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    // 1. Project root always comes first.
    if !project_dir.trim().is_empty() {
        let norm = normalize_dir_for_cmp(project_dir).to_owned();
        seen.insert(norm.clone());
        let branch = live_branch_by_norm.get(&norm).cloned().or(project_branch);
        out.push(canban_types::ProjectCheckout {
            kind: canban_types::ProjectCheckoutKind::Project,
            path: project_dir.to_owned(),
            branch,
            card_id: None,
            managed_worktree_id: None,
        });
    }

    // 2. Active Card worktrees (via canonical `Card::checkout()`), newest card number first.
    let mut active_cards: Vec<&canban_types::Card> = s
        .cards
        .iter()
        .filter(|c| c.project_id == project_id && c.removed_at.is_none() && c.archived_at.is_none())
        .collect();
    active_cards.sort_by_key(|c| std::cmp::Reverse(c.number));
    let active_card_ids: BTreeSet<&str> = active_cards.iter().map(|c| c.id.as_str()).collect();

    for c in active_cards {
        let Some(co) = c.checkout() else {
            continue;
        };
        let norm = normalize_dir_for_cmp(co.path).to_owned();
        if seen.insert(norm.clone()) {
            let branch = live_branch_by_norm
                .get(&norm)
                .cloned()
                .or_else(|| co.branch.map(str::to_owned));
            out.push(canban_types::ProjectCheckout {
                kind: canban_types::ProjectCheckoutKind::Card,
                path: co.path.to_owned(),
                branch,
                card_id: Some(c.id.clone()),
                managed_worktree_id: None,
            });
        }
    }

    // 3. Managed worktrees from Snapshot.
    for w in &s.worktrees {
        if w.project_id != project_id || w.path.trim().is_empty() {
            continue;
        }
        let norm = normalize_dir_for_cmp(&w.path).to_owned();
        if seen.insert(norm.clone()) {
            let branch = live_branch_by_norm
                .get(&norm)
                .cloned()
                .or_else(|| (!w.branch.trim().is_empty()).then(|| w.branch.trim().to_owned()));
            out.push(canban_types::ProjectCheckout {
                kind: canban_types::ProjectCheckoutKind::ManagedWorktree,
                path: w.path.clone(),
                branch,
                card_id: None,
                managed_worktree_id: Some(w.id.clone()),
            });
        }
    }

    // 4. Remaining discovered checkouts (e.g. external git worktrees created outside Canban).
    if let Some(disc) = discovery {
        for co in &disc.checkouts {
            let norm = normalize_dir_for_cmp(&co.path).to_owned();
            if norm.is_empty() || !seen.insert(norm) {
                continue;
            }
            let valid_card_id = co
                .card_id
                .as_deref()
                .filter(|cid| active_card_ids.contains(*cid))
                .map(str::to_owned);
            let kind = if valid_card_id.is_some() {
                canban_types::ProjectCheckoutKind::Card
            } else if co.managed_worktree_id.is_some() {
                canban_types::ProjectCheckoutKind::ManagedWorktree
            } else {
                canban_types::ProjectCheckoutKind::ExternalWorktree
            };
            out.push(canban_types::ProjectCheckout {
                kind,
                path: co.path.clone(),
                branch: co.branch.clone(),
                card_id: valid_card_id,
                managed_worktree_id: co.managed_worktree_id.clone(),
            });
        }
    }

    out
}

fn validate_project_worktree_path(
    s: &canban_types::Snapshot,
    project_id: &str,
    selected_path: &str,
    discovery: Option<&super::ProjectGitDiscovery>,
) -> Option<(String, Option<String>, Option<CardWorktreeOption>)> {
    let norm = normalize_dir_for_cmp(selected_path);
    if norm.is_empty() {
        return None;
    }
    for c in &s.cards {
        if c.project_id != project_id || c.removed_at.is_some() {
            continue;
        }
        let Some(co) = c.checkout() else {
            continue;
        };
        if normalize_dir_for_cmp(co.path) == norm {
            let br = co.branch.unwrap_or("").trim();
            let lbl = if br.is_empty() {
                format!("#{}", c.number)
            } else {
                format!("#{} {br}", c.number)
            };
            let card_opt = CardWorktreeOption {
                card_id: c.id.clone(),
                card_number: c.number,
                project_id: c.project_id.clone(),
                worktree_path: co.path.to_owned(),
                branch: br.to_owned(),
            };
            return Some((co.path.to_owned(), Some(lbl), Some(card_opt)));
        }
    }
    for w in &s.worktrees {
        if w.project_id == project_id && normalize_dir_for_cmp(&w.path) == norm {
            let lbl = (!w.branch.trim().is_empty()).then(|| w.branch.trim().to_owned());
            return Some((w.path.clone(), lbl, None));
        }
    }
    // If live `git.refs` discovery has populated checkouts for this project, validate against it
    // so externally-removed worktrees self-heal cleanly back to default checkout.
    if let Some(disc) = discovery
        && !disc.checkouts.is_empty()
    {
        return disc
            .checkouts
            .iter()
            .find(|co| normalize_dir_for_cmp(&co.path) == norm)
            .map(|co| {
                let lbl = co
                    .branch
                    .as_deref()
                    .map(str::trim)
                    .filter(|b| !b.is_empty())
                    .map(str::to_owned);
                (co.path.clone(), lbl, None)
            });
    }
    // Before `git.refs` finishes loading, trust server-persisted `selected_worktree_path`.
    // Leave `selected_worktree_label = None` when branch is unknown so live `current_git.branch`
    // is never masked by a folder basename.
    let term_branch = s
        .terminal_contexts
        .iter()
        .find(|ctx| {
            ctx.project_id.as_deref() == Some(project_id)
                && ctx
                    .directory_root
                    .as_deref()
                    .or(ctx.cwd.as_deref())
                    .is_some_and(|p| normalize_dir_for_cmp(p) == norm)
        })
        .and_then(|ctx| ctx.branch.as_deref())
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_owned);
    Some((selected_path.to_owned(), term_branch, None))
}

/// Pure single-source-of-truth checkout target resolution for any chat thread from `Snapshot`.
pub(crate) fn resolve_thread_checkout_target_in_snapshot(
    s: &canban_types::Snapshot,
    tid: &str,
) -> Option<WorkbenchCheckoutTarget> {
    resolve_thread_checkout_target_in_snapshot_with_discovery(s, tid, None)
}

pub fn resolve_thread_checkout_target_in_snapshot_with_discovery(
    s: &canban_types::Snapshot,
    tid: &str,
    discovery: Option<&BTreeMap<String, super::ProjectGitDiscovery>>,
) -> Option<WorkbenchCheckoutTarget> {
    let thread = s.chat_threads.iter().find(|t| t.id == tid);
    let selected_wt_path = thread
        .and_then(|t| t.selected_worktree_path.as_deref())
        .map(str::trim)
        .filter(|p| !p.is_empty());

    if let Some(card) = crate::chats::state::card_for_thread(s, tid) {
        let project = s.projects.iter().find(|p| p.id == card.project_id)?;
        let proj_disc = discovery.and_then(|m| m.get(&project.id));
        let host_id = s.project_host(&project.id).to_owned();
        let host_offline = s.is_host_offline(&host_id);
        let default_card_worktree = card_worktree_option_in_snapshot(s, &project.id, &card.id);
        let (cwd, using_card_worktree, selected_worktree_label, resolved_card_worktree) =
            match selected_wt_path {
                Some(sel)
                    if normalize_dir_for_cmp(sel) == normalize_dir_for_cmp(&project.directory) =>
                {
                    (
                        project.directory.clone(),
                        false,
                        None,
                        default_card_worktree,
                    )
                }
                Some(sel) => match validate_project_worktree_path(s, &project.id, sel, proj_disc) {
                    Some((valid_path, lbl, matched_card)) => (
                        valid_path,
                        true,
                        lbl,
                        matched_card.or(default_card_worktree),
                    ),
                    None => match &default_card_worktree {
                        Some(opt) if !opt.worktree_path.trim().is_empty() => {
                            let lbl = if opt.branch.is_empty() {
                                format!("#{}", opt.card_number)
                            } else {
                                format!("#{} {}", opt.card_number, opt.branch)
                            };
                            (
                                opt.worktree_path.clone(),
                                true,
                                Some(lbl),
                                default_card_worktree,
                            )
                        }
                        _ => (
                            project.directory.clone(),
                            false,
                            None,
                            default_card_worktree,
                        ),
                    },
                },
                None => match &default_card_worktree {
                    Some(opt) if !opt.worktree_path.trim().is_empty() => {
                        let lbl = if opt.branch.is_empty() {
                            format!("#{}", opt.card_number)
                        } else {
                            format!("#{} {}", opt.card_number, opt.branch)
                        };
                        (
                            opt.worktree_path.clone(),
                            true,
                            Some(lbl),
                            default_card_worktree,
                        )
                    }
                    _ => (
                        project.directory.clone(),
                        false,
                        None,
                        default_card_worktree,
                    ),
                },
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
            card_worktree: resolved_card_worktree,
            using_card_worktree,
            selected_worktree_label,
            worker_worktree: None,
        });
    }

    let thread = thread?;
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
    let proj_disc = discovery.and_then(|m| m.get(&project.id));
    let host_id = s.project_host(&project.id).to_owned();
    let host_offline = s.is_host_offline(&host_id);
    let (cwd, using_card_worktree, selected_worktree_label, card_worktree) = match selected_wt_path
    {
        Some(sel) if normalize_dir_for_cmp(sel) != normalize_dir_for_cmp(&project.directory) => {
            match validate_project_worktree_path(s, &project.id, sel, proj_disc) {
                Some((valid_path, lbl, matched_card)) => (valid_path, true, lbl, matched_card),
                None => (project.directory.clone(), false, None, None),
            }
        }
        _ => (project.directory.clone(), false, None, None),
    };
    Some(WorkbenchCheckoutTarget {
        host_id,
        host_offline,
        project_id: project.id.clone(),
        project_name: s.project_display_name(&project.id),
        is_override: false,
        cwd,
        card_worktree,
        using_card_worktree,
        selected_worktree_label,
        worker_worktree: None,
    })
}

/// Resolve the git checkout target for a specific chat thread (`Task` or `Project Conversation`).
pub fn resolve_thread_checkout_target(ui: Ui, thread_id: &str) -> Option<WorkbenchCheckoutTarget> {
    ui.files.discovered_checkouts.with(|disc| {
        ui.snapshot.with(|s| {
            resolve_thread_checkout_target_in_snapshot_with_discovery(s, thread_id, Some(disc))
        })
    })
}

/// Resolve the git checkout target for the currently selected chat thread when it is a
/// Task Conversation (`#N`) or a Project Conversation. Returns `None` for General
/// conversations, Bot main chats, and External chats without an associated project/worktree.
pub(crate) fn resolve_chat_checkout_target(ui: Ui) -> Option<WorkbenchCheckoutTarget> {
    let tid = ui.chats.selected_thread.get();
    resolve_thread_checkout_target(ui, &tid)
}

/// Persists a per-thread checkout switch via `chat.thread.update` (with optimistic `Snapshot`
/// overlay) and refreshes the Right Workbench git state atomically.
pub(crate) fn select_thread_checkout(
    ui: Ui,
    thread_id: String,
    host_offline: bool,
    next_path: Option<String>,
) {
    if thread_id.is_empty() {
        return;
    }
    if host_offline {
        ui.notify("Switch branch unavailable: host is offline");
        return;
    }
    batch(move || {
        let _ = ui.files.workbench_worker_worktree.try_set(None);
        let _ = ui.files.workbench_worktree.try_set(None);
        ui.files
            .workbench_git_revision
            .update(|n| *n = n.wrapping_add(1));
    });
    crate::chats::state::update_thread_worktree(ui, thread_id, next_path);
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
        && normalize_dir_for_cmp(&card_opt.worktree_path) == normalize_dir_for_cmp(&target.cwd)
    {
        params["card_id"] = json!(card_opt.card_id);
    }
    let project_id = target.project_id.clone();
    let host_id_check = target.host_id.clone();
    let is_non_root_cwd = target.using_card_worktree && !project_id.is_empty();
    ui.spawn(async move {
        let res = ui
            .call_in_window("git.refs", params, project_id.clone())
            .await;
        if git_fetch_ticket.try_get() != Some(ticket) {
            return;
        }
        match res {
            Ok(val) => {
                record_project_git_discovery(ui, &project_id, &val);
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
                // Self-heal stale externally-removed worktrees by refreshing project-root discovery once.
                if !is_now_offline && is_non_root_cwd {
                    let fallback_params = json!({
                        "host_id": host_id_check,
                        "project_id": project_id,
                    });
                    if let Ok(root_val) = ui
                        .call_in_window("git.refs", fallback_params, project_id.clone())
                        .await
                    {
                        record_project_git_discovery(ui, &project_id, &root_val);
                    }
                }
            }
        }
    });
}

fn describe_worktree_label(
    s: &canban_types::Snapshot,
    project_id: &str,
    wt: &WorkbenchWorktreeTarget,
) -> String {
    let norm = normalize_dir_for_cmp(&wt.worktree_path);
    if let Some(card) = s.cards.iter().find(|c| {
        c.project_id == project_id
            && c.removed_at.is_none()
            && c.worktree
                .as_deref()
                .or_else(|| c.workspace.as_ref().map(|w| w.path.as_str()))
                .is_some_and(|p| normalize_dir_for_cmp(p) == norm)
    }) {
        let br = if !wt.branch.trim().is_empty() {
            wt.branch.trim()
        } else {
            card.branch
                .as_deref()
                .or_else(|| card.workspace.as_ref().and_then(|w| w.branch.as_deref()))
                .unwrap_or("")
        };
        if br.is_empty() {
            return format!("#{}", card.number);
        }
        return format!("#{} {br}", card.number);
    }
    if !wt.branch.trim().is_empty() {
        return wt.branch.trim().to_owned();
    }
    filename(&wt.worktree_path).to_owned()
}

fn resolve_worker_checkout_from_snapshot(
    s: &canban_types::Snapshot,
    worker: WorkbenchWorkerWorktree,
    include_mode_in_label: bool,
) -> WorkbenchCheckoutTarget {
    let project_id = worker.project_id.clone();
    let project_name = if project_id.is_empty() {
        worker.worker_name.clone()
    } else {
        s.project_display_name(&project_id)
    };
    let host_id = if !worker.host_id.is_empty() {
        worker.host_id.clone()
    } else if !project_id.is_empty() {
        s.project_host(&project_id).to_owned()
    } else {
        "local".to_owned()
    };
    let host_offline = s.is_host_offline(&host_id);
    let cwd = worker.worktree_path.clone();
    let label = if include_mode_in_label && !worker.mode.is_empty() {
        format!("@{} · {}", worker.worker_name, worker.mode)
    } else {
        format!("@{}", worker.worker_name)
    };
    WorkbenchCheckoutTarget {
        host_id,
        host_offline,
        project_id,
        project_name,
        is_override: false,
        cwd,
        card_worktree: None,
        using_card_worktree: true,
        selected_worktree_label: Some(label),
        worker_worktree: Some(worker),
    }
}

fn resolve_checkout_from_snapshot(
    s: &canban_types::Snapshot,
    project_id: String,
    project_name: Option<String>,
    is_override: bool,
    card_worktree: Option<CardWorktreeOption>,
    selected_wt: Option<WorkbenchWorktreeTarget>,
) -> Option<WorkbenchCheckoutTarget> {
    let project = s.projects.iter().find(|p| p.id == project_id)?;
    let host_id = s.project_host(&project.id).to_owned();
    let host_offline = s.is_host_offline(&host_id);
    let project_name = project_name.unwrap_or_else(|| s.project_display_name(&project.id));
    let (cwd, using_card_worktree, selected_worktree_label) = match selected_wt {
        Some(wt) => {
            let lbl = describe_worktree_label(s, &project_id, &wt);
            (wt.worktree_path, true, Some(lbl))
        }
        None => (project.directory.clone(), false, None),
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
        selected_worktree_label,
        worker_worktree: None,
    })
}

fn resolve_workbench_checkout_inner(ui: Ui, track: SignalTrack) -> Option<WorkbenchCheckoutTarget> {
    if let Some(worker) = track.get(ui.files.workbench_worker_worktree)
        && !worker.worktree_path.trim().is_empty()
    {
        let include_mode = matches!(track, SignalTrack::Tracked);
        return Some(track.with(ui.snapshot, |s| {
            resolve_worker_checkout_from_snapshot(s, worker, include_mode)
        }));
    }

    // On the Chats page without a drilled card override, the active chat thread's checkout
    // target (`resolve_thread_checkout_target_in_snapshot`) is the single source of truth for
    // Top Chrome Context Branch Pill, Sync button, and Right Workbench (Diff / Files / Shell).
    let pane = ui.focused_pane();
    if track.get(pane.page) == "chats" && track.get(ui.files.drilled_card).is_none() {
        let tid = track.get(pane.chats.selected_thread);
        if let Some(chat_target) = track.with(ui.files.discovered_checkouts, |disc| {
            track.with(ui.snapshot, |s| {
                resolve_thread_checkout_target_in_snapshot_with_discovery(s, &tid, Some(disc))
            })
        }) {
            return Some(chat_target);
        }
    }

    let (project_id, project_name, is_override) = match track {
        SignalTrack::Tracked => {
            let ctx = resolve_workbench_project(ui);
            let is_override = ctx.is_selected_override();
            match ctx {
                WorkbenchProjectContext::Locked {
                    project_id,
                    project_name,
                }
                | WorkbenchProjectContext::Selected {
                    project_id,
                    project_name,
                } => (project_id, Some(project_name), is_override),
                WorkbenchProjectContext::Unselected => return None,
            }
        }
        SignalTrack::Untracked => (resolved_project_id_untracked(ui)?, None, false),
    };
    let card_worktree = focused_card_worktree_inner(ui, &project_id, track);
    let selected_wt = active_worktree_for_project_inner(ui, &project_id, track);
    track.with(ui.snapshot, |s| {
        resolve_checkout_from_snapshot(
            s,
            project_id,
            project_name,
            is_override,
            card_worktree,
            selected_wt,
        )
    })
}

pub(super) fn resolve_workbench_checkout(ui: Ui) -> Option<WorkbenchCheckoutTarget> {
    resolve_workbench_checkout_inner(ui, SignalTrack::Tracked)
}

pub fn resolve_workbench_checkout_untracked(ui: Ui) -> Option<WorkbenchCheckoutTarget> {
    resolve_workbench_checkout_inner(ui, SignalTrack::Untracked)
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
        .sync_state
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
        target
            .card_worktree
            .as_ref()
            .filter(|c| {
                normalize_dir_for_cmp(&c.worktree_path) == normalize_dir_for_cmp(&target.cwd)
            })
            .map(|c| c.card_id.clone())
    } else {
        None
    };

    ui.sync_state.pending_methods.update(|s| {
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
        if let Some(mut s) = ui.sync_state.pending_methods.try_get() {
            s.remove("git.sync");
            let _ = ui.sync_state.pending_methods.try_set(s);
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

fn build_checkout_menu_items(ui: Ui, target: &WorkbenchCheckoutTarget) -> Vec<MenuItem> {
    let mut items = Vec::new();
    let cur_norm = normalize_dir_for_cmp(&target.cwd).to_owned();
    let project_id = target.project_id.clone();
    let host_offline = target.host_offline;
    let chat_thread_id = if ui.focused_pane().page.get_untracked() == "chats"
        && ui.files.drilled_card.get_untracked().is_none()
    {
        let tid = ui.focused_pane().chats.selected_thread.get_untracked();
        ui.snapshot
            .with_untracked(|s| resolve_thread_checkout_target_in_snapshot(s, &tid))
            .filter(|ct| ct.project_id == project_id)
            .map(|_| tid)
    } else {
        None
    };

    let discovery = ui
        .files
        .discovered_checkouts
        .with_untracked(|m| m.get(&project_id).cloned());
    let (project_dir, checkouts, card_numbers) = ui.snapshot.with_untracked(|s| {
        let pdir = s
            .projects
            .iter()
            .find(|p| p.id == project_id)
            .map(|p| p.directory.clone())
            .unwrap_or_default();
        let list = collect_project_checkouts(s, &project_id, discovery.as_ref());
        let card_nums: BTreeMap<String, u64> = s
            .cards
            .iter()
            .filter(|c| c.project_id == project_id && c.removed_at.is_none())
            .map(|c| (c.id.clone(), c.number))
            .collect();
        (pdir, list, card_nums)
    });

    let is_root = !target.using_card_worktree || normalize_dir_for_cmp(&project_dir) == cur_norm;
    let chat_tid_root = chat_thread_id.clone();
    let main_path_for_task = target
        .card_worktree
        .is_some()
        .then(|| project_dir.clone())
        .filter(|p| !p.trim().is_empty());
    items.push(
        MenuItem::new(format!("{} (Project)", target.project_name))
            .checked(is_root)
            .disabled(chat_thread_id.is_some() && host_offline)
            .on_select(move || {
                if let Some(tid) = chat_tid_root.clone() {
                    select_thread_checkout(ui, tid, host_offline, main_path_for_task.clone());
                } else {
                    batch(move || {
                        let _ = ui.files.workbench_worker_worktree.try_set(None);
                        let _ = ui.files.workbench_worktree.try_set(None);
                    });
                }
            }),
    );

    // Put active focused card worktree right after Project root if present.
    let mut focused_wt_norm = None;
    if let Some(ref active_card) = target.card_worktree {
        let norm = normalize_dir_for_cmp(&active_card.worktree_path).to_owned();
        focused_wt_norm = Some(norm.clone());
        let lbl = if active_card.branch.is_empty() {
            format!("#{} (Task worktree)", active_card.card_number)
        } else {
            format!("#{} · {}", active_card.card_number, active_card.branch)
        };
        let wt_target = WorkbenchWorktreeTarget {
            project_id: active_card.project_id.clone(),
            worktree_path: active_card.worktree_path.clone(),
            branch: active_card.branch.clone(),
        };
        let chat_tid_card = chat_thread_id.clone();
        items.push(
            MenuItem::new(lbl)
                .checked(norm == cur_norm)
                .disabled(chat_thread_id.is_some() && host_offline)
                .on_select(move || {
                    if let Some(tid) = chat_tid_card.clone() {
                        select_thread_checkout(
                            ui,
                            tid,
                            host_offline,
                            Some(wt_target.worktree_path.clone()),
                        );
                    } else {
                        let wt = wt_target.clone();
                        batch(move || {
                            let _ = ui.files.workbench_worker_worktree.try_set(None);
                            let _ = ui.files.workbench_worktree.try_set(Some(wt));
                        });
                    }
                }),
        );
    }

    let extra_checkouts: Vec<_> = checkouts
        .into_iter()
        .filter(|co| {
            co.kind != canban_types::ProjectCheckoutKind::Project
                && focused_wt_norm
                    .as_deref()
                    .is_none_or(|f| f != normalize_dir_for_cmp(&co.path))
        })
        .take(30)
        .collect();

    if !extra_checkouts.is_empty() {
        items.push(MenuItem::separator());
    }
    for co in extra_checkouts {
        let norm = normalize_dir_for_cmp(&co.path).to_owned();
        let branch = co.branch.unwrap_or_default();
        let lbl = if let Some(num) = co
            .card_id
            .as_deref()
            .and_then(|cid| card_numbers.get(cid).copied())
        {
            if branch.trim().is_empty() {
                format!("#{num}")
            } else {
                format!("#{num} · {}", branch.trim())
            }
        } else if !branch.trim().is_empty() {
            branch.trim().to_owned()
        } else {
            filename(&co.path).to_owned()
        };
        let wt_target = WorkbenchWorktreeTarget {
            project_id: project_id.clone(),
            worktree_path: co.path,
            branch,
        };
        let chat_tid_wt = chat_thread_id.clone();
        items.push(
            MenuItem::new(lbl)
                .checked(norm == cur_norm)
                .disabled(chat_thread_id.is_some() && host_offline)
                .on_select(move || {
                    if let Some(tid) = chat_tid_wt.clone() {
                        select_thread_checkout(
                            ui,
                            tid,
                            host_offline,
                            Some(wt_target.worktree_path.clone()),
                        );
                    } else {
                        let wt = wt_target.clone();
                        batch(move || {
                            let _ = ui.files.workbench_worker_worktree.try_set(None);
                            let _ = ui.files.workbench_worktree.try_set(Some(wt));
                        });
                    }
                }),
        );
    }

    if target.is_override {
        items.push(MenuItem::separator());
        items.push(MenuItem::new("Switch project…").on_select(move || {
            batch(move || {
                let _ = ui.files.workbench_worker_worktree.try_set(None);
                let _ = ui.files.workbench_worktree.try_set(None);
                let _ = ui.files.workbench_project.try_set(None);
            });
        }));
    }

    items
}

/// Row 2: Single 28px Unified Context & Git Ribbon (total chrome = 42 + 28 = 70px).
fn workbench_context_and_git_ribbon(
    ui: Ui,
    active_checkout: Memo<Option<WorkbenchCheckoutTarget>>,
    git_status: Signal<Option<(String, WorkbenchGitStatus)>>,
    tab: Memo<WorkbenchTab>,
    has_focused_task: Memo<bool>,
) -> impl IntoElement {
    let syncing_memo = computed(move || ui.is_method_pending("git.sync"));
    dynamic(move || {
        let cur_tab = tab.get();
        // Hidden on Swarm (has its own 28px ribbon) and on Board when Task detail is open.
        if cur_tab == WorkbenchTab::Swarm
            || (cur_tab == WorkbenchTab::Board && has_focused_task.get())
        {
            return view().into_element();
        }
        let Some(target) = active_checkout.get() else {
            return view().into_element();
        };

        // Left: Worker worktree dismissible scope pill OR Checkout/Project switcher dropdown.
        let left_context = if let Some(ref worker) = target.worker_worktree {
            let pill_label = if worker.mode.is_empty() {
                format!("@{}", worker.worker_name)
            } else {
                format!("@{} · {}", worker.worker_name, worker.mode)
            };
            view()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_1()
                .child(
                    view()
                        .h(px(20.))
                        .px_1p5()
                        .rounded(px(RADIUS_SM))
                        .bg(SELECTED)
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .tooltip(hint_tooltip(worker.worktree_path.clone()))
                        .child(
                            icon_tinted(Icon::Branch, ACCENT)
                                .w(px(11.))
                                .h(px(11.))
                                .flex_shrink_0(),
                        )
                        .child(
                            text(pill_label)
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(ACCENT)
                                .truncate()
                                .min_w(px(0.)),
                        )
                        .child(
                            press_target()
                                .w(px(14.))
                                .h(px(14.))
                                .rounded(px(RADIUS_SM))
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(INSET))
                                .accessibility_label("Exit worker worktree scope")
                                .on_press(move || clear_worker_worktree(ui))
                                .child(icon_tinted(Icon::Close, ACCENT).w(px(10.)).h(px(10.))),
                        ),
                )
                .into_element()
        } else {
            let switcher_anchor = element_ref();
            let target_menu = target.clone();
            let expected_key = target.checkout_key();
            let live_branch = git_status.with(|entry| {
                entry
                    .as_ref()
                    .filter(|(k, st)| k == &expected_key && st.is_git && !st.branch.is_empty())
                    .map(|(_, st)| st.branch.clone())
            });
            let active_label = if let Some(ref wt_lbl) = target.selected_worktree_label {
                wt_lbl.clone()
            } else if target.using_card_worktree {
                live_branch.unwrap_or_else(|| filename(&target.cwd).to_owned())
            } else {
                target.project_name.clone()
            };
            let is_wt = target.using_card_worktree;
            press_target()
                .element_ref(&switcher_anchor)
                .flex_shrink(1.0)
                .min_w(px(0.))
                .max_w(Percentage(0.58))
                .h(px(22.))
                .px_1()
                .rounded(px(RADIUS_SM))
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .flex_row()
                .items_center()
                .gap_1()
                .overflow_hidden()
                .tooltip(hint_tooltip(target.cwd.clone()))
                .on_press(move || {
                    let items = build_checkout_menu_items(ui, &target_menu);
                    ui.spawn(async move {
                        if let Some(bounds) = switcher_anchor.measure().await {
                            popup_menu_at(
                                items,
                                point(bounds.page.x, bounds.page.y + bounds.frame.size.height),
                            )
                            .await;
                        }
                    });
                })
                .child(
                    icon_tinted(if is_wt { Icon::Branch } else { Icon::Folder }, MUTED)
                        .w(px(11.5))
                        .h(px(11.5))
                        .flex_shrink_0(),
                )
                .child(
                    label(active_label)
                        .font_weight(FontWeight::MEDIUM)
                        .text_size(px(11.5))
                        .truncate()
                        .min_w(px(0.)),
                )
                .child(
                    icon_tinted(Icon::ChevronDown, MUTED)
                        .w(px(10.5))
                        .h(px(10.5))
                        .flex_shrink_0(),
                )
                .into_element()
        };

        // Right: Board shows only `Open full board` (no git.refs); Diff/Files/Shell show compact Git + tab icon.
        let mut right_side = view()
            .flex_row()
            .items_center()
            .gap_1()
            .flex_shrink(1.0)
            .min_w(px(0.));

        if cur_tab == WorkbenchTab::Board {
            let pid_open = target.project_id.clone();
            if !pid_open.is_empty() {
                right_side = right_side.child(compact_icon_button(
                    Icon::Board,
                    "Open full board",
                    move || {
                        let pane = ui.focused_pane();
                        pane.project.set(pid_open.clone());
                        pane.open_board();
                    },
                ));
            }
        } else {
            let expected_key = target.checkout_key();
            let current_git = git_status.with(|entry| {
                entry
                    .as_ref()
                    .filter(|(k, st)| k == &expected_key && st.is_git)
                    .map(|(_, st)| st.clone())
            });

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

                right_side = right_side.child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .min_w(px(0.))
                        .flex_shrink(1.0)
                        .max_w(px(110.))
                        .overflow_hidden()
                        .tooltip(hint_tooltip(format!("{} · {}", st.branch, target.cwd)))
                        .child(
                            icon_tinted(Icon::Branch, MUTED)
                                .w(px(10.5))
                                .h(px(10.5))
                                .flex_shrink_0(),
                        )
                        .child(
                            muted(st.branch.clone())
                                .font_family(MONO_FONT)
                                .text_size(px(11.))
                                .min_w(px(0.))
                                .flex_shrink(1.0)
                                .truncate(),
                        ),
                );

                if st.dirty {
                    let dirty_hint = if st.dirty_count > 0 {
                        format!("{} uncommitted changes — open Diff", st.dirty_count)
                    } else {
                        "Uncommitted changes — open Diff".to_owned()
                    };
                    right_side = right_side.child(
                        press_target()
                            .h(px(20.))
                            .px_1()
                            .rounded(px(RADIUS_SM))
                            .items_center()
                            .justify_center()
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
                    .min_w(px(22.))
                    .h(px(22.))
                    .px_1()
                    .rounded(px(RADIUS_SM))
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap_0p5()
                    .flex_shrink_0()
                    .bg(CLEAR)
                    .hover(|s| s.bg(INSET))
                    .active(|s| s.opacity(0.6))
                    .focus(|s| s.border_1().border_color(ACCENT))
                    .disabled_style(|s| s.opacity(0.4))
                    .disabled(move || sync_disabled)
                    .accessibility_label(move || Some(a11y_label.clone().into()))
                    .tooltip(hint_tooltip(sync_hint).placement(Placement::Bottom))
                    .on_press(move |_: &()| {
                        sync_workbench_git(ui, target_sync.clone(), st_sync.clone());
                    })
                    .child(
                        icon_tinted(Icon::Refresh, icon_color)
                            .w(px(11.5))
                            .h(px(11.5))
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
                            .text_size(px(10.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if sync_disabled { MUTED } else { TEXT })
                            .flex_shrink_0(),
                    );
                }
                right_side = right_side.child(sync_btn);
            }

            if cur_tab == WorkbenchTab::Diff {
                let pid_open = target.project_id.clone();
                let wt_cwd = target.using_card_worktree.then(|| target.cwd.clone());
                right_side = right_side.child(compact_icon_button(
                    Icon::Expand,
                    "Open full Git view",
                    move || {
                        let pane = ui.focused_pane();
                        if !pid_open.is_empty() {
                            pane.project.set(pid_open.clone());
                        }
                        if let Some(ref cwd) = wt_cwd {
                            crate::review::git_ops::select_checkout(pane, cwd.clone());
                            pane.navigate("review");
                        } else {
                            crate::review::open_compare(pane);
                        }
                    },
                ));
            }
        }

        view()
            .w_full()
            .h(px(28.))
            .min_w(px(0.))
            .overflow_hidden()
            .flex_shrink_0()
            .px_2()
            .border_b_1()
            .border_color(BORDER)
            .flex_row()
            .items_center()
            .justify_between()
            .gap_1p5()
            .child(left_context)
            .child(right_side)
            .into_element()
    })
}

fn workbench_diff(ui: Ui) -> impl IntoElement {
    let active_checkout = computed(move || resolve_workbench_checkout(ui));
    let diff_project = signal(String::new());
    let diff_card = signal(String::new());
    let diff_review_state = ui.files.workbench_review_state;
    diff_review_state.compact.set(true);
    diff_review_state.sidebar_open.set(false);
    diff_review_state.compact_commits_open.set(false);
    let diff_ui = Ui {
        project: diff_project,
        card: diff_card,
        review_state: diff_review_state,
        ..ui
    };
    crate::review::init_compact(diff_ui);
    let last_diff_cwd = stored(diff_ui.review_state.checkout_cwd.get_untracked());
    let last_git_rev = stored(ui.files.workbench_git_revision.get_untracked());

    effect(move || {
        let checkout = active_checkout.get();
        let (next_pid, next_cwd, next_repo) = match checkout {
            Some(ref t) => {
                if t.project_id.is_empty() && !t.cwd.is_empty() {
                    (
                        String::new(),
                        t.cwd.clone(),
                        Some(crate::review::RepositoryLocation {
                            host_id: if t.host_id.is_empty() {
                                "local".to_owned()
                            } else {
                                t.host_id.clone()
                            },
                            root: t.cwd.clone(),
                        }),
                    )
                } else {
                    let cwd = if t.using_card_worktree || t.worker_worktree.is_some() {
                        t.cwd.clone()
                    } else {
                        String::new()
                    };
                    (t.project_id.clone(), cwd, None)
                }
            }
            None => (String::new(), String::new(), None),
        };
        let next_card = String::new();
        let had_checkout = !diff_project.get_untracked().is_empty()
            || diff_ui
                .review_state
                .repository
                .with_untracked(Option::is_some);
        let repo_changed = diff_ui.review_state.repository.get_untracked() != next_repo;
        let cwd_changed = last_diff_cwd.with(|prev| *prev != next_cwd);
        let proj_changed =
            diff_project.get_untracked() != next_pid || diff_card.get_untracked() != next_card;
        if proj_changed || cwd_changed || repo_changed {
            last_diff_cwd.replace(next_cwd.clone());
            let has_next_checkout = !next_pid.is_empty() || next_repo.is_some();
            crate::review::bind_repository(diff_ui, next_repo.clone());
            batch(move || {
                let _ = diff_project.try_set(next_pid);
                let _ = diff_card.try_set(next_card);
                if proj_changed || repo_changed {
                    diff_ui.review_state.read_context.with(String::clear);
                }
                let _ = diff_ui.review_state.checkout_cwd.try_set(next_cwd);
                let _ = diff_ui.review_state.review_card_id.try_set(String::new());
                let _ = diff_ui.review_state.mode.try_set("git".to_owned());
                let _ = diff_ui.review_state.base_ref.try_set(String::new());
                let _ = diff_ui.review_state.compare_ref.try_set(String::new());
                let _ = diff_ui.review_state.three_dot.try_set(false);
                let _ = diff_ui.review_state.log_branch.try_set(String::new());
                let _ = diff_ui.review_state.log_commits.try_set(Vec::new());
                let _ = diff_ui.review_state.log_has_more.try_set(false);
                let _ = diff_ui.review_state.selected_file.try_set(String::new());
                let _ = diff_ui.review_state.active_line.try_set(None);
                let _ = diff_ui.review_state.error.try_set(String::new());
            });
            super::workbench_annotations::sync_workbench_draft_scope(ui, checkout.as_ref());
            if had_checkout && has_next_checkout && diff_ui.has_rpc_dispatcher() {
                last_git_rev.replace(ui.files.workbench_git_revision.get_untracked());
                crate::review::invalidate_reads(diff_ui);
                crate::review::load_refs_and_compare(diff_ui, true);
                if diff_ui.review_state.compact_commits_open.get_untracked() {
                    crate::review::git_ops::load_branch_log(
                        diff_ui,
                        diff_ui.review_state.log_branch.get_untracked(),
                        false,
                    );
                }
            }
        }
    });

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
            let has_target = !diff_project.get_untracked().is_empty()
                || diff_ui
                    .review_state
                    .repository
                    .with_untracked(Option::is_some);
            if ui.files.sidebar_open.get_untracked()
                && ui.files.workbench_tab.get_untracked() == WorkbenchTab::Diff
                && diff_ui.has_rpc_dispatcher()
                && has_target
            {
                crate::review::invalidate_reads(diff_ui);
                crate::review::load_refs_and_compare(diff_ui, false);
            }
        }
    });

    let has_checkout = computed(move || active_checkout.with(Option::is_some));

    view()
        .flex_1()
        .w_full()
        .min_h(px(0.))
        .min_w(px(0.))
        .overflow_hidden()
        .flex_col()
        .child(dynamic(move || {
            if has_checkout.get() {
                untracked(|| crate::review::screen(diff_ui).into_element())
            } else {
                untracked(|| workbench_project_picker(ui).into_element())
            }
        }))
}

pub(super) fn active_project_file_scope_untracked(ui: Ui) -> Option<ProjectFileScope> {
    if let Some(worker) = ui.files.workbench_worker_worktree.get_untracked()
        && !worker.worktree_path.trim().is_empty()
    {
        let host = if !worker.host_id.is_empty() {
            worker.host_id
        } else {
            ui.snapshot
                .with_untracked(|s| s.project_host(&worker.project_id).to_owned())
        };
        return Some(ProjectFileScope {
            project_id: worker.project_id,
            host,
            directory: worker.worktree_path,
        });
    }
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
        let checkout = resolve_workbench_checkout(ui)?;
        let project_filter = ProjectFileScope {
            project_id: checkout.project_id.clone(),
            host: checkout.host_id,
            directory: checkout.cwd,
        };
        Some((checkout.project_id, Some(project_filter)))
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
