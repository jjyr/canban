//! Built-in collapsible Workspace File Tree with lazy directory listing and Git status overlay.
use super::*;
use canban_types::{WorkspaceDirEntry, WorkspaceDirList};
use nsh_core::element::desktop::{MenuItem, popup_menu_at};

const MAX_CACHED_DIRS: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GitMarker {
    Modified,
    Added,
    Deleted,
    Untracked,
    Conflicted,
}

impl GitMarker {
    pub(super) const fn code(self) -> &'static str {
        match self {
            Self::Modified => "M",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Untracked => "?",
            Self::Conflicted => "!",
        }
    }

    pub(super) const fn color(self) -> ThemeColor {
        match self {
            Self::Modified => ATTENTION,
            Self::Added | Self::Untracked => SUCCESS,
            Self::Deleted | Self::Conflicted => DANGER,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CachedDir {
    pub(super) entries: Vec<WorkspaceDirEntry>,
    pub(super) truncated: bool,
    pub(super) loading: bool,
    pub(super) error: Option<String>,
}

#[derive(Clone, Copy)]
pub(crate) struct TreeState {
    pub(super) checkout_key: Signal<String>,
    pub(super) expanded: Signal<BTreeSet<String>>,
    pub(super) dir_cache: Signal<BTreeMap<String, CachedDir>>,
    pub(super) cache_order: Signal<Vec<String>>,
    pub(super) filter: Signal<String>,
    pub(super) changed_only: Signal<bool>,
    pub(super) git_status: Signal<BTreeMap<String, GitMarker>>,
    pub(super) git_loaded: Signal<Option<(String, u64)>>,
    pub(super) git_ticket: Signal<u64>,
    pub(super) list_epoch: Signal<u64>,
    pub(super) search_results: Signal<Vec<WorkspaceFileMatch>>,
    pub(super) search_pending: Signal<bool>,
    pub(super) search_epoch: Signal<u64>,
}

impl TreeState {
    pub(crate) fn new() -> Self {
        Self {
            checkout_key: signal(String::new()),
            expanded: signal(BTreeSet::new()),
            dir_cache: signal(BTreeMap::new()),
            cache_order: signal(Vec::new()),
            filter: signal(String::new()),
            changed_only: signal(false),
            git_status: signal(BTreeMap::new()),
            git_loaded: signal(None),
            git_ticket: signal(0),
            list_epoch: signal(0),
            search_results: signal(Vec::new()),
            search_pending: signal(false),
            search_epoch: signal(0),
        }
    }
}

pub(super) fn normalize_rel_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    normalized
        .trim()
        .trim_start_matches("./")
        .trim_start_matches('/')
        .trim_end_matches('/')
        .to_owned()
}

pub(super) fn relative_to_dir(abs_path: &str, scope_dir: &str) -> String {
    let dir = scope_dir.trim().trim_end_matches(['/', '\\']);
    if !dir.is_empty()
        && let Some(rest) = abs_path.strip_prefix(dir)
        && let Some(trimmed) = rest.strip_prefix(['/', '\\'])
    {
        return normalize_rel_path(trimmed);
    }
    abs_path.to_owned()
}

pub(super) fn git_marker_for_abs_path(
    ui: Ui,
    scope_dir: &str,
    abs_path: &str,
) -> Option<GitMarker> {
    let rel = relative_to_dir(abs_path, scope_dir);
    ui.files.tree.git_status.with(|map| map.get(&rel).copied())
}

fn parse_status_files(val: &serde_json::Value) -> BTreeMap<String, GitMarker> {
    let mut map = BTreeMap::new();
    let Some(arr) = val["status_files"].as_array() else {
        return map;
    };
    for item in arr {
        let Some(raw_path) = item["path"].as_str() else {
            continue;
        };
        let path = normalize_rel_path(raw_path);
        if path.is_empty() {
            continue;
        }
        let conflicted = item["conflicted"].as_bool().unwrap_or(false);
        let untracked = item["untracked"].as_bool().unwrap_or(false);
        let index_code = item["index_code"].as_str().unwrap_or(" ");
        let worktree_code = item["worktree_code"].as_str().unwrap_or(" ");
        let marker = if conflicted {
            GitMarker::Conflicted
        } else if untracked {
            GitMarker::Untracked
        } else if worktree_code == "D" || index_code == "D" {
            GitMarker::Deleted
        } else if index_code == "A" {
            GitMarker::Added
        } else {
            GitMarker::Modified
        };
        map.insert(path, marker);
    }
    map
}

fn dirty_ancestor_dirs(git_status: &BTreeMap<String, GitMarker>) -> BTreeSet<String> {
    let mut dirs = BTreeSet::new();
    for path in git_status.keys() {
        let mut cursor = path.as_str();
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            if parent.is_empty() || !dirs.insert(parent.to_owned()) {
                break;
            }
            cursor = parent;
        }
    }
    dirs
}

fn checkout_key_for(host: &str, directory: &str) -> String {
    format!("{}:{}", host.trim(), directory.trim().trim_end_matches('/'))
}

fn insert_cached_dir(tree: TreeState, rel_dir: String, entry: CachedDir) {
    tree.dir_cache.update(|cache| {
        cache.insert(rel_dir.clone(), entry);
    });
    if !rel_dir.is_empty() {
        tree.cache_order.update(|order| {
            order.retain(|k| k != &rel_dir);
            order.push(rel_dir);
            while order.len() > MAX_CACHED_DIRS {
                let evicted = order.remove(0);
                tree.dir_cache.update(|cache| {
                    cache.remove(&evicted);
                });
            }
        });
    }
}

pub(super) fn fetch_dir(ui: Ui, host: String, directory: String, rel_dir: String, force: bool) {
    if directory.trim().is_empty() || !ui.has_rpc_dispatcher() {
        return;
    }
    let tree = ui.files.tree;
    let rel_key = normalize_rel_path(&rel_dir);
    if !force
        && tree.dir_cache.with_untracked(|cache| {
            cache
                .get(&rel_key)
                .is_some_and(|c| c.loading || c.error.is_none())
        })
    {
        return;
    }
    if ui.snapshot.with_untracked(|s| s.is_host_offline(&host)) {
        return;
    }

    let epoch = tree.list_epoch.get_untracked();
    let existing_entries = tree.dir_cache.with_untracked(|cache| {
        cache
            .get(&rel_key)
            .map(|c| c.entries.clone())
            .unwrap_or_default()
    });
    insert_cached_dir(
        tree,
        rel_key.clone(),
        CachedDir {
            entries: existing_entries,
            truncated: false,
            loading: true,
            error: None,
        },
    );

    let req_rel = rel_key.clone();
    ui.spawn(async move {
        let result = ui
            .call_pane_rpc(
                "workspace.file.list",
                json!({
                    "host_id": host,
                    "directory": directory,
                    "path": req_rel,
                    "include_hidden": false,
                }),
            )
            .await
            .and_then(|value| Ok(serde_json::from_value::<WorkspaceDirList>(value)?));

        if tree.list_epoch.try_get() != Some(epoch) {
            return;
        }
        match result {
            Ok(listed) => {
                insert_cached_dir(
                    tree,
                    rel_key,
                    CachedDir {
                        entries: listed.entries,
                        truncated: listed.truncated,
                        loading: false,
                        error: None,
                    },
                );
            }
            Err(error) => {
                insert_cached_dir(
                    tree,
                    rel_key,
                    CachedDir {
                        entries: Vec::new(),
                        truncated: false,
                        loading: false,
                        error: Some(error.to_string()),
                    },
                );
            }
        }
    });
}

pub(super) fn fetch_git_status(ui: Ui, scope: &ProjectFileScope, force: bool) {
    if scope.directory.trim().is_empty() || !ui.has_rpc_dispatcher() {
        return;
    }
    if ui
        .snapshot
        .with_untracked(|s| s.is_host_offline(&scope.host))
    {
        return;
    }
    let tree = ui.files.tree;
    let ckey = checkout_key_for(&scope.host, &scope.directory);
    let git_rev = ui.files.workbench_git_revision.get_untracked();
    if !force && tree.git_loaded.get_untracked().as_ref() == Some(&(ckey.clone(), git_rev)) {
        return;
    }
    let ticket = tree.git_ticket.get_untracked().wrapping_add(1);
    tree.git_ticket.set(ticket);
    tree.git_loaded.set(Some((ckey, git_rev)));

    let host = scope.host.clone();
    let project_id = scope.project_id.clone();
    let cwd = scope.directory.clone();
    let params = json!({
        "host_id": host,
        "project_id": project_id,
        "cwd": cwd,
    });
    ui.spawn(async move {
        let res = ui.call_in_window("git.refs", params, project_id).await;
        if tree.git_ticket.try_get() != Some(ticket) {
            return;
        }
        match res {
            Ok(val) => {
                let parsed = parse_status_files(&val);
                let _ = tree.git_status.try_set(parsed);
            }
            Err(_) => {
                // Non-git directories or minimal test mocks simply have no git overlay.
                let _ = tree.git_status.try_set(BTreeMap::new());
            }
        }
    });
}

pub(super) fn refresh_tree(ui: Ui, scope: &ProjectFileScope) {
    let tree = ui.files.tree;
    let next_epoch = tree.list_epoch.get_untracked().wrapping_add(1);
    let expanded_dirs = tree.expanded.get_untracked();
    batch(|| {
        tree.list_epoch.set(next_epoch);
        tree.dir_cache.set(BTreeMap::new());
        tree.cache_order.set(Vec::new());
        tree.git_loaded.set(None);
    });
    fetch_dir(
        ui,
        scope.host.clone(),
        scope.directory.clone(),
        String::new(),
        true,
    );
    for rel in expanded_dirs {
        fetch_dir(ui, scope.host.clone(), scope.directory.clone(), rel, true);
    }
    fetch_git_status(ui, scope, true);
}

pub(super) fn reveal_dir_in_tree(ui: Ui, host: String, directory: String, rel_dir: &str) {
    let tree = ui.files.tree;
    let norm = normalize_rel_path(rel_dir);
    let mut to_expand = Vec::new();
    let mut acc = String::new();
    for seg in norm.split('/').filter(|s| !s.is_empty()) {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(seg);
        to_expand.push(acc.clone());
    }
    tree.expanded.update(|set| {
        for dir in &to_expand {
            set.insert(dir.clone());
        }
    });
    tree.changed_only.set(false);
    tree.filter.set(String::new());
    ui.files.tree_open.set(true);
    fetch_dir(ui, host.clone(), directory.clone(), String::new(), false);
    for dir in to_expand {
        fetch_dir(ui, host.clone(), directory.clone(), dir, false);
    }
}

fn ensure_checkout_synced(ui: Ui, scope: &ProjectFileScope) {
    let tree = ui.files.tree;
    let ckey = checkout_key_for(&scope.host, &scope.directory);
    let changed_checkout = tree.checkout_key.with_untracked(|cur| cur != &ckey);
    if changed_checkout {
        let next_epoch = tree.list_epoch.get_untracked().wrapping_add(1);
        batch(|| {
            tree.checkout_key.set(ckey);
            tree.list_epoch.set(next_epoch);
            tree.expanded.set(BTreeSet::new());
            tree.dir_cache.set(BTreeMap::new());
            tree.cache_order.set(Vec::new());
            tree.git_status.set(BTreeMap::new());
            tree.git_loaded.set(None);
            tree.search_results.set(Vec::new());
            tree.search_pending.set(false);
        });
    }
    fetch_dir(
        ui,
        scope.host.clone(),
        scope.directory.clone(),
        String::new(),
        false,
    );
    fetch_git_status(ui, scope, false);
}

fn open_tree_file_menu(
    ui: Ui,
    scope: ProjectFileScope,
    abs_path: String,
    rel_path: String,
    has_git_change: bool,
    position: Point<Points>,
) {
    let is_local = scope.host == "local";
    let open_scope = make_scope(
        scope.host.clone(),
        scope.directory.clone(),
        filename(&scope.directory).to_owned(),
    );
    let open_path = abs_path.clone();
    let dl_host = scope.host.clone();
    let dl_dir = scope.directory.clone();
    let dl_abs = abs_path.clone();
    let diff_rel = rel_path.clone();
    let copy_rel = rel_path;
    let copy_abs = abs_path.clone();

    let mut items = vec![MenuItem::new("Open").on_select(move || {
        open(ui, open_scope.clone(), open_path.clone(), None);
    })];
    if has_git_change {
        items.push(MenuItem::new("Open in Diff").on_select(move || {
            sidebar::open_diff_file(ui, diff_rel.clone());
        }));
    }
    items.push(MenuItem::new("Download…").on_select(move || {
        download::download_path(ui, dl_host.clone(), dl_dir.clone(), dl_abs.clone());
    }));
    items.push(MenuItem::separator());
    items.push(MenuItem::new("Copy Relative Path").on_select(move || {
        drop(set_clipboard_text(&copy_rel));
        ui.notify("Copied relative path");
    }));
    items.push(MenuItem::new("Copy Path").on_select(move || {
        drop(set_clipboard_text(&copy_abs));
        ui.notify("Copied path");
    }));
    if is_local {
        let reveal_target = abs_path.clone();
        let default_target = abs_path;
        items.push(MenuItem::separator());
        items.push(MenuItem::new(menu::reveal_label()).on_select(move || {
            menu::reveal_in_file_manager(ui, reveal_target.clone());
        }));
        items.push(MenuItem::new("Open in Default App").on_select(move || {
            menu::open_in_default_app(ui, default_target.clone());
        }));
    }
    ui.spawn(async move {
        popup_menu_at(items, position).await;
    });
}

#[derive(Clone)]
struct FlatTreeRow {
    entry: WorkspaceDirEntry,
    depth: usize,
    expanded: bool,
}

fn collect_tree_rows(
    dir_cache: &BTreeMap<String, CachedDir>,
    expanded: &BTreeSet<String>,
    parent_rel: &str,
    depth: usize,
    out: &mut Vec<FlatTreeRow>,
) {
    let Some(cached) = dir_cache.get(parent_rel) else {
        return;
    };
    for entry in &cached.entries {
        let rel = normalize_rel_path(&entry.rel_path);
        let is_exp = entry.is_dir && expanded.contains(&rel);
        out.push(FlatTreeRow {
            entry: entry.clone(),
            depth,
            expanded: is_exp,
        });
        if is_exp {
            collect_tree_rows(dir_cache, expanded, &rel, depth + 1, out);
        }
    }
}

/// Interactive collapsible workspace file tree (full-width primary view, narrow drawer, or 200px split).
pub(super) fn file_tree_view(
    ui: Ui,
    scope: Option<ProjectFileScope>,
    compact_width: bool,
    auto_collapse_on_open: bool,
) -> impl IntoElement {
    let tree = ui.files.tree;
    let scope_sync = scope.clone();

    // Sync root listing + Git status when checkout changes or workbench_git_revision bumps.
    effect(move || {
        let _rev = ui.files.workbench_git_revision.get();
        let Some(ref sc) = scope_sync else {
            return;
        };
        if sc.directory.trim().is_empty() {
            return;
        }
        ensure_checkout_synced(ui, sc);
    });

    // Debounced workspace.file.search when filter query is non-empty and changed_only is off.
    let scope_search = scope.clone();
    effect(move || {
        let query = tree.filter.get();
        let changed_only = tree.changed_only.get();
        let trimmed = query.trim().to_owned();
        let next_epoch = tree.search_epoch.get_untracked().wrapping_add(1);
        tree.search_epoch.set(next_epoch);

        if trimmed.is_empty() || changed_only {
            tree.search_pending.set(false);
            tree.search_results.set(Vec::new());
            return;
        }
        let Some(ref sc) = scope_search else {
            return;
        };
        if sc.directory.trim().is_empty() || !ui.has_rpc_dispatcher() {
            return;
        }
        let host = sc.host.clone();
        let directory = sc.directory.clone();
        tree.search_pending.set(true);
        set_timeout(Duration::from_millis(100), move || {
            if tree.search_epoch.try_get() != Some(next_epoch) {
                return;
            }
            ui.spawn(async move {
                let res = ui
                    .call_pane_rpc(
                        "workspace.file.search",
                        json!({
                            "host_id": host,
                            "directory": directory,
                            "query": trimmed,
                        }),
                    )
                    .await
                    .and_then(|v| Ok(serde_json::from_value::<Vec<WorkspaceFileMatch>>(v)?));
                if tree.search_epoch.try_get() != Some(next_epoch) {
                    return;
                }
                let _ = tree.search_pending.try_set(false);
                if let Ok(rows) = res {
                    let _ = tree.search_results.try_set(rows);
                }
            });
        });
    });

    let scope_toolbar_new = scope.clone();
    let scope_toolbar_refresh = scope.clone();
    let scope_submit = scope.clone();

    let filter_placeholder = if compact_width {
        "Filter…".to_owned()
    } else {
        format!(
            "Filter files ({})…",
            crate::commands::shortcuts::OPEN_FILE_DISPLAY
        )
    };
    let toolbar = view()
        .w_full()
        .h(px(32.))
        .min_w(px(0.))
        .flex_shrink_0()
        .px_1p5()
        .gap_1()
        .flex_row()
        .items_center()
        .border_b_1()
        .border_color(BORDER)
        .child(
            bound_field(
                move || tree.filter.get(),
                move |next| tree.filter.set(next.to_owned()),
                &filter_placeholder,
            )
            .label("Filter files")
            .min_w(px(0.))
            .flex_1()
            .h(px(24.))
            .text_size(px(11.5))
            .submit_behavior(SubmitBehavior::Submit)
            .on_submit(move |val: &str| {
                let q = val.trim();
                if q.is_empty() {
                    sidebar::picker(ui);
                    return;
                }
                if let Some(first) = tree.search_results.with_untracked(|r| r.first().cloned())
                    && let Some(ref sc) = scope_submit
                {
                    let open_scope = make_scope(
                        sc.host.clone(),
                        sc.directory.clone(),
                        filename(&sc.directory).to_owned(),
                    );
                    open(ui, open_scope, first.path, None);
                    if auto_collapse_on_open {
                        ui.files.tree_open.set(false);
                    }
                }
            }),
        )
        .child(when(
            move || tree.filter.with(|f| !f.is_empty()),
            move || {
                press_target()
                    .w(px(20.))
                    .h(px(20.))
                    .rounded(px(RADIUS_SM))
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .hover(|s| s.bg(INSET))
                    .accessibility_label("Clear filter")
                    .on_press(move || tree.filter.set(String::new()))
                    .child(icon_tinted(Icon::Close, MUTED).w(px(11.)).h(px(11.)))
            },
        ))
        .child({
            let changed_toggle = press_target()
                .h(px(22.))
                .px_1()
                .rounded(px(RADIUS_SM))
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .gap_0p5()
                .bg(move || {
                    if tree.changed_only.get() {
                        SELECTED
                    } else {
                        CLEAR
                    }
                })
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .accessibility_label("Filter changed files")
                .on_press(move || tree.changed_only.update(|v| *v = !*v))
                .child(
                    text(move || {
                        let count = tree.git_status.with(BTreeMap::len);
                        if compact_width {
                            if count > 0 {
                                format!("Δ{count}")
                            } else {
                                "Δ".to_owned()
                            }
                        } else if count > 0 {
                            format!("Δ Changed ({count})")
                        } else {
                            "Δ Changed".to_owned()
                        }
                    })
                    .font_family(MONO_FONT)
                    .tabular_nums()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(move || {
                        if tree.changed_only.get() {
                            ACCENT
                        } else {
                            MUTED
                        }
                    }),
                );
            view()
                .flex_shrink_0()
                .tooltip(hint_tooltip("Changed files").placement(Placement::Bottom))
                .child(changed_toggle)
        })
        .child(
            view()
                .flex_shrink_0()
                .tooltip(hint_tooltip("New File").placement(Placement::Bottom))
                .child(
                    press_target()
                        .w(px(22.))
                        .h(px(22.))
                        .rounded(px(RADIUS_SM))
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .accessibility_label("New File")
                        .on_press(move || {
                            if let Some(ref sc) = scope_toolbar_new {
                                let lbl = filename(&sc.directory).to_owned();
                                new_file_in_scope(
                                    ui,
                                    make_scope(sc.host.clone(), sc.directory.clone(), lbl),
                                );
                            } else {
                                new_file(ui);
                            }
                            if auto_collapse_on_open {
                                ui.files.tree_open.set(false);
                            }
                        })
                        .child(icon_tinted(Icon::Plus, MUTED).w(px(13.)).h(px(13.))),
                ),
        )
        .child(
            view()
                .flex_shrink_0()
                .tooltip(hint_tooltip("Refresh").placement(Placement::Bottom))
                .child(
                    press_target()
                        .w(px(22.))
                        .h(px(22.))
                        .rounded(px(RADIUS_SM))
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .accessibility_label("Refresh file tree")
                        .on_press(move || {
                            if let Some(ref sc) = scope_toolbar_refresh {
                                refresh_tree(ui, sc);
                            }
                        })
                        .child(icon_tinted(Icon::Refresh, MUTED).w(px(12.)).h(px(12.))),
                ),
        );

    let scope_body = scope;
    let body = scroll()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .child(dynamic(move || {
            let Some(ref sc) = scope_body else {
                return view()
                    .p_3()
                    .items_center()
                    .gap_2()
                    .child(
                        action("Open File…", Variant::Quiet, move |_| sidebar::picker(ui))
                            .accessibility_label("Open File…"),
                    )
                    .into_element();
            };
            if sc.directory.trim().is_empty() {
                return view()
                    .p_3()
                    .items_center()
                    .gap_2()
                    .child(
                        action("Open File…", Variant::Quiet, move |_| sidebar::picker(ui))
                            .accessibility_label("Open File…"),
                    )
                    .into_element();
            }

            let selected_path = ui
                .files
                .selected
                .get()
                .and_then(|k| k.path().map(str::to_owned));
            let query = tree.filter.get();
            let query_lower = query.trim().to_ascii_lowercase();
            let changed_only = tree.changed_only.get();
            let git_map = tree.git_status.get();

            // Mode 1: Changed-only flat list
            if changed_only {
                let items: Vec<(String, GitMarker)> = git_map
                    .iter()
                    .filter(|(rel, _)| {
                        query_lower.is_empty() || rel.to_ascii_lowercase().contains(&query_lower)
                    })
                    .map(|(rel, &m)| (rel.clone(), m))
                    .collect();

                if items.is_empty() {
                    return view()
                        .p_3()
                        .items_center()
                        .child(muted("No changed files").text_size(px(12.)))
                        .into_element();
                }

                let mut col = view().w_full().min_w(px(0.)).py_0p5().flex_col();
                for (rel, marker) in items {
                    let abs_path = format!("{}/{}", sc.directory.trim_end_matches('/'), rel);
                    let is_active = selected_path.as_deref() == Some(abs_path.as_str());
                    let file_name = filename(&rel).to_owned();
                    let parent = rel
                        .rsplit_once('/')
                        .map(|(p, _)| p.to_owned())
                        .unwrap_or_default();
                    let open_sc = sc.clone();
                    let open_abs = abs_path.clone();
                    let menu_sc = sc.clone();
                    let menu_abs = abs_path.clone();
                    let menu_rel = rel.clone();
                    let diff_rel = rel.clone();

                    let mut row = press_target()
                        .w_full()
                        .h(px(26.))
                        .pr_2()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .bg(if is_active { SELECTED } else { CLEAR })
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .on_context_menu(move |event: &nsh_core::ContextMenuEvent| {
                            open_tree_file_menu(
                                ui,
                                menu_sc.clone(),
                                menu_abs.clone(),
                                menu_rel.clone(),
                                true,
                                event.position,
                            );
                        })
                        .on_press(move || {
                            let s = make_scope(
                                open_sc.host.clone(),
                                open_sc.directory.clone(),
                                filename(&open_sc.directory).to_owned(),
                            );
                            open(ui, s, open_abs.clone(), None);
                            if auto_collapse_on_open {
                                ui.files.tree_open.set(false);
                            }
                        })
                        .child(view().w(px(2.)).h_full().flex_shrink_0().bg(if is_active {
                            ACCENT
                        } else {
                            CLEAR
                        }))
                        .child(
                            icon_tinted(Icon::Note, MUTED)
                                .ml_1()
                                .w(px(12.))
                                .h(px(12.))
                                .flex_shrink_0(),
                        )
                        .child(
                            label(file_name)
                                .text_size(px(12.))
                                .truncate()
                                .flex_shrink_0(),
                        );

                    if !parent.is_empty() {
                        row = row.child(
                            muted(parent)
                                .text_size(px(11.))
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        );
                    } else {
                        row = row.child(view().flex_1());
                    }

                    row = row
                        .child(
                            text(marker.code())
                                .font_family(MONO_FONT)
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(marker.color())
                                .flex_shrink_0(),
                        )
                        .child(
                            press_target()
                                .w(px(18.))
                                .h(px(18.))
                                .rounded(px(RADIUS_SM))
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .hover(|s| s.bg(SELECTED))
                                .accessibility_label("Open in Diff")
                                .on_press(move || sidebar::open_diff_file(ui, diff_rel.clone()))
                                .child(icon_tinted(Icon::Compare, MUTED).w(px(11.)).h(px(11.))),
                        );
                    col = col.child(row);
                }
                return col.into_element();
            }

            // Mode 2: Filtered search results
            if !query_lower.is_empty() {
                let remote_matches = tree.search_results.get();
                let pending = tree.search_pending.get();

                // Merge server matches with instant cached matches for zero-flicker typing.
                let mut rows: Vec<(String, String)> = Vec::new();
                let mut seen = BTreeSet::new();
                for m in remote_matches {
                    if seen.insert(m.path.clone()) {
                        rows.push((m.path, normalize_rel_path(&m.label)));
                    }
                }
                if rows.is_empty() {
                    tree.dir_cache.with(|cache| {
                        for dir in cache.values() {
                            for entry in &dir.entries {
                                if !entry.is_dir {
                                    let rel = normalize_rel_path(&entry.rel_path);
                                    if rel.to_ascii_lowercase().contains(&query_lower)
                                        && seen.insert(entry.path.clone())
                                    {
                                        rows.push((entry.path.clone(), rel));
                                    }
                                }
                            }
                        }
                    });
                }

                if rows.is_empty() {
                    let msg = if pending {
                        "Searching…"
                    } else {
                        "No matching files"
                    };
                    return view()
                        .p_3()
                        .items_center()
                        .child(muted(msg).text_size(px(12.)))
                        .into_element();
                }

                let mut col = view().w_full().min_w(px(0.)).py_0p5().flex_col();
                for (abs_path, rel) in rows {
                    let is_active = selected_path.as_deref() == Some(abs_path.as_str());
                    let marker = git_map.get(&rel).copied();
                    let file_name = filename(&rel).to_owned();
                    let parent = rel
                        .rsplit_once('/')
                        .map(|(p, _)| p.to_owned())
                        .unwrap_or_default();
                    let open_sc = sc.clone();
                    let open_abs = abs_path.clone();
                    let menu_sc = sc.clone();
                    let menu_abs = abs_path.clone();
                    let menu_rel = rel.clone();

                    let mut row = press_target()
                        .w_full()
                        .h(px(26.))
                        .pr_2()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .bg(if is_active { SELECTED } else { CLEAR })
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .on_context_menu(move |event: &nsh_core::ContextMenuEvent| {
                            open_tree_file_menu(
                                ui,
                                menu_sc.clone(),
                                menu_abs.clone(),
                                menu_rel.clone(),
                                marker.is_some(),
                                event.position,
                            );
                        })
                        .on_press(move || {
                            let s = make_scope(
                                open_sc.host.clone(),
                                open_sc.directory.clone(),
                                filename(&open_sc.directory).to_owned(),
                            );
                            open(ui, s, open_abs.clone(), None);
                            if auto_collapse_on_open {
                                ui.files.tree_open.set(false);
                            }
                        })
                        .child(view().w(px(2.)).h_full().flex_shrink_0().bg(if is_active {
                            ACCENT
                        } else {
                            CLEAR
                        }))
                        .child(
                            icon_tinted(Icon::Note, MUTED)
                                .ml_1()
                                .w(px(12.))
                                .h(px(12.))
                                .flex_shrink_0(),
                        )
                        .child(
                            label(file_name)
                                .text_size(px(12.))
                                .truncate()
                                .flex_shrink_0(),
                        );

                    if !parent.is_empty() {
                        row = row.child(
                            muted(parent)
                                .text_size(px(11.))
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        );
                    } else {
                        row = row.child(view().flex_1());
                    }

                    if let Some(m) = marker {
                        row = row.child(
                            text(m.code())
                                .font_family(MONO_FONT)
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(m.color())
                                .flex_shrink_0(),
                        );
                    }
                    col = col.child(row);
                }
                return col.into_element();
            }

            // Mode 3: Lazy collapsible hierarchical file tree
            let dir_cache = tree.dir_cache.get();
            let expanded = tree.expanded.get();
            let root = dir_cache.get("");

            if let Some(root_entry) = root {
                if root_entry.loading && root_entry.entries.is_empty() {
                    return view()
                        .p_3()
                        .items_center()
                        .child(muted("Loading…").text_size(px(12.)))
                        .into_element();
                }
                if let Some(ref err) = root_entry.error
                    && root_entry.entries.is_empty()
                {
                    let retry_sc = sc.clone();
                    return view()
                        .p_3()
                        .items_center()
                        .gap_2()
                        .child(muted(err.clone()).text_size(px(12.)).truncate())
                        .child(
                            compact_action("Retry", Variant::Quiet, move |_| {
                                refresh_tree(ui, &retry_sc);
                            })
                            .accessibility_label("Retry loading files"),
                        )
                        .into_element();
                }
            }

            let mut flat = Vec::new();
            collect_tree_rows(&dir_cache, &expanded, "", 0, &mut flat);

            if flat.is_empty() {
                return view()
                    .p_3()
                    .items_center()
                    .gap_2()
                    .child(muted("Empty directory").text_size(px(12.)))
                    .child(
                        compact_action("Open File…", Variant::Quiet, move |_| {
                            sidebar::picker(ui)
                        })
                        .accessibility_label("Open File…"),
                    )
                    .into_element();
            }

            let dirty_dirs = dirty_ancestor_dirs(&git_map);
            let mut col = view().w_full().min_w(px(0.)).py_0p5().flex_col();

            for item in flat {
                let entry = item.entry;
                let rel = normalize_rel_path(&entry.rel_path);
                let indent = px((item.depth as f32) * 12.0 + 6.0);

                if entry.is_dir {
                    let is_expanded = item.expanded;
                    let has_dirty_child = dirty_dirs.contains(&rel);
                    let toggle_rel = rel.clone();
                    let host_load = sc.host.clone();
                    let dir_load = sc.directory.clone();
                    let loading_child = is_expanded
                        && dir_cache
                            .get(&rel)
                            .is_some_and(|c| c.loading && c.entries.is_empty());

                    let mut row = press_target()
                        .w_full()
                        .h(px(24.))
                        .pl(indent)
                        .pr_2()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .on_press(move || {
                            let mut now_expanded = false;
                            tree.expanded.update(|set| {
                                if set.contains(&toggle_rel) {
                                    set.remove(&toggle_rel);
                                } else {
                                    set.insert(toggle_rel.clone());
                                    now_expanded = true;
                                }
                            });
                            if now_expanded {
                                fetch_dir(
                                    ui,
                                    host_load.clone(),
                                    dir_load.clone(),
                                    toggle_rel.clone(),
                                    false,
                                );
                            }
                        })
                        .child(
                            icon_tinted(
                                if is_expanded {
                                    Icon::ChevronDown
                                } else {
                                    Icon::Forward
                                },
                                MUTED,
                            )
                            .w(px(11.))
                            .h(px(11.))
                            .flex_shrink_0(),
                        )
                        .child(
                            icon_tinted(
                                if is_expanded {
                                    Icon::Projects
                                } else {
                                    Icon::Folder
                                },
                                MUTED,
                            )
                            .w(px(12.5))
                            .h(px(12.5))
                            .flex_shrink_0(),
                        )
                        .child(
                            label(entry.name)
                                .text_size(px(12.))
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        );

                    if loading_child {
                        row = row.child(muted("…").text_size(px(11.)).flex_shrink_0());
                    } else if has_dirty_child {
                        row = row.child(status_dot(ATTENTION));
                    }
                    col = col.child(row);
                } else {
                    let is_active = selected_path.as_deref() == Some(entry.path.as_str());
                    let marker = git_map.get(&rel).copied();
                    let open_sc = sc.clone();
                    let open_abs = entry.path.clone();
                    let menu_sc = sc.clone();
                    let menu_abs = entry.path.clone();
                    let menu_rel = rel.clone();

                    let mut row = press_target()
                        .w_full()
                        .h(px(24.))
                        .pr_2()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .bg(if is_active { SELECTED } else { CLEAR })
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .on_context_menu(move |event: &nsh_core::ContextMenuEvent| {
                            open_tree_file_menu(
                                ui,
                                menu_sc.clone(),
                                menu_abs.clone(),
                                menu_rel.clone(),
                                marker.is_some(),
                                event.position,
                            );
                        })
                        .on_press(move || {
                            let s = make_scope(
                                open_sc.host.clone(),
                                open_sc.directory.clone(),
                                filename(&open_sc.directory).to_owned(),
                            );
                            open(ui, s, open_abs.clone(), None);
                            if auto_collapse_on_open {
                                ui.files.tree_open.set(false);
                            }
                        })
                        .child(view().w(px(2.)).h_full().flex_shrink_0().bg(if is_active {
                            ACCENT
                        } else {
                            CLEAR
                        }))
                        .child(
                            icon_tinted(Icon::Note, MUTED)
                                .ml(indent + px(11.))
                                .w(px(12.))
                                .h(px(12.))
                                .flex_shrink_0(),
                        )
                        .child(
                            text(entry.name)
                                .text_size(px(12.))
                                .text_color(if is_active {
                                    TEXT
                                } else if let Some(m) = marker {
                                    m.color()
                                } else {
                                    TEXT
                                })
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        );

                    if let Some(m) = marker {
                        row = row.child(
                            text(m.code())
                                .font_family(MONO_FONT)
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(m.color())
                                .flex_shrink_0(),
                        );
                    }
                    col = col.child(row);
                }
            }

            if root.is_some_and(|r| r.truncated) {
                col = col.child(
                    view()
                        .px_2()
                        .py_1()
                        .child(muted("Truncated (1,000+)").text_size(px(11.))),
                );
            }
            col.into_element()
        }));

    view()
        .flex_1()
        .w_full()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .overflow_hidden()
        .bg(BACKGROUND)
        .child(toolbar)
        .child(body)
}

/// Opens a compact popup menu of sibling files in `rel_dir` (from cache or via `workspace.file.list`)
/// plus a `Reveal in Tree` action, anchored at `position`.
pub(super) fn open_breadcrumb_dir_menu(
    ui: Ui,
    scope: Scope,
    rel_dir: String,
    position: Point<Points>,
) {
    let norm = normalize_rel_path(&rel_dir);
    let cached = ui
        .files
        .tree
        .dir_cache
        .with_untracked(|cache| cache.get(&norm).cloned());

    let menu_scope = scope.clone();
    let menu_norm = norm.clone();
    let build_and_show = move |entries: Vec<WorkspaceDirEntry>| {
        let mut items = Vec::new();
        let reveal_host = menu_scope.host.clone();
        let reveal_dir = menu_scope.directory.clone();
        let reveal_rel = menu_norm.clone();
        items.push(MenuItem::new("Reveal in Tree").on_select(move || {
            reveal_dir_in_tree(ui, reveal_host.clone(), reveal_dir.clone(), &reveal_rel);
        }));
        if !entries.is_empty() {
            items.push(MenuItem::separator());
            for entry in entries.into_iter().take(40) {
                if entry.is_dir {
                    let sub_host = menu_scope.host.clone();
                    let sub_dir = menu_scope.directory.clone();
                    let sub_rel = entry.rel_path.clone();
                    items.push(
                        MenuItem::new(format!("{}/", entry.name)).on_select(move || {
                            reveal_dir_in_tree(ui, sub_host.clone(), sub_dir.clone(), &sub_rel);
                        }),
                    );
                } else {
                    let open_scope = menu_scope.clone();
                    let open_path = entry.path.clone();
                    items.push(MenuItem::new(entry.name).on_select(move || {
                        open(ui, open_scope.clone(), open_path.clone(), None);
                    }));
                }
            }
        }
        ui.spawn(async move {
            popup_menu_at(items, position).await;
        });
    };

    if let Some(dir) = cached
        && !dir.loading
        && dir.error.is_none()
    {
        build_and_show(dir.entries);
        return;
    }

    if scope.directory.trim().is_empty() || !ui.has_rpc_dispatcher() {
        build_and_show(Vec::new());
        return;
    }

    let host = scope.host.clone();
    let directory = scope.directory.clone();
    let req_rel = norm.clone();
    let epoch = ui.files.tree.list_epoch.get_untracked();
    ui.spawn(async move {
        let res = ui
            .call_pane_rpc(
                "workspace.file.list",
                json!({
                    "host_id": host,
                    "directory": directory,
                    "path": req_rel,
                    "include_hidden": false,
                }),
            )
            .await
            .and_then(|value| Ok(serde_json::from_value::<WorkspaceDirList>(value)?));
        let entries = match res {
            Ok(listed) => {
                if ui.files.tree.list_epoch.try_get() == Some(epoch) {
                    insert_cached_dir(
                        ui.files.tree,
                        req_rel,
                        CachedDir {
                            entries: listed.entries.clone(),
                            truncated: listed.truncated,
                            loading: false,
                            error: None,
                        },
                    );
                }
                listed.entries
            }
            Err(_) => Vec::new(),
        };
        build_and_show(entries);
    });
}
