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
    let target_project = target.project_id;
    batch(move || {
        ui.chats.drawer_open.set(false);
        ui.focused_pane().chats.drawer_open.set(false);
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
        target.files.scope.set(Some(make_scope(host, dir, name)));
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
    let on_chats = computed(move || ui.focused_pane().page.get() == "chats");
    let tabs = dynamic(move || {
        let chats_mode = on_chats.get();
        let mut row = view().flex_row().items_center().gap_1();
        for item in WorkbenchTab::ALL {
            let title = if item == WorkbenchTab::Board && chats_mode {
                "Cards"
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

#[derive(Clone, PartialEq, Eq)]
struct BotCardRow {
    id: String,
    project_id: String,
    project_name: String,
    number: u64,
    title: String,
    stage: String,
    branch: Option<String>,
    pr_number: Option<u64>,
    task_bot_state: Option<canban_types::AcpSessionState>,
}

#[derive(Clone, PartialEq, Eq)]
struct BotCardsModel {
    bot_name: String,
    project_id: Option<String>,
    cards: Vec<BotCardRow>,
}

fn workbench_bot_cards(ui: Ui) -> impl IntoElement {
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
                .unwrap_or_else(|| "Cards".to_owned());
            let scoped_pid = crate::chats::state::thread_scope_project_id(s, &tid);
            let bot_id = bot.map(|b| b.id.as_str()).unwrap_or("");
            let bot_slug = bot.map(|b| b.slug.as_str()).unwrap_or("");
            let is_main = bot.is_none_or(crate::chats::state::is_main_bot);

            let active_task_bot = |card_id: &str| -> Option<canban_types::AcpSessionState> {
                let expected = canban_types::resource_thread_id("card", card_id);
                let ctid = s
                    .chat_threads
                    .iter()
                    .find(|t| {
                        t.id == expected
                            || (t.owner.owner_kind() == "card" && t.owner.owner_id() == card_id)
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
            };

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
                    let tb = active_task_bot(&c.id);
                    if !matches_bot(c, tb) {
                        return None;
                    }
                    let stage_name = s
                        .projects
                        .iter()
                        .find(|p| p.id == c.project_id)
                        .and_then(|p| p.workflow.stages.iter().find(|st| st.id == c.stage))
                        .map(|st| st.name.clone())
                        .unwrap_or_else(|| c.stage.clone());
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
                        stage: stage_name,
                        branch,
                        pr_number: c.pull_request.as_ref().map(|pr| pr.number),
                        task_bot_state: tb,
                    })
                })
                .collect();

            // Sort actively executing Task Bots first, then newest card number.
            rows.sort_by(|a, b| {
                b.task_bot_state
                    .is_some()
                    .cmp(&a.task_bot_state.is_some())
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
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .child(dynamic(move || {
            let m = model.get();
            let pid_open = m.project_id.clone();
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
                    label(format!("{} · Cards", m.bot_name))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(12.5))
                        .truncate()
                        .min_w(px(0.)),
                )
                .children(pid_open.map(|pid| {
                    compact_action("Full Board", Variant::Quiet, move |_| {
                        let pane = ui.focused_pane();
                        pane.project.set(pid.clone());
                        pane.open_board();
                    })
                }))
                .into_element()
        }))
        .child(scroll().flex_1().min_h(px(0.)).child(dynamic(move || {
            let m = model.get();
            if m.cards.is_empty() {
                return view()
                    .p_5()
                    .items_center()
                    .child(muted("No cards").text_size(px(12.5)))
                    .into_element();
            }
            let show_project = m.project_id.is_none();
            let mut list = view().px_2().py_1().gap_0();
            for card in m.cards {
                let cid_open = card.id.clone();
                let cid_btn = card.id.clone();
                let cid_diff = card.id.clone();
                let pid_diff = card.project_id.clone();
                let has_changes = card.branch.is_some() || card.pr_number.is_some();

                let mut meta_row = view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .min_w(px(0.));
                if show_project && !card.project_name.is_empty() {
                    meta_row = meta_row.child(muted(card.project_name).text_size(px(11.)));
                }
                if let Some(branch) = card.branch {
                    meta_row = meta_row.child(
                        muted(format!("⎇ {branch}"))
                            .text_size(px(11.))
                            .truncate()
                            .min_w(px(0.)),
                    );
                }
                if let Some(pr) = card.pr_number {
                    meta_row = meta_row.child(muted(format!("PR #{pr}")).text_size(px(11.)));
                }

                let mut badges = view().flex_row().items_center().gap_1().flex_shrink_0();
                if let Some(st) = card.task_bot_state {
                    let (bot_label, tone) = match st {
                        canban_types::AcpSessionState::Starting => ("Starting", Tone::Info),
                        canban_types::AcpSessionState::WaitingPermission => {
                            ("Needs approval", Tone::Attention)
                        }
                        _ => ("Running", Tone::Info),
                    };
                    badges = badges.child(status(bot_label, tone));
                }
                badges = badges.child(status(card.stage, Tone::Neutral));

                let mut actions = view().flex_row().items_center().gap_1().flex_shrink_0();
                if has_changes {
                    actions = actions.child(compact_action("Diff", Variant::Quiet, move |_| {
                        let pane = ui.focused_pane();
                        pane.project.set(pid_diff.clone());
                        crate::review::open_card(pane, &cid_diff);
                    }));
                }
                actions =
                    actions.child(compact_action("Open Task Bot", Variant::Quiet, move |_| {
                        ui.focused_pane().open_card(cid_btn.clone());
                    }));

                list = list.child(
                    view()
                        .w_full()
                        .px_2()
                        .py_2()
                        .border_b_1()
                        .border_color(BORDER)
                        .gap_1()
                        .child(
                            press_target()
                                .w_full()
                                .rounded(px(4.))
                                .hover(|s| s.bg(INSET))
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .on_press(move || {
                                    ui.focused_pane().open_card(cid_open.clone());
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
                                                .text_size(px(11.5))
                                                .tabular_nums()
                                                .flex_shrink_0(),
                                        )
                                        .child(
                                            label(card.title)
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .truncate()
                                                .min_w(px(0.)),
                                        ),
                                )
                                .child(badges),
                        )
                        .child(
                            view()
                                .w_full()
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
        })))
}

fn workbench_board(ui: Ui) -> impl IntoElement {
    let on_chats = computed(move || ui.focused_pane().page.get() == "chats");
    let ctx = computed(move || resolve_workbench_project(ui));

    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .child(dynamic(move || {
            if on_chats.get() {
                return workbench_bot_cards(ui).into_element();
            }
            match ctx.get() {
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
                                                    let _ =
                                                        ui.files.workbench_worktree.try_set(None);
                                                    let _ =
                                                        ui.files.workbench_project.try_set(None);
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
            }
        }))
}

pub(super) fn active_worktree_for_project_untracked(
    _ui: Ui,
    _project_id: &str,
) -> Option<WorkbenchWorktreeTarget> {
    // Workbench Files | Diff | >_ Shell remain consistently Project-level.
    None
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
        // Keep Diff consistently Project-level (NOT bound to Card worktrees).
        let next_pid = match ctx.get() {
            WorkbenchProjectContext::Locked { project_id, .. }
            | WorkbenchProjectContext::Selected { project_id, .. } => project_id,
            WorkbenchProjectContext::Unselected => String::new(),
        };
        let next_cwd = String::new();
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
                let pid_open = pid.clone();
                view()
                    .flex_1()
                    .min_h(px(0.))
                    .min_w(px(0.))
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
                                label(project_name)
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
                                    .child(compact_action("Open Git", Variant::Quiet, move |_| {
                                        let pane = ui.focused_pane();
                                        pane.project.set(pid_open.clone());
                                        crate::review::open_compare(pane);
                                    })),
                            ),
                    )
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
                // Keep Files consistently Project-level (NOT bound to Card worktrees).
                let project_filter = ui.snapshot.with_untracked(|s| {
                    s.projects
                        .iter()
                        .find(|p| p.id == pid)
                        .map(|p| (s.project_host(&p.id).to_owned(), p.directory.clone()))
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
                                label(project_name)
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
    command_exit_code: Option<Option<i32>>,
    command_label: Option<String>,
}

fn workbench_shell_ids_untracked(ui: Ui) -> Vec<String> {
    ui.closing_terminals.with_untracked(|closing| {
        ui.terminal_entries.with_untracked(|entries| {
            entries
                .iter()
                .filter(|e| e.listed() && e.saved.agent.is_none() && !closing.contains(&e.saved.id))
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
    ui.files.shell_terminal_id.set(list[next].clone());
    ui.files.sidebar_focused.set(true);
    ui.terminal_focus.update(|n| *n = n.wrapping_add(1));
}

pub(crate) fn select_shell_index(ui: Ui, index: usize) {
    let list = workbench_shell_ids_untracked(ui);
    if let Some(target) = list.get(index) {
        ui.files.shell_terminal_id.set(target.clone());
        ui.files.sidebar_focused.set(true);
        ui.terminal_focus.update(|n| *n = n.wrapping_add(1));
    }
}

pub(crate) fn create_auxiliary_shell(ui: Ui) {
    // Keep >_ Shell consistently Project-level (NOT bound to Card worktrees).
    let project_id = resolved_project_id_untracked(ui).unwrap_or_default();
    let cwd = if !project_id.is_empty() {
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
    let shells = computed(move || {
        ui.terminal_entries.with(|entries| {
            entries
                .iter()
                .filter(|e| {
                    e.listed()
                        && e.saved.agent.is_none()
                        && !ui.closing_terminals.with(|c| c.contains(&e.saved.id))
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

    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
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
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .on_press(move |_: &()| {
                                                    ui.files.shell_terminal_id.set(id.clone());
                                                    ui.files.sidebar_focused.set(true);
                                                    ui.terminal_focus
                                                        .update(|n| *n = n.wrapping_add(1));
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
