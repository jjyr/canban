//! Unified window-owned collapsible right workbench: `[Board | Diff | Files | >_]`.
//!
//! Owns the single `canban_ui_kit::split::horizontal_group` split and deterministic `Cmd+J`
//! focus handoff between the active chat composer (`sidebar_focused = false`) and the pure
//! human auxiliary shell PTY (`sidebar_focused = true`).
use super::*;
use crate::presenter::dispatch_complete;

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
            Self::Board => "Board",
            Self::Diff => "Diff",
            Self::Files => "Files",
            Self::Shell => ">_",
        }
    }
}

pub(crate) fn toggle(ui: Ui) {
    let open = !ui.files.sidebar_open.get_untracked();
    if open {
        open_tab(ui, ui.files.workbench_tab.get_untracked());
    } else {
        close(ui);
    }
}

pub fn open_tab(ui: Ui, tab: WorkbenchTab) {
    batch(move || {
        // Mutual exclusion: opening right Workbench closes Bot Drawer.
        ui.chats.drawer_open.set(false);
        ui.focused_pane().chats.drawer_open.set(false);
        ui.files.workbench_tab.set(tab);
        ui.files.sidebar_open.set(true);
        ui.files.sidebar_focused.set(true);
        if tab == WorkbenchTab::Shell {
            ui.terminal_focus.update(|n| *n = n.wrapping_add(1));
        }
    });
}

pub fn open_worktree_tab(ui: Ui, target: WorkbenchWorktreeTarget, tab: WorkbenchTab) {
    let target_project = target.project_id.clone();
    let target_path = target.worktree_path.clone();
    batch(move || {
        ui.chats.drawer_open.set(false);
        ui.focused_pane().chats.drawer_open.set(false);
        if !target_project.is_empty() {
            ui.files.workbench_project.set(Some(target_project));
        }
        ui.files.workbench_worktree.set(Some(target));
        ui.files.workbench_tab.set(tab);
        ui.files.sidebar_open.set(true);
        ui.files.sidebar_focused.set(true);
        if tab == WorkbenchTab::Shell {
            ui.terminal_focus.update(|n| *n = n.wrapping_add(1));
        }
    });
    if tab == WorkbenchTab::Shell && !target_path.is_empty() {
        let existing = ui.terminal_entries.with_untracked(|entries| {
            entries.iter().find_map(|e| {
                if !e.listed() || e.saved.agent.is_some() {
                    return None;
                }
                let cwd = e
                    .location
                    .as_ref()
                    .and_then(|loc| loc.cwd.as_deref())
                    .unwrap_or("");
                (cwd == target_path).then(|| e.saved.id.clone())
            })
        });
        if let Some(id) = existing {
            let _ = ui.files.shell_terminal_id.try_set(id);
        } else {
            create_auxiliary_shell(ui);
        }
    }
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
        && let Some(wt) = active_worktree_for_project_untracked(ui, &pid)
        && let Some((host, name)) = ui.snapshot.with_untracked(|s| {
            s.projects
                .iter()
                .find(|p| p.id == pid)
                .map(|p| (s.project_host(&p.id).to_owned(), p.name.clone()))
        })
    {
        target.files.scope.set(Some(make_scope(
            host,
            wt.worktree_path,
            format!("{name} · {}", wt.branch),
        )));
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

fn workbench_panel(ui: Ui) -> impl IntoElement {
    effect(move || {
        let pane = ui.focused_pane();
        let page = pane.page.get();
        let active_pid = if page == "chats" {
            let tid = pane.chats.selected_thread.get();
            let scoped = ui
                .snapshot
                .with(|s| crate::chats::state::thread_scope_project_id(s, &tid));
            if scoped.is_some() && ui.files.workbench_project.get_untracked().is_some() {
                let _ = ui.files.workbench_project.try_set(None);
            }
            scoped.or_else(|| ui.files.workbench_project.get())
        } else {
            let active = pane.project.get();
            (!active.is_empty()).then_some(active)
        };
        if let Some(wt) = ui.files.workbench_worktree.get_untracked()
            && active_pid.as_deref() != Some(wt.project_id.as_str())
        {
            let _ = ui.files.workbench_worktree.try_set(None);
        }
    });

    let tab = computed(move || ui.files.workbench_tab.get());
    let mut tabs = view().flex_row().items_center().gap_1();
    for item in WorkbenchTab::ALL {
        tabs = tabs.child(compact_segment(
            item.label(),
            None,
            move || tab.get() == item,
            move |_| open_tab(ui, item),
        ));
    }

    view()
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .flex_col()
        .child(
            view()
                .h(px(34.))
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
        .child(dynamic(move || match tab.get() {
            WorkbenchTab::Board => workbench_board(ui).into_element(),
            WorkbenchTab::Diff => workbench_diff(ui).into_element(),
            WorkbenchTab::Files => workbench_files(ui).into_element(),
            WorkbenchTab::Shell => workbench_shell(ui).into_element(),
        }))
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
        .min_h(px(0.))
        .min_w(px(0.))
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

#[derive(Clone, PartialEq, Eq)]
struct MiniCardRow {
    id: String,
    number: u64,
    title: String,
    stage: String,
}

#[derive(Clone, PartialEq, Eq)]
struct MiniBoardModel {
    project_id: String,
    project_name: String,
    is_override: bool,
    cards: Vec<MiniCardRow>,
}

fn workbench_board(ui: Ui) -> impl IntoElement {
    let ctx = computed(move || resolve_workbench_project(ui));

    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .child(dynamic(move || match ctx.get() {
            WorkbenchProjectContext::Unselected => workbench_project_picker(ui).into_element(),
            c @ (WorkbenchProjectContext::Locked { .. }
            | WorkbenchProjectContext::Selected { .. }) => {
                let is_override = c.is_selected_override();
                let (pid, project_name) = match c {
                    WorkbenchProjectContext::Locked {
                        project_id,
                        project_name,
                    }
                    | WorkbenchProjectContext::Selected {
                        project_id,
                        project_name,
                    } => (project_id, project_name),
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
                            .map(|c| MiniCardRow {
                                id: c.id.clone(),
                                number: c.number,
                                title: c.title.clone(),
                                stage: c.stage.clone(),
                            })
                            .collect()
                    });
                    MiniBoardModel {
                        project_id: pid_for_cards.clone(),
                        project_name: project_name.clone(),
                        is_override,
                        cards,
                    }
                });
                let pid_open = pid.clone();
                view()
                    .flex_1()
                    .min_h(px(0.))
                    .min_w(px(0.))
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
                            .gap_2()
                            .child(
                                label(move || model.with(|m| m.project_name.clone()))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(12.5))
                                    .truncate()
                                    .min_w(px(0.)),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .flex_shrink_0()
                                    .children(is_override.then(|| {
                                        compact_action("Change", Variant::Quiet, move |_| {
                                            batch(move || {
                                                let _ = ui.files.workbench_worktree.try_set(None);
                                                let _ = ui.files.workbench_project.try_set(None);
                                            });
                                        })
                                    }))
                                    .child(compact_action(
                                        "Full Board",
                                        Variant::Quiet,
                                        move |_| {
                                            let pane = ui.focused_pane();
                                            pane.project.set(pid_open.clone());
                                            pane.open_board();
                                        },
                                    )),
                            ),
                    )
                    .child(scroll().flex_1().min_h(px(0.)).child(dynamic(move || {
                        let m = model.get();
                        let _ = (&m.project_id, m.is_override);
                        if m.cards.is_empty() {
                            return view()
                                .p_5()
                                .items_center()
                                .child(muted("No cards").text_size(px(12.5)))
                                .into_element();
                        }
                        let mut list = view().px_2().py_1().gap_0();
                        for card in m.cards {
                            let cid = card.id.clone();
                            list = list.child(
                                press_target()
                                    .w_full()
                                    .px_2()
                                    .py_2()
                                    .border_b_1()
                                    .border_color(BORDER)
                                    .hover(|s| s.bg(INSET))
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .on_press(move || {
                                        let pane = ui.focused_pane();
                                        pane.open_card(cid.clone());
                                    })
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .min_w(px(0.))
                                            .flex_1()
                                            .child(
                                                muted(format!("#{}", card.number))
                                                    .text_size(px(11.5)),
                                            )
                                            .child(
                                                label(card.title)
                                                    .text_size(px(12.5))
                                                    .truncate()
                                                    .min_w(px(0.)),
                                            ),
                                    )
                                    .child(status(card.stage, Tone::Neutral)),
                            );
                        }
                        list.into_element()
                    })))
                    .into_element()
            }
        }))
}

fn active_worktree_for_project(ui: Ui, project_id: &str) -> Option<WorkbenchWorktreeTarget> {
    ui.files
        .workbench_worktree
        .get()
        .filter(|wt| wt.project_id == project_id && !wt.worktree_path.is_empty())
}

pub(super) fn active_worktree_for_project_untracked(
    ui: Ui,
    project_id: &str,
) -> Option<WorkbenchWorktreeTarget> {
    ui.files
        .workbench_worktree
        .get_untracked()
        .filter(|wt| wt.project_id == project_id && !wt.worktree_path.is_empty())
}

fn workbench_diff(ui: Ui) -> impl IntoElement {
    let ctx = computed(move || resolve_workbench_project(ui));
    let diff_project = signal(String::new());
    let diff_card = signal(String::new());
    let diff_ui = Ui {
        project: diff_project,
        card: diff_card,
        review_state: crate::review::State::new(),
        ..ui
    };

    effect(move || {
        let pane = ui.focused_pane();
        let page = pane.page.get();
        let next_pid = match ctx.get() {
            WorkbenchProjectContext::Locked { project_id, .. }
            | WorkbenchProjectContext::Selected { project_id, .. } => project_id,
            WorkbenchProjectContext::Unselected => String::new(),
        };
        let active_wt = active_worktree_for_project(ui, &next_pid);
        let next_cwd = active_wt
            .as_ref()
            .map(|w| w.worktree_path.clone())
            .unwrap_or_default();
        let next_card = if active_wt.is_some() {
            String::new()
        } else if page == "card" {
            pane.card.get()
        } else {
            String::new()
        };
        let cwd_changed = diff_ui.review_state.checkout_cwd.get_untracked() != next_cwd;
        let proj_changed =
            diff_project.get_untracked() != next_pid || diff_card.get_untracked() != next_card;
        if proj_changed || cwd_changed {
            batch(move || {
                let _ = diff_project.try_set(next_pid);
                let _ = diff_card.try_set(next_card);
                if proj_changed {
                    // Clear stale foreign project context before `review::screen` mounts so
                    // `clear_foreign_project_selection` does not wipe the newly-targeted `checkout_cwd`.
                    diff_ui.review_state.read_context.with(String::clear);
                    let _ = diff_ui.review_state.active_draft_scope.try_set(None);
                }
                let _ = diff_ui.review_state.checkout_cwd.try_set(next_cwd);
                if proj_changed || cwd_changed {
                    let _ = diff_ui.review_state.review_card_id.try_set(String::new());
                    let _ = diff_ui.review_state.mode.try_set("git".to_owned());
                    let _ = diff_ui.review_state.base_ref.try_set(String::new());
                }
            });
            if cwd_changed && !proj_changed && diff_ui.has_rpc_dispatcher() {
                crate::review::load_refs_and_compare(diff_ui, true);
            }
        }
    });

    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .child(dynamic(move || match ctx.get() {
            WorkbenchProjectContext::Unselected => workbench_project_picker(ui).into_element(),
            c @ (WorkbenchProjectContext::Locked { .. }
            | WorkbenchProjectContext::Selected { .. }) => {
                let is_override = c.is_selected_override();
                let (pid, project_name) = match c {
                    WorkbenchProjectContext::Locked {
                        project_id,
                        project_name,
                    }
                    | WorkbenchProjectContext::Selected {
                        project_id,
                        project_name,
                    } => (project_id, project_name),
                    WorkbenchProjectContext::Unselected => unreachable!(),
                };
                let pid_header = pid.clone();
                let name_header = project_name.clone();
                let pid_open = pid.clone();
                view()
                    .flex_1()
                    .min_h(px(0.))
                    .min_w(px(0.))
                    .flex_col()
                    .child(dynamic(move || {
                        let active_wt = active_worktree_for_project(ui, &pid_header);
                        let header_label = match &active_wt {
                            Some(wt) => format!("📁 {name_header} · ⎇ {}", wt.branch),
                            None => name_header.clone(),
                        };
                        let pid_git = pid_open.clone();
                        view()
                            .px_3()
                            .py_1p5()
                            .border_b_1()
                            .border_color(BORDER)
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                label(header_label)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(12.5))
                                    .truncate()
                                    .min_w(px(0.)),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .flex_shrink_0()
                                    .children(active_wt.is_some().then(|| {
                                        compact_action("Main Repo", Variant::Quiet, move |_| {
                                            let _ = ui.files.workbench_worktree.try_set(None);
                                        })
                                    }))
                                    .children(is_override.then(|| {
                                        compact_action("Change", Variant::Quiet, move |_| {
                                            batch(move || {
                                                let _ = ui.files.workbench_worktree.try_set(None);
                                                let _ = ui.files.workbench_project.try_set(None);
                                            });
                                        })
                                    }))
                                    .child(compact_action("Open Git", Variant::Quiet, move |_| {
                                        let pane = ui.focused_pane();
                                        pane.project.set(pid_git.clone());
                                        crate::review::open_compare(pane);
                                    })),
                            )
                            .into_element()
                    }))
                    .child(crate::review::screen(diff_ui))
                    .into_element()
            }
        }))
}

fn workbench_files(ui: Ui) -> impl IntoElement {
    let ctx = computed(move || resolve_workbench_project(ui));

    view()
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .flex_col()
        .child(dynamic(move || match ctx.get() {
            WorkbenchProjectContext::Unselected => workbench_project_picker(ui).into_element(),
            c @ (WorkbenchProjectContext::Locked { .. }
            | WorkbenchProjectContext::Selected { .. }) => {
                let is_override = c.is_selected_override();
                let (pid, project_name) = match c {
                    WorkbenchProjectContext::Locked {
                        project_id,
                        project_name,
                    }
                    | WorkbenchProjectContext::Selected {
                        project_id,
                        project_name,
                    } => (project_id, project_name),
                    WorkbenchProjectContext::Unselected => unreachable!(),
                };
                let active_wt = active_worktree_for_project(ui, &pid);
                let header_label = match &active_wt {
                    Some(wt) => format!("📁 {project_name} · ⎇ {}", wt.branch),
                    None => project_name,
                };
                let project_filter = ui.snapshot.with_untracked(|s| {
                    s.projects.iter().find(|p| p.id == pid).map(|p| {
                        let dir = active_wt
                            .as_ref()
                            .map(|w| w.worktree_path.clone())
                            .unwrap_or_else(|| p.directory.clone());
                        (s.project_host(&p.id).to_owned(), dir)
                    })
                });
                view()
                    .flex_1()
                    .min_w(px(0.))
                    .min_h(px(0.))
                    .flex_col()
                    .child(
                        view()
                            .px_3()
                            .py_1p5()
                            .border_b_1()
                            .border_color(BORDER)
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                label(header_label)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(12.5))
                                    .truncate()
                                    .min_w(px(0.)),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .flex_shrink_0()
                                    .children(active_wt.is_some().then(|| {
                                        compact_action("Main Repo", Variant::Quiet, move |_| {
                                            let _ = ui.files.workbench_worktree.try_set(None);
                                        })
                                    }))
                                    .children(is_override.then(|| {
                                        compact_action("Change", Variant::Quiet, move |_| {
                                            batch(move || {
                                                let _ = ui.files.workbench_worktree.try_set(None);
                                                let _ = ui.files.workbench_project.try_set(None);
                                            });
                                        })
                                    })),
                            ),
                    )
                    .child(
                        view()
                            .h(px(36.))
                            .flex_shrink_0()
                            .flex_row()
                            .items_center()
                            .border_b_1()
                            .border_color(BORDER)
                            .child(chrome_scoped(ui, project_filter.clone())),
                    )
                    .child(screen_scoped(ui, project_filter))
                    .into_element()
            }
        }))
}

#[derive(Clone, PartialEq, Eq)]
struct ShellTabRow {
    id: String,
    title: String,
}

fn create_auxiliary_shell(ui: Ui) {
    let pane = ui.focused_pane();
    let project_id = resolved_project_id_untracked(ui).unwrap_or_default();
    let active_wt = active_worktree_for_project_untracked(ui, &project_id);
    let card_id = if active_wt.is_none() && pane.page.get_untracked() == "card" {
        pane.card.get_untracked()
    } else {
        String::new()
    };
    let cwd = if let Some(wt) = &active_wt {
        wt.worktree_path.clone()
    } else if !card_id.is_empty() {
        pane.current_card()
            .and_then(|c| c.workspace.map(|w| w.path))
            .unwrap_or_default()
    } else if !project_id.is_empty() {
        ui.snapshot.with_untracked(|s| {
            s.projects
                .iter()
                .find(|p| p.id == project_id)
                .map(|p| p.directory.clone())
                .unwrap_or_default()
        })
    } else {
        String::new()
    };
    let mut params = json!({});
    if !project_id.is_empty() {
        params["project_id"] = json!(project_id);
    }
    if !card_id.is_empty() {
        params["card_id"] = json!(card_id);
    }
    if !cwd.is_empty() {
        params["cwd"] = json!(cwd);
    }
    if let Some(wt) = &active_wt
        && !wt.branch.is_empty()
    {
        params["name"] = json!(wt.branch);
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
    let shells = computed(move || {
        ui.terminal_entries.with(|entries| {
            entries
                .iter()
                .filter(|e| {
                    e.listed()
                        && e.saved.agent.is_none()
                        && !ui.closing_terminals.with(|c| c.contains(&e.saved.id))
                })
                .map(|e| ShellTabRow {
                    id: e.saved.id.clone(),
                    title: {
                        let t = e.saved.title();
                        if t.trim().is_empty() {
                            "Shell".to_owned()
                        } else {
                            t.to_owned()
                        }
                    },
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
        if !ui.files.sidebar_open.get() || ui.files.workbench_tab.get() != WorkbenchTab::Shell {
            return None;
        }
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
        .ui_command_keys(["o", "n", "/", "i", "j", "t", "w", "[", "]", "{", "}"])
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
        .ui_command_keys(["o", "n", "/", "i", "j", "t", "w", "[", "]", "{", "}"])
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

    let shell_ctx = computed(move || resolve_workbench_project(ui));
    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .child(dynamic(move || {
            let (pid, project_name) = match shell_ctx.get() {
                WorkbenchProjectContext::Locked {
                    project_id,
                    project_name,
                }
                | WorkbenchProjectContext::Selected {
                    project_id,
                    project_name,
                } => (project_id, project_name),
                WorkbenchProjectContext::Unselected => return view().into_element(),
            };
            let Some(wt) = active_worktree_for_project(ui, &pid) else {
                return view().into_element();
            };
            view()
                .px_3()
                .py_1p5()
                .border_b_1()
                .border_color(BORDER)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    label(format!("📁 {project_name} · ⎇ {}", wt.branch))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(12.5))
                        .truncate()
                        .min_w(px(0.)),
                )
                .child(compact_action("Main Repo", Variant::Quiet, move |_| {
                    let _ = ui.files.workbench_worktree.try_set(None);
                }))
                .into_element()
        }))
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
                                        .child(
                                            press_target()
                                                .pl_2()
                                                .pr_1()
                                                .py_1()
                                                .on_press(move |_: &()| {
                                                    ui.files.shell_terminal_id.set(id.clone());
                                                    ui.files.sidebar_focused.set(true);
                                                    ui.terminal_focus
                                                        .update(|n| *n = n.wrapping_add(1));
                                                })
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
                                                ),
                                        )
                                        .child(
                                            press_target()
                                                .px_1()
                                                .py_1()
                                                .rounded(px(4.))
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
