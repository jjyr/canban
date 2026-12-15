//! Window chrome and explicit actions. Menus carry secondary runtime details.

use super::*;
use crate::components::git_workspace::compact;
use canban_types::Snapshot;
use nsh_core::element::desktop::{MenuItem, current_window, popup_menu, popup_menu_at};
use std::collections::BTreeSet;
pub fn context_updates(ui: Ui) {
    // Regrouping only reveals the selected row. It never changes the tab/viewer or unfolds
    // an intentionally collapsed scope when switching terminals from the header/tabs.
    let group = computed(move || {
        current(ui).map(|e| {
            let loc = super::worktrees::location_key(&e);
            let pid = ui
                .snapshot
                .with(|s| super::worktrees::entry_scope(s, &e).project_id(s));
            (e.saved.id, pid, loc)
        })
    });
    let prev_group = stored(group.get_untracked());
    effect(move || {
        let next = group.get();
        let prev = prev_group.replace(next.clone());
        if let (Some((prev_id, prev_pid, prev_loc)), Some((cur_id, cur_pid, cur_loc))) =
            (prev, next)
            && prev_id == cur_id
            && (prev_pid != cur_pid || prev_loc != cur_loc)
        {
            reveal_group(ui, &cur_id);
        }
    });
    let title = computed(move || {
        current(ui)
            .map(|e| {
                if e.agent.is_some() {
                    format!(
                        "{} · {} · {} — Canban",
                        e.title(),
                        e.stage.as_deref().unwrap_or_default(),
                        e.profile().unwrap_or_default()
                    )
                } else {
                    format!("{} — {} — Canban", e.title(), e.project_name)
                }
            })
            .unwrap_or_else(|| "Canban".into())
    });
    let window = current_window();
    effect(move || {
        if !ui.pane_is_active() || !matches!(ui.page.get().as_str(), "terminals" | "terminal") {
            return;
        }
        let mut attributes = nsh_core::desktop::WindowAttributes::default();
        attributes.title = Some(title.get());
        window.set(attributes);
    });
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TerminalMenuEntry {
    RenameTab,
    CloseTerminal,
    OpenCard {
        card_id: String,
    },
    DisabledInfo(String),
    SyncGitBranch {
        target: super::worktrees::GitSyncTarget,
        disabled: bool,
    },
    InterruptAgent,
    ContextAndHistory,
    InterruptTerminal,
    ReopenTerminal,
}

pub(crate) fn terminal_menu_entries(
    s: &Snapshot,
    e: &Entry,
    syncing_keys: &BTreeSet<String>,
) -> Vec<TerminalMenuEntry> {
    let mut out = vec![
        TerminalMenuEntry::RenameTab,
        TerminalMenuEntry::CloseTerminal,
    ];
    if let Some(card) = &e.card {
        out.push(TerminalMenuEntry::OpenCard {
            card_id: card.id.clone(),
        });
    }
    out.push(TerminalMenuEntry::DisabledInfo(
        e.cwd().unwrap_or_else(|| "Directory unavailable".into()),
    ));
    if let Some(branch) = e.location.as_ref().and_then(|c| c.branch.clone()) {
        let mut line = format!("Branch: {branch}");
        if let Some(loc) = &e.location {
            let ind = super::worktrees::format_git_indicators(loc.dirty, loc.ahead, loc.behind);
            if !ind.is_empty() {
                line.push_str(&format!(" ({})", ind.join(" · ")));
            }
        }
        out.push(TerminalMenuEntry::DisabledInfo(line));
    }
    if let Some(target) = super::worktrees::git_sync_target(s, e) {
        let disabled = s.is_host_offline(&target.host_id)
            || syncing_keys.contains(&target.sync_key())
            || target.unavailable_reason().is_some();
        out.push(TerminalMenuEntry::SyncGitBranch { target, disabled });
    }
    if let Some(agent) = &e.agent {
        if agent
            .agent()
            .is_some_and(|a| !a.finished() && a.terminal.is_some())
            && e.card.as_ref().is_some_and(|c| c.archived_at.is_none())
        {
            out.push(TerminalMenuEntry::InterruptAgent);
        }
        out.push(TerminalMenuEntry::ContextAndHistory);
    } else if !e.ended() && e.binding().is_some() {
        out.push(TerminalMenuEntry::InterruptTerminal);
    } else if e.ended() || e.inactive() {
        out.push(TerminalMenuEntry::ReopenTerminal);
    }
    out
}

pub async fn menu(ui: Ui, id: String, at: Option<Point<Points>>) {
    let Some(e) = ui
        .terminal_entries
        .with_untracked(|rows| rows.iter().find(|e| e.saved.id == id).cloned())
    else {
        return;
    };
    let entries = ui.snapshot.with_untracked(|s| {
        ui.terminal_git_syncing
            .with_untracked(|syncing| terminal_menu_entries(s, &e, syncing))
    });
    let items: Vec<MenuItem> = entries
        .into_iter()
        .map(|entry| match entry {
            TerminalMenuEntry::RenameTab => {
                let rename = id.clone();
                MenuItem::new("Rename tab…")
                    .on_select(move || ui.terminal_rename.set(Some(rename.clone())))
            }
            TerminalMenuEntry::CloseTerminal => {
                let close = id.clone();
                MenuItem::new("Close terminal").on_select(move || close_entry(ui, &close))
            }
            TerminalMenuEntry::OpenCard { card_id } => {
                let terminal = e.saved.id.clone();
                MenuItem::new("Open Task")
                    .on_select(move || ui.terminal_card(card_id.clone(), Some(terminal.clone())))
            }
            TerminalMenuEntry::DisabledInfo(text) => MenuItem::new(text).disabled(true),
            TerminalMenuEntry::SyncGitBranch { target, disabled } => {
                MenuItem::new("Sync Git Branch (Pull & Push)")
                    .disabled(disabled)
                    .on_select(move || super::worktrees::sync_git_target(ui, target.clone()))
            }
            TerminalMenuEntry::InterruptAgent => {
                let terminal_id = e.saved.id.clone();
                MenuItem::new("Interrupt").on_select(move || {
                    dispatch(ui, "agent.interrupt", json!({"terminal_id":terminal_id}))
                })
            }
            TerminalMenuEntry::ContextAndHistory => {
                let open_id = id.clone();
                MenuItem::new("Context and execution history").on_select(move || {
                    ui.open_terminal(open_id.clone());
                    ui.terminal_details.set(true);
                })
            }
            TerminalMenuEntry::InterruptTerminal => {
                let interrupt = e.saved.id.clone();
                MenuItem::new("Interrupt").on_select(move || {
                    dispatch(ui, "terminal.interrupt", json!({"terminal_id":interrupt}))
                })
            }
            TerminalMenuEntry::ReopenTerminal => {
                let reopen_id = e.saved.id.clone();
                MenuItem::new("Reopen terminal").on_select(move || reopen(ui, reopen_id.clone()))
            }
        })
        .collect();
    if let Some(at) = at {
        popup_menu_at(items, at).await
    } else {
        popup_menu(items).await
    };
    ui.terminal_focus.update(|v| *v += 1);
}
fn anchored(ui: Ui, id: String, anchor: ElementRef) {
    ui.spawn(async move {
        if let Some(m) = anchor.measure().await
            && ui.page.get_untracked() == "terminals"
            && ui.terminal_selection.get_untracked() == id
        {
            menu(
                ui,
                id,
                Some(Point {
                    x: m.page.x,
                    y: px(m.page.y.0 + m.frame.size.height.0),
                }),
            )
            .await;
        }
    });
}
fn tab(
    ui: Ui,
    entry: ReadSignal<Entry>,
    max_tab_w: Memo<f32>,
    show_card_number: Memo<bool>,
) -> impl IntoElement {
    let id = entry.get_untracked().saved.id;
    let id_sel = id.clone();
    let is_selected = computed(move || ui.terminal_selection.get() == id_sel);
    dynamic(move || {
        let e = entry.get();
        let show_card_number = show_card_number.get();
        let base_width = super::labels::tab_width(&e, show_card_number);
        let selected = is_selected.get();
        let id = id.clone();
        let close = id.clone();
        let context = id.clone();
        let rename = id.clone();
        let hint = e.hint_with_policy(ui.idle_minutes.get());
        let managed = e.is_managed();
        let mut tab_button = view()
            .h_full()
            .focusable(true)
            .flex_1()
            .min_w(px(0.))
            .overflow_hidden()
            .px_2()
            .bg(CLEAR)
            .items_center()
            .justify_center()
            .role(AccessibilityRole::Tab)
            .cursor_pointer()
            .accessibility_state(move || nsh_core::AccessibilityState {
                selected,
                ..Default::default()
            })
            .label(format!("Tab {hint}"))
            .flex_row()
            .gap_2();
        if let Some(mark_el) = super::labels::status_mark(&e) {
            tab_button = tab_button.child(mark_el);
        }
        tab_button = tab_button
            .child(super::labels::tab(&e, selected, show_card_number))
            .on_press_down(move |event: &nsh_core::PressEvent| {
                if event.clicks >= 2 {
                    ui.terminal_rename.set(Some(rename.clone()));
                }
            })
            .on_context_menu(move |event: &nsh_core::ContextMenuEvent| {
                ui.spawn(menu(ui, context.clone(), Some(event.page_position)));
            })
            .on_press(move |_: &nsh_core::PressEvent| ui.select_terminal_in_scope(id.clone()));
        let bg = if selected {
            SELECTED
        } else if managed {
            HIGHLIGHT_SURFACE
        } else {
            CLEAR
        };
        let mut cell = view()
            .relative()
            .w(move || px(base_width.min(max_tab_w.get())))
            .h_full()
            .flex_shrink_0()
            .window_drag(false)
            .flex_row()
            .items_center()
            .gap_0()
            .px_1()
            .bg(bg)
            .hover(move |s| s.bg(if selected { SELECTED } else { CARD_HOVER }))
            .border_r_1()
            .border_color(BORDER)
            .tooltip(hint_tooltip(hint.clone()).placement(Placement::Bottom))
            .child(tab_button)
            .child(chrome_button(
                Icon::Close,
                format!("Close terminal {}", e.title()),
                move |_| close_tab(ui, &close),
            ));
        if managed {
            cell = cell.child(
                view()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top_0()
                    .h(px(1.5))
                    .bg(HIGHLIGHT)
                    .pointer_events(PointerEvents::None),
            );
        }
        if selected {
            cell = cell.child(
                view()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .h(px(2.))
                    .bg(ACCENT)
                    .pointer_events(PointerEvents::None),
            );
        }
        cell
    })
}
#[derive(Clone, PartialEq)]
struct ContextBar {
    id: String,
    card: Option<(String, u64, String)>,
    inferred_card: bool,
    project: Option<(String, String)>,
    cwd: Option<String>,
    host_id: String,
    host_name: String,
    has_remote: bool,
    branch: Option<String>,
    git: super::worktrees::ScopeGitSummary,
    target: Option<super::worktrees::CompareTarget>,
    sync: Option<(super::worktrees::GitSyncTarget, bool)>,
    narrow: bool,
}

pub fn header(ui: Ui, primary: bool) -> impl IntoElement {
    let active_scope = computed(move || {
        let cur = current(ui)?;
        Some(ui.snapshot.with(|s| super::worktrees::entry_scope(s, &cur)))
    });
    let show_card_number = computed(move || {
        !matches!(
            active_scope.get(),
            Some(super::worktrees::WorktreeScope::CardWorktree(_))
        )
    });
    let tabs = computed(move || super::scope_tabs(ui));
    let context = computed(move || {
        let current = current(ui)?;
        let scope = active_scope.get()?;
        let narrow = ui.narrow.get();
        ui.snapshot.with(|snapshot| {
            let location = current.location.as_ref();
            let sync = super::worktrees::git_sync_target(snapshot, &current).map(|target| {
                let offline = snapshot.is_host_offline(&target.host_id);
                (target, offline)
            });
            Some(ContextBar {
                id: current.saved.id.clone(),
                card: current
                    .card
                    .as_ref()
                    .map(|c| (c.id.clone(), c.number, c.title.clone())),
                inferred_card: current.inferred_card,
                project: current
                    .project_id
                    .as_ref()
                    .map(|id| (id.clone(), snapshot.project_display_name(id))),
                cwd: current.cwd(),
                host_id: current.host_id.clone(),
                host_name: snapshot.host_display_name(&current.host_id).to_owned(),
                has_remote: snapshot.has_remote_hosts(),
                branch: location.and_then(|loc| loc.branch.clone()),
                git: tabs.with(|rows| super::worktrees::scope_git_summary(snapshot, &scope, rows)),
                target: super::worktrees::compare_target(snapshot, &current),
                sync,
                narrow,
            })
        })
    });
    let width = signal(1000f32);
    let max_tab_w = computed(move || (width.get() * 0.5).max(80.));
    let strip = element_ref();
    let active = computed(move || ui.terminal_selection.get());
    effect(move || {
        let selected = active.get();
        let tabs = tabs.get();
        let cap = max_tab_w.get();
        let show_num = show_card_number.get();
        let mut offset = 0.;
        for e in &tabs {
            if e.saved.id == selected {
                break;
            }
            offset += super::labels::tab_width(e, show_num).min(cap);
        }
        strip.scroll_to(
            Point {
                x: px(offset),
                y: px(0.),
            },
            false,
        );
    });
    view()
        .h(px(42.))
        .on_layout(move |b: &Bounds<Points>| width.set(b.size.width.0))
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .gap_1()
        .bg(INSET)
        .border_b_1()
        .border_color(BORDER)
        .window_drag(true)
        .pl(move || {
            px(if ui.terminal_sidebar.get() {
                0.
            } else if primary {
                (crate::frame::chrome_left_padding() - 56.).max(6.)
            } else {
                6.
            })
        })
        .pr(move || {
            px(if primary {
                crate::frame::chrome_right_padding()
            } else {
                6.
            })
        })
        .child(when(
            move || !ui.terminal_sidebar.get(),
            move || super::controls(ui),
        ))
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .h_full()
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_1()
                .window_drag(true)
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.))
                        .h_full()
                        .overflow_hidden()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .window_drag(true)
                        .child(
                            scroll()
                                .horizontal()
                                .scrollbar(false)
                                .element_ref(&strip)
                                .flex_shrink(1.)
                                .min_w(px(0.))
                                .h_full()
                                .child(
                                    view()
                                        .h_full()
                                        .flex_row()
                                        .items_center()
                                        .window_drag(true)
                                        .child(each(
                                            move || tabs.get(),
                                            |entry| entry.saved.id.clone(),
                                            move |entry, _| {
                                                tab(ui, entry, max_tab_w, show_card_number)
                                            },
                                        )),
                                ),
                        )
                        .child(chrome_button_disabled(
                            Icon::Plus,
                            format!(
                                "New terminal in current worktree · {}",
                                crate::commands::shortcuts::NEW_TERMINAL_DISPLAY
                            ),
                            move || ui.is_method_pending("terminal.create"),
                            move |_| new_tab(ui),
                        ))
                        .child(
                            action("▾", Variant::Quiet, move |_| machine_menu(ui))
                                .flex_shrink_0()
                                .accessibility_label(|| {
                                    Some("Choose terminal worktree or machine".into())
                                }),
                        )
                        .child(chrome_button_disabled(
                            Icon::Agent,
                            "Open Agent",
                            move || ui.is_method_pending("agent.open"),
                            move |_| open_ephemeral_agent(ui),
                        ))
                        .child(view().flex_1().min_w(px(0.)).h_full().window_drag(true)),
                )
                .child(dynamic(move || {
                    let Some(ContextBar {
                        id,
                        card,
                        inferred_card,
                        project,
                        cwd,
                        host_id,
                        host_name,
                        has_remote,
                        branch,
                        git,
                        target,
                        sync,
                        narrow,
                    }) = context.get()
                    else {
                        return view();
                    };
                    let more_anchor = element_ref();

                    let mut context_bar = view()
                        .window_drag(false)
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap_1()
                        .min_w(px(0.))
                        .max_w(move || px((width.get() * 0.38).min(376.)))
                        .overflow_hidden()
                        .flex_shrink(1.);

                    if let Some((card_id, number, title)) = card {
                        let terminal = id.clone();
                        context_bar = context_bar.child(
                            view()
                                .flex_shrink(1.5)
                                .min_w(px(0.))
                                .overflow_hidden()
                                .tooltip(
                                    hint_tooltip(format!(
                                        "#{} {}\n{}",
                                        number,
                                        title,
                                        if inferred_card {
                                            "Card inferred from directory or branch"
                                        } else {
                                            "Open task Card"
                                        }
                                    ))
                                    .placement(Placement::Bottom),
                                )
                                .child(
                                    canban_ui_kit::press_target()
                                        .w_full()
                                        .min_w(px(0.))
                                        .h(px(30.))
                                        .justify_center()
                                        .px_2()
                                        .rounded(px(5.))
                                        .bg(CLEAR)
                                        .hover(|st| st.bg(SURFACE))
                                        .focus(|st| st.border_1().border_color(ACCENT))
                                        .child(
                                            label(format!("#{} {}", number, title))
                                                .text_color(if inferred_card {
                                                    MUTED
                                                } else {
                                                    TEXT
                                                })
                                                .w_full()
                                                .truncate(),
                                        )
                                        .accessibility_label(move || {
                                            Some("Open current Card".into())
                                        })
                                        .on_press(move |_: &()| {
                                            ui.terminal_card(
                                                card_id.clone(),
                                                Some(terminal.clone()),
                                            )
                                        }),
                                ),
                        );
                    } else if let Some((project, proj_label)) = project {
                        context_bar = context_bar.child(
                            canban_ui_kit::press_target()
                                .flex_shrink(1.5)
                                .min_w(px(0.))
                                .overflow_hidden()
                                .h(px(30.))
                                .justify_center()
                                .px_2()
                                .rounded(px(5.))
                                .bg(CLEAR)
                                .hover(|st| st.bg(SURFACE))
                                .focus(|st| st.border_1().border_color(ACCENT))
                                .child(label(proj_label).w_full().truncate())
                                .accessibility_label(move || Some("Open current Project".into()))
                                .on_press(move |_: &()| ui.select_project(project.clone())),
                        );
                    } else if let Some(cwd) = &cwd {
                        let title = super::worktrees::display_directory_path(cwd, &host_id);
                        let host_suffix = if has_remote {
                            format!(" · {}", host_name)
                        } else {
                            String::new()
                        };
                        let display = format!(
                            "{}{host_suffix}",
                            compact(&title, if narrow { 14 } else { 32 })
                        );
                        context_bar = context_bar.child(
                            view()
                                .flex_shrink(1.5)
                                .min_w(px(0.))
                                .h(px(30.))
                                .justify_center()
                                .px_2()
                                .overflow_hidden()
                                .tooltip(
                                    hint_tooltip(format!("{}\nHost: {}", cwd, host_name))
                                        .placement(Placement::Bottom),
                                )
                                .child(muted(display).w_full().truncate()),
                        );
                    }
                    let hint = match &target {
                    Some(_) => format!(
                        "View changes in Git\nBranch: {}\nDirectory: {}\nWorking tree: {}",
                        branch.as_deref().unwrap_or("Detached HEAD"),
                        cwd.as_deref().unwrap_or_default(),
                        git.tooltip_indicators().join(" · "),
                    ),
                    None => {
                        "Changes unavailable: no Git checkout could be resolved for this terminal"
                            .into()
                    }
                };
                    let limit = if narrow { 10 } else { 18 };
                    let mut pill = canban_ui_kit::press_target()
                        .h(px(30.))
                        .max_w(move || px(if ui.narrow.get() { 160. } else { 250. }))
                        .min_w(px(0.))
                        .overflow_hidden()
                        .px_2()
                        .rounded(px(5.))
                        .flex_row()
                        .gap_1()
                        .items_center()
                        .bg(CLEAR)
                        .hover(|st| st.bg(SURFACE))
                        .focus(|st| st.border_1().border_color(ACCENT))
                        .disabled(target.is_none())
                        .accessibility_label(|| Some("View terminal changes in Git".into()))
                        .child(icon(Icon::Branch).w(px(13.)).h(px(13.)).flex_shrink_0())
                        .child(
                            muted(compact(
                                branch.as_deref().unwrap_or(if target.is_some() {
                                    "Detached HEAD"
                                } else {
                                    "No Git checkout"
                                }),
                                limit,
                            ))
                            .flex_shrink(1.)
                            .min_w(px(0.))
                            .truncate(),
                        );
                    if git.dirty {
                        pill = pill
                            .child(
                                label(format!("+{}", git.additions))
                                    .text_size(px(11.))
                                    .font_family(MONO_FONT)
                                    .text_color(SUCCESS)
                                    .flex_shrink_0(),
                            )
                            .child(
                                label(format!("−{}", git.deletions))
                                    .text_size(px(11.))
                                    .font_family(MONO_FONT)
                                    .text_color(DANGER)
                                    .flex_shrink_0(),
                            );
                    }
                    for (count, arrow) in [(git.ahead, "↑"), (git.behind, "↓")] {
                        if count > 0 {
                            pill = pill.child(
                                muted(format!("{arrow}{count}"))
                                    .text_size(px(11.))
                                    .flex_shrink_0(),
                            );
                        }
                    }
                    pill = pill.on_press(move |_: &()| {
                        if let Some(target) = &target {
                            super::worktrees::open_compare_target(ui, target);
                        }
                    });
                    context_bar = context_bar.child(
                        view()
                            .flex_shrink(1.)
                            .min_w(px(0.))
                            .tooltip(hint_tooltip(hint).placement(Placement::Bottom))
                            .child(pill),
                    );
                    if let Some((sync_target, host_offline)) = sync {
                        let sync_key = sync_target.sync_key();
                        let sync_branch = sync_target.branch.clone();
                        let ahead = git.ahead;
                        let behind = git.behind;
                        context_bar = context_bar.child(dynamic(move || {
                            let syncing =
                                ui.terminal_git_syncing.with(|set| set.contains(&sync_key));
                            let unavailable = sync_target.unavailable_reason();
                            let title = unavailable.map(str::to_owned).unwrap_or_else(|| {
                                super::worktrees::sync_git_button_hint(
                                    &sync_branch,
                                    ahead,
                                    behind,
                                    syncing,
                                    host_offline,
                                )
                            });
                            let target_for_press = sync_target.clone();
                            canban_ui_kit::chrome::sync_action(
                                Icon::Refresh,
                                title,
                                syncing || host_offline || unavailable.is_some(),
                                syncing,
                                move |_| {
                                    super::worktrees::sync_git_target(ui, target_for_press.clone())
                                },
                            )
                        }));
                    }
                    context_bar = context_bar.child(
                        chrome_button(Icon::More, "Terminal actions", move |_| {
                            anchored(ui, id.clone(), more_anchor)
                        })
                        .element_ref(&more_anchor),
                    );
                    context_bar
                })),
        )
        .child(
            view()
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .gap_1()
                .window_drag(false)
                .children(primary.then(|| crate::files::sidebar::button(ui)))
                .children(primary.then(|| crate::hosts::trigger_pill(ui)))
                .children(primary.then(|| crate::overview::trigger_pill(ui)))
                .children((!primary).then(|| crate::panes::close_button(ui))),
        )
}
pub fn rename_dialog(ui: Ui) -> impl IntoElement {
    when(
        move || ui.terminal_rename.get().is_some(),
        move || {
            let id = ui.terminal_rename.get_untracked().unwrap();
            let initial = ui
                .terminal_entries
                .with_untracked(|rows| {
                    rows.iter()
                        .find(|e| e.saved.id == id)
                        .and_then(|e| e.saved.name.clone())
                })
                .unwrap_or_default();
            let name = signal(initial);
            let input = element_ref();
            on_key_with(
                "mod+a",
                KeyOptions {
                    when: nsh_core::keymap::When::Always,
                    ..Default::default()
                },
                move |_| input.set_selection(0, name.get_untracked().encode_utf16().count() as u32),
            );
            let error = signal(String::new());
            let close_rename = move || {
                ui.terminal_rename.set(None);
                ui.terminal_focus.update(|n| *n += 1);
            };
            let save = move || {
                let next = name.get_untracked();
                if next.chars().count() > 80 || next.chars().any(char::is_control) {
                    error.set("Use at most 80 printable characters".into());
                    return;
                }
                let trimmed = next.trim();
                let optimistic_name = if !trimmed.is_empty() {
                    Some(trimmed.to_owned())
                } else {
                    ui.snapshot.with_untracked(|s| {
                        s.terminals.iter().find(|t| t.id == id).and_then(|target| {
                            if target.conversation_id.is_none() {
                                let pid = s.terminal_project_id(target).map(str::to_owned);
                                Some(s.next_terminal_label(
                                    pid.as_deref(),
                                    target.agent_engine.as_deref(),
                                    Some(&target.id),
                                ))
                            } else {
                                None
                            }
                        })
                    })
                };
                if !crate::backend::is_connected() {
                    ui.snapshot.update(|s| {
                        if let Some(t) = s.terminals.iter_mut().find(|t| t.id == id) {
                            t.name = optimistic_name;
                        }
                    });
                    close_rename();
                    return;
                }
                if ui.is_entity_pending_untracked(&id) || ui.is_method_pending("terminal.rename") {
                    return;
                }
                let op_id = ui.begin_in_flight(
                    id.clone(),
                    crate::presenter::submission::InFlightMutationKind::TerminalRename {
                        name: optimistic_name,
                    },
                );
                close_rename();
                dispatch_complete(
                    ui,
                    "terminal.rename",
                    json!({"terminal_id":id,"name":next}),
                    move |r| match r {
                        Ok(_) => ui.finish_in_flight(op_id, true, None),
                        Err(e) => ui.finish_in_flight(
                            op_id,
                            false,
                            Some(format!("Failed to rename terminal: {e}")),
                        ),
                    },
                );
            };
            let enter = save.clone();
            nsh_base::dialog()
                .animation(canban_ui_kit::motion::modal)
                .close_on_escape(true)
                .close_on_backdrop_press(true)
                .on_cancel(close_rename)
                .child(
                    view()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .bg(rgba(0x00000055))
                        .child(
                            panel()
                                .w(px(360.))
                                .border_1()
                                .border_color(BORDER)
                                .child(
                                    view()
                                        .flex_row()
                                        .justify_between()
                                        .items_center()
                                        .child(
                                            label("Rename tab").font_weight(FontWeight::SEMIBOLD),
                                        )
                                        .child(chrome_button(
                                            Icon::Close,
                                            "Close rename dialog",
                                            move |_| close_rename(),
                                        )),
                                )
                                .child(
                                    field(name, "Custom name (optional)")
                                        .element_ref(&input)
                                        .on_focus(move || {
                                            input.set_selection(
                                                0,
                                                name.get_untracked().encode_utf16().count() as u32,
                                            )
                                        })
                                        .label("Custom name (optional)")
                                        .auto_focus(true)
                                        .on_submit(move |_: &str| enter()),
                                )
                                .child(muted("Leave empty to restore its automatic title."))
                                .child(muted(move || error.get()))
                                .child(
                                    view()
                                        .flex_row()
                                        .gap_2()
                                        .child(action("Save", Variant::Primary, move |_| save()))
                                        .child(action("Cancel", Variant::Quiet, move |_| {
                                            close_rename()
                                        })),
                                ),
                        ),
                )
        },
    )
}

pub fn close_confirm_dialog(ui: Ui) -> impl IntoElement {
    when(
        move || ui.terminal_close_confirm.get().is_some(),
        move || {
            let id = ui
                .terminal_close_confirm
                .get_untracked()
                .unwrap_or_default();
            let (title, subtitle, reason) = ui.snapshot.with_untracked(|s| {
                let entry = ui
                    .terminal_entries
                    .with_untracked(|rows| rows.iter().find(|e| e.saved.id == id).cloned());
                let title = entry
                    .as_ref()
                    .map(|e| format!("Close {}?", e.title()))
                    .unwrap_or_else(|| "Close terminal?".into());
                let subtitle = entry.as_ref().and_then(|e| {
                    if e.agent.is_some() {
                        Some(format!(
                            "{} · {} · @{}",
                            e.project_name,
                            e.stage.as_deref().unwrap_or("Stage"),
                            e.profile().unwrap_or("agent")
                        ))
                    } else if let Some(card) = &e.card {
                        Some(format!("{} · #{} {}", e.project_name, card.number, card.title))
                    } else if e.project_id.is_some() {
                        Some(e.project_name.clone())
                    } else {
                        None
                    }
                });
                let reason = entry
                    .and_then(|e| e.close_confirm_reason(s))
                    .unwrap_or_else(|| {
                        "An Agent is still running in this terminal and is not done. Closing this terminal terminates its live process.".into()
                    });
                (title, subtitle, reason)
            });
            let dismiss = move || {
                ui.terminal_close_confirm.set(None);
                ui.terminal_focus.update(|n| *n += 1);
            };
            let confirm_id = id.clone();
            let confirm_id_pending = id.clone();
            let mut body = panel()
                .w(px(420.))
                .max_w(Percentage(0.95))
                .border_1()
                .border_color(BORDER)
                .gap_3()
                .child(
                    view()
                        .flex_row()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .child(
                            label(title)
                                .font_weight(FontWeight::SEMIBOLD)
                                .flex_1()
                                .min_w(px(0.))
                                .truncate(),
                        )
                        .child(chrome_button(
                            Icon::Close,
                            "Cancel terminal close",
                            move |_| dismiss(),
                        )),
                );
            if let Some(sub) = subtitle {
                body = body.child(muted(sub).w_full().min_w(px(0.)).truncate());
            }
            body = body.child(notice(reason, Tone::Attention)).child(
                view()
                    .flex_row()
                    .justify_end()
                    .gap_2()
                    .child(action("Cancel", Variant::Quiet, move |_| dismiss()))
                    .child(
                        action("Close terminal", Variant::Danger, move |_| {
                            close_entry_confirmed(ui, &confirm_id)
                        })
                        .disabled(move || {
                            ui.closing_terminals
                                .with(|c| c.contains(&confirm_id_pending))
                        }),
                    ),
            );
            nsh_base::dialog()
                .animation(canban_ui_kit::motion::modal)
                .close_on_escape(true)
                .close_on_backdrop_press(true)
                .on_cancel(dismiss)
                .child(
                    view()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .bg(rgba(0x00000055))
                        .child(body),
                )
        },
    )
}
