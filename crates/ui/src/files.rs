//! Host-scoped file picker and source documents shared by both panes.
pub(crate) mod sidebar;
use crate::presenter::Ui;
use canban_types::{WorkspaceFile, WorkspaceFileMatch, WorkspaceFileSave};
use canban_ui_kit::{tokens::*, *};
use nsh_base::editor::{
    Editor, EditorApi, EditorCommand, EditorPosition, EditorSearch, EditorSearchResult,
    EditorSelection,
};
use nsh_core::{keymap::When, prelude::*};
use serde_json::json;
use std::{collections::BTreeMap, path::Path, time::Duration};

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
pub(crate) struct Key {
    host: String,
    path: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Scope {
    pub host: String,
    pub directory: String,
    pub label: String,
}

#[derive(Clone, PartialEq)]
struct Document {
    editor: ComponentRef<Editor>,
    scope: Scope,
    baseline: Signal<WorkspaceFile>,
    text: Signal<String>,
    editing: Signal<bool>,
    saving: Signal<bool>,
    changed: Signal<Option<WorkspaceFile>>,
    disk_view: Signal<bool>,
    selection: Signal<Vec<EditorSelection>>,
    jump: Signal<Option<(u32, u32)>>,
}

#[derive(Clone, Copy)]
pub(crate) struct State {
    pub sidebar_open: Signal<bool>,
    pub sidebar_focused: Signal<bool>,
    docs: Signal<BTreeMap<Key, Document>>,
    tabs: Signal<Vec<Key>>,
    pub(crate) selected: Signal<Option<Key>>,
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
        Self {
            sidebar_open: signal(false),
            sidebar_focused: signal(false),
            docs: signal(BTreeMap::new()),
            tabs: signal(Vec::new()),
            selected: signal(None),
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
        .terminal_entries
        .with_untracked(|entries| entries.iter().find(|entry| entry.saved.id == id).cloned())?;
    Some(entry_scope(&entry, use_cwd))
}

fn default_scope(ui: Ui) -> Scope {
    match ui.page.get_untracked().as_str() {
        "terminals" | "terminal" => {
            if let Some(scope) = terminal_scope(ui, &ui.terminal_selection.get_untracked(), false) {
                return scope;
            }
        }
        "card" => {
            if let Some(scope) = terminal_scope(ui, &ui.card_tab.get_untracked(), false) {
                return scope;
            }
            if let Some(card) = ui.current_card()
                && let Some(workspace) = card.workspace.as_ref()
            {
                let host = ui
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
            let directory = ui.review_state.checkout_cwd.get_untracked();
            if !directory.is_empty() {
                return make_scope(ui.active_project_host(), directory.clone(), directory);
            }
        }
        _ => {}
    }
    ui.current_project().map_or_else(
        || {
            let host =
                crate::backend::resolve_target_host("workspace.file.search", &json!({}), None);
            make_scope(host, String::new(), String::new())
        },
        |project| make_scope(ui.active_project_host(), project.directory, project.name),
    )
}

fn scopes(ui: Ui) -> Vec<Scope> {
    ui.snapshot.with(|snapshot| {
        let mut by_path = BTreeMap::new();
        for project in &snapshot.projects {
            let host = snapshot.project_host(&project.id).to_owned();
            let path = project.directory.clone();
            by_path.insert(
                (host.clone(), path.clone()),
                make_scope(host, path, project.name.clone()),
            );
        }
        for tree in &snapshot.worktrees {
            let host = snapshot.project_host(&tree.project_id).to_owned();
            let path = tree.path.clone();
            by_path.insert(
                (host.clone(), path.clone()),
                make_scope(host, path, tree.branch.clone()),
            );
        }
        for card in &snapshot.cards {
            if let Some(workspace) = card.workspace.as_ref() {
                let host = snapshot.card_host(&card.id).to_owned();
                let path = workspace.path.clone();
                let label = workspace
                    .branch
                    .clone()
                    .unwrap_or_else(|| format!("Card #{}", card.number));
                by_path.insert((host.clone(), path.clone()), make_scope(host, path, label));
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
}

pub(crate) fn show_picker(ui: Ui) {
    crate::utilities::close(ui);
    ui.files.scope.set(Some(default_scope(ui)));
    ui.files.picker.set(true);
    ui.project_picker.set(false);
    ui.search_query.set(String::new());
    ui.quick_open.set(true);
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
        if !ui.quick_open.get() || !in_picker(ui) {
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
                    .items_center()
                    .gap_1()
                    .child(
                        label(move || {
                            let scope = ui.files.scope.get().unwrap_or_else(|| default_scope(ui));
                            scope_label(ui, &scope)
                        })
                        .truncate(),
                    )
                    .child(icon(Icon::ChevronDown).w(px(12.)).h(px(12.))),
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
    ui.quick_open.set(false);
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

fn same_hostname(a: &str, b: &str) -> bool {
    fn normalize(s: &str) -> &str {
        let s = s.trim().trim_end_matches('.');
        s.strip_suffix(".local").unwrap_or(s)
    }
    a.eq_ignore_ascii_case(b) || normalize(a).eq_ignore_ascii_case(normalize(b))
}

pub(crate) fn open_terminal_link(ui: Ui, scope: Scope, link: canban_terminal::FileLink) {
    if let Some(hostname) = link.authority.as_deref() {
        let authority = ui.hosts.with_untracked(|hosts| {
            hosts
                .iter()
                .find(|host| {
                    same_hostname(&host.name, hostname)
                        || same_hostname(&host.endpoint_label, hostname)
                        || host.ssh_target.as_deref().is_some_and(|target| {
                            target
                                .rsplit('@')
                                .next()
                                .is_some_and(|target| same_hostname(target, hostname))
                        })
                })
                .map(|host| host.id.clone())
        });
        if authority.as_ref().is_some_and(|host| *host != scope.host)
            || authority.is_none()
                && scope.host == "local"
                && local_hostname().is_none_or(|host| !same_hostname(&host, hostname))
        {
            ui.notify("File link points to another machine");
            return;
        }
    }
    ui.focus_pane();
    let (path, jump) = parse_location(&link.path);
    open(ui, scope, path.to_owned(), jump);
}

pub fn open(ui: Ui, scope: Scope, path: String, jump: Option<(u32, u32)>) {
    let epoch = ui.files.open_epoch.get_untracked().wrapping_add(1);
    ui.files.open_epoch.set(epoch);
    let location = ui.location();
    ui.spawn(async move {
        let result = ui
            .call_pane_rpc(
                "workspace.file.read",
                json!({"host_id":scope.host,"directory":scope.directory,"path":path}),
            )
            .await
            .and_then(|value| Ok(serde_json::from_value::<WorkspaceFile>(value)?));
        if ui.files.open_epoch.try_get() != Some(epoch) || ui.location() != location {
            return;
        }
        let file = match result {
            Ok(file) => file,
            Err(error) => {
                ui.operation_error.set(error.to_string());
                return;
            }
        };
        let key = Key {
            host: scope.host.clone(),
            path: file.path.clone(),
        };
        let existing = ui.files.docs.with_untracked(|docs| docs.get(&key).cloned());
        if let Some(document) = existing {
            if !dirty(&document) {
                document.text.set(file.text.clone());
                document.baseline.set(file);
                document.changed.set(None);
                document.disk_view.set(false);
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
            let document = ui.owner.run(|| Document {
                editor: component_ref(),
                scope,
                text: signal(file.text.clone()),
                baseline: signal(file),
                editing: signal(false),
                saving: signal(false),
                changed: signal(None),
                disk_view: signal(false),
                selection: signal(Vec::new()),
                jump: signal(jump),
            });
            ui.files.docs.update(|docs| {
                docs.insert(key.clone(), document);
            });
        }
        select_tab(ui, key);
    });
}

fn select_tab(ui: Ui, key: Key) {
    ui.files.tabs.update(|tabs| {
        if !tabs.contains(&key) {
            tabs.push(key.clone());
        }
    });
    ui.files.selected.set(Some(key));
    ui.files.sidebar_open.set(true);
}

fn remove_tab(ui: Ui, key: &Key) {
    ui.files.tabs.update(|tabs| {
        if let Some(index) = tabs.iter().position(|id| id == key) {
            tabs.remove(index);
            if ui.files.selected.get_untracked().as_ref() == Some(key) {
                ui.files
                    .selected
                    .set(tabs.get(index.saturating_sub(1)).cloned());
            }
        }
    });
}

fn close_tab(ui: Ui, key: &Key) {
    if ui
        .files
        .docs
        .with_untracked(|docs| docs.get(key).is_some_and(dirty))
    {
        ui.notify("Save the file before closing its tab");
        return;
    }
    remove_tab(ui, key);
    ui.files.docs.update(|docs| {
        docs.remove(key);
    });
}

fn dirty(doc: &Document) -> bool {
    doc.baseline
        .with(|file| doc.text.with(|text| &file.text != text))
}

fn filename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

pub(crate) fn chrome(ui: Ui) -> impl IntoElement {
    view()
        .h_full()
        .min_w(px(0.))
        .flex_1()
        .flex_row()
        .items_center()
        .child(
            scroll()
                .horizontal()
                .scrollbar(false)
                .flex_1()
                .min_w(px(0.))
                .child(view().flex_row().h_full().child(dynamic(move || {
                    let keys = ui.files.tabs.get();
                    let selected = ui.files.selected.get();
                    view().flex_row().h_full().children(keys.iter().map(|key| {
                        let name = filename(&key.path);
                        let title = if keys
                            .iter()
                            .filter(|other| filename(&other.path) == name)
                            .count()
                            > 1
                        {
                            let host = ui
                                .snapshot
                                .with(|s| s.host_display_name(&key.host).to_owned());
                            format!("{name} · {host}")
                        } else {
                            name.to_owned()
                        };
                        let key_select = key.clone();
                        let key_close = key.clone();
                        let key_dirty = key.clone();
                        let active = selected.as_ref() == Some(key);
                        view()
                            .flex_row()
                            .items_center()
                            .h_full()
                            .bg(if active { SELECTED } else { CLEAR })
                            .child(
                                view()
                                    .focusable(true)
                                    .cursor_pointer()
                                    .window_drag(false)
                                    .px_2()
                                    .h_full()
                                    .justify_center()
                                    .role(AccessibilityRole::Tab)
                                    .accessibility_state(move || nsh_core::AccessibilityState {
                                        selected: active,
                                        ..Default::default()
                                    })
                                    .child(label(move || {
                                        if ui
                                            .files
                                            .docs
                                            .with(|docs| docs.get(&key_dirty).is_some_and(dirty))
                                        {
                                            format!("• {title}")
                                        } else {
                                            title.clone()
                                        }
                                    }))
                                    .on_press(move || select_tab(ui, key_select.clone())),
                            )
                            .child(chrome_button(
                                Icon::Close,
                                format!("Close {name}"),
                                move |_| close_tab(ui, &key_close),
                            ))
                    }))
                }))),
        )
        .child(chrome_button(Icon::Plus, "Open File", move |_| {
            sidebar::picker(ui)
        }))
}

fn save(ui: Ui, key: Key, doc: Document) {
    if doc.disk_view.get_untracked() {
        return;
    }
    let revision = doc.baseline.with_untracked(|file| file.revision.clone());
    save_with_revision(ui, key, doc, revision);
}

fn save_with_revision(ui: Ui, key: Key, doc: Document, revision: String) {
    if doc.saving.get_untracked() || !dirty(&doc) {
        return;
    }
    let text = doc.text.get_untracked();
    doc.saving.set(true);
    ui.spawn(async move {
        let result = ui
            .call_pane_rpc(
                "workspace.file.save",
                json!({
                    "host_id": key.host, "path": key.path, "revision": revision, "text": text,
                }),
            )
            .await
            .and_then(|value| Ok(serde_json::from_value::<WorkspaceFileSave>(value)?));
        doc.saving.set(false);
        match result {
            Ok(WorkspaceFileSave::Saved { revision }) => {
                doc.baseline.set(WorkspaceFile {
                    path: key.path,
                    text,
                    revision,
                });
                doc.changed.set(None);
                doc.disk_view.set(false);
                ui.notify("File saved");
            }
            Ok(WorkspaceFileSave::Changed { file }) => doc.changed.set(Some(file)),
            Err(error) => ui.operation_error.set(error.to_string()),
        }
    });
}

fn language(path: &str) -> Option<String> {
    let ext = Path::new(path).extension()?.to_str()?;
    Some(
        match ext {
            "rs" => "rust",
            "py" => "python",
            "js" | "jsx" => "javascript",
            "ts" | "tsx" => "typescript",
            "md" => "markdown",
            "yml" => "yaml",
            "sh" | "bash" | "zsh" => "bash",
            other => other,
        }
        .to_owned(),
    )
}

fn source_editor(ui: Ui, key: Key, doc: Document) -> impl IntoElement {
    let editor = doc.editor;
    let edit_doc = doc.clone();
    let value_doc = doc.clone();
    let snapshot_doc = doc.clone();
    let jump = doc.jump;
    let selection = doc.selection;
    let text = doc.text;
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
            let max =
                text.with_untracked(|value| value.split('\n').count().saturating_sub(1) as u32);
            let at = EditorPosition::new(line.min(max), column);
            let caret = vec![EditorSelection::caret(at)];
            selection.set(caret.clone());
            api.set_selections(caret);
            api.reveal_position(at, true);
            jump.set(None);
        });
    });
    let save_doc = doc.clone();
    let save_key = key.clone();
    let finding = signal(false);
    let query = signal(String::new());
    let result = signal(EditorSearchResult::default());
    let input = element_ref();
    let open_find = move || {
        ui.files.sidebar_focused.set(true);
        if !finding.get_untracked() {
            if let Some(api) = editor.api::<EditorApi>() {
                let selected = api.selected_text();
                if !selected.is_empty() && !selected.contains('\n') {
                    query.set(selected);
                }
            }
            finding.set(true);
        } else {
            input.focus();
            input.select_all();
        }
    };
    let find = move |command| {
        if let Some(api) = editor.api::<EditorApi>() {
            api.run(command);
        }
    };
    let close_find = move || {
        finding.set(false);
        if let Some(api) = editor.api::<EditorApi>() {
            api.focus();
        }
    };
    effect(move || {
        if !ui.files.sidebar_open.get()
            || !ui.files.sidebar_focused.get()
            || ui.focused_pane().quick_open.get()
        {
            return;
        }
        let keys = KeyOptions {
            when: When::Always,
            ..Default::default()
        };
        on_key_with("mod+f", keys, move |_| open_find());
        if save_doc.editing.get() {
            let doc = save_doc.clone();
            let key = save_key.clone();
            on_key_with("mod+s", keys, move |_| save(ui, key.clone(), doc.clone()));
        }
        if finding.get() {
            on_key_with("escape", keys, move |_| close_find());
        }
    });
    let scope = doc.scope.clone();
    let path = key.path.clone();
    let bar_doc = doc.clone();
    let buttons_doc = doc.clone();
    let reload_doc = doc.clone();
    let overwrite_key = key.clone();
    let save_button_doc = doc.clone();
    let save_button_key = key.clone();
    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .px_3()
                .h(px(35.))
                .border_b_1()
                .border_color(BORDER)
                .child(
                    muted(move || format!("{} · {path}", scope_label(ui, &scope)))
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                )
                .child(chrome_button(Icon::Search, "Find in File", move |_| {
                    open_find()
                }))
                .child(dynamic(move || {
                    let save_doc = save_button_doc.clone();
                    let edit_doc = buttons_doc.clone();
                    let key = save_button_key.clone();
                    if save_doc.editing.get() {
                        let revert_doc = save_doc.clone();
                        let save_disabled_doc = save_doc.clone();
                        let is_dirty = dirty(&save_doc);
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .children(is_dirty.then(|| {
                                action("Revert", Variant::Quiet, move |_| {
                                    let base =
                                        revert_doc.baseline.with_untracked(|f| f.text.clone());
                                    revert_doc.text.set(base);
                                    revert_doc.changed.set(None);
                                    revert_doc.disk_view.set(false);
                                })
                                .disabled(move || save_doc.saving.get())
                            }))
                            .child({
                                let click_doc = save_disabled_doc.clone();
                                action(
                                    if save_disabled_doc.saving.get() {
                                        "Saving…"
                                    } else {
                                        "Save"
                                    },
                                    Variant::Quiet,
                                    move |_| save(ui, key.clone(), click_doc.clone()),
                                )
                                .disabled(move || {
                                    save_disabled_doc.saving.get()
                                        || !dirty(&save_disabled_doc)
                                        || save_disabled_doc.disk_view.get()
                                })
                            })
                            .into_element()
                    } else {
                        action("Edit", Variant::Quiet, move |_| {
                            ui.files.sidebar_focused.set(true);
                            edit_doc.editing.set(true);
                            if let Some(api) = editor.api::<EditorApi>() {
                                api.focus();
                            }
                        })
                        .accessibility_label("Edit source file")
                        .into_element()
                    }
                })),
        )
        .child(when(
            move || finding.get(),
            move || {
                let empty = move || result.with(|r| r.count == 0);
                view()
                    .flex_row()
                    .items_center()
                    .px_2()
                    .gap_1()
                    .child(
                        field(query, "Find in file")
                            .label("Find in file")
                            .element_ref(&input)
                            .min_w(px(0.))
                            .flex_1()
                            .auto_focus(true)
                            .select_text_on_focus(true)
                            .on_submit(move |_: &str| find(EditorCommand::FindNext)),
                    )
                    .child(muted(move || {
                        result.with(|r| match r.current {
                            Some(index) => format!("{}/{}", index + 1, r.count),
                            None => r.count.to_string(),
                        })
                    }))
                    .child(chrome_button_disabled(
                        Icon::ArrowUp,
                        "Previous Match",
                        empty,
                        move |_| find(EditorCommand::FindPrevious),
                    ))
                    .child(chrome_button_disabled(
                        Icon::ArrowDown,
                        "Next Match",
                        empty,
                        move |_| find(EditorCommand::FindNext),
                    ))
                    .child(chrome_button(Icon::Close, "Close Find", move |_| {
                        close_find()
                    }))
            },
        ))
        .child(when(
            move || bar_doc.changed.get().is_some(),
            move || {
                let doc = reload_doc.clone();
                let overwrite_doc = reload_doc.clone();
                let overwrite_key = overwrite_key.clone();
                let disk = doc.disk_view;
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .child(label("File changed on disk").flex_1())
                    .child(dynamic(move || {
                        action(
                            if disk.get() {
                                "View Draft"
                            } else {
                                "View Disk Version"
                            },
                            Variant::Quiet,
                            move |_| disk.update(|show| *show = !*show),
                        )
                    }))
                    .child(action("Overwrite Disk", Variant::Quiet, move |_| {
                        if let Some(file) = overwrite_doc.changed.get_untracked() {
                            save_with_revision(
                                ui,
                                overwrite_key.clone(),
                                overwrite_doc.clone(),
                                file.revision,
                            );
                        }
                    }))
                    .child(action("Reload from Disk", Variant::Quiet, move |_| {
                        if let Some(file) = doc.changed.get_untracked() {
                            doc.text.set(file.text.clone());
                            doc.baseline.set(file);
                            doc.changed.set(None);
                            disk.set(false);
                        }
                    }))
            },
        ))
        .child(
            nsh_base::editor()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .component_ref(&editor)
                .accessibility_label("Source file")
                .font_family(MONO_FONT)
                .language(language(&key.path).map(SharedString::from))
                .search(move || finding.get().then(|| EditorSearch::new(query.get())))
                .on_search_change(move |r: &EditorSearchResult| result.set(r.clone()))
                .line_numbers(true)
                .highlighting(true)
                .active_line(true)
                .read_only(move || !edit_doc.editing.get() || edit_doc.disk_view.get())
                .value(move || {
                    if value_doc.disk_view.get() {
                        return value_doc
                            .changed
                            .with(|file| file.as_ref().map(|file| file.text.clone().into()));
                    }
                    Some(value_doc.text.get().into())
                })
                .on_change(move |value: &SharedString| {
                    if !snapshot_doc.disk_view.get_untracked() {
                        snapshot_doc.text.set(value.to_string());
                    }
                })
                .on_selection_change(move |selections: &Vec<EditorSelection>| {
                    selection.set(selections.clone())
                }),
        )
}

/// The mounted editor for the selected host and path.
pub fn active_editor(ui: Ui) -> Option<std::rc::Rc<EditorApi>> {
    let key = ui.files.selected.get_untracked()?;
    ui.files
        .docs
        .with_untracked(|docs| docs.get(&key)?.editor.api())
}

pub fn screen(ui: Ui) -> impl IntoElement {
    let active = computed(move || {
        ui.files.selected.get().and_then(|key| {
            ui.files
                .docs
                .with(|docs| docs.get(&key).cloned())
                .map(|doc| (key, doc))
        })
    });
    dynamic(move || {
        let Some((key, document)) = active.get() else {
            return view()
                .flex_1()
                .items_center()
                .justify_center()
                .child(action("Open File…", Variant::Quiet, move |_| {
                    sidebar::picker(ui)
                }))
                .into_element();
        };
        untracked(|| source_editor(ui, key, document).into_element())
    })
}
