//! Host-scoped file picker and source documents shared by both panes.
mod dialogs;
mod download;
mod find;
mod menu;
pub mod sidebar;
mod tree;
pub mod workbench_annotations;
mod workbench_shell;
mod workbench_swarm;
mod workbench_tasks;
use crate::presenter::Ui;
use canban_types::{WorkspaceFile, WorkspaceFileMatch, WorkspaceFileSave, WorkspaceFileSaveAs};
use canban_ui_kit::{tokens::*, *};
pub use download::{
    DownloadFuture, LocalDownloadFs, LocalDownloadWriter, OsLocalDownloadFs, StagedLocalFile,
    copy_local_atomic,
};
use nsh_base::editor::{
    Editor, EditorApi, EditorBlock, EditorCommand, EditorPosition, EditorRange, EditorSearch,
    EditorSearchResult, EditorSelection,
};
use nsh_core::{MouseButton, MouseEvent, PressEvent, keymap::When, prelude::*};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Target {
    File(String),
    Untitled(u64),
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Key {
    pub(crate) host: String,
    pub(crate) target: Target,
}

impl Key {
    pub(crate) fn file(host: String, path: String) -> Self {
        Self {
            host,
            target: Target::File(path),
        }
    }

    pub(crate) fn untitled(host: String, seq: u64) -> Self {
        Self {
            host,
            target: Target::Untitled(seq),
        }
    }

    pub(crate) fn path(&self) -> Option<&str> {
        match &self.target {
            Target::File(path) => Some(path.as_str()),
            Target::Untitled(_) => None,
        }
    }

    pub(crate) fn is_untitled(&self) -> bool {
        matches!(self.target, Target::Untitled(_))
    }

    pub(crate) fn display_name(&self) -> String {
        match &self.target {
            Target::File(path) => filename(path).to_owned(),
            Target::Untitled(1) => "Untitled".to_owned(),
            Target::Untitled(seq) => format!("Untitled-{seq}"),
        }
    }

    pub(crate) fn default_save_filename(&self) -> String {
        match &self.target {
            Target::File(path) => filename(path).to_owned(),
            Target::Untitled(1) => "untitled.txt".to_owned(),
            Target::Untitled(seq) => format!("untitled-{seq}.txt"),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Scope {
    pub host: String,
    pub directory: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UneditableFile {
    pub(crate) reason: String,
    pub(crate) path: String,
    pub(crate) image: Option<crate::image_preview::ImagePreview>,
}

#[derive(Clone, PartialEq)]
struct Document {
    editor: ComponentRef<Editor>,
    scope: Scope,
    baseline: Signal<WorkspaceFile>,
    text: Signal<String>,
    read_only: Signal<bool>,
    focused: Signal<bool>,
    saving: Signal<bool>,
    changed: Signal<Option<WorkspaceFile>>,
    disk_view: Signal<bool>,
    selection: Signal<Vec<EditorSelection>>,
    jump: Signal<Option<(u32, u32)>>,
    reload_epoch: Signal<u64>,
    find: find::FindState,
    preview: Signal<bool>,
    uneditable: Signal<Option<UneditableFile>>,
    disk_status: Signal<Option<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClosePrompt {
    pub(crate) key: Key,
    pub(crate) remaining: Vec<Key>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SaveAsDialogState {
    pub(crate) key: Key,
    pub(crate) path: String,
    pub(crate) error: String,
    pub(crate) overwrite_confirm_path: Option<String>,
    pub(crate) close_after: Option<Vec<Key>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkbenchWorktreeTarget {
    pub project_id: String,
    pub worktree_path: String,
    pub branch: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkbenchWorkerWorktree {
    pub worker_name: String,
    pub mode: String,
    pub project_id: String,
    pub host_id: String,
    pub worktree_path: String,
    pub branch: String,
}

#[derive(Clone, Copy)]
struct FilesOverlayState {
    untitled_seq: Signal<u64>,
    close_prompt: Signal<Option<ClosePrompt>>,
    save_as_dialog: Signal<Option<SaveAsDialogState>>,
    download_fs: Stored<Option<std::rc::Rc<dyn LocalDownloadFs>>>,
    download_status: Signal<Option<String>>,
    download_seq: Signal<u64>,
}

/// Per-project Git checkouts and branch discovery cached from `git.refs` responses.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectGitDiscovery {
    pub checkouts: Vec<canban_types::ProjectCheckout>,
    pub default_branch: Option<String>,
    pub default_base_ref: Option<String>,
    pub local_branches: Vec<String>,
    pub remote_branches: Vec<String>,
}

#[derive(Clone, Copy)]
pub(crate) struct State {
    pub sidebar_open: Signal<bool>,
    pub sidebar_focused: Signal<bool>,
    pub workbench_tab: Signal<sidebar::WorkbenchTab>,
    pub workbench_project: Signal<Option<String>>,
    pub workbench_worktree: Signal<Option<WorkbenchWorktreeTarget>>,
    pub workbench_worker_worktree: Signal<Option<WorkbenchWorkerWorktree>>,
    pub discovered_checkouts: Signal<BTreeMap<String, ProjectGitDiscovery>>,
    pub workbench_diff_file: Signal<Option<String>>,
    pub workbench_git_revision: Signal<u64>,
    pub drilled_card: Signal<Option<String>>,
    pub workbench_wide: Signal<bool>,
    pub swarm_pinned: Signal<bool>,
    pub workbench_card_preview: Signal<Option<String>>,
    pub shell_terminal_id: Signal<String>,
    pub workbench_review_state: crate::review::State,
    pub workbench_notes_drawer_open: Signal<bool>,
    pub workbench_send_picker_open: Signal<bool>,
    pub workbench_file_composer: Signal<Option<workbench_annotations::FileAnnotationTarget>>,
    pub workbench_file_composer_draft: Signal<String>,
    pub workbench_last_copied: Signal<String>,
    pub(crate) tree_open: Signal<bool>,
    pub(crate) tree: tree::TreeState,
    docs: Signal<BTreeMap<Key, Document>>,
    tabs: Signal<Vec<Key>>,
    pinned_in_project: Signal<BTreeMap<String, BTreeSet<Key>>>,
    pub(crate) selected: Signal<Option<Key>>,
    overlays: Stored<FilesOverlayState>,
    picker: Signal<bool>,
    scope: Signal<Option<Scope>>,
    results: Signal<Vec<WorkspaceFileMatch>>,
    error: Signal<String>,
    pending: Signal<bool>,
    search_epoch: Signal<u64>,
    open_epoch: Signal<u64>,
}

impl State {
    pub(crate) fn new() -> Self {
        let workbench_review_state = crate::review::State::new();
        workbench_review_state.compact.set(true);
        workbench_review_state.sidebar_open.set(false);
        Self {
            sidebar_open: signal(false),
            sidebar_focused: signal(false),
            workbench_tab: signal(sidebar::WorkbenchTab::Files),
            workbench_project: signal(None),
            workbench_worktree: signal(None),
            workbench_worker_worktree: signal(None),
            discovered_checkouts: signal(BTreeMap::new()),
            workbench_diff_file: signal(None),
            workbench_git_revision: signal(0),
            drilled_card: signal(None),
            workbench_wide: signal(false),
            swarm_pinned: signal(false),
            workbench_card_preview: signal(None),
            shell_terminal_id: signal(String::new()),
            workbench_review_state,
            workbench_notes_drawer_open: signal(false),
            workbench_send_picker_open: signal(false),
            workbench_file_composer: signal(None),
            workbench_file_composer_draft: signal(String::new()),
            workbench_last_copied: signal(String::new()),
            tree_open: signal(false),
            tree: tree::TreeState::new(),
            docs: signal(BTreeMap::new()),
            tabs: signal(Vec::new()),
            pinned_in_project: signal(BTreeMap::new()),
            selected: signal(None),
            overlays: stored(FilesOverlayState {
                untitled_seq: signal(0),
                close_prompt: signal(None),
                save_as_dialog: signal(None),
                download_fs: stored(None),
                download_status: signal(None),
                download_seq: signal(0),
            }),
            picker: signal(false),
            scope: signal(None),
            results: signal(Vec::new()),
            error: signal(String::new()),
            pending: signal(false),
            search_epoch: signal(0),
            open_epoch: signal(0),
        }
    }

    pub(crate) fn for_pane(self) -> Self {
        Self {
            picker: signal(false),
            scope: signal(None),
            results: signal(Vec::new()),
            error: signal(String::new()),
            pending: signal(false),
            search_epoch: signal(0),
            ..self
        }
    }

    pub(crate) fn leave_picker(self) {
        self.picker.set(false);
        self.scope.set(None);
        self.search_epoch.update(|epoch| *epoch += 1);
    }

    pub(super) fn untitled_seq(self) -> Signal<u64> {
        self.overlays.with(|o| o.untitled_seq)
    }

    pub(super) fn close_prompt(self) -> Signal<Option<ClosePrompt>> {
        self.overlays.with(|o| o.close_prompt)
    }

    pub(super) fn save_as_dialog(self) -> Signal<Option<SaveAsDialogState>> {
        self.overlays.with(|o| o.save_as_dialog)
    }

    pub(super) fn download_fs(self) -> Stored<Option<std::rc::Rc<dyn LocalDownloadFs>>> {
        self.overlays.with(|o| o.download_fs)
    }

    pub(super) fn download_status(self) -> Signal<Option<String>> {
        self.overlays.with(|o| o.download_status)
    }

    pub(super) fn download_seq(self) -> Signal<u64> {
        self.overlays.with(|o| o.download_seq)
    }

    pub(crate) fn has_modal_open(self) -> bool {
        self.close_prompt().with(Option::is_some) || self.save_as_dialog().with(Option::is_some)
    }

    pub(crate) fn has_modal_open_untracked(self) -> bool {
        self.close_prompt().with_untracked(Option::is_some)
            || self.save_as_dialog().with_untracked(Option::is_some)
    }
}

fn split_number(text: &str) -> Option<(&str, u32)> {
    let (left, last) = text.rsplit_once(':')?;
    let value = last.parse::<u32>().ok()?;
    (value > 0 && !left.is_empty()).then(|| (left, value - 1))
}

fn parse_location(text: &str) -> (&str, Option<(u32, u32)>) {
    let text = text.trim();
    if let Some((prefix, last)) = split_number(text) {
        if let Some((path, line)) = split_number(prefix) {
            return (path, Some((line, last)));
        }
        return (prefix, Some((last, 0)));
    }
    (text, None)
}

pub(crate) fn command_argument(query: &str) -> Option<&str> {
    let query = query.trim_start().strip_prefix('>')?.trim_start();
    let prefix = query.get(..9)?;
    if !prefix.eq_ignore_ascii_case("open file") {
        return None;
    }
    let tail = &query[9..];
    if !tail.starts_with(char::is_whitespace) {
        return None;
    }
    let tail = tail.trim();
    (!tail.is_empty()).then_some(tail)
}

fn make_scope(host: String, directory: String, label: String) -> Scope {
    Scope {
        host,
        directory,
        label,
    }
}

fn scope_label(ui: Ui, scope: &Scope) -> String {
    let host = ui
        .snapshot
        .with(|s| s.host_display_name(&scope.host).to_owned());
    if scope.label.is_empty() {
        host
    } else {
        format!("{host} · {}", scope.label)
    }
}

fn scope_label_untracked(ui: Ui, scope: &Scope) -> String {
    let host = ui
        .snapshot
        .with_untracked(|s| s.host_display_name(&scope.host).to_owned());
    if scope.label.is_empty() {
        host
    } else {
        format!("{host} · {}", scope.label)
    }
}

pub(crate) fn entry_scope(entry: &crate::terminals::Entry, use_cwd: bool) -> Scope {
    let context = entry.location.as_ref();
    let root = (!use_cwd)
        .then(|| context.and_then(|loc| loc.directory_root.clone()))
        .flatten();
    let directory = root
        .or_else(|| entry.cwd())
        .or_else(|| entry.saved.agent.as_ref().map(|agent| agent.cwd.clone()))
        .unwrap_or_default();
    let label = context
        .and_then(|loc| loc.branch.clone())
        .unwrap_or_else(|| directory.clone());
    make_scope(entry.host_id.clone(), directory, label)
}

fn terminal_scope(ui: Ui, id: &str, use_cwd: bool) -> Option<Scope> {
    let entry = ui
        .terminals
        .entries
        .with_untracked(|entries| entries.iter().find(|entry| entry.saved.id == id).cloned())?;
    Some(entry_scope(&entry, use_cwd))
}

fn default_scope(ui: Ui) -> Scope {
    let pane = ui.focused_pane();
    match pane.page.get_untracked().as_str() {
        "terminals" | "terminal" => {
            if let Some(scope) =
                terminal_scope(pane, &pane.terminal_selection.get_untracked(), false)
            {
                return scope;
            }
        }
        "card" => {
            if let Some(scope) = terminal_scope(pane, &pane.card_tab.get_untracked(), false) {
                return scope;
            }
            if let Some(card) = pane.current_card()
                && let Some(workspace) = card.workspace.as_ref()
            {
                let host = pane
                    .snapshot
                    .with_untracked(|s| s.card_host(&card.id).to_owned());
                return make_scope(
                    host,
                    workspace.path.clone(),
                    format!("Card #{}", card.number),
                );
            }
        }
        "review" => {
            let directory = pane.review_state.checkout_cwd.get_untracked();
            if !directory.is_empty() {
                return make_scope(pane.active_project_host(), directory.clone(), directory);
            }
        }
        "chats" => {
            if let Some(pid) = sidebar::resolved_project_id_untracked(ui)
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
                if let Some(wt) = sidebar::active_worktree_for_project_untracked(ui, &pid) {
                    return make_scope(host, wt.worktree_path, format!("{name} · {}", wt.branch));
                }
                return make_scope(host, dir, name);
            }
            let tid = pane.chats.selected_thread.get_untracked();
            return chat_thread_scope(pane, &tid);
        }
        _ => {}
    }
    pane.current_project().map_or_else(
        || {
            let host =
                crate::backend::resolve_target_host("workspace.file.search", &json!({}), None);
            make_scope(host, String::new(), String::new())
        },
        |project| {
            if let Some(wt) = sidebar::active_worktree_for_project_untracked(ui, &project.id) {
                make_scope(
                    pane.active_project_host(),
                    wt.worktree_path,
                    format!("{} · {}", project.name, wt.branch),
                )
            } else {
                make_scope(pane.active_project_host(), project.directory, project.name)
            }
        },
    )
}

fn scopes(ui: Ui) -> Vec<Scope> {
    ui.files.discovered_checkouts.with(|discovered| {
        ui.snapshot.with(|snapshot| {
            let mut by_path = BTreeMap::new();
            let card_numbers: BTreeMap<&str, u64> = snapshot
                .cards
                .iter()
                .filter(|c| c.removed_at.is_none())
                .map(|c| (c.id.as_str(), c.number))
                .collect();
            for project in &snapshot.projects {
                let host = snapshot.project_host(&project.id).to_owned();
                for co in sidebar::collect_project_checkouts(
                    snapshot,
                    &project.id,
                    discovered.get(&project.id),
                ) {
                    let label = match co.kind {
                        canban_types::ProjectCheckoutKind::Project => project.name.clone(),
                        canban_types::ProjectCheckoutKind::Card => co
                            .branch
                            .clone()
                            .filter(|b| !b.trim().is_empty())
                            .or_else(|| {
                                co.card_id
                                    .as_deref()
                                    .and_then(|cid| card_numbers.get(cid).copied())
                                    .map(|num| format!("Card #{num}"))
                            })
                            .unwrap_or_else(|| project.name.clone()),
                        canban_types::ProjectCheckoutKind::ManagedWorktree
                        | canban_types::ProjectCheckoutKind::ExternalWorktree => co
                            .branch
                            .clone()
                            .filter(|b| !b.trim().is_empty())
                            .unwrap_or_else(|| {
                                co.path
                                    .rsplit('/')
                                    .find(|s| !s.is_empty())
                                    .unwrap_or(&co.path)
                                    .to_owned()
                            }),
                    };
                    let path = co.path;
                    by_path.insert(
                        (host.clone(), path.clone()),
                        make_scope(host.clone(), path, label),
                    );
                }
            }
            for host in ui.hosts.get() {
                by_path.insert(
                    (host.id.clone(), String::new()),
                    make_scope(host.id, String::new(), "Home".into()),
                );
            }
            by_path.into_values().collect()
        })
    })
}

pub(crate) fn show_picker(ui: Ui) {
    crate::utilities::close(ui);
    ui.files.scope.set(Some(default_scope(ui)));
    ui.files.picker.set(true);
    ui.overlays.project_picker.set(false);
    ui.search_query.set(String::new());
    ui.overlays.quick_open.set(true);
}

pub(crate) fn in_picker(ui: Ui) -> bool {
    ui.files.picker.get()
        || ui
            .search_query
            .with(|query| command_argument(query).is_some())
}

fn picker_query(ui: Ui) -> String {
    let query = ui.search_query.get();
    command_argument(&query).unwrap_or(&query).to_owned()
}

pub(crate) fn watch_picker(ui: Ui) {
    effect(move || {
        if !ui.overlays.quick_open.get() || !in_picker(ui) {
            ui.files.search_epoch.update(|n| *n += 1);
            return;
        }
        let scope = ui.files.scope.get().unwrap_or_else(|| default_scope(ui));
        let raw = picker_query(ui);
        let query = parse_location(&raw).0.to_owned();
        let epoch = ui.files.search_epoch.get_untracked().wrapping_add(1);
        ui.files.search_epoch.set(epoch);
        ui.files.error.set(String::new());
        ui.files.pending.set(true);
        set_timeout(Duration::from_millis(100), move || {
            if ui.files.search_epoch.try_get() != Some(epoch) {
                return;
            }
            ui.spawn(async move {
                let result = async {
                    let directory =
                        if scope.directory.is_empty() && !Path::new(&query).is_absolute() {
                            let browse = ui
                                .call_pane_rpc("directory.list", json!({"host_id":scope.host}))
                                .await?;
                            browse["path"].as_str().unwrap_or("/").to_owned()
                        } else if scope.directory.is_empty() {
                            "/".to_owned()
                        } else {
                            scope.directory
                        };
                    let value = ui
                        .call_pane_rpc(
                            "workspace.file.search",
                            json!({"host_id":scope.host,"directory":directory,"query":query}),
                        )
                        .await?;
                    Ok::<Vec<WorkspaceFileMatch>, anyhow::Error>(serde_json::from_value(value)?)
                }
                .await;
                if ui.files.search_epoch.try_get() != Some(epoch) {
                    return;
                }
                ui.files.pending.set(false);
                match result {
                    Ok(rows) => ui.files.results.set(rows),
                    Err(error) => {
                        ui.files.results.set(Vec::new());
                        ui.files.error.set(error.to_string());
                    }
                }
            });
        });
    });
}

pub(crate) fn choices(ui: Ui) -> Vec<SearchChoice> {
    ui.files.results.with(|items| {
        items
            .iter()
            .map(|item| SearchChoice {
                id: format!("file:{}", item.path),
                title: item.label.clone(),
                detail: String::new(),
                icon: Icon::Folder,
                selected: false,
                attention: 0,
            })
            .collect()
    })
}

pub(crate) fn picker_footer(ui: Ui) -> impl IntoElement {
    let options = computed(move || scopes(ui));
    view()
        .flex_row()
        .items_center()
        .gap_2()
        .child(
            canban_ui_kit::picker::search_popover(
                canban_ui_kit::press_target()
                    .flex_row()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .items_center()
                    .gap_1()
                    .child(
                        label(move || {
                            let scope = ui.files.scope.get().unwrap_or_else(|| default_scope(ui));
                            scope_label(ui, &scope)
                        })
                        .truncate()
                        .min_w(px(0.)),
                    )
                    .child(
                        icon(Icon::ChevronDown)
                            .w(px(12.))
                            .h(px(12.))
                            .flex_shrink_0(),
                    ),
                move || {
                    options.with(|items| {
                        items
                            .iter()
                            .enumerate()
                            .map(|(i, scope)| {
                                canban_ui_kit::picker::PickerOption::new(
                                    i.to_string(),
                                    scope_label(ui, scope),
                                )
                                .detail(scope.directory.clone())
                            })
                            .collect()
                    })
                },
                move |id| {
                    if let Ok(index) = id.parse::<usize>()
                        && let Some(scope) = options.with(|items| items.get(index).cloned())
                    {
                        ui.files.results.set(Vec::new());
                        ui.files.scope.set(Some(scope));
                    }
                },
            )
            .placeholder("Machine or worktree"),
        )
        .child(
            muted(move || {
                let error = ui.files.error.get();
                if !error.is_empty() {
                    error
                } else if ui.files.pending.get() {
                    "Searching…".into()
                } else if ui.files.results.with(Vec::is_empty) {
                    "No matching files".into()
                } else {
                    String::new()
                }
            })
            .flex_1()
            .min_w(px(0.))
            .truncate(),
        )
}

pub(crate) fn choose(ui: Ui, path: String) {
    let raw = picker_query(ui);
    let jump = parse_location(&raw).1;
    let scope = ui
        .files
        .scope
        .get_untracked()
        .unwrap_or_else(|| default_scope(ui));
    ui.files.leave_picker();
    ui.overlays.quick_open.set(false);
    open(ui, scope, path, jump);
}

fn local_hostname() -> Option<String> {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        unsafe extern "C" {
            fn gethostname(name: *mut std::ffi::c_char, len: usize) -> std::ffi::c_int;
        }
        // SAFETY: `buf` is valid for `buf.len()` bytes.
        if unsafe { gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(name) = std::str::from_utf8(&buf[..end]) {
                let name = name.trim();
                if !name.is_empty() {
                    return Some(name.to_owned());
                }
            }
        }
    }
    std::env::var("HOSTNAME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Resolves the host, working directory, and display label for a Chat thread so file links
/// open on the thread's actual host and workspace/worktree/project directory.
pub(crate) fn chat_thread_scope(ui: Ui, thread_id: &str) -> Scope {
    let hosts = ui.hosts.with_untracked(Clone::clone);
    let selected_wt = ui.files.workbench_worktree.get_untracked();
    let fallback_wb_project = ui.files.workbench_project.get_untracked();

    ui.snapshot.with_untracked(|snap| {
        let host = canban_types::split_qualified_host_id(thread_id)
            .map(|(h, _)| h)
            .filter(|h| !h.is_empty())
            .map(str::to_owned)
            .or_else(|| snap.client.host_for(thread_id).map(str::to_owned))
            .or_else(|| {
                crate::chats::state::card_for_thread(snap, thread_id)
                    .map(|c| snap.card_host(&c.id).to_owned())
            })
            .or_else(|| {
                crate::chats::state::thread_scope_project_id(snap, thread_id)
                    .map(|pid| snap.project_host(&pid).to_owned())
            })
            .or_else(|| {
                snap.acp_sessions
                    .iter()
                    .find(|s| s.thread_id == thread_id)
                    .and_then(|s| {
                        let h = snap.host_of(&s.id);
                        (!h.is_empty()).then(|| h.to_owned())
                    })
            })
            .or_else(|| {
                crate::chats::state::bot_for_thread(snap, thread_id).and_then(|b| {
                    let h = snap.host_of(&b.id);
                    (!h.is_empty()).then(|| h.to_owned())
                })
            })
            .unwrap_or_else(|| crate::chats::state::operating_host_id(&hosts, snap));

        let card = crate::chats::state::card_for_thread(snap, thread_id);
        let project_id = crate::chats::state::thread_scope_project_id(snap, thread_id);
        let project = project_id
            .as_deref()
            .and_then(|pid| snap.projects.iter().find(|p| p.id == pid));

        let acp_cwd = snap
            .acp_sessions
            .iter()
            .filter(|s| s.thread_id == thread_id && !s.cwd.trim().is_empty())
            .max_by_key(|s| (s.state.is_active(), s.updated_at))
            .map(|s| s.cwd.trim().to_owned());

        if let Some(dir) = acp_cwd {
            let label = card
                .map(|c| format!("Card #{}", c.number))
                .or_else(|| project.map(|p| p.name.clone()))
                .unwrap_or_else(|| filename(&dir).to_owned());
            return make_scope(host, dir, label);
        }

        if let Some(card) = card {
            let card_dir = card
                .worktree
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .or_else(|| {
                    card.workspace
                        .as_ref()
                        .map(|w| w.path.trim())
                        .filter(|p| !p.is_empty())
                });
            if let Some(dir) = card_dir {
                let label = card
                    .workspace
                    .as_ref()
                    .and_then(|w| w.branch.as_deref())
                    .filter(|b| !b.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("Card #{}", card.number));
                return make_scope(host, dir.to_owned(), label);
            }
        }

        if let Some(project) = project {
            if let Some(wt) = selected_wt
                .as_ref()
                .filter(|wt| wt.project_id == project.id && !wt.worktree_path.is_empty())
            {
                return make_scope(
                    host,
                    wt.worktree_path.clone(),
                    format!("{} · {}", project.name, wt.branch),
                );
            }
            return make_scope(host, project.directory.clone(), project.name.clone());
        }

        if let Some(pid) = fallback_wb_project.as_deref()
            && let Some(p) = snap.projects.iter().find(|p| p.id == pid)
            && snap.project_host(&p.id) == host
        {
            if let Some(wt) = selected_wt
                .as_ref()
                .filter(|wt| wt.project_id == p.id && !wt.worktree_path.is_empty())
            {
                return make_scope(
                    host,
                    wt.worktree_path.clone(),
                    format!("{} · {}", p.name, wt.branch),
                );
            }
            return make_scope(host, p.directory.clone(), p.name.clone());
        }

        let label = snap
            .chat_threads
            .iter()
            .find(|t| t.id == thread_id)
            .map(|t| t.title.trim().to_owned())
            .filter(|t| !t.is_empty())
            .unwrap_or_default();
        make_scope(host, String::new(), label)
    })
}

fn same_hostname(a: &str, b: &str) -> bool {
    fn normalize(s: &str) -> &str {
        let s = s.trim();
        let s = s
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap_or(s);
        let s = s.trim().trim_end_matches('.');
        s.strip_suffix(".local").unwrap_or(s)
    }
    let a = normalize(a);
    let b = normalize(b);
    !a.is_empty() && !b.is_empty() && a.eq_ignore_ascii_case(b)
}

fn effective_local_hostname(ui: Ui) -> Option<String> {
    match ui.local_hostname_override() {
        Some(overridden) => overridden,
        None => local_hostname(),
    }
}

fn host_from_endpoint(raw: &str) -> Option<&str> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let s = s.split_once("://").map_or(s, |(_, rest)| rest);
    let s = s.split(['/', '?', '#']).next().unwrap_or("");
    let s = s.rsplit('@').next().unwrap_or(s);
    if let Some(bracketed) = s.strip_prefix('[') {
        return bracketed.split(']').next().filter(|h| !h.is_empty());
    }
    let host = s.split(':').next().unwrap_or(s).trim();
    (!host.is_empty()).then_some(host)
}

fn host_summary_matches_hostname(host: &canban_types::HostSummary, hostname: &str) -> bool {
    same_hostname(&host.id, hostname)
        || same_hostname(&host.name, hostname)
        || host_from_endpoint(&host.endpoint_label).is_some_and(|h| same_hostname(h, hostname))
        || host
            .ssh_target
            .as_deref()
            .and_then(host_from_endpoint)
            .is_some_and(|h| same_hostname(h, hostname))
}

fn authority_allowed_for_scope(ui: Ui, scope_host: &str, hostname: &str) -> bool {
    let mut hosts = ui.hosts.with_untracked(Clone::clone);
    ui.snapshot.with_untracked(|snap| {
        for summary in snap.client.host_summaries.values() {
            if !hosts.iter().any(|h| h.id == summary.id) {
                hosts.push(summary.clone());
            }
        }
    });

    // 1. Accept if the hostname explicitly identifies the target session's own host.
    if same_hostname(scope_host, hostname)
        || hosts
            .iter()
            .any(|h| h.id == scope_host && host_summary_matches_hostname(h, hostname))
    {
        return true;
    }

    // 2. Reject if the hostname explicitly identifies a different known host.
    //    Check known hosts before the OS local hostname so a remote host name that
    //    happens to match the local machine's hostname is never misrouted to `local`.
    if hosts
        .iter()
        .any(|h| h.id != scope_host && host_summary_matches_hostname(h, hostname))
    {
        return false;
    }

    // 3. Check against the local machine's hostname (or DST-injected override):
    //    - On `local`: accept only when it matches the local hostname; reject foreign hosts.
    //    - On remote: reject links pointing to the local machine's hostname, while allowing
    //      unrecognized remote OS hostnames that differ from the Canban display name/SSH alias.
    let matches_local_os =
        effective_local_hostname(ui).is_some_and(|local| same_hostname(&local, hostname));
    if scope_host == "local" {
        return matches_local_os;
    }
    !matches_local_os
}

pub(crate) fn open_file_link(
    ui: Ui,
    scope: Scope,
    authority: Option<&str>,
    path: String,
    jump: Option<(u32, u32)>,
) {
    if let Some(hostname) = authority
        && !authority_allowed_for_scope(ui, &scope.host, hostname)
    {
        ui.notify("File link points to another machine");
        return;
    }
    ui.focus_pane();
    open(ui, scope, path, jump);
}

#[cfg(feature = "native-client")]
pub(crate) fn open_terminal_link(ui: Ui, scope: Scope, link: canban_terminal::FileLink) {
    let (path, jump) = parse_location(&link.path);
    open_file_link(ui, scope, link.authority.as_deref(), path.to_owned(), jump);
}

fn classify_uneditable_error(error: &str) -> Option<&'static str> {
    let lower = error.to_ascii_lowercase();
    if lower.contains("exceeds 1 mib") || lower.contains("too large") {
        Some("File exceeds 1 MiB")
    } else if lower.contains("binary") {
        Some("Binary file")
    } else if lower.contains("not utf-8") || lower.contains("invalid utf-8") {
        Some("Non-UTF-8 file")
    } else {
        None
    }
}

fn resolve_display_path(directory: &str, path: &str) -> String {
    if Path::new(path).is_absolute() || directory.trim().is_empty() {
        path.to_owned()
    } else {
        format!("{}/{}", directory.trim_end_matches('/'), path)
    }
}

fn create_document(
    ui: Ui,
    scope: Scope,
    file: WorkspaceFile,
    jump: Option<(u32, u32)>,
) -> Document {
    ui.owner.run(|| Document {
        editor: component_ref(),
        scope,
        text: signal(file.text.clone()),
        baseline: signal(file),
        read_only: signal(false),
        focused: signal(false),
        saving: signal(false),
        changed: signal(None),
        disk_view: signal(false),
        selection: signal(Vec::new()),
        jump: signal(jump),
        reload_epoch: signal(0),
        find: find::FindState::new(),
        preview: signal(false),
        uneditable: signal(None),
        disk_status: signal(None),
    })
}

fn create_uneditable_document(
    ui: Ui,
    scope: Scope,
    path: String,
    reason: &'static str,
    image: Option<crate::image_preview::ImagePreview>,
) -> Document {
    ui.owner.run(|| Document {
        editor: component_ref(),
        scope,
        text: signal(String::new()),
        baseline: signal(WorkspaceFile {
            path: path.clone(),
            text: String::new(),
            revision: String::new(),
        }),
        read_only: signal(true),
        focused: signal(false),
        saving: signal(false),
        changed: signal(None),
        disk_view: signal(false),
        selection: signal(Vec::new()),
        jump: signal(None),
        reload_epoch: signal(0),
        find: find::FindState::new(),
        preview: signal(false),
        uneditable: signal(Some(UneditableFile {
            reason: reason.to_owned(),
            path,
            image,
        })),
        disk_status: signal(None),
    })
}

async fn load_workspace_image_preview(
    ui: Ui,
    scope: &Scope,
    path: &str,
    mime_type: &str,
) -> anyhow::Result<crate::image_preview::ImagePreview> {
    use base64::Engine as _;

    let mut offset = 0u64;
    let mut all_bytes: Vec<u8> = Vec::new();
    let mut single_chunk_b64: Option<String> = None;
    let mut resolved_path = path.to_owned();

    loop {
        let value = ui
            .call_pane_rpc(
                "workspace.file.read_chunk",
                json!({
                    "host_id": scope.host,
                    "directory": scope.directory,
                    "path": path,
                    "offset": offset,
                    "max_bytes": 1024 * 1024,
                }),
            )
            .await?;
        let chunk: canban_types::WorkspaceFileChunk = serde_json::from_value(value)?;
        if chunk.total_size > crate::image_preview::MAX_PREVIEW_IMAGE_BYTES {
            anyhow::bail!("Image exceeds 10 MiB preview limit");
        }
        if !chunk.path.is_empty() {
            resolved_path = chunk.path;
        }
        if offset == 0 && chunk.eof {
            single_chunk_b64 = Some(chunk.data_base64);
            break;
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(chunk.data_base64.as_bytes())
            .map_err(|e| anyhow::anyhow!("Invalid image chunk: {e}"))?;
        all_bytes.extend_from_slice(&decoded);
        if chunk.eof || chunk.next_offset <= offset {
            break;
        }
        offset = chunk.next_offset;
    }

    let (data_base64, dims) = match single_chunk_b64 {
        Some(b64) => {
            let dims = crate::image_preview::infer_dimensions_from_base64(mime_type, &b64);
            (b64, dims)
        }
        None => {
            let dims = crate::image_preview::infer_dimensions_from_bytes(&all_bytes);
            let b64 = base64::engine::general_purpose::STANDARD.encode(&all_bytes);
            (b64, dims)
        }
    };
    let name = filename(&resolved_path).to_owned();
    Ok(crate::image_preview::ImagePreview {
        name,
        mime_type: mime_type.to_owned(),
        data_base64,
        width: dims.map(|(w, _)| w),
        height: dims.map(|(_, h)| h),
    })
}

pub fn open(ui: Ui, scope: Scope, path: String, jump: Option<(u32, u32)>) {
    let epoch = ui.files.open_epoch.get_untracked().wrapping_add(1);
    ui.files.open_epoch.set(epoch);
    let location = ui.location();
    let chat_thread = (location.page == "chats").then(|| {
        (
            ui.chats.selected_thread.get_untracked(),
            ui.focused_pane().chats.selected_thread.get_untracked(),
        )
    });
    ui.spawn(async move {
        let result = ui
            .call_pane_rpc(
                "workspace.file.read",
                json!({"host_id":scope.host,"directory":scope.directory,"path":path}),
            )
            .await
            .and_then(|value| Ok(serde_json::from_value::<WorkspaceFile>(value)?));
        let thread_changed = chat_thread.as_ref().is_some_and(|(own, focused)| {
            ui.chats.selected_thread.try_get().as_ref() != Some(own)
                || ui.focused_pane().chats.selected_thread.try_get().as_ref() != Some(focused)
        });
        if ui.files.open_epoch.try_get() != Some(epoch)
            || ui.location() != location
            || thread_changed
        {
            return;
        }
        let file = match result {
            Ok(file) => file,
            Err(error) => {
                let msg = error.to_string();
                if let Some(reason) = classify_uneditable_error(&msg) {
                    let resolved = resolve_display_path(&scope.directory, &path);
                    let image = if let Some(mime) = crate::image_preview::image_mime_for_path(&path)
                    {
                        load_workspace_image_preview(ui, &scope, &path, mime)
                            .await
                            .ok()
                    } else {
                        None
                    };
                    if ui.files.open_epoch.try_get() != Some(epoch) || ui.location() != location {
                        return;
                    }
                    let key = Key::file(scope.host.clone(), resolved.clone());
                    let existing = ui.files.docs.with_untracked(|docs| docs.get(&key).cloned());
                    if let Some(document) = existing {
                        document.read_only.set(true);
                        document.uneditable.set(Some(UneditableFile {
                            reason: reason.to_owned(),
                            path: resolved,
                            image,
                        }));
                    } else {
                        let document =
                            create_uneditable_document(ui, scope, resolved, reason, image);
                        ui.files.docs.update(|docs| {
                            docs.insert(key.clone(), document);
                        });
                    }
                    select_tab(ui, key);
                } else {
                    ui.operation_error.set(msg);
                }
                return;
            }
        };
        let key = Key::file(scope.host.clone(), file.path.clone());
        let existing = ui.files.docs.with_untracked(|docs| docs.get(&key).cloned());
        if let Some(document) = existing {
            if document.uneditable.with_untracked(Option::is_some) {
                document.uneditable.set(None);
                document.read_only.set(false);
            }
            if !dirty(&document) {
                document.text.set(file.text.clone());
                document.baseline.set(file);
                document.changed.set(None);
                document.disk_view.set(false);
                document.disk_status.set(None);
            } else if document
                .baseline
                .with_untracked(|baseline| baseline.revision != file.revision)
            {
                document.changed.set(Some(file));
            }
            if jump.is_some() {
                document.jump.set(jump);
            }
        } else {
            let document = create_document(ui, scope, file, jump);
            ui.files.docs.update(|docs| {
                docs.insert(key.clone(), document);
            });
        }
        select_tab(ui, key);
    });
}

fn active_scope(ui: Ui) -> Scope {
    ui.files
        .selected
        .with_untracked(|key| {
            ui.files.docs.with_untracked(|docs| {
                key.as_ref()
                    .and_then(|key| docs.get(key))
                    .map(|doc| doc.scope.clone())
            })
        })
        .unwrap_or_else(|| default_scope(ui))
}

pub(crate) fn new_file(ui: Ui) {
    new_file_in_scope(ui, active_scope(ui));
}

pub(crate) fn new_file_in_scope(ui: Ui, scope: Scope) {
    let mut seq = 0;
    ui.files.untitled_seq().update(|next| {
        *next += 1;
        seq = *next;
    });
    let key = Key::untitled(scope.host.clone(), seq);
    let doc = create_document(
        ui,
        scope,
        WorkspaceFile {
            path: String::new(),
            text: String::new(),
            revision: String::new(),
        },
        None,
    );
    let editor = doc.editor;
    batch(|| {
        ui.files.docs.update(|docs| {
            docs.insert(key.clone(), doc);
        });
        select_tab(ui, key);
    });
    ui.spawn(async move {
        next_frame().await;
        if let Some(api) = editor.api::<EditorApi>() {
            api.focus();
        }
    });
}

fn select_tab(ui: Ui, key: Key) {
    let active_scope = sidebar::active_project_file_scope_untracked(ui);
    batch(|| {
        // Mutual exclusion: opening right Workbench closes Bot Drawer.
        ui.chats.drawer_open.set(false);
        ui.focused_pane().chats.drawer_open.set(false);
        ui.files.tabs.update(|tabs| {
            if !tabs.contains(&key) {
                tabs.push(key.clone());
            }
        });
        if let Some(scope) = active_scope {
            let matches = ui.files.docs.with_untracked(|docs| {
                docs.get(&key).is_some_and(|doc| {
                    doc_matches_project(&key, doc, &scope.host, &scope.directory)
                })
            });
            if !matches {
                ui.files.pinned_in_project.update(|pinned| {
                    pinned
                        .entry(scope.project_id)
                        .or_default()
                        .insert(key.clone());
                });
            }
        }
        ui.chats.drawer_open.set(false);
        ui.focused_pane().chats.drawer_open.set(false);
        ui.chats.orchestration.close();
        ui.focused_pane().chats.orchestration.close();
        ui.files.selected.set(Some(key));
        ui.files.workbench_tab.set(sidebar::WorkbenchTab::Files);
        ui.files.sidebar_open.set(true);
        ui.files.sidebar_focused.set(true);
    });
}

fn remove_tab(ui: Ui, key: &Key) {
    batch(|| {
        let mut next_selected = None;
        ui.files.tabs.update(|tabs| {
            if let Some(index) = tabs.iter().position(|id| id == key) {
                tabs.remove(index);
                if ui.files.selected.get_untracked().as_ref() == Some(key) {
                    next_selected = Some(tabs.get(index.saturating_sub(1)).cloned());
                }
            }
        });
        if let Some(next) = next_selected {
            ui.files.selected.set(next);
        }
    });
}

fn force_close_tab(ui: Ui, key: &Key) {
    remove_tab(ui, key);
    ui.files.pinned_in_project.update(|pinned| {
        pinned.retain(|_, keys| {
            keys.remove(key);
            !keys.is_empty()
        });
    });
    ui.files.docs.update(|docs| {
        docs.remove(key);
    });
}

pub(crate) fn request_close_tabs(ui: Ui, mut keys: Vec<Key>) {
    while !keys.is_empty() {
        let key = keys.remove(0);
        let doc = ui.files.docs.with_untracked(|docs| docs.get(&key).cloned());
        let Some(doc) = doc else {
            continue;
        };
        if is_modified_untracked(&key, &doc) {
            select_tab(ui, key.clone());
            ui.files.close_prompt().set(Some(ClosePrompt {
                key,
                remaining: keys,
            }));
            return;
        }
        force_close_tab(ui, &key);
    }
}

pub(crate) fn request_close_tab(ui: Ui, key: Key) {
    request_close_tabs(ui, vec![key]);
}

pub(crate) fn close_other_tabs(ui: Ui, keep: Key) {
    let others = ui.files.tabs.with_untracked(|tabs| {
        tabs.iter()
            .filter(|key| *key != &keep)
            .cloned()
            .collect::<Vec<_>>()
    });
    request_close_tabs(ui, others);
}

pub(crate) fn close_all_tabs(ui: Ui) {
    let all = ui.files.tabs.with_untracked(Clone::clone);
    request_close_tabs(ui, all);
}

fn dirty(doc: &Document) -> bool {
    doc.baseline
        .with(|file| doc.text.with(|text| &file.text != text))
}

fn dirty_untracked(doc: &Document) -> bool {
    doc.baseline
        .with_untracked(|file| doc.text.with_untracked(|text| &file.text != text))
}

fn is_modified(key: &Key, doc: &Document) -> bool {
    match &key.target {
        Target::File(_) => dirty(doc),
        Target::Untitled(_) => doc.text.with(|text| !text.is_empty()),
    }
}

fn is_modified_untracked(key: &Key, doc: &Document) -> bool {
    match &key.target {
        Target::File(_) => dirty_untracked(doc),
        Target::Untitled(_) => doc.text.with_untracked(|text| !text.is_empty()),
    }
}

fn can_save(key: &Key, doc: &Document) -> bool {
    if doc.saving.get() || doc.disk_view.get() || doc.uneditable.with(Option::is_some) {
        return false;
    }
    match &key.target {
        Target::File(_) => dirty(doc),
        Target::Untitled(_) => true,
    }
}

fn can_save_untracked(key: &Key, doc: &Document) -> bool {
    if doc.saving.get_untracked()
        || doc.disk_view.get_untracked()
        || doc.uneditable.with_untracked(Option::is_some)
    {
        return false;
    }
    match &key.target {
        Target::File(_) => dirty_untracked(doc),
        Target::Untitled(_) => true,
    }
}

fn can_revert_untracked(key: &Key, doc: &Document) -> bool {
    !key.is_untitled()
        && !doc.saving.get_untracked()
        && doc.uneditable.with_untracked(Option::is_none)
        && dirty_untracked(doc)
}

fn any_saveable_untracked(ui: Ui) -> bool {
    ui.files.tabs.with_untracked(|tabs| {
        ui.files.docs.with_untracked(|docs| {
            tabs.iter().any(|key| {
                docs.get(key).is_some_and(|doc| {
                    if key.is_untitled() {
                        !doc.saving.get_untracked() && is_modified_untracked(key, doc)
                    } else {
                        can_save_untracked(key, doc)
                    }
                })
            })
        })
    })
}

fn filename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn path_in_directory(path: &str, dir: &str) -> bool {
    if dir.is_empty() {
        return false;
    }
    let dir = dir.trim_end_matches(['/', '\\']);
    path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProjectFileScope {
    pub(crate) project_id: String,
    pub(crate) host: String,
    pub(crate) directory: String,
}

fn doc_matches_project(key: &Key, doc: &Document, host: &str, directory: &str) -> bool {
    if key.host != host {
        return false;
    }
    path_in_directory(&doc.scope.directory, directory)
        || key.path().is_some_and(|p| path_in_directory(p, directory))
}

fn doc_visible_in_scope(
    key: &Key,
    doc: &Document,
    scope: &ProjectFileScope,
    pinned: Option<&BTreeSet<Key>>,
) -> bool {
    doc_matches_project(key, doc, &scope.host, &scope.directory)
        || pinned.is_some_and(|keys| keys.contains(key))
}

pub(super) fn has_dirty_docs_in_scope(ui: Ui, scope: Option<&ProjectFileScope>) -> bool {
    let all_keys = ui.files.tabs.get();
    if let Some(scope) = scope {
        ui.files.pinned_in_project.with(|pinned| {
            let extra = pinned.get(&scope.project_id);
            ui.files.docs.with(|docs| {
                all_keys.iter().any(|key| {
                    docs.get(key).is_some_and(|doc| {
                        doc_visible_in_scope(key, doc, scope, extra) && is_modified(key, doc)
                    })
                })
            })
        })
    } else {
        ui.files.docs.with(|docs| {
            all_keys
                .iter()
                .any(|key| docs.get(key).is_some_and(|doc| is_modified(key, doc)))
        })
    }
}

pub(super) fn has_any_focused_editor_untracked(ui: Ui) -> bool {
    ui.files
        .docs
        .with_untracked(|docs| docs.values().any(|doc| doc.focused.get_untracked()))
}

/// Disambiguates duplicate open tab filenames using the shortest unique parent directory
/// suffix (e.g. `files/sidebar.rs` vs `review/sidebar.rs`), appending `· <host>` only when
/// two colliding tabs share the exact same path across different hosts.
fn disambiguate_tab_labels(ui: Ui, keys: &[Key]) -> Vec<String> {
    let mut name_counts: BTreeMap<String, usize> = BTreeMap::new();
    for key in keys {
        *name_counts.entry(key.display_name()).or_default() += 1;
    }
    let mut labels = Vec::with_capacity(keys.len());
    for (idx, key) in keys.iter().enumerate() {
        let name = key.display_name();
        if name_counts.get(&name).copied().unwrap_or(0) <= 1 {
            labels.push(name);
            continue;
        }
        let Some(path) = key.path() else {
            let host = ui
                .snapshot
                .with_untracked(|s| s.host_display_name(&key.host).to_owned());
            labels.push(format!("{name} · {host}"));
            continue;
        };
        let segs: Vec<&str> = path.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
        let peer_segs: Vec<(usize, &str, Vec<&str>)> = keys
            .iter()
            .enumerate()
            .filter(|(other_idx, other)| *other_idx != idx && other.display_name() == name)
            .map(|(other_idx, other)| {
                let parts = other
                    .path()
                    .map(|p| {
                        p.split(['/', '\\'])
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                (other_idx, other.host.as_str(), parts)
            })
            .collect();

        let mut chosen = None;
        for take in 2..=segs.len() {
            let suffix = &segs[segs.len() - take..];
            let unique = peer_segs
                .iter()
                .all(|(_, _, other)| other.len() < take || &other[other.len() - take..] != suffix);
            if unique {
                chosen = Some(suffix.join("/"));
                break;
            }
        }
        let disambiguated = match chosen {
            Some(label) => label,
            None => {
                let host = ui
                    .snapshot
                    .with_untracked(|s| s.host_display_name(&key.host).to_owned());
                format!("{name} · {host}")
            }
        };
        labels.push(disambiguated);
    }
    labels
}

pub(crate) fn chrome_scoped(ui: Ui, project_filter: Option<ProjectFileScope>) -> impl IntoElement {
    let new_file_filter = project_filter.clone();
    let scope_dir_for_git = project_filter
        .as_ref()
        .map(|s| s.directory.clone())
        .unwrap_or_default();
    let tree_open = ui.files.tree_open;
    let quick_open_hint = crate::commands::shortcuts::OPEN_FILE_DISPLAY;

    view()
        .h_full()
        .min_w(px(0.))
        .flex_1()
        .flex_row()
        .items_center()
        .px_1()
        .gap_0p5()
        .child(
            view()
                .flex_shrink_0()
                .tooltip(hint_tooltip("Toggle File Tree").placement(Placement::Bottom))
                .child(
                    press_target()
                        .w(px(24.))
                        .h(px(24.))
                        .rounded(px(RADIUS_SM))
                        .items_center()
                        .justify_center()
                        .bg(move || if tree_open.get() { SELECTED } else { CLEAR })
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .accessibility_label("Toggle File Tree")
                        .selected(move || tree_open.get())
                        .on_press(move || tree_open.update(|v| *v = !*v))
                        .child(
                            icon_tinted(Icon::Sidebar, move || {
                                if tree_open.get() { ACCENT } else { MUTED }
                            })
                            .w(px(13.))
                            .h(px(13.)),
                        ),
                ),
        )
        .child(
            scroll()
                .horizontal()
                .scrollbar(false)
                .h_full()
                .flex_1()
                .min_w(px(0.))
                .child(view().flex_row().h_full().child(dynamic(move || {
                    let all_keys = ui.files.tabs.get();
                    let keys: Vec<Key> = if let Some(ref scope) = project_filter {
                        ui.files.pinned_in_project.with(|pinned| {
                            let extra = pinned.get(&scope.project_id);
                            ui.files.docs.with(|docs| {
                                all_keys
                                    .into_iter()
                                    .filter(|k| {
                                        docs.get(k).is_some_and(|doc| {
                                            doc_visible_in_scope(k, doc, scope, extra)
                                        })
                                    })
                                    .collect()
                            })
                        })
                    } else {
                        all_keys
                    };
                    let labels = disambiguate_tab_labels(ui, &keys);
                    let selected = ui.files.selected.get();
                    view()
                        .flex_row()
                        .h_full()
                        .children(keys.into_iter().zip(labels).map(|(key, title)| {
                            let name = key.display_name();
                            let key_select = key.clone();
                            let key_close = key.clone();
                            let key_dirty = key.clone();
                            let key_menu = key.clone();
                            let git_path = key.path().map(str::to_owned);
                            let git_scope_dir = scope_dir_for_git.clone();
                            let active = selected.as_ref() == Some(&key);
                            let tab_tip = key.path().unwrap_or(&title).to_owned();

                            view()
                                .flex_row()
                                .items_center()
                                .h_full()
                                .flex_shrink_0()
                                .bg(if active { SELECTED } else { CLEAR })
                                .border_r_1()
                                .border_color(BORDER)
                                .tooltip(hint_tooltip(tab_tip).placement(Placement::Bottom))
                                .on_context_menu(move |event: &nsh_core::ContextMenuEvent| {
                                    menu::open_tab_menu(ui, key_menu.clone(), event.position);
                                })
                                .child(
                                    press_target()
                                        .pl_2()
                                        .pr_1()
                                        .h_full()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .hover(|s| s.bg(INSET))
                                        .role(AccessibilityRole::Tab)
                                        .selected(active)
                                        .on_press(move || select_tab(ui, key_select.clone()))
                                        .child(
                                            text(move || {
                                                let modified = ui.files.docs.with(|docs| {
                                                    docs.get(&key_dirty).is_some_and(|doc| {
                                                        is_modified(&key_dirty, doc)
                                                    })
                                                });
                                                if modified {
                                                    format!("• {title}")
                                                } else {
                                                    title.clone()
                                                }
                                            })
                                            .text_size(px(12.))
                                            .font_weight(if active {
                                                FontWeight::MEDIUM
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(if active { TEXT } else { MUTED }),
                                        )
                                        .child(dynamic(move || {
                                            let Some(ref abs) = git_path else {
                                                return view().into_element();
                                            };
                                            let Some(marker) = tree::git_marker_for_abs_path(
                                                ui,
                                                &git_scope_dir,
                                                abs,
                                            ) else {
                                                return view().into_element();
                                            };
                                            text(marker.code())
                                                .font_family(MONO_FONT)
                                                .text_size(px(10.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(marker.color())
                                                .into_element()
                                        })),
                                )
                                .child(
                                    press_target()
                                        .w(px(20.))
                                        .h(px(20.))
                                        .mr_1()
                                        .rounded(px(RADIUS_SM))
                                        .items_center()
                                        .justify_center()
                                        .hover(|s| s.bg(INSET))
                                        .focus(|s| s.border_1().border_color(ACCENT))
                                        .accessibility_label(format!("Close {name}"))
                                        .on_press(move || request_close_tab(ui, key_close.clone()))
                                        .child(
                                            icon_tinted(Icon::Close, MUTED).w(px(11.)).h(px(11.)),
                                        ),
                                )
                        }))
                }))),
        )
        .child(
            view()
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .gap_0p5()
                .child(
                    view()
                        .flex_shrink_0()
                        .tooltip(hint_tooltip("New File").placement(Placement::Bottom))
                        .child(
                            press_target()
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(px(RADIUS_SM))
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(INSET))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .accessibility_label("New File")
                                .on_press(move || {
                                    if let Some(scope) = new_file_filter.clone() {
                                        let lbl = filename(&scope.directory).to_owned();
                                        new_file_in_scope(
                                            ui,
                                            make_scope(scope.host, scope.directory, lbl),
                                        );
                                    } else {
                                        new_file(ui);
                                    }
                                })
                                .child(icon_tinted(Icon::Plus, MUTED).w(px(13.)).h(px(13.))),
                        ),
                )
                .child(
                    view()
                        .flex_shrink_0()
                        .tooltip(
                            hint_tooltip(format!("Quick Open ({quick_open_hint})"))
                                .placement(Placement::Bottom),
                        )
                        .child(
                            press_target()
                                .h(px(22.))
                                .px_1p5()
                                .rounded(px(RADIUS_SM))
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(INSET))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .accessibility_label("Open File")
                                .on_press(move || sidebar::picker(ui))
                                .child(
                                    text(quick_open_hint)
                                        .font_family(MONO_FONT)
                                        .text_size(px(10.5))
                                        .text_color(MUTED),
                                ),
                        ),
                ),
        )
}

fn save(ui: Ui, key: Key, doc: Document) {
    save_then_close(ui, key, doc, None);
}

fn save_then_close(ui: Ui, key: Key, doc: Document, close_after: Option<Vec<Key>>) {
    if key.is_untitled() {
        save_untitled(ui, key, doc, close_after);
        return;
    }
    if !dirty_untracked(&doc) && !doc.saving.get_untracked() {
        if let Some(remaining) = close_after {
            force_close_tab(ui, &key);
            request_close_tabs(ui, remaining);
        }
        return;
    }
    if doc.disk_view.get_untracked() {
        return;
    }
    let revision = doc.baseline.with_untracked(|file| file.revision.clone());
    save_with_revision(ui, key, doc, revision, close_after);
}

fn save_with_revision(
    ui: Ui,
    key: Key,
    doc: Document,
    revision: String,
    close_after: Option<Vec<Key>>,
) {
    let Some(path) = key.path().map(str::to_owned) else {
        return;
    };
    if doc.saving.get_untracked() || !dirty_untracked(&doc) {
        return;
    }
    let text = doc.text.get_untracked();
    doc.saving.set(true);
    ui.spawn(async move {
        let result = ui
            .call_pane_rpc(
                "workspace.file.save",
                json!({
                    "host_id": key.host, "path": path, "revision": revision, "text": text,
                }),
            )
            .await
            .and_then(|value| Ok(serde_json::from_value::<WorkspaceFileSave>(value)?));
        doc.saving.set(false);
        match result {
            Ok(WorkspaceFileSave::Saved { revision }) => {
                doc.baseline.set(WorkspaceFile {
                    path,
                    text,
                    revision,
                });
                doc.changed.set(None);
                doc.disk_view.set(false);
                doc.disk_status.set(None);
                ui.notify("File saved");
                if let Some(remaining) = close_after {
                    force_close_tab(ui, &key);
                    request_close_tabs(ui, remaining);
                }
            }
            Ok(WorkspaceFileSave::Changed { file }) => doc.changed.set(Some(file)),
            Err(error) => ui.operation_error.set(error.to_string()),
        }
    });
}

fn save_untitled(ui: Ui, key: Key, doc: Document, close_after: Option<Vec<Key>>) {
    if doc.saving.get_untracked() {
        return;
    }
    let file_name = key.default_save_filename();
    let parent_dir = key
        .path()
        .and_then(|path| Path::new(path).parent())
        .map(Path::to_path_buf)
        .or_else(|| {
            (!doc.scope.directory.is_empty()).then(|| Path::new(&doc.scope.directory).to_path_buf())
        });

    if key.host == "local" {
        ui.overlays.native_modal.set(true);
        if let Some(api) = doc.editor.api::<EditorApi>() {
            api.blur();
        }
        ui.spawn(async move {
            next_frame().await;
            let mut dialog = file_dialog()
                .title("Save")
                .button_label("Save")
                .file_name(file_name);
            if let Some(dir) = parent_dir {
                dialog = dialog.directory(dir);
            }
            let result = dialog.save_file().await;
            let _ = ui.overlays.native_modal.try_set(false);
            match result {
                Ok(Some(path)) => {
                    let Some(target) = path.to_str().map(str::to_owned) else {
                        let _ = ui
                            .operation_error
                            .try_set("The file path is not UTF-8".into());
                        return;
                    };
                    perform_save_as(ui, key, doc, target, true, close_after, false);
                }
                Ok(None) => {
                    if let Some(api) = doc.editor.api::<EditorApi>() {
                        api.focus();
                    }
                }
                Err(error) => {
                    let _ = ui.operation_error.try_set(error);
                }
            }
        });
        return;
    }

    let default_path = match key.path() {
        Some(path) => path.to_owned(),
        None if !doc.scope.directory.is_empty() => {
            format!(
                "{}/{}",
                doc.scope.directory.trim_end_matches('/'),
                file_name
            )
        }
        None => file_name,
    };
    ui.files.save_as_dialog().set(Some(SaveAsDialogState {
        key,
        path: default_path,
        error: String::new(),
        overwrite_confirm_path: None,
        close_after,
    }));
}

fn perform_save_as(
    ui: Ui,
    old_key: Key,
    doc: Document,
    target_path: String,
    overwrite: bool,
    close_after: Option<Vec<Key>>,
    from_dialog: bool,
) {
    if doc.saving.get_untracked() {
        return;
    }
    let text = doc.text.get_untracked();
    let directory = doc.scope.directory.clone();
    let host = old_key.host.clone();
    doc.saving.set(true);
    ui.spawn(async move {
        let result = ui
            .call_pane_rpc(
                "workspace.file.save_as",
                json!({
                    "host_id": host,
                    "directory": directory,
                    "path": target_path,
                    "text": text,
                    "overwrite": overwrite,
                }),
            )
            .await
            .and_then(|value| Ok(serde_json::from_value::<WorkspaceFileSaveAs>(value)?));
        doc.saving.set(false);
        match result {
            Ok(WorkspaceFileSaveAs::Saved { file }) => {
                if from_dialog {
                    ui.files.save_as_dialog().set(None);
                }
                let new_key = retarget_after_save_as(ui, &old_key, doc, file);
                ui.notify("File saved");
                if let Some(remaining) = close_after {
                    force_close_tab(ui, &new_key);
                    request_close_tabs(ui, remaining);
                }
            }
            Ok(WorkspaceFileSaveAs::Exists { path }) => {
                if from_dialog {
                    ui.files.save_as_dialog().update(|slot| {
                        if let Some(state) = slot {
                            state.error.clear();
                            state.overwrite_confirm_path = Some(path);
                        }
                    });
                } else {
                    ui.operation_error
                        .set(format!("File already exists: {path}"));
                }
            }
            Err(error) => {
                let msg = error.to_string();
                if from_dialog {
                    ui.files.save_as_dialog().update(|slot| {
                        if let Some(state) = slot {
                            state.overwrite_confirm_path = None;
                            state.error = msg;
                        }
                    });
                } else {
                    ui.operation_error.set(msg);
                }
            }
        }
    });
}

fn retarget_after_save_as(ui: Ui, old_key: &Key, doc: Document, file: WorkspaceFile) -> Key {
    let new_key = Key::file(old_key.host.clone(), file.path.clone());
    doc.baseline.set(file);
    doc.changed.set(None);
    doc.disk_view.set(false);
    batch(|| {
        let still_open = ui
            .files
            .docs
            .with_untracked(|docs| docs.contains_key(old_key));
        if !still_open || &new_key == old_key {
            return;
        }
        let already_in_tabs = ui.files.tabs.with_untracked(|tabs| tabs.contains(&new_key));
        ui.files.docs.update(|docs| {
            docs.remove(old_key);
            docs.insert(new_key.clone(), doc);
        });
        ui.files.tabs.update(|tabs| {
            if already_in_tabs {
                tabs.retain(|key| key != old_key);
            } else if let Some(slot) = tabs.iter_mut().find(|key| *key == old_key) {
                *slot = new_key.clone();
            } else {
                tabs.push(new_key.clone());
            }
        });
        ui.files.pinned_in_project.update(|pinned| {
            for keys in pinned.values_mut() {
                if keys.remove(old_key) {
                    keys.insert(new_key.clone());
                }
            }
        });
        if ui.files.selected.get_untracked().as_ref() == Some(old_key) || already_in_tabs {
            ui.files.selected.set(Some(new_key.clone()));
        }
    });
    new_key
}

fn revert(doc: Document) {
    let base = doc.baseline.with_untracked(|file| file.text.clone());
    doc.text.set(base);
    doc.changed.set(None);
    doc.disk_view.set(false);
    doc.disk_status.set(None);
}

fn reload_from_disk(ui: Ui, key: Key, doc: Document) {
    let Some(path) = key.path().map(str::to_owned) else {
        return;
    };
    if doc.saving.get_untracked() || doc.uneditable.with_untracked(Option::is_some) {
        return;
    }
    let epoch = doc.reload_epoch.get_untracked().wrapping_add(1);
    doc.reload_epoch.set(epoch);
    let directory = doc.scope.directory.clone();
    let host = key.host.clone();
    ui.spawn(async move {
        let result = ui
            .call_pane_rpc(
                "workspace.file.read",
                json!({
                    "host_id": host,
                    "directory": directory,
                    "path": path,
                }),
            )
            .await
            .and_then(|value| Ok(serde_json::from_value::<WorkspaceFile>(value)?));
        if doc.reload_epoch.try_get() != Some(epoch)
            || !ui.files.docs.with_untracked(|docs| docs.contains_key(&key))
        {
            return;
        }
        match result {
            Ok(file) => {
                if !dirty_untracked(&doc) {
                    if doc.baseline.with_untracked(|b| b.revision != file.revision) {
                        doc.text.set(file.text.clone());
                        doc.baseline.set(file);
                    }
                    doc.changed.set(None);
                    doc.disk_view.set(false);
                    doc.disk_status.set(None);
                    ui.notify("Reloaded from disk");
                } else if doc.baseline.with_untracked(|b| b.revision != file.revision) {
                    doc.changed.set(Some(file));
                    ui.notify("File changed on disk");
                } else {
                    ui.notify("Disk version unchanged");
                }
            }
            Err(error) => {
                ui.operation_error.set(error.to_string());
            }
        }
    });
}

/// Silently checks disk revision on external Git/agent changes or tab reactivation:
/// - Clean buffer: hot-reloads text + baseline and sets subtle `"Updated from disk"` status.
/// - Dirty buffer: populates `doc.changed` so the compact conflict banner appears.
fn silent_check_disk_change(ui: Ui, key: Key, doc: Document) {
    let Some(path) = key.path().map(str::to_owned) else {
        return;
    };
    if doc.saving.get_untracked()
        || doc.uneditable.with_untracked(Option::is_some)
        || !ui.has_rpc_dispatcher()
    {
        return;
    }
    if ui.snapshot.with_untracked(|s| s.is_host_offline(&key.host)) {
        return;
    }
    let epoch = doc.reload_epoch.get_untracked().wrapping_add(1);
    doc.reload_epoch.set(epoch);
    let directory = doc.scope.directory.clone();
    let host = key.host.clone();
    ui.spawn(async move {
        let result = ui
            .call_pane_rpc(
                "workspace.file.read",
                json!({
                    "host_id": host,
                    "directory": directory,
                    "path": path,
                }),
            )
            .await
            .and_then(|value| Ok(serde_json::from_value::<WorkspaceFile>(value)?));
        if doc.reload_epoch.try_get() != Some(epoch)
            || !ui.files.docs.with_untracked(|docs| docs.contains_key(&key))
        {
            return;
        }
        let Ok(file) = result else {
            return;
        };
        let baseline_changed = doc
            .baseline
            .with_untracked(|b| !b.revision.is_empty() && b.revision != file.revision);
        if !baseline_changed {
            return;
        }
        if !dirty_untracked(&doc) {
            doc.text.set(file.text.clone());
            doc.baseline.set(file);
            doc.changed.set(None);
            doc.disk_view.set(false);
            doc.disk_status.set(Some("Updated from disk".to_owned()));
        } else {
            let already_same = doc
                .changed
                .with_untracked(|c| c.as_ref().is_some_and(|f| f.revision == file.revision));
            if !already_same {
                doc.changed.set(Some(file));
            }
        }
    });
}

pub(crate) fn save_all(ui: Ui) {
    let entries: Vec<(Key, Document)> = ui.files.tabs.with_untracked(|tabs| {
        ui.files.docs.with_untracked(|docs| {
            tabs.iter()
                .filter_map(|key| docs.get(key).cloned().map(|doc| (key.clone(), doc)))
                .collect()
        })
    });
    let mut first_untitled = None;
    for (key, doc) in entries {
        if key.is_untitled() {
            if first_untitled.is_none() && is_modified_untracked(&key, &doc) {
                first_untitled = Some((key, doc));
            }
        } else if can_save_untracked(&key, &doc) {
            save(ui, key, doc);
        }
    }
    if let Some((key, doc)) = first_untitled {
        select_tab(ui, key.clone());
        save_untitled(ui, key, doc, None);
    }
}

fn active_document(ui: Ui) -> Option<(Key, Document)> {
    let key = ui.files.selected.get_untracked()?;
    let doc = ui
        .files
        .docs
        .with_untracked(|docs| docs.get(&key).cloned())?;
    Some((key, doc))
}

pub(crate) fn save_active(ui: Ui) {
    if let Some((key, doc)) = active_document(ui) {
        save(ui, key, doc);
    }
}

pub(crate) fn download_active(ui: Ui) {
    if let Some((key, doc)) = active_document(ui) {
        download::download_document(ui, key, doc);
    }
}

/// Overrides the local download filesystem implementation for deterministic simulation testing.
pub fn set_local_download_fs(ui: Ui, fs: std::rc::Rc<dyn LocalDownloadFs>) {
    ui.files.download_fs().replace(Some(fs));
}

pub(crate) fn reload_active(ui: Ui) {
    if let Some((key, doc)) = active_document(ui) {
        reload_from_disk(ui, key, doc);
    }
}

pub(crate) fn revert_active(ui: Ui) {
    if let Some((key, doc)) = active_document(ui)
        && can_revert_untracked(&key, &doc)
    {
        revert(doc);
    }
}

pub(crate) fn toggle_read_only_active(ui: Ui) {
    if let Some((_, doc)) = active_document(ui) {
        doc.read_only.update(|ro| *ro = !*ro);
    }
}

pub(crate) fn close_active_tab(ui: Ui) {
    if let Some((key, _)) = active_document(ui) {
        request_close_tab(ui, key);
    }
}

fn language(path: &str) -> Option<String> {
    let name = filename(path);
    if name.eq_ignore_ascii_case("dockerfile")
        || name.to_ascii_lowercase().starts_with("dockerfile.")
    {
        return Some("dockerfile".to_owned());
    }
    if matches!(name, "Makefile" | "GNUmakefile" | "makefile") {
        return Some("makefile".to_owned());
    }
    if matches!(name, "Cargo.toml" | "Cargo.lock") {
        return Some("toml".to_owned());
    }
    let ext = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    Some(
        match ext.as_str() {
            "rs" => "rust",
            "py" => "python",
            "js" | "jsx" | "mjs" | "cjs" => "javascript",
            "ts" | "tsx" | "mts" | "cts" => "typescript",
            "md" | "markdown" => "markdown",
            "json" | "jsonc" => "json",
            "toml" => "toml",
            "yml" | "yaml" => "yaml",
            "go" => "go",
            "c" | "h" => "c",
            "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
            "swift" => "swift",
            "sh" | "bash" | "zsh" => "bash",
            "html" | "htm" => "html",
            "css" | "scss" => "css",
            "sql" => "sql",
            "xml" | "svg" => "xml",
            other => return Some(other.to_owned()),
        }
        .to_owned(),
    )
}

fn language_label(path: Option<&str>) -> &'static str {
    let Some(path) = path else {
        return "Plain Text";
    };
    match language(path).as_deref() {
        Some("rust") => "Rust",
        Some("python") => "Python",
        Some("javascript") => "JavaScript",
        Some("typescript") => "TypeScript",
        Some("markdown") => "Markdown",
        Some("json") => "JSON",
        Some("toml") => "TOML",
        Some("yaml") => "YAML",
        Some("go") => "Go",
        Some("c") => "C",
        Some("cpp") => "C++",
        Some("swift") => "Swift",
        Some("bash") => "Shell",
        Some("dockerfile") => "Dockerfile",
        Some("makefile") => "Makefile",
        Some("html") => "HTML",
        Some("css") => "CSS",
        Some("sql") => "SQL",
        Some("xml") => "XML",
        _ => "Plain Text",
    }
}

fn is_markdown_path(path: Option<&str>) -> bool {
    let Some(path) = path else {
        return false;
    };
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
}

fn breadcrumbs_view(ui: Ui, key: &Key, scope: &Scope) -> impl IntoElement {
    let Some(path) = key.path() else {
        return view()
            .flex_1()
            .min_w(px(0.))
            .flex_row()
            .items_center()
            .overflow_hidden()
            .child(muted(key.display_name()).text_size(px(11.5)).truncate());
    };

    let rel = tree::relative_to_dir(path, &scope.directory);
    let segments: Vec<String> = rel
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let total = segments.len();

    let mut row = view().flex_row().items_center().gap_0p5().min_w(px(0.));

    let mut acc = String::new();
    for (idx, seg) in segments.into_iter().enumerate() {
        let is_last = idx + 1 == total;
        if idx > 0 {
            row = row.child(muted("›").text_size(px(11.)).flex_shrink_0());
        }
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(&seg);

        let anchor = element_ref();
        let seg_scope = scope.clone();
        let seg_rel = if is_last {
            acc.rsplit_once('/')
                .map(|(p, _)| p.to_owned())
                .unwrap_or_default()
        } else {
            acc.clone()
        };
        let copy_rel = rel.clone();

        row = row.child(
            press_target()
                .element_ref(&anchor)
                .h(px(20.))
                .px_1()
                .rounded(px(RADIUS_SM))
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .on_press(move || {
                    if is_last {
                        drop(set_clipboard_text(&copy_rel));
                        ui.notify("Copied relative path");
                    } else {
                        let sc = seg_scope.clone();
                        let dir = seg_rel.clone();
                        ui.spawn(async move {
                            if let Some(bounds) = anchor.measure().await {
                                tree::open_breadcrumb_dir_menu(
                                    ui,
                                    sc,
                                    dir,
                                    point(bounds.page.x, bounds.page.y + bounds.frame.size.height),
                                );
                            }
                        });
                    }
                })
                .child(
                    text(seg)
                        .text_size(px(11.5))
                        .font_weight(if is_last {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if is_last { TEXT } else { MUTED }),
                ),
        );
    }

    view()
        .flex_1()
        .min_w(px(0.))
        .overflow_hidden()
        .child(scroll().horizontal().scrollbar(false).child(row))
}

fn uneditable_placeholder(
    ui: Ui,
    key: &Key,
    scope: &Scope,
    info: UneditableFile,
) -> impl IntoElement {
    let is_local = key.host == "local";
    let name = filename(&info.path).to_owned();
    let dl_host = key.host.clone();
    let dl_dir = scope.directory.clone();
    let dl_path = info.path.clone();
    let open_path = info.path.clone();
    let reveal_target = info.path.clone();
    let copy_target = info.path.clone();

    let mut actions = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_center()
        .gap_2()
        .child(
            action(
                "Download…",
                if is_local {
                    Variant::Quiet
                } else {
                    Variant::Primary
                },
                move |_| {
                    download::download_path(ui, dl_host.clone(), dl_dir.clone(), dl_path.clone());
                },
            )
            .accessibility_label("Download file"),
        );
    if is_local {
        actions = actions
            .child(
                action("Open in Default App", Variant::Quiet, move |_| {
                    menu::open_in_default_app(ui, open_path.clone());
                })
                .accessibility_label("Open in Default App"),
            )
            .child(
                action(menu::reveal_label(), Variant::Quiet, move |_| {
                    menu::reveal_in_file_manager(ui, reveal_target.clone());
                })
                .accessibility_label(menu::reveal_label()),
            );
    } else {
        actions = actions.child(
            action("Copy Path", Variant::Quiet, move |_| {
                drop(set_clipboard_text(&copy_target));
                ui.notify("Copied path");
            })
            .accessibility_label("Copy Path"),
        );
    }

    if let Some(img) = info.image {
        let uri = crate::image_preview::data_uri(&img.mime_type, &img.data_base64);
        let dims = img.resolved_dimensions();
        let meta = match dims {
            Some((w, h)) => format!("{w}×{h} · {}", img.approx_size_label()),
            None => format!("{} · {}", img.mime_type, img.approx_size_label()),
        };
        let (box_w, box_h) = crate::image_preview::fit_image_box(dims, 640.0, 440.0, 360.0, 240.0);
        let img_for_lightbox = img;
        return view()
            .flex_1()
            .min_h(px(0.))
            .min_w(px(0.))
            .items_center()
            .justify_center()
            .p_6()
            .gap_3()
            .child(
                press_target()
                    .accessibility_label(Some(SharedString::from(format!("Preview {name}"))))
                    .rounded(px(RADIUS))
                    .overflow_hidden()
                    .bg(INSET)
                    .p_2()
                    .cursor(Cursor::Pointer)
                    .active(|s| s.opacity(0.85))
                    .on_press(move |_: &()| {
                        let _ = ui
                            .overlays
                            .image_preview
                            .try_set(Some(img_for_lightbox.clone()));
                    })
                    .child(
                        image(uri)
                            .w(px(box_w))
                            .h(px(box_h))
                            .object_fit(nsh_core::ResizeMode::Contain),
                    ),
            )
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(label(name).font_weight(FontWeight::SEMIBOLD))
                    .child(muted(meta).text_size(px(12.))),
            )
            .child(
                muted(info.path)
                    .font_family(MONO_FONT)
                    .text_size(px(11.))
                    .max_w(Percentage(0.9))
                    .truncate(),
            )
            .child(view().pt_1().child(actions));
    }

    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .items_center()
        .justify_center()
        .p_6()
        .gap_2()
        .child(icon_tinted(Icon::Note, MUTED).w(px(24.)).h(px(24.)))
        .child(label(name).font_weight(FontWeight::SEMIBOLD))
        .child(muted(info.reason).text_size(px(12.)))
        .child(
            muted(info.path)
                .font_family(MONO_FONT)
                .text_size(px(11.))
                .max_w(Percentage(0.9))
                .truncate(),
        )
        .child(view().pt_2().child(actions))
}

fn markdown_preview_view(ui: Ui, scope: Scope, doc: Document) -> impl IntoElement {
    let text_sig = doc.text;
    let disk_view = doc.disk_view;
    let changed = doc.changed;
    scroll()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .child(view().w_full().min_w(px(0.)).p_4().child(dynamic(move || {
            let body = if disk_view.get() {
                changed
                    .with(|c| c.as_ref().map(|f| f.text.clone()))
                    .unwrap_or_default()
            } else {
                text_sig.get()
            };
            let link_scope = scope.clone();
            canban_ui_kit::markdown::rich_reader_with_handlers(
                &body,
                move || ui.notify("Copied code"),
                move |url| {
                    if url.starts_with("http://") || url.starts_with("https://") {
                        crate::github::open_url(ui, url.to_owned());
                    } else {
                        let (path, jump) = parse_location(url);
                        open_file_link(ui, link_scope.clone(), None, path.to_owned(), jump);
                    }
                },
                move |src, theme| ui.render_mermaid_cached(src, theme),
                Some(crate::links::mermaid_expand_handler(ui)),
            )
        })))
}

fn resolve_editor_line_at_y(api: &EditorApi, y: f32) -> Option<(u32, f32, f32)> {
    let vis = api.visible_range();
    let mut lo = vis.start.line;
    let mut hi = vis.end.line;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let bounds = api.range_bounds(EditorRange::new(
            EditorPosition::new(mid, 0),
            EditorPosition::new(mid, 0),
        ));
        let (Some(first), Some(last)) = (bounds.first(), bounds.last()) else {
            // Folded line: advance past it safely.
            if mid == hi {
                break;
            }
            lo = mid + 1;
            continue;
        };
        let top = first.bounds.origin.y.0;
        let first_h = first.bounds.size.height.0;
        let bottom = last.bounds.origin.y.0 + last.bounds.size.height.0;
        if y < top {
            if mid == 0 || mid == lo {
                break;
            }
            hi = mid - 1;
        } else if y >= bottom {
            if mid == hi {
                break;
            }
            lo = mid + 1;
        } else {
            return Some((mid + 1, top, first_h));
        }
    }
    None
}

fn source_editor(ui: Ui, key: Key, doc: Document) -> impl IntoElement {
    let editor = doc.editor;
    let edit_doc = doc.clone();
    let value_doc = doc.clone();
    let snapshot_doc = doc.clone();
    let focus_doc = doc.clone();
    let blur_doc = doc.clone();
    let jump = doc.jump;
    let selection = doc.selection;
    let doc_text = doc.text;
    if jump.get_untracked().is_none() && !selection.with_untracked(Vec::is_empty) {
        ui.spawn(async move {
            next_frame().await;
            if jump.get_untracked().is_some() {
                return;
            }
            if let Some(api) = editor.api::<EditorApi>() {
                let saved = selection.get_untracked();
                if !saved.is_empty() {
                    api.set_selections(saved);
                }
            }
        });
    }
    effect(move || {
        let Some((line, column)) = jump.get() else {
            return;
        };
        ui.spawn(async move {
            next_frame().await;
            let Some(api) = editor.api::<EditorApi>() else {
                return;
            };
            let (target_line, target_col) = doc_text.with_untracked(|value| {
                let lines: Vec<&str> = value.split('\n').collect();
                let max_line = lines.len().saturating_sub(1) as u32;
                let clamped_line = line.min(max_line);
                let max_col = lines.get(clamped_line as usize).map_or(0, |s| {
                    s.trim_end_matches('\r').encode_utf16().count() as u32
                });
                (clamped_line, column.min(max_col))
            });
            let at = EditorPosition::new(target_line, target_col);
            let caret = vec![EditorSelection::caret(at)];
            selection.set(caret.clone());
            api.set_selections(caret);
            api.reveal_position(at, true);
            jump.set(None);
        });
    });

    // Proactive external-change detection: watch workbench_git_revision and Files tab reactivation.
    let sync_key = key.clone();
    let sync_doc = doc.clone();
    let last_git_rev = stored(ui.files.workbench_git_revision.get_untracked());
    let was_files_visible = stored(
        ui.files.sidebar_open.get_untracked()
            && ui.files.workbench_tab.get_untracked() == sidebar::WorkbenchTab::Files,
    );
    effect(move || {
        let git_rev = ui.files.workbench_git_revision.get();
        let files_visible = ui.files.sidebar_open.get()
            && ui.files.workbench_tab.get() == sidebar::WorkbenchTab::Files;
        let prev_rev = last_git_rev.replace(git_rev);
        let prev_visible = was_files_visible.replace(files_visible);
        if files_visible && (prev_rev != git_rev || !prev_visible) {
            silent_check_disk_change(ui, sync_key.clone(), sync_doc.clone());
        }
    });

    let save_doc = doc.clone();
    let save_key = key.clone();
    let download_doc = doc.clone();
    let download_key = key.clone();
    let close_key = key.clone();
    let comment_shortcut_doc = doc.clone();
    let comment_shortcut_key = key.clone();
    let find = find::FindBar::new(&doc);
    effect(move || {
        if !ui.files.sidebar_open.get()
            || !ui.files.sidebar_focused.get()
            || ui.files.workbench_tab.get() != sidebar::WorkbenchTab::Files
            || ui.focused_pane().overlays.quick_open.get()
            || ui.files.has_modal_open()
            || ui.overlays.native_modal.get()
        {
            return;
        }
        let keys = KeyOptions {
            when: When::Always,
            ..Default::default()
        };
        find.bind(keys);
        {
            let doc = comment_shortcut_doc.clone();
            let key = comment_shortcut_key.clone();
            on_key_with(
                "mod+shift+m",
                KeyOptions {
                    when: When::Always,
                    over_focused: nsh_core::keymap::OverFocused::Always,
                    ..Default::default()
                },
                move |_| {
                    workbench_annotations::open_file_annotation_composer(ui, &key, &doc);
                },
            );
        }
        {
            let doc = save_doc.clone();
            let key = save_key.clone();
            on_key_with("mod+s", keys, move |_| save(ui, key.clone(), doc.clone()));
        }
        {
            let doc = download_doc.clone();
            let key = download_key.clone();
            on_key_with("mod+shift+s", keys, move |_| {
                download::download_document(ui, key.clone(), doc.clone())
            });
        }
        {
            let key = close_key.clone();
            on_key_with("mod+w", keys, move |_| request_close_tab(ui, key.clone()));
        }
    });

    let scope = doc.scope.clone();
    let bar_doc = doc.clone();
    let reload_doc = doc.clone();
    let overwrite_key = key.clone();
    let save_label_doc = doc.clone();
    let save_btn_doc = doc.clone();
    let save_btn_key = key.clone();
    let save_disabled_doc = doc.clone();
    let save_disabled_key = key.clone();
    let save_primary_doc = doc.clone();
    let save_primary_key = key.clone();
    let menu_doc = doc.clone();
    let menu_key = key.clone();
    let lang = key.path().and_then(language).map(SharedString::from);
    let lang_badge = language_label(key.path());
    let is_md = is_markdown_path(key.path());
    let preview_sig = doc.preview;
    let uneditable_sig = doc.uneditable;
    let diff_rel_path = key.path().map(|p| menu::relative_display_path(p, &scope));

    let body_mode = computed(move || (uneditable_sig.with(Option::is_some), preview_sig.get()));

    let ro_status_doc = doc.clone();
    let ro_toggle_doc = doc.clone();
    let status_disk_doc = doc.clone();
    let status_uneditable = doc.uneditable;
    let status_download = ui.files.download_status();

    let mut right_actions = view().flex_row().items_center().gap_0p5().flex_shrink_0();

    {
        let comment_btn_key = key.clone();
        let comment_btn_doc = doc.clone();
        let comment_uneditable = doc.uneditable;
        let comment_preview = doc.preview;
        let comment_sel = doc.selection;
        let comment_badge = computed(move || {
            comment_sel.with(|sels| {
                let Some(sel) = sels.first() else {
                    return String::new();
                };
                let start = sel.anchor.min(sel.head);
                let end = sel.anchor.max(sel.head);
                let start_line = start.line + 1;
                let end_line = if end.line > start.line && end.column == 0 {
                    end.line
                } else {
                    end.line + 1
                }
                .max(start_line);
                if end_line > start_line {
                    format!("L{start_line}-{end_line}")
                } else {
                    format!("L{start_line}")
                }
            })
        });
        right_actions = right_actions.child(
            view()
                .flex_shrink_0()
                .tooltip(hint_tooltip("Add Comment").placement(Placement::Bottom))
                .child(
                    press_target()
                        .h(px(22.))
                        .px_1()
                        .rounded(px(RADIUS_SM))
                        .flex_shrink_0()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap_0p5()
                        .bg(CLEAR)
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .disabled_style(|s| s.opacity(0.45))
                        .disabled(move || {
                            comment_uneditable.with(Option::is_some) || comment_preview.get()
                        })
                        .accessibility_label("Add Comment")
                        .on_press(move || {
                            ui.files.sidebar_focused.set(true);
                            workbench_annotations::open_file_annotation_composer(
                                ui,
                                &comment_btn_key,
                                &comment_btn_doc,
                            );
                        })
                        .child(
                            icon_tinted(Icon::MessageSquare, MUTED)
                                .w(px(12.))
                                .h(px(12.))
                                .flex_shrink_0(),
                        )
                        .child(dynamic(move || {
                            let badge_txt = comment_badge.get();
                            if badge_txt.is_empty() {
                                text("+")
                                    .font_family(MONO_FONT)
                                    .text_size(px(10.5))
                                    .text_color(MUTED)
                                    .into_element()
                            } else {
                                text(badge_txt)
                                    .font_family(MONO_FONT)
                                    .tabular_nums()
                                    .text_size(px(10.5))
                                    .text_color(MUTED)
                                    .into_element()
                            }
                        })),
                ),
        );
    }

    if let Some(rel) = diff_rel_path {
        right_actions = right_actions.child(
            view()
                .flex_shrink_0()
                .tooltip(hint_tooltip("Open in Diff").placement(Placement::Bottom))
                .child(
                    press_target()
                        .w(px(22.))
                        .h(px(22.))
                        .rounded(px(RADIUS_SM))
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .accessibility_label("Open in Diff")
                        .on_press(move || sidebar::open_diff_file(ui, rel.clone()))
                        .child(icon_tinted(Icon::Compare, MUTED).w(px(12.5)).h(px(12.5))),
                ),
        );
    }

    right_actions = right_actions
        .child({
            let is_dirty_saveable =
                computed(move || can_save(&save_primary_key, &save_primary_doc));
            press_target()
                .h(px(22.))
                .px_1p5()
                .rounded(px(RADIUS_SM))
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .bg(move || {
                    if is_dirty_saveable.get() {
                        ACCENT_FILL
                    } else {
                        CLEAR
                    }
                })
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .disabled_style(|s| s.opacity(0.45))
                .disabled(move || !can_save(&save_disabled_key, &save_disabled_doc))
                .accessibility_label("Save file")
                .on_press(move || save(ui, save_btn_key.clone(), save_btn_doc.clone()))
                .child(
                    text(move || {
                        if save_label_doc.saving.get() {
                            "Saving…"
                        } else {
                            "Save"
                        }
                    })
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(move || {
                        if is_dirty_saveable.get() {
                            ON_ACCENT
                        } else {
                            MUTED
                        }
                    }),
                )
        })
        .child(
            view()
                .flex_shrink_0()
                .tooltip(hint_tooltip("Find in File").placement(Placement::Bottom))
                .child(
                    press_target()
                        .w(px(22.))
                        .h(px(22.))
                        .rounded(px(RADIUS_SM))
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .accessibility_label("Find in File")
                        .on_press(move || {
                            ui.files.sidebar_focused.set(true);
                            find.show(false);
                        })
                        .child(icon_tinted(Icon::Search, MUTED).w(px(12.5)).h(px(12.5))),
                ),
        );

    if is_md {
        right_actions = right_actions.child(when(
            move || uneditable_sig.with(Option::is_none),
            move || {
                view()
                    .flex_shrink_0()
                    .tooltip(
                        hint_tooltip(move || {
                            if preview_sig.get() {
                                "Edit Source"
                            } else {
                                "Preview Markdown"
                            }
                        })
                        .placement(Placement::Bottom),
                    )
                    .child(
                        press_target()
                            .w(px(22.))
                            .h(px(22.))
                            .rounded(px(RADIUS_SM))
                            .items_center()
                            .justify_center()
                            .bg(move || if preview_sig.get() { SELECTED } else { CLEAR })
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .accessibility_label("Toggle Markdown Preview")
                            .selected(move || preview_sig.get())
                            .on_press(move || preview_sig.update(|v| *v = !*v))
                            .child(
                                icon_tinted(Icon::Eye, move || {
                                    if preview_sig.get() { ACCENT } else { MUTED }
                                })
                                .w(px(12.5))
                                .h(px(12.5)),
                            ),
                    )
            },
        ));
    }

    right_actions = right_actions.child(
        view()
            .flex_shrink_0()
            .tooltip(hint_tooltip("Editor Actions").placement(Placement::Bottom))
            .child(
                press_target()
                    .w(px(22.))
                    .h(px(22.))
                    .rounded(px(RADIUS_SM))
                    .items_center()
                    .justify_center()
                    .hover(|s| s.bg(INSET))
                    .focus(|s| s.border_1().border_color(ACCENT))
                    .accessibility_label("Editor Actions")
                    .on_press(move || {
                        ui.files.sidebar_focused.set(true);
                        menu::open_document_menu(ui, menu_key.clone(), menu_doc.clone(), find);
                    })
                    .child(icon_tinted(Icon::More, MUTED).w(px(12.5)).h(px(12.5))),
            ),
    );

    let key_for_placeholder = key.clone();
    let scope_for_placeholder = scope.clone();
    let key_for_editor = key.clone();
    let key_for_ctx_menu = key.clone();
    let doc_for_ctx_menu = doc.clone();
    let scope_for_md = scope.clone();
    let doc_for_md = doc.clone();

    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .on_press_down(move || ui.files.sidebar_focused.set(true))
        // Row 2: 28px Interactive Breadcrumb & Action Strip
        .child(
            view()
                .w_full()
                .h(px(28.))
                .min_w(px(0.))
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1()
                .px_2()
                .border_b_1()
                .border_color(BORDER)
                .child(breadcrumbs_view(ui, &key, &scope))
                .child(right_actions),
        )
        .child(find.view(ui))
        // Narrow-safe 2-row compact disk conflict banner (2px ATTENTION left rail)
        .child(when(
            move || bar_doc.changed.get().is_some(),
            move || {
                let doc = reload_doc.clone();
                let overwrite_doc = reload_doc.clone();
                let overwrite_key = overwrite_key.clone();
                let disk = doc.disk_view;
                view()
                    .w_full()
                    .min_w(px(0.))
                    .flex_shrink_0()
                    .flex_row()
                    .bg(ATTENTION_SURFACE)
                    .border_b_1()
                    .border_color(BORDER)
                    .child(view().w(px(2.)).flex_shrink_0().bg(ATTENTION))
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .flex_col()
                            .gap_1()
                            .px_2()
                            .py_1p5()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        icon_tinted(Icon::TriangleAlert, ATTENTION)
                                            .w(px(12.))
                                            .h(px(12.))
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        label("File changed on disk")
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .truncate()
                                            .min_w(px(0.)),
                                    ),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_1()
                                    .child(dynamic(move || {
                                        compact_action(
                                            if disk.get() {
                                                "View Draft"
                                            } else {
                                                "View Disk"
                                            },
                                            Variant::Quiet,
                                            move |_| disk.update(|show| *show = !*show),
                                        )
                                    }))
                                    .child(
                                        compact_action("Keep Mine", Variant::Quiet, move |_| {
                                            if let Some(file) =
                                                overwrite_doc.changed.get_untracked()
                                            {
                                                save_with_revision(
                                                    ui,
                                                    overwrite_key.clone(),
                                                    overwrite_doc.clone(),
                                                    file.revision,
                                                    None,
                                                );
                                            }
                                        })
                                        .accessibility_label("Overwrite Disk"),
                                    )
                                    .child(
                                        compact_action("Reload", Variant::Primary, move |_| {
                                            if let Some(file) = doc.changed.get_untracked() {
                                                doc.text.set(file.text.clone());
                                                doc.baseline.set(file);
                                                doc.changed.set(None);
                                                doc.disk_status.set(None);
                                                disk.set(false);
                                            }
                                        })
                                        .accessibility_label("Reload from Disk"),
                                    ),
                            ),
                    )
            },
        ))
        // Body: Uneditable placeholder / Markdown preview / Source Editor
        .child(dynamic(move || {
            let (is_uneditable, is_preview) = body_mode.get();
            if is_uneditable && let Some(info) = uneditable_sig.get_untracked() {
                let sc = scope_for_placeholder.clone();
                return untracked(|| {
                    uneditable_placeholder(ui, &key_for_placeholder, &sc, info).into_element()
                });
            }
            if is_preview {
                let sc = scope_for_md.clone();
                let md_doc = doc_for_md.clone();
                return untracked(|| markdown_preview_view(ui, sc, md_doc).into_element());
            }
            let edit_doc = edit_doc.clone();
            let value_doc = value_doc.clone();
            let snapshot_doc = snapshot_doc.clone();
            let focus_doc = focus_doc.clone();
            let blur_doc = blur_doc.clone();
            let lang = lang.clone();
            let ctx_key = key_for_ctx_menu.clone();
            let ctx_doc = doc_for_ctx_menu.clone();
            let ed_key = key_for_editor.clone();
            let ed_doc = doc_for_ctx_menu.clone();
            let rel_path = workbench_annotations::doc_relative_path(&ed_key, &ed_doc);
            untracked(|| {
                let hovered_gutter: Signal<Option<(u32, f32, f32)>> = signal(None);
                let last_mouse_y: Signal<Option<f32>> = signal(None);
                let drag_anchor_line: Signal<Option<u32>> = signal(None);
                let drag_current_line: Signal<Option<u32>> = signal(None);
                let drag_committed = signal(false);
                let editor_viewport_w = signal(0.0_f32);
                let editor_gutter_w = signal(54.0_f32);
                let plus_hovered = signal(false);
                let shift_held = signal(false);

                let move_ed = editor;
                let scroll_ed = editor;
                let layout_ed = editor;
                let dec_key = ed_key.clone();
                let dec_rel_path = rel_path.clone();
                let block_key = ed_key.clone();
                let block_rel_path = rel_path.clone();
                let render_key = ed_key.clone();
                let ln_key = ed_key.clone();
                let ln_doc = ed_doc.clone();
                let up_key = ed_key.clone();
                let up_doc = ed_doc.clone();
                let plus_key = ed_key;
                let plus_doc = ed_doc;

                let plus_overlay = dynamic(move || {
                    let Some((line_1, top_y, row_h)) = hovered_gutter.get() else {
                        plus_hovered.set(false);
                        return view().into_element();
                    };
                    let btn_top = (top_y + ((row_h - 16.0) / 2.0).max(0.0)).max(0.0);
                    let p_key = plus_key.clone();
                    let p_doc = plus_doc.clone();
                    let active_fill =
                        computed(move || plus_hovered.get() || drag_anchor_line.get().is_some());
                    press_target_view()
                        .absolute()
                        .left(px(3.))
                        .top(px(btn_top))
                        .w(px(16.))
                        .h(px(16.))
                        .rounded(px(RADIUS_SM))
                        .border_1()
                        .style_with(move |s| {
                            if active_fill.get() {
                                s.bg(ACCENT_FILL).border_color(ACCENT_FILL)
                            } else {
                                s.bg(SELECTED).border_color(ACCENT)
                            }
                        })
                        .items_center()
                        .justify_center()
                        .label(format!("Add comment on line {line_1}"))
                        .on_mouse_enter(move |_: &MouseEvent| {
                            let _ = plus_hovered.try_set(true);
                        })
                        .on_mouse_leave(move |_: &MouseEvent| {
                            let _ = plus_hovered.try_set(false);
                        })
                        .on_press_down(move |ev: &PressEvent| {
                            if !ev.modifiers.shift {
                                drag_committed.set(false);
                                drag_anchor_line.set(Some(line_1));
                                drag_current_line.set(Some(line_1));
                            }
                        })
                        .on_press(move |ev: &PressEvent| {
                            if drag_committed.get_untracked() {
                                drag_committed.set(false);
                                return;
                            }
                            drag_anchor_line.set(None);
                            drag_current_line.set(None);
                            workbench_annotations::handle_file_gutter_line_press(
                                ui,
                                &p_key,
                                &p_doc,
                                line_1,
                                ev.modifiers.shift,
                            );
                        })
                        .child(
                            icon_tinted(Icon::Plus, move || {
                                if active_fill.get() { ON_ACCENT } else { ACCENT }
                            })
                            .w(px(10.))
                            .h(px(10.)),
                        )
                        .into_element()
                });

                view()
                    .relative()
                    .flex_1()
                    .min_h(px(0.))
                    .min_w(px(0.))
                    .flex_col()
                    .label("Source file canvas")
                    .on_layout(move |b: &Bounds<Points>| {
                        let w = b.size.width.0;
                        if (editor_viewport_w.get_untracked() - w).abs() > 0.5 {
                            let _ = editor_viewport_w.try_set(w);
                        }
                        if let Some(gw) = layout_ed.api::<EditorApi>().and_then(|api| {
                            api.range_bounds(EditorRange::new(
                                EditorPosition::new(0, 0),
                                EditorPosition::new(0, 0),
                            ))
                            .first()
                            .map(|r| r.bounds.origin.x.0)
                            .filter(|x| *x > 16.0 && *x < 160.0)
                        }) && (editor_gutter_w.get_untracked() - gw).abs() > 0.5
                        {
                            let _ = editor_gutter_w.try_set(gw);
                        }
                    })
                    .on_press_down(move |ev: &PressEvent| {
                        shift_held.set(ev.modifiers.shift);
                    })
                    .on_mouse_move(move |ev: &MouseEvent| {
                        shift_held.set(ev.modifiers.shift);
                        let y = ev.position.y.0;
                        last_mouse_y.set(Some(y));
                        let (hit, gw_opt) = move_ed
                            .api::<EditorApi>()
                            .map(|api| {
                                let hit = resolve_editor_line_at_y(&api, y);
                                let gw = api
                                    .range_bounds(EditorRange::new(
                                        EditorPosition::new(0, 0),
                                        EditorPosition::new(0, 0),
                                    ))
                                    .first()
                                    .map(|r| r.bounds.origin.x.0)
                                    .filter(|x| *x > 16.0 && *x < 160.0);
                                (hit, gw)
                            })
                            .unwrap_or((None, None));
                        if let Some(gw) = gw_opt
                            && (editor_gutter_w.get_untracked() - gw).abs() > 0.5
                        {
                            let _ = editor_gutter_w.try_set(gw);
                        }
                        if hovered_gutter.get_untracked() != hit {
                            hovered_gutter.set(hit);
                        }
                        if drag_anchor_line.get_untracked().is_some()
                            && ev.pressed_button == Some(MouseButton::Left)
                            && let Some((ln, _, _)) = hit
                            && drag_current_line.get_untracked() != Some(ln)
                        {
                            drag_current_line.set(Some(ln));
                        }
                    })
                    .on_mouse_leave(move |_: &MouseEvent| {
                        last_mouse_y.set(None);
                        shift_held.set(false);
                        if drag_anchor_line.get_untracked().is_none() {
                            hovered_gutter.set(None);
                        }
                    })
                    .on_mouse_up(move |ev: &MouseEvent| {
                        shift_held.set(ev.modifiers.shift);
                        if let Some(anchor) = drag_anchor_line.get_untracked() {
                            let cur = drag_current_line.get_untracked().unwrap_or(anchor);
                            drag_anchor_line.set(None);
                            drag_current_line.set(None);
                            if cur != anchor {
                                drag_committed.set(true);
                                workbench_annotations::open_file_annotation_composer_for_range(
                                    ui,
                                    &up_key,
                                    &up_doc,
                                    anchor.min(cur),
                                    anchor.max(cur),
                                    false,
                                );
                            }
                        }
                    })
                    .on_context_menu(move |ev: &nsh_core::ContextMenuEvent| {
                        menu::open_editor_context_menu(
                            ui,
                            ctx_key.clone(),
                            ctx_doc.clone(),
                            ev.page_position,
                        );
                    })
                    .child(
                        nsh_base::editor()
                            .flex_1()
                            .min_h(px(0.))
                            .min_w(px(0.))
                            .component_ref(&editor)
                            .accessibility_label("Source file")
                            .font_family(MONO_FONT)
                            .language(lang)
                            .search(move || find.search())
                            .on_search_change(move |r: &EditorSearchResult| find.update(r))
                            .line_numbers(true)
                            .highlighting(true)
                            .active_line(true)
                            .gutter_decorations_width(px(3.))
                            .decorations(move || {
                                let drag_range = drag_anchor_line
                                    .get()
                                    .map(|a| (a, drag_current_line.get().unwrap_or(a)));
                                workbench_annotations::file_editor_decorations(
                                    ui,
                                    &dec_key,
                                    &dec_rel_path,
                                    drag_range,
                                )
                            })
                            .blocks(move || {
                                workbench_annotations::file_editor_blocks(
                                    ui,
                                    &block_key,
                                    &block_rel_path,
                                    editor_viewport_w.get(),
                                    editor_gutter_w.get(),
                                )
                            })
                            .render_block(move |block: &EditorBlock| {
                                workbench_annotations::render_file_editor_block(
                                    ui,
                                    render_key.clone(),
                                    block,
                                    editor_viewport_w,
                                    editor_gutter_w,
                                )
                            })
                            .on_line_number_press(move |line_0: &u32| {
                                workbench_annotations::handle_file_gutter_line_press(
                                    ui,
                                    &ln_key,
                                    &ln_doc,
                                    line_0.saturating_add(1),
                                    shift_held.get_untracked(),
                                );
                            })
                            .on_scroll(move |_: &nsh_base::editor::EditorEvent| {
                                if let Some(y) = last_mouse_y.get_untracked() {
                                    let hit = scroll_ed
                                        .api::<EditorApi>()
                                        .and_then(|api| resolve_editor_line_at_y(&api, y));
                                    if hovered_gutter.get_untracked() != hit {
                                        hovered_gutter.set(hit);
                                    }
                                }
                            })
                            .read_only(move || edit_doc.read_only.get() || edit_doc.disk_view.get())
                            .value(move || {
                                if value_doc.disk_view.get() {
                                    return value_doc.changed.with(|file| {
                                        file.as_ref().map(|file| file.text.clone().into())
                                    });
                                }
                                Some(value_doc.text.get().into())
                            })
                            .on_change(move |value: &SharedString| {
                                if !snapshot_doc.disk_view.get_untracked() {
                                    snapshot_doc.text.set(value.to_string());
                                    if snapshot_doc.disk_status.with_untracked(Option::is_some) {
                                        snapshot_doc.disk_status.set(None);
                                    }
                                }
                            })
                            .on_focus(move |_: &()| {
                                focus_doc.focused.set(true);
                                ui.files.sidebar_focused.set(true);
                            })
                            .on_blur(move |_: &()| blur_doc.focused.set(false))
                            .on_selection_change(move |selections: &Vec<EditorSelection>| {
                                selection.set(selections.clone())
                            }),
                    )
                    .child(plus_overlay)
                    .into_element()
            })
        }))
        // 22px Bottom Status Bar
        .child(
            view()
                .w_full()
                .h(px(22.))
                .min_w(px(0.))
                .flex_shrink_0()
                .px_2()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .border_t_1()
                .border_color(BORDER)
                .bg(SURFACE)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .child(
                            text(move || {
                                selection.with(|sels| {
                                    if let Some(sel) = sels.first() {
                                        format!(
                                            "Ln {}, Col {}",
                                            sel.head.line + 1,
                                            sel.head.column + 1
                                        )
                                    } else {
                                        "Ln 1, Col 1".to_owned()
                                    }
                                })
                            })
                            .font_family(MONO_FONT)
                            .tabular_nums()
                            .text_size(px(10.5))
                            .text_color(MUTED)
                            .flex_shrink_0(),
                        )
                        .child(when(
                            move || status_disk_doc.disk_status.with(Option::is_some),
                            move || {
                                text(move || status_disk_doc.disk_status.get().unwrap_or_default())
                                    .text_size(px(10.5))
                                    .text_color(ACCENT)
                                    .truncate()
                                    .min_w(px(0.))
                            },
                        ))
                        .child(when(
                            move || status_download.with(Option::is_some),
                            move || {
                                text(move || status_download.get().unwrap_or_default())
                                    .text_size(px(10.5))
                                    .text_color(ACCENT)
                                    .truncate()
                                    .min_w(px(0.))
                            },
                        )),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .flex_shrink_0()
                        .child(muted(lang_badge).text_size(px(10.5)).flex_shrink_0())
                        .child(
                            press_target()
                                .h(px(18.))
                                .px_1()
                                .rounded(px(RADIUS_SM))
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(INSET))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .disabled(move || status_uneditable.with(Option::is_some))
                                .accessibility_label(move || {
                                    Some(
                                        if ro_status_doc.read_only.get() {
                                            "Disable read-only mode"
                                        } else {
                                            "Enable read-only mode"
                                        }
                                        .into(),
                                    )
                                })
                                .on_press(move || {
                                    let was_ro = ro_toggle_doc.read_only.get_untracked();
                                    ro_toggle_doc.read_only.set(!was_ro);
                                    if was_ro && let Some(api) = editor.api::<EditorApi>() {
                                        api.focus();
                                    }
                                })
                                .child(
                                    text(move || {
                                        if ro_status_doc.read_only.get() {
                                            "Read-Only"
                                        } else {
                                            "Editable"
                                        }
                                    })
                                    .text_size(px(10.5))
                                    .text_color(move || {
                                        if ro_status_doc.read_only.get() {
                                            ATTENTION
                                        } else {
                                            MUTED
                                        }
                                    }),
                                ),
                        )
                        .child(
                            text(move || {
                                status_uneditable.with(|u| match u {
                                    Some(info) => info.reason.clone(),
                                    None => "UTF-8".to_owned(),
                                })
                            })
                            .font_family(MONO_FONT)
                            .text_size(px(10.5))
                            .text_color(MUTED)
                            .flex_shrink_0(),
                        ),
                ),
        )
}

/// The mounted editor for the selected host and path.
pub fn active_editor(ui: Ui) -> Option<std::rc::Rc<EditorApi>> {
    let key = ui.files.selected.get_untracked()?;
    ui.files
        .docs
        .with_untracked(|docs| docs.get(&key)?.editor.api())
}

/// Shared Right Workbench annotation review state (shared by both Diff and Files tabs).
pub fn workbench_review_state(ui: Ui) -> crate::review::State {
    ui.files.workbench_review_state
}

/// Returns the most recent Markdown copied via the Workbench annotation bar `Copy` action.
pub fn workbench_last_copied_annotations(ui: Ui) -> String {
    ui.files.workbench_last_copied.get_untracked()
}

pub fn screen(ui: Ui) -> impl IntoElement {
    screen_scoped(ui, None)
}

pub(crate) fn screen_scoped(ui: Ui, project_filter: Option<ProjectFileScope>) -> impl IntoElement {
    let tree_filter_empty = project_filter.clone();
    let tree_filter_narrow = project_filter.clone();
    let tree_filter_wide = project_filter.clone();
    let panel_width = signal(0_f32);
    let is_wide = computed(move || panel_width.get() >= 560.0);

    let active = computed(move || {
        let selected = ui.files.selected.get();
        let tabs = ui.files.tabs.get();
        ui.files.pinned_in_project.with(|pinned| {
            let extra = project_filter
                .as_ref()
                .and_then(|scope| pinned.get(&scope.project_id));
            ui.files.docs.with(|docs| {
                let matches = |key: &Key, doc: &Document| match project_filter.as_ref() {
                    Some(scope) => doc_visible_in_scope(key, doc, scope, extra),
                    None => true,
                };
                if let Some(key) = selected
                    && let Some(doc) = docs.get(&key)
                    && matches(&key, doc)
                {
                    return Some((key, doc.clone()));
                }
                if project_filter.is_some() {
                    for key in tabs {
                        if let Some(doc) = docs.get(&key)
                            && matches(&key, doc)
                        {
                            return Some((key, doc.clone()));
                        }
                    }
                }
                None
            })
        })
    });
    let has_active = computed(move || active.with(Option::is_some));

    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .on_layout(move |bounds: &Bounds<Points>| {
            let w = bounds.size.width.0;
            if (panel_width.get_untracked() - w).abs() > 1.0 {
                panel_width.set(w);
            }
        })
        // Narrow workbench: inline top drawer that auto-collapses when opening a file
        .child(when(
            move || has_active.get() && ui.files.tree_open.get() && !is_wide.get(),
            move || {
                view()
                    .w_full()
                    .h(px(230.))
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(BORDER)
                    .child(tree::file_tree_view(
                        ui,
                        tree_filter_narrow.clone(),
                        false,
                        true,
                    ))
            },
        ))
        .child(
            view()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .flex_row()
                // Wide workbench: persistent 200px left file-tree split alongside the editor
                .child(when(
                    move || has_active.get() && ui.files.tree_open.get() && is_wide.get(),
                    move || {
                        view()
                            .w(px(200.))
                            .h_full()
                            .flex_shrink_0()
                            .border_r_1()
                            .border_color(BORDER)
                            .child(tree::file_tree_view(
                                ui,
                                tree_filter_wide.clone(),
                                true,
                                false,
                            ))
                    },
                ))
                // Primary body: full-width interactive File Tree when no file is open, else Editor
                .child(dynamic(move || {
                    let Some((key, document)) = active.get() else {
                        let scope = tree_filter_empty.clone();
                        return untracked(|| {
                            tree::file_tree_view(ui, scope, false, false).into_element()
                        });
                    };
                    untracked(|| source_editor(ui, key, document).into_element())
                })),
        )
        .child(dialogs::render(ui))
}
