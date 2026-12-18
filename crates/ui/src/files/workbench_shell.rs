//! Auxiliary Shell tab (`>_`) for the Right Workbench.
//!
//! Extracted cleanly from `sidebar.rs` so shell terminal management and future upgrades
//! stay self-contained.
use super::sidebar::{
    WorkbenchCheckoutTarget, WorkbenchTab, active_worktree_for_project_untracked,
    normalize_dir_for_cmp, resolve_workbench_checkout, resolve_workbench_checkout_untracked,
    resolved_project_id_untracked,
};
use super::*;
use crate::presenter::dispatch_complete;

#[derive(Clone, PartialEq, Eq)]
struct ShellTabRow {
    id: String,
    title: String,
    command_exit_code: Option<Option<i32>>,
    command_label: Option<String>,
}

pub(super) fn shell_matches_checkout(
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

pub(super) fn active_shell_count(ui: Ui, checkout: Option<&WorkbenchCheckoutTarget>) -> usize {
    let preferred = ui.files.shell_terminal_id.get_untracked();
    ui.closing_terminals.with(|closing| {
        ui.terminal_entries.with(|entries| {
            entries
                .iter()
                .filter(|e| {
                    e.listed()
                        && e.saved.agent.is_none()
                        && !closing.contains(&e.saved.id)
                        && checkout
                            .filter(|t| !t.cwd.trim().is_empty())
                            .is_none_or(|t| shell_matches_checkout(e, t, &preferred))
                })
                .count()
        })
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

pub(super) fn workbench_shell(ui: Ui) -> impl IntoElement {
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
