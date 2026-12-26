//! Auxiliary Shell tab (`>_`) for the Right Workbench.
//!
//! Owns origin-checkout binding, exited-state scrollback retention & in-place restart,
//! first-open auto-spawn with measured launch sizing, smart close confirmation,
//! drift-strip navigation, and full 34px shell header controls.
use super::sidebar::{
    WorkbenchCheckoutTarget, WorkbenchTab, active_worktree_for_project_untracked,
    normalize_dir_for_cmp, open_worktree_tab, resolve_workbench_checkout,
    resolve_workbench_checkout_untracked, resolved_project_id_untracked,
};
use super::*;
use crate::presenter::{dispatch, dispatch_complete};
use nsh_core::element::desktop::{MenuItem, popup_menu_at};

const DOUBLE_CLICK_MS: u64 = 400;

#[derive(Clone, Debug, PartialEq, Eq)]
struct ShellOriginCheckout {
    host_id: String,
    project_id: String,
    cwd: String,
}

impl ShellOriginCheckout {
    fn checkout_key(&self) -> String {
        format!("{}:{}", self.host_id, self.cwd)
    }
}

#[derive(Clone, Copy)]
struct WorkbenchShellStore {
    origins: Signal<BTreeMap<String, ShellOriginCheckout>>,
    observed_live: Signal<BTreeSet<String>>,
    retained_exited: Signal<BTreeSet<String>>,
    last_exit_codes: Signal<BTreeMap<String, Option<i32>>>,
    auto_spawned_checkouts: Signal<BTreeSet<String>>,
    container_size: Signal<Option<(f32, f32)>>,
    last_spawn_error: Signal<Option<(String, String)>>,
}

fn shell_store(ui: Ui) -> WorkbenchShellStore {
    if let Some(existing) = ui.owner.run(use_context::<WorkbenchShellStore>) {
        return existing;
    }
    ui.owner.run(|| {
        let store = WorkbenchShellStore {
            origins: signal(BTreeMap::new()),
            observed_live: signal(BTreeSet::new()),
            retained_exited: signal(BTreeSet::new()),
            last_exit_codes: signal(BTreeMap::new()),
            auto_spawned_checkouts: signal(BTreeSet::new()),
            container_size: signal(None),
            last_spawn_error: signal(None),
        };
        provide_context(store);
        store
    })
}

#[derive(Clone, PartialEq, Eq)]
struct ShellTabRow {
    id: String,
    title: String,
    ended: bool,
    read_only: bool,
    command_exit_code: Option<Option<i32>>,
    exited_code: Option<i32>,
    command_label: Option<String>,
}

fn shell_quote(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

fn compact_drift_cwd(live_cwd: &str, checkout_root: &str) -> String {
    let live_trimmed = live_cwd.trim_end_matches('/');
    let root_trimmed = checkout_root.trim_end_matches('/');
    if !root_trimmed.is_empty()
        && let Some(rel) = live_trimmed.strip_prefix(root_trimmed)
        && let Some(sub) = rel.strip_prefix('/')
        && !sub.is_empty()
    {
        return sub.to_owned();
    }
    let home_abbreviated = if let Some(rest) = live_trimmed.strip_prefix("/Users/") {
        rest.split_once('/')
            .map(|(_, tail)| format!("~/{tail}"))
            .unwrap_or_else(|| "~".to_owned())
    } else if let Some(rest) = live_trimmed.strip_prefix("/home/") {
        rest.split_once('/')
            .map(|(_, tail)| format!("~/{tail}"))
            .unwrap_or_else(|| "~".to_owned())
    } else if live_trimmed.is_empty() {
        "/".to_owned()
    } else {
        live_trimmed.to_owned()
    };
    if home_abbreviated.chars().count() <= 44 {
        return home_abbreviated;
    }
    let parts: Vec<&str> = home_abbreviated
        .split('/')
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() >= 2 {
        format!("…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    } else {
        home_abbreviated
    }
}

fn is_visible_workbench_shell(
    e: &crate::terminals::Entry,
    closing: &BTreeSet<String>,
    retained_exited: &BTreeSet<String>,
    dismissed: &BTreeSet<String>,
) -> bool {
    if e.saved.agent.is_some() || closing.contains(&e.saved.id) {
        return false;
    }
    e.listed()
        || (e.ended() && retained_exited.contains(&e.saved.id) && !dismissed.contains(&e.saved.id))
}

fn shell_matches_checkout_with_origin(
    e: &crate::terminals::Entry,
    origin: Option<&ShellOriginCheckout>,
    target: &WorkbenchCheckoutTarget,
    preferred_id: &str,
) -> bool {
    if e.host_id != target.host_id {
        return false;
    }
    let target_norm = normalize_dir_for_cmp(&target.cwd);
    if let Some(orig) = origin {
        if !orig.host_id.is_empty() && orig.host_id != target.host_id {
            return false;
        }
        if !orig.cwd.trim().is_empty() {
            return normalize_dir_for_cmp(&orig.cwd) == target_norm;
        }
        if !orig.project_id.is_empty() {
            return orig.project_id == target.project_id && !target.using_card_worktree;
        }
    }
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
    let store = shell_store(ui);
    let dismissed = crate::terminals::workbench_dismissed_shells(ui);
    let preferred = ui.files.shell_terminal_id.get();
    store.origins.with(|origins| {
        store.retained_exited.with(|retained| {
            dismissed.with(|dismissed_set| {
                ui.terminals.closing.with(|closing| {
                    ui.terminals.entries.with(|entries| {
                        entries
                            .iter()
                            .filter(|e| {
                                is_visible_workbench_shell(e, closing, retained, dismissed_set)
                                    && checkout.filter(|t| !t.cwd.trim().is_empty()).is_none_or(
                                        |t| {
                                            shell_matches_checkout_with_origin(
                                                e,
                                                origins.get(&e.saved.id),
                                                t,
                                                &preferred,
                                            )
                                        },
                                    )
                            })
                            .count()
                    })
                })
            })
        })
    })
}

fn workbench_shell_ids_untracked(ui: Ui) -> Vec<String> {
    let store = shell_store(ui);
    let dismissed = crate::terminals::workbench_dismissed_shells(ui);
    let checkout = resolve_workbench_checkout_untracked(ui);
    let preferred = ui.files.shell_terminal_id.get_untracked();
    store.origins.with_untracked(|origins| {
        store.retained_exited.with_untracked(|retained| {
            dismissed.with_untracked(|dismissed_set| {
                ui.terminals.closing.with_untracked(|closing| {
                    ui.terminals.entries.with_untracked(|entries| {
                        entries
                            .iter()
                            .filter(|e| {
                                is_visible_workbench_shell(e, closing, retained, dismissed_set)
                                    && checkout
                                        .as_ref()
                                        .filter(|t| !t.cwd.trim().is_empty())
                                        .is_none_or(|t| {
                                            shell_matches_checkout_with_origin(
                                                e,
                                                origins.get(&e.saved.id),
                                                t,
                                                &preferred,
                                            )
                                        })
                            })
                            .map(|e| e.saved.id.clone())
                            .collect()
                    })
                })
            })
        })
    })
}

fn neighbor_shell_after_closing(ui: Ui, closing_id: &str) -> String {
    let list = workbench_shell_ids_untracked(ui);
    let Some(pos) = list.iter().position(|id| id == closing_id) else {
        return String::new();
    };
    if pos > 0 {
        list[pos - 1].clone()
    } else if pos + 1 < list.len() {
        list[pos + 1].clone()
    } else {
        String::new()
    }
}

fn evict_entry_session(entry: &crate::terminals::Entry) {
    #[cfg(feature = "native-client")]
    if let Some(rt) = entry.saved.runtime.as_ref()
        && let (Some(core_id), Some(terminal)) = (rt.core_id.as_deref(), rt.terminal.as_deref())
        && !core_id.is_empty()
        && !terminal.is_empty()
    {
        canban_terminal::evict_session(core_id, terminal);
    }
    #[cfg(not(feature = "native-client"))]
    let _ = entry;
}

fn dismiss_exited_shell(ui: Ui, id: &str, update_selection: bool) {
    if id.is_empty() {
        return;
    }
    let store = shell_store(ui);
    let entry = ui
        .terminals
        .entries
        .with_untracked(|rows| rows.iter().find(|e| e.saved.id == id).cloned());
    if let Some(ref e) = entry {
        evict_entry_session(e);
    }
    let next_sel = if update_selection && ui.files.shell_terminal_id.get_untracked() == id {
        Some(neighbor_shell_after_closing(ui, id))
    } else {
        None
    };
    batch(|| {
        crate::terminals::mark_workbench_shell_dismissed(ui, id);
        store.retained_exited.update(|set| {
            set.remove(id);
        });
        store.observed_live.update(|set| {
            set.remove(id);
        });
        if let Some(next) = next_sel {
            ui.files.shell_terminal_id.set(next);
        }
    });
}

fn close_shell_tab(ui: Ui, id: &str, force_immediate: bool) {
    if id.is_empty() {
        return;
    }
    let entry = ui
        .terminals
        .entries
        .with_untracked(|rows| rows.iter().find(|e| e.saved.id == id).cloned());
    let Some(entry) = entry else {
        dismiss_exited_shell(ui, id, true);
        return;
    };
    if entry.ended() {
        dismiss_exited_shell(ui, id, true);
        return;
    }
    if !force_immediate && entry.has_running_shell_command() {
        crate::terminals::close_entry(ui, id);
        return;
    }
    let next_sel = (ui.files.shell_terminal_id.get_untracked() == id)
        .then(|| neighbor_shell_after_closing(ui, id));
    if let Some(next) = next_sel {
        ui.files.shell_terminal_id.set(next);
    }
    crate::terminals::close_entry_confirmed(ui, id);
}

fn close_all_checkout_shells(ui: Ui) {
    let ids = workbench_shell_ids_untracked(ui);
    if ids.is_empty() {
        return;
    }
    let mut first_running: Option<String> = None;
    for id in ids {
        let entry = ui
            .terminals
            .entries
            .with_untracked(|rows| rows.iter().find(|e| e.saved.id == id).cloned());
        match entry {
            None => dismiss_exited_shell(ui, &id, true),
            Some(e) if e.ended() => dismiss_exited_shell(ui, &id, true),
            Some(e) if e.has_running_shell_command() => {
                if first_running.is_none() {
                    first_running = Some(id);
                }
            }
            Some(_) => close_shell_tab(ui, &id, true),
        }
    }
    if let Some(running_id) = first_running {
        ui.files.shell_terminal_id.set(running_id.clone());
        crate::terminals::close_entry(ui, &running_id);
    }
}

fn infer_origin_for_entry(ui: Ui, e: &crate::terminals::Entry) -> Option<ShellOriginCheckout> {
    let dir = e
        .location
        .as_ref()
        .and_then(|loc| loc.directory_root.as_deref().or(loc.cwd.as_deref()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let project_id = e.project_id.clone().unwrap_or_default();
    let cwd = if !project_id.is_empty() {
        ui.snapshot.with_untracked(|s| {
            let proj_dir = s
                .projects
                .iter()
                .find(|p| p.id == project_id)
                .map(|p| p.directory.clone())
                .filter(|d| !d.trim().is_empty());
            // If this shell originated on a Card with a dedicated worktree, keep it anchored there.
            let card_wt = e.saved.origin_card_id.as_deref().and_then(|cid| {
                s.cards
                    .iter()
                    .find(|c| c.id == cid && c.removed_at.is_none())
                    .and_then(|c| {
                        c.worktree
                            .as_deref()
                            .filter(|p| !p.trim().is_empty())
                            .or_else(|| c.workspace.as_ref().map(|w| w.path.as_str()))
                            .filter(|p| !p.trim().is_empty())
                            .map(str::to_owned)
                    })
            });
            // Keep an observed dir only if it matches a known checkout (project root, managed worktree,
            // or card worktree) for this project. If the user `cd`'d outside the project (e.g. `/tmp`)
            // before an app restart, anchor back to the owning card worktree or project root so the tab
            // never vanishes on reload.
            if let Some(ref observed) = dir {
                let obs_norm = normalize_dir_for_cmp(observed);
                let known_in_project = proj_dir
                    .as_deref()
                    .is_some_and(|p| normalize_dir_for_cmp(p) == obs_norm)
                    || s.worktrees.iter().any(|w| {
                        w.project_id == project_id && normalize_dir_for_cmp(&w.path) == obs_norm
                    })
                    || s.cards.iter().any(|c| {
                        c.project_id == project_id
                            && c.removed_at.is_none()
                            && (c
                                .worktree
                                .as_deref()
                                .is_some_and(|p| normalize_dir_for_cmp(p) == obs_norm)
                                || c.workspace
                                    .as_ref()
                                    .is_some_and(|w| normalize_dir_for_cmp(&w.path) == obs_norm))
                    });
                if known_in_project {
                    return Some(observed.clone());
                }
            }
            card_wt.or(proj_dir).or(dir)
        })
    } else {
        dir
    }?;
    Some(ShellOriginCheckout {
        host_id: if e.host_id.is_empty() {
            "local".to_owned()
        } else {
            e.host_id.clone()
        },
        project_id,
        cwd,
    })
}

fn resolve_origin_for_shell_id(ui: Ui, id: &str) -> ShellOriginCheckout {
    let store = shell_store(ui);
    if let Some(origin) = store.origins.with_untracked(|m| m.get(id).cloned()) {
        return origin;
    }
    if let Some(entry) = ui
        .terminals
        .entries
        .with_untracked(|rows| rows.iter().find(|e| e.saved.id == id).cloned())
        && let Some(origin) = infer_origin_for_entry(ui, &entry)
    {
        return origin;
    }
    resolve_origin_from_checkout_untracked(ui)
}

fn resolve_origin_from_checkout_untracked(ui: Ui) -> ShellOriginCheckout {
    if let Some(checkout) = resolve_workbench_checkout_untracked(ui) {
        return ShellOriginCheckout {
            host_id: if checkout.host_id.is_empty() {
                "local".to_owned()
            } else {
                checkout.host_id
            },
            project_id: checkout.project_id,
            cwd: checkout.cwd,
        };
    }
    let project_id = resolved_project_id_untracked(ui).unwrap_or_default();
    let (host_id, cwd) = if !project_id.is_empty() {
        let host = ui
            .snapshot
            .with_untracked(|s| s.project_host(&project_id).to_owned());
        let dir = if let Some(wt) = active_worktree_for_project_untracked(ui, &project_id) {
            wt.worktree_path
        } else {
            ui.snapshot.with_untracked(|s| {
                s.projects
                    .iter()
                    .find(|p| p.id == project_id)
                    .map(|p| p.directory.clone())
                    .unwrap_or_default()
            })
        };
        (host, dir)
    } else {
        ("local".to_owned(), String::new())
    };
    ShellOriginCheckout {
        host_id: if host_id.is_empty() {
            "local".to_owned()
        } else {
            host_id
        },
        project_id,
        cwd,
    }
}

fn create_shell_in_target(
    ui: Ui,
    origin: ShellOriginCheckout,
    replace_shell_id: Option<(String, bool)>,
) {
    let store = shell_store(ui);
    let checkout_key = origin.checkout_key();
    let mut params = json!({});
    if !origin.host_id.is_empty() {
        params["host_id"] = json!(origin.host_id);
    }
    if !origin.project_id.is_empty() {
        params["project_id"] = json!(origin.project_id);
    }
    if !origin.cwd.is_empty() {
        params["cwd"] = json!(origin.cwd);
    }
    crate::terminals::attach_launch_size_for_bounds(
        &mut params,
        ui,
        store.container_size.get_untracked(),
        true,
    );
    store.last_spawn_error.update(|cur| {
        if cur.as_ref().is_some_and(|(k, _)| k == &checkout_key) {
            *cur = None;
        }
    });
    if !ui.has_rpc_dispatcher() {
        crate::terminals::launch_custom(ui, params);
        let new_id = ui.files.shell_terminal_id.get_untracked();
        if !new_id.is_empty() {
            store.origins.update(|m| {
                m.insert(new_id.clone(), origin);
            });
            store.observed_live.update(|s| {
                s.insert(new_id);
            });
        }
        if let Some((old_id, was_ended)) = replace_shell_id {
            if was_ended {
                dismiss_exited_shell(ui, &old_id, false);
            } else {
                crate::terminals::close_entry_confirmed(ui, &old_id);
            }
        }
        return;
    }
    dispatch_complete(ui, "terminal.create", params, move |res| match res {
        Ok(val) => {
            if let Some(id) = val["terminal"]["id"]
                .as_str()
                .or_else(|| val["id"].as_str())
            {
                let new_id = id.to_owned();
                batch(|| {
                    store.origins.update(|m| {
                        m.insert(new_id.clone(), origin.clone());
                    });
                    store.observed_live.update(|s| {
                        s.insert(new_id.clone());
                    });
                    let _ = ui.files.shell_terminal_id.try_set(new_id);
                    if let Some(n) = ui.terminals.focus.try_get() {
                        let _ = ui.terminals.focus.try_set(n.wrapping_add(1));
                    }
                });
                if let Some((old_id, was_ended)) = replace_shell_id.clone() {
                    if was_ended {
                        dismiss_exited_shell(ui, &old_id, false);
                    } else {
                        crate::terminals::close_entry_confirmed(ui, &old_id);
                    }
                }
            }
        }
        Err(err) => {
            let _ = store.last_spawn_error.try_set(Some((checkout_key, err)));
        }
    });
}

fn clear_shell(ui: Ui, id: &str) {
    if id.is_empty() || !ui.has_rpc_dispatcher() {
        return;
    }
    dispatch(
        ui,
        "terminal.send",
        json!({
            "terminal_id": id,
            "text": "\x0c",
            "submit": false,
        }),
    );
    ui.terminals.focus.update(|n| *n = n.wrapping_add(1));
}

fn interrupt_shell(ui: Ui, id: &str) {
    if id.is_empty() || !ui.has_rpc_dispatcher() {
        return;
    }
    dispatch(ui, "terminal.interrupt", json!({ "terminal_id": id }));
    ui.terminals.focus.update(|n| *n = n.wrapping_add(1));
}

fn send_cd_back(ui: Ui, id: &str, checkout_root: &str) {
    if id.is_empty() || checkout_root.trim().is_empty() || !ui.has_rpc_dispatcher() {
        return;
    }
    dispatch(
        ui,
        "terminal.send",
        json!({
            "terminal_id": id,
            "text": format!("cd {}", shell_quote(checkout_root)),
            "submit": true,
        }),
    );
    ui.terminals.focus.update(|n| *n = n.wrapping_add(1));
}

fn duplicate_shell(ui: Ui, id: &str) {
    let origin = resolve_origin_for_shell_id(ui, id);
    create_shell_in_target(ui, origin, None);
}

fn restart_shell(ui: Ui, id: &str) {
    let origin = resolve_origin_for_shell_id(ui, id);
    let was_ended = ui.terminals.entries.with_untracked(|rows| {
        rows.iter()
            .find(|e| e.saved.id == id)
            .is_none_or(crate::terminals::Entry::ended)
    });
    create_shell_in_target(ui, origin, Some((id.to_owned(), was_ended)));
}

fn jump_to_running_shell(ui: Ui, entry: &crate::terminals::Entry) {
    let origin = resolve_origin_for_shell_id(ui, &entry.saved.id);
    if !origin.project_id.is_empty() {
        let branch = entry
            .location
            .as_ref()
            .and_then(|l| l.branch.clone())
            .unwrap_or_default();
        open_worktree_tab(
            ui,
            WorkbenchWorktreeTarget {
                project_id: origin.project_id,
                worktree_path: origin.cwd,
                branch,
            },
            WorkbenchTab::Shell,
        );
    }
    let next_id = entry.saved.id.clone();
    batch(move || {
        ui.files.shell_terminal_id.set(next_id);
        ui.files.sidebar_focused.set(true);
        ui.terminals.focus.update(|n| *n = n.wrapping_add(1));
    });
}

fn build_shell_tab_menu_items(ui: Ui, item: &ShellTabRow) -> Vec<MenuItem> {
    let rename_id = item.id.clone();
    let dup_id = item.id.clone();
    let clear_id = item.id.clone();
    let int_id = item.id.clone();
    let restart_id = item.id.clone();
    let close_id = item.id.clone();
    let writable = !item.ended && !item.read_only && ui.has_rpc_dispatcher();

    vec![
        MenuItem::new("Rename…").on_select(move || {
            crate::terminals::open_rename_dialog(ui, rename_id.clone());
        }),
        MenuItem::new("Duplicate").on_select(move || {
            duplicate_shell(ui, &dup_id);
        }),
        MenuItem::new("Clear")
            .disabled(!writable)
            .on_select(move || {
                clear_shell(ui, &clear_id);
            }),
        MenuItem::new("Interrupt (Ctrl+C)")
            .disabled(!writable)
            .on_select(move || {
                interrupt_shell(ui, &int_id);
            }),
        MenuItem::new("Restart").on_select(move || {
            restart_shell(ui, &restart_id);
        }),
        MenuItem::separator(),
        MenuItem::new("Close").on_select(move || {
            close_shell_tab(ui, &close_id, false);
        }),
    ]
}

fn build_shell_overflow_menu_items(
    ui: Ui,
    active_entry: Option<&crate::terminals::Entry>,
    active_checkout: Option<&WorkbenchCheckoutTarget>,
    checkout_shell_count: usize,
) -> Vec<MenuItem> {
    let copy_cwd = active_entry
        .and_then(crate::terminals::Entry::cwd)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            active_checkout
                .map(|c| c.cwd.clone())
                .filter(|s| !s.trim().is_empty())
        });
    let mut items = vec![MenuItem::new("Font…").on_select(move || {
        crate::utilities::open(ui, "terminal-font");
    })];
    match copy_cwd {
        Some(path) => {
            items.push(MenuItem::new("Copy CWD").on_select(move || {
                drop(set_clipboard_text(&path));
                ui.notify("Copied path");
            }));
        }
        None => {
            items.push(MenuItem::new("Copy CWD").disabled(true));
        }
    }

    items.push(MenuItem::separator());
    let live_shells: Vec<crate::terminals::Entry> =
        ui.terminals.closing.with_untracked(|closing| {
            ui.terminals.entries.with_untracked(|entries| {
                entries
                    .iter()
                    .filter(|e| {
                        e.listed() && e.saved.agent.is_none() && !closing.contains(&e.saved.id)
                    })
                    .cloned()
                    .collect()
            })
        });
    let active_id = active_entry
        .map(|e| e.saved.id.as_str())
        .unwrap_or_default();
    let has_remote = ui.snapshot.with_untracked(|s| s.has_remote_hosts());
    items.push(MenuItem::new(format!("All Running Shells ({})", live_shells.len())).disabled(true));
    for entry in live_shells {
        let title = {
            let t = entry.saved.title();
            if t.trim().is_empty() {
                "Shell".to_owned()
            } else {
                t.to_owned()
            }
        };
        let loc_part = entry
            .cwd()
            .as_deref()
            .map(filename)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| entry.project_name.clone());
        let host_suffix = if has_remote && entry.host_id != "local" {
            let hname = ui
                .snapshot
                .with_untracked(|s| s.host_display_name(&entry.host_id).to_owned());
            format!(" · {hname}")
        } else {
            String::new()
        };
        let prefix = if entry.saved.id == active_id {
            "✓ "
        } else if entry.has_running_shell_command() {
            "● "
        } else {
            ""
        };
        let row_label = format!("{prefix}{title} · {loc_part}{host_suffix}");
        let jump_entry = entry.clone();
        let close_id = entry.saved.id.clone();
        items.push(MenuItem::submenu(
            row_label,
            vec![
                MenuItem::new("Open").on_select(move || {
                    jump_to_running_shell(ui, &jump_entry);
                }),
                MenuItem::new("Close").on_select(move || {
                    close_shell_tab(ui, &close_id, false);
                }),
            ],
        ));
    }

    items.push(MenuItem::separator());
    items.push(
        MenuItem::new("Close All")
            .disabled(checkout_shell_count == 0)
            .on_select(move || {
                close_all_checkout_shells(ui);
            }),
    );
    items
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
    close_shell_tab(ui, &active_id, false);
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
        ui.terminals.focus.update(|n| *n = n.wrapping_add(1));
    });
}

pub(crate) fn select_shell_index(ui: Ui, index: usize) {
    let list = workbench_shell_ids_untracked(ui);
    if let Some(target) = list.get(index) {
        let target_id = target.clone();
        batch(move || {
            ui.files.shell_terminal_id.set(target_id);
            ui.files.sidebar_focused.set(true);
            ui.terminals.focus.update(|n| *n = n.wrapping_add(1));
        });
    }
}

pub(crate) fn create_auxiliary_shell(ui: Ui) {
    let origin = resolve_origin_from_checkout_untracked(ui);
    create_shell_in_target(ui, origin, None);
}

pub(super) fn workbench_shell(ui: Ui) -> impl IntoElement {
    let store = shell_store(ui);
    let dismissed = crate::terminals::workbench_dismissed_shells(ui);
    let active_checkout = computed(move || resolve_workbench_checkout(ui));
    let last_tab_click = stored((String::new(), 0u64));

    // Synchronize origin checkout records, last exit codes, and exited-state retention.
    effect(move || {
        let closing_snapshot = ui.terminals.closing.get();
        let dismissed_snapshot = dismissed.get();
        let entries_snapshot = ui.terminals.entries.get();
        let mut present_ids = BTreeSet::new();
        let mut new_live = Vec::new();
        let mut new_origins = Vec::new();
        let mut new_exit_codes = Vec::new();
        let mut new_retained = Vec::new();

        let observed_live_cur = store.observed_live.get_untracked();
        let origins_cur = store.origins.get_untracked();
        let exit_codes_cur = store.last_exit_codes.get_untracked();
        let retained_cur = store.retained_exited.get_untracked();

        for e in &entries_snapshot {
            if e.saved.agent.is_some() {
                continue;
            }
            present_ids.insert(e.saved.id.clone());
            let is_closing = closing_snapshot.contains(&e.saved.id);
            let is_dismissed = dismissed_snapshot.contains(&e.saved.id);
            if e.listed() && !is_closing {
                if !observed_live_cur.contains(&e.saved.id) {
                    new_live.push(e.saved.id.clone());
                }
                if !origins_cur.contains_key(&e.saved.id)
                    && let Some(origin) = infer_origin_for_entry(ui, e)
                {
                    new_origins.push((e.saved.id.clone(), origin));
                }
                if let Some(cmd) = e.saved.shell_command()
                    && let Some(code) = cmd.exit_code
                    && exit_codes_cur.get(&e.saved.id).copied().flatten() != Some(code)
                {
                    new_exit_codes.push((e.saved.id.clone(), Some(code)));
                }
            } else if e.ended()
                && !is_closing
                && !is_dismissed
                && (observed_live_cur.contains(&e.saved.id)
                    || origins_cur.contains_key(&e.saved.id))
                && !retained_cur.contains(&e.saved.id)
            {
                new_retained.push(e.saved.id.clone());
            }
        }

        let stale_retained = retained_cur.iter().any(|id| !present_ids.contains(id));
        if !new_live.is_empty()
            || !new_origins.is_empty()
            || !new_exit_codes.is_empty()
            || !new_retained.is_empty()
            || stale_retained
        {
            batch(|| {
                if !new_live.is_empty() {
                    store.observed_live.update(|set| {
                        for id in new_live {
                            set.insert(id);
                        }
                    });
                }
                if !new_origins.is_empty() {
                    store.origins.update(|map| {
                        for (id, origin) in new_origins {
                            map.entry(id).or_insert(origin);
                        }
                    });
                }
                if !new_exit_codes.is_empty() {
                    store.last_exit_codes.update(|map| {
                        for (id, code) in new_exit_codes {
                            map.insert(id, code);
                        }
                    });
                }
                if !new_retained.is_empty() || stale_retained {
                    store.retained_exited.update(|set| {
                        for id in new_retained {
                            set.insert(id);
                        }
                        if stale_retained {
                            set.retain(|id| present_ids.contains(id));
                        }
                    });
                }
            });
        }
    });

    let shells = computed(move || {
        let checkout = active_checkout.get();
        let preferred = ui.files.shell_terminal_id.get();
        store.origins.with(|origins| {
            store.retained_exited.with(|retained| {
                store.last_exit_codes.with(|exit_codes| {
                    dismissed.with(|dismissed_set| {
                        ui.terminals.closing.with(|closing| {
                            ui.terminals.entries.with(|entries| {
                                entries
                                    .iter()
                                    .filter(|e| {
                                        is_visible_workbench_shell(
                                            e,
                                            closing,
                                            retained,
                                            dismissed_set,
                                        ) && checkout
                                            .as_ref()
                                            .filter(|t| !t.cwd.trim().is_empty())
                                            .is_none_or(|t| {
                                                shell_matches_checkout_with_origin(
                                                    e,
                                                    origins.get(&e.saved.id),
                                                    t,
                                                    &preferred,
                                                )
                                            })
                                    })
                                    .map(|e| {
                                        let ended = e.ended();
                                        let cmd = e.saved.shell_command();
                                        let exited_code = if ended {
                                            cmd.and_then(|c| c.exit_code).or_else(|| {
                                                exit_codes.get(&e.saved.id).copied().flatten()
                                            })
                                        } else {
                                            None
                                        };
                                        let read_only = e
                                            .workbench_binding()
                                            .is_none_or(|b| b["read_only"] == true);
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
                                            ended,
                                            read_only,
                                            command_exit_code: cmd.map(|c| c.exit_code),
                                            exited_code,
                                            command_label: cmd
                                                .filter(|c| !c.label.is_empty())
                                                .map(|c| c.label.clone()),
                                        }
                                    })
                                    .collect::<Vec<_>>()
                            })
                        })
                    })
                })
            })
        })
    });

    // Auto-spawn a fresh shell once per checkout when opening the Shell tab with zero shells.
    effect(move || {
        let is_shell_open =
            ui.files.sidebar_open.get() && ui.files.workbench_tab.get() == WorkbenchTab::Shell;
        let snapshot_ready = ui.snapshot_ready.get();
        let checkout = active_checkout.get();
        let shells_empty = shells.with(Vec::is_empty);
        let create_pending = ui.is_method_pending("terminal.create");
        if !is_shell_open
            || !crate::backend::is_connected()
            || !snapshot_ready
            || create_pending
            || !shells_empty
        {
            return;
        }
        let Some(target) = checkout else {
            return;
        };
        if target.host_offline || target.cwd.trim().is_empty() {
            return;
        }
        let key = target.checkout_key();
        if store
            .auto_spawned_checkouts
            .with_untracked(|s| s.contains(&key))
        {
            return;
        }
        store.auto_spawned_checkouts.update(|s| {
            s.insert(key);
        });
        create_shell_in_target(
            ui,
            ShellOriginCheckout {
                host_id: target.host_id,
                project_id: target.project_id,
                cwd: target.cwd,
            },
            None,
        );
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
        ui.terminals
            .entries
            .with(|rows| rows.iter().find(|e| e.saved.id == id).cloned())
    });

    let target = computed(move || {
        active_entry.get().and_then(|e| {
            let b = e.workbench_binding()?;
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

    let active_is_ended = computed(move || {
        active_entry.with(|e| e.as_ref().is_some_and(crate::terminals::Entry::ended))
    });
    let active_is_writable = computed(move || {
        !active_is_ended.get()
            && ui.has_rpc_dispatcher()
            && target.with(|t| t.as_ref().is_some_and(|(_, _, _, ro, _, _)| !*ro))
    });
    let active_command_running = computed(move || {
        active_entry.with(|e| {
            e.as_ref()
                .is_some_and(crate::terminals::Entry::has_running_shell_command)
        })
    });

    // Drift info: `(terminal_id, live_cwd, checkout_root)` when live & writable shell drifted from checkout root.
    let drift_info = computed(move || {
        if !active_is_writable.get() {
            return None;
        }
        let checkout = active_checkout.get()?;
        if checkout.cwd.trim().is_empty() {
            return None;
        }
        let entry = active_entry.get()?;
        let live_cwd = entry.cwd()?;
        if live_cwd.trim().is_empty() {
            return None;
        }
        if normalize_dir_for_cmp(&live_cwd) == normalize_dir_for_cmp(&checkout.cwd) {
            return None;
        }
        Some((entry.saved.id, live_cwd, checkout.cwd))
    });

    // Exited banner info: `(terminal_id, exited_code)` when active shell is a retained exited tab.
    let exited_info = computed(move || {
        let entry = active_entry.get()?;
        if !entry.ended() {
            return None;
        }
        let code = entry
            .saved
            .shell_command()
            .and_then(|c| c.exit_code)
            .or_else(|| {
                store
                    .last_exit_codes
                    .with(|m| m.get(&entry.saved.id).copied().flatten())
            });
        Some((entry.saved.id, code))
    });

    #[cfg(feature = "native-client")]
    let focus_req = move || canban_terminal::FocusRequest {
        ticket: ui.terminals.focus.get(),
        enabled: ui.files.sidebar_open.get()
            && ui.files.sidebar_focused.get()
            && ui.files.workbench_tab.get() == WorkbenchTab::Shell
            && has_live_target.get()
            && !active_is_ended.get()
            && !ui.focused_pane().overlays.quick_open.get()
            && ui.utility_bar.popup.get().is_empty()
            && !ui.overlays.native_modal.get(),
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
    let offline_notice_fn = move || {
        let Some(entry) = active_entry.get() else {
            return String::new();
        };
        ui.snapshot.with(|s| {
            if s.is_host_offline(&entry.host_id) {
                format!("{} is offline", s.host_display_name(&entry.host_id))
            } else {
                String::new()
            }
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
            &offline_notice_fn,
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
        .offline_notice(offline_notice_fn)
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
        .offline_notice(offline_notice_fn)
        .hidden(move || !has_live_target.get())
    };

    let overflow_anchor = element_ref();

    view()
        .flex_1()
        .w_full()
        .min_h(px(0.))
        .min_w(px(0.))
        .overflow_hidden()
        .flex_col()
        // 34px Shell Header
        .child(
            view()
                .h(px(34.))
                .px_2()
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1p5()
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
                                let ctx_item = item.clone();
                                let is_sel = active == item.id;
                                let is_ended = item.ended;
                                let ended_nonzero = item.exited_code.is_some_and(|code| code != 0);
                                let tab_tooltip = {
                                    let suffix = item
                                        .command_label
                                        .as_deref()
                                        .map(|l| format!(" — {l}"))
                                        .unwrap_or_default();
                                    if is_ended {
                                        match item.exited_code {
                                            Some(code) if code != 0 => {
                                                format!("Exited (code {code})")
                                            }
                                            _ => "Exited".to_owned(),
                                        }
                                    } else {
                                        match item.command_exit_code {
                                            Some(None) => format!("Running{suffix}"),
                                            Some(Some(0)) => format!("Exit 0{suffix}"),
                                            Some(Some(code)) => format!("Exit {code}{suffix}"),
                                            None => String::new(),
                                        }
                                    }
                                };
                                row = row.child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .rounded(px(RADIUS_SM))
                                        .bg(if is_sel { INSET } else { CLEAR })
                                        .hover(|s| s.bg(INSET))
                                        .tooltip(hint_tooltip(tab_tooltip))
                                        .on_context_menu(move |ev: &nsh_core::ContextMenuEvent| {
                                            let items = build_shell_tab_menu_items(ui, &ctx_item);
                                            let pos = point(ev.position.x, ev.position.y);
                                            ui.spawn(async move {
                                                popup_menu_at(items, pos).await;
                                            });
                                        })
                                        .child(
                                            press_target()
                                                .pl_2()
                                                .pr_1()
                                                .h(px(24.))
                                                .rounded(px(RADIUS_SM))
                                                .focus(|s| s.border_1().border_color(ACCENT))
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .on_press(move |_: &()| {
                                                    let now = ui.now_ms();
                                                    let is_double = last_tab_click.with(|last| {
                                                        let matched = last.0 == id
                                                            && now.saturating_sub(last.1)
                                                                <= DOUBLE_CLICK_MS;
                                                        if matched {
                                                            *last = (String::new(), 0);
                                                        } else {
                                                            *last = (id.clone(), now);
                                                        }
                                                        matched
                                                    });
                                                    if is_double {
                                                        crate::terminals::open_rename_dialog(
                                                            ui,
                                                            id.clone(),
                                                        );
                                                        return;
                                                    }
                                                    let next_id = id.clone();
                                                    batch(move || {
                                                        ui.files.shell_terminal_id.set(next_id);
                                                        ui.files.sidebar_focused.set(true);
                                                        ui.terminals
                                                            .focus
                                                            .update(|n| *n = n.wrapping_add(1));
                                                    });
                                                })
                                                .children(if is_ended {
                                                    Some(if ended_nonzero {
                                                        icon_tinted(Icon::TriangleAlert, DANGER)
                                                            .w(px(11.5))
                                                            .h(px(11.5))
                                                            .flex_shrink_0()
                                                            .into_element()
                                                    } else {
                                                        icon_tinted(Icon::Check, MUTED)
                                                            .w(px(11.5))
                                                            .h(px(11.5))
                                                            .flex_shrink_0()
                                                            .into_element()
                                                    })
                                                } else {
                                                    item.command_exit_code.map(|exit| match exit {
                                                        None => status_dot(ACCENT).into_element(),
                                                        Some(0) => {
                                                            icon_tinted(Icon::Check, SUCCESS)
                                                                .w(px(11.5))
                                                                .h(px(11.5))
                                                                .flex_shrink_0()
                                                                .into_element()
                                                        }
                                                        Some(_) => {
                                                            icon_tinted(Icon::TriangleAlert, DANGER)
                                                                .w(px(11.5))
                                                                .h(px(11.5))
                                                                .flex_shrink_0()
                                                                .into_element()
                                                        }
                                                    })
                                                })
                                                .child(
                                                    label(item.title)
                                                        .text_size(px(12.))
                                                        .font_weight(if is_sel {
                                                            FontWeight::MEDIUM
                                                        } else {
                                                            FontWeight::NORMAL
                                                        })
                                                        .text_color(if is_sel && !is_ended {
                                                            TEXT
                                                        } else {
                                                            MUTED
                                                        }),
                                                )
                                                .children(if is_ended {
                                                    item.exited_code.filter(|code| *code != 0).map(
                                                        |code| {
                                                            label(format!("{code}"))
                                                                .text_size(px(10.5))
                                                                .text_color(DANGER)
                                                        },
                                                    )
                                                } else {
                                                    item.command_exit_code
                                                        .and_then(|c| c)
                                                        .filter(|code| *code != 0)
                                                        .map(|code| {
                                                            label(format!("{code}"))
                                                                .text_size(px(10.5))
                                                                .text_color(DANGER)
                                                        })
                                                }),
                                        )
                                        .child(
                                            press_target()
                                                .w(px(18.))
                                                .h(px(18.))
                                                .mr_0p5()
                                                .rounded(px(RADIUS_SM))
                                                .items_center()
                                                .justify_center()
                                                .hover(|s| s.bg(BORDER))
                                                .focus(|s| s.border_1().border_color(ACCENT))
                                                .accessibility_label("Close shell tab")
                                                .tooltip(hint_tooltip("Close shell"))
                                                .on_press(move |_: &()| {
                                                    close_shell_tab(ui, &close_id, false);
                                                })
                                                .child(
                                                    icon_tinted(Icon::Close, MUTED)
                                                        .w(px(10.5))
                                                        .h(px(10.5)),
                                                ),
                                        ),
                                );
                            }
                            row.into_element()
                        })),
                )
                // Right controls: [+] New · [■] Interrupt · [⌫] Clear · [⋯] Menu
                .child(
                    view()
                        .flex_shrink_0()
                        .flex_row()
                        .items_center()
                        .gap_0p5()
                        .child(
                            press_target()
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(px(RADIUS_SM))
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(INSET))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .accessibility_label("New shell")
                                .tooltip(hint_tooltip("New shell"))
                                .disabled(move || {
                                    ui.is_method_pending("terminal.create")
                                        || active_checkout
                                            .with(|c| c.as_ref().is_some_and(|t| t.host_offline))
                                })
                                .on_press(move |_: &()| {
                                    create_auxiliary_shell(ui);
                                })
                                .child(icon_tinted(Icon::Plus, MUTED).w(px(13.)).h(px(13.))),
                        )
                        .child(
                            press_target()
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(px(RADIUS_SM))
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(INSET))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .accessibility_label("Interrupt running command")
                                .tooltip(hint_tooltip("Interrupt (Ctrl+C)"))
                                .disabled(move || !active_is_writable.get())
                                .on_press(move |_: &()| {
                                    let id = selected_id.get_untracked();
                                    interrupt_shell(ui, &id);
                                })
                                .child(
                                    icon_tinted(Icon::Stop, move || {
                                        if active_command_running.get() {
                                            DANGER
                                        } else {
                                            MUTED
                                        }
                                    })
                                    .w(px(12.))
                                    .h(px(12.)),
                                ),
                        )
                        .child(
                            press_target()
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(px(RADIUS_SM))
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(INSET))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .accessibility_label("Clear terminal")
                                .tooltip(hint_tooltip(if cfg!(target_os = "macos") {
                                    "Clear (⌘K)"
                                } else {
                                    "Clear (Ctrl+L)"
                                }))
                                .disabled(move || !active_is_writable.get())
                                .on_press(move |_: &()| {
                                    let id = selected_id.get_untracked();
                                    clear_shell(ui, &id);
                                })
                                .child(label("⌫").text_size(px(12.)).text_color(move || {
                                    if active_is_writable.get() {
                                        MUTED
                                    } else {
                                        BORDER
                                    }
                                })),
                        )
                        .child(
                            press_target()
                                .element_ref(&overflow_anchor)
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(px(RADIUS_SM))
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(INSET))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .accessibility_label("Shell menu")
                                .tooltip(hint_tooltip("Shell menu"))
                                .on_press(move |_: &()| {
                                    let entry = active_entry.get_untracked();
                                    let checkout = active_checkout.get_untracked();
                                    let count = shells.with_untracked(Vec::len);
                                    let items = build_shell_overflow_menu_items(
                                        ui,
                                        entry.as_ref(),
                                        checkout.as_ref(),
                                        count,
                                    );
                                    ui.spawn(async move {
                                        if let Some(bounds) = overflow_anchor.measure().await {
                                            popup_menu_at(
                                                items,
                                                point(
                                                    bounds.page.x,
                                                    bounds.page.y + bounds.frame.size.height,
                                                ),
                                            )
                                            .await;
                                        }
                                    });
                                })
                                .child(icon_tinted(Icon::More, MUTED).w(px(13.)).h(px(13.))),
                        ),
                ),
        )
        // Main terminal viewport (measured for accurate launch cols/rows)
        .child(
            view()
                .relative()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .bg(crate::utilities::terminal_bg_color)
                .on_layout(move |bounds: &Bounds<Points>| {
                    let w = bounds.size.width.0;
                    let h = bounds.size.height.0;
                    if w > 60.0 && h > 40.0 {
                        let changed = store.container_size.with_untracked(|cur| match *cur {
                            Some((cw, ch)) => (cw - w).abs() > 1.0 || (ch - h).abs() > 1.0,
                            None => true,
                        });
                        if changed {
                            store.container_size.set(Some((w, h)));
                        }
                    }
                })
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
                            .child(dynamic(move || {
                                let checkout = active_checkout.get();
                                if let Some(ref target) = checkout
                                    && target.host_offline
                                {
                                    let host_label = ui.snapshot.with_untracked(|s| {
                                        s.host_display_name(&target.host_id).to_owned()
                                    });
                                    return muted(format!("{host_label} offline")).into_element();
                                }
                                let checkout_key = checkout
                                    .as_ref()
                                    .map(WorkbenchCheckoutTarget::checkout_key)
                                    .unwrap_or_default();
                                let pending = ui.is_method_pending("terminal.create");
                                let has_err = store
                                    .last_spawn_error
                                    .with(|e| e.as_ref().is_some_and(|(k, _)| k == &checkout_key));
                                let btn_label = if pending {
                                    "Starting…"
                                } else if has_err {
                                    "Retry"
                                } else {
                                    "New Shell"
                                };
                                compact_action(btn_label, Variant::Secondary, move |_| {
                                    create_auxiliary_shell(ui);
                                })
                                .disabled(move || ui.is_method_pending("terminal.create"))
                                .into_element()
                            }))
                    },
                )),
        )
        // 24px bottom CWD drift strip (only when live & writable and drifted from checkout root)
        .child(when(
            move || drift_info.with(Option::is_some),
            move || {
                dynamic(move || {
                    let Some((term_id, live_cwd, checkout_root)) = drift_info.get() else {
                        return view().h(px(0.)).into_element();
                    };
                    let compact = compact_drift_cwd(&live_cwd, &checkout_root);
                    let cd_id = term_id.clone();
                    let cd_root = checkout_root.clone();
                    view()
                        .h(px(24.))
                        .px_2p5()
                        .flex_shrink_0()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .border_t_1()
                        .border_color(BORDER)
                        .bg(BACKGROUND)
                        .child(
                            label(format!("↗ {compact}"))
                                .text_size(px(11.))
                                .text_color(MUTED)
                                .truncate()
                                .min_w(px(0.))
                                .flex_1()
                                .tooltip(hint_tooltip(live_cwd)),
                        )
                        .child(
                            press_target()
                                .h(px(18.))
                                .px_1p5()
                                .rounded(px(RADIUS_SM))
                                .flex_shrink_0()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(INSET))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .tooltip(hint_tooltip(format!("cd {}", checkout_root)))
                                .on_press(move |_: &()| {
                                    send_cd_back(ui, &cd_id, &cd_root);
                                })
                                .child(
                                    label("cd back ↵")
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(ACCENT),
                                ),
                        )
                        .into_element()
                })
            },
        ))
        // 32px bottom Exited strip (2px left DANGER or MUTED rail)
        .child(when(
            move || exited_info.with(Option::is_some),
            move || {
                dynamic(move || {
                    let Some((term_id, code)) = exited_info.get() else {
                        return view().h(px(0.)).into_element();
                    };
                    let nonzero = code.is_some_and(|c| c != 0);
                    let rail_color = if nonzero { DANGER } else { MUTED };
                    let text = match code {
                        Some(c) if c != 0 => format!("Shell exited (code {c})"),
                        _ => "Shell exited".to_owned(),
                    };
                    let restart_id = term_id.clone();
                    let close_id = term_id.clone();
                    view()
                        .h(px(32.))
                        .flex_shrink_0()
                        .flex_row()
                        .items_center()
                        .border_t_1()
                        .border_color(BORDER)
                        .bg(BACKGROUND)
                        .child(view().w(px(2.)).self_stretch().bg(rail_color))
                        .child(
                            view()
                                .flex_1()
                                .min_w(px(0.))
                                .px_2p5()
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
                                        .child(
                                            icon_tinted(
                                                if nonzero {
                                                    Icon::TriangleAlert
                                                } else {
                                                    Icon::Check
                                                },
                                                rail_color,
                                            )
                                            .w(px(12.))
                                            .h(px(12.))
                                            .flex_shrink_0(),
                                        )
                                        .child(
                                            label(text)
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if nonzero { DANGER } else { MUTED })
                                                .truncate()
                                                .min_w(px(0.)),
                                        ),
                                )
                                .child(
                                    view()
                                        .flex_shrink_0()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            press_target()
                                                .h(px(22.))
                                                .px_2()
                                                .rounded(px(RADIUS_SM))
                                                .flex_row()
                                                .items_center()
                                                .gap_1()
                                                .bg(INSET)
                                                .hover(|s| s.bg(BORDER))
                                                .focus(|s| s.border_1().border_color(ACCENT))
                                                .disabled(move || {
                                                    ui.is_method_pending("terminal.create")
                                                })
                                                .on_press(move |_: &()| {
                                                    restart_shell(ui, &restart_id);
                                                })
                                                .child(
                                                    icon_tinted(Icon::Refresh, TEXT)
                                                        .w(px(11.))
                                                        .h(px(11.)),
                                                )
                                                .child(
                                                    label("Restart")
                                                        .text_size(px(11.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(TEXT),
                                                ),
                                        )
                                        .child(
                                            press_target()
                                                .h(px(22.))
                                                .px_2()
                                                .rounded(px(RADIUS_SM))
                                                .flex_row()
                                                .items_center()
                                                .gap_1()
                                                .hover(|s| s.bg(INSET))
                                                .focus(|s| s.border_1().border_color(ACCENT))
                                                .on_press(move |_: &()| {
                                                    close_shell_tab(ui, &close_id, true);
                                                })
                                                .child(
                                                    icon_tinted(Icon::Close, MUTED)
                                                        .w(px(11.))
                                                        .h(px(11.)),
                                                )
                                                .child(
                                                    label("Close")
                                                        .text_size(px(11.5))
                                                        .text_color(MUTED),
                                                ),
                                        ),
                                ),
                        )
                        .into_element()
                })
            },
        ))
}
