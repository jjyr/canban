//! Document and tab menus plus host file actions for the source editor.
use super::*;
use nsh_core::element::desktop::{MenuItem, popup_menu, popup_menu_at};
use std::path::PathBuf;

fn copy_text(ui: Ui, text: &str, message: &'static str) {
    drop(set_clipboard_text(text));
    ui.notify(message);
}

pub(super) fn reveal_label() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "Reveal in Finder"
    }
    #[cfg(not(target_os = "macos"))]
    {
        "Reveal in File Manager"
    }
}

pub(super) fn reveal_in_file_manager(ui: Ui, path: String) {
    ui.spawn(async move {
        if let Err(error) = reveal_path(PathBuf::from(path)).await {
            let _ = ui.operation_error.try_set(error);
        }
    });
}

pub(super) fn open_in_default_app(ui: Ui, path: String) {
    ui.spawn(async move {
        if let Err(error) = open_path(PathBuf::from(path)).await {
            let _ = ui.operation_error.try_set(error);
        }
    });
}

pub(super) fn relative_display_path(path: &str, scope: &Scope) -> String {
    tree::relative_to_dir(path, &scope.directory)
}

pub(super) fn selection_line_range(doc: &Document) -> (u32, u32) {
    let sels = doc
        .editor
        .api::<EditorApi>()
        .map(|api| api.selections())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| doc.selection.get_untracked());
    let Some(sel) = sels.first() else {
        return (1, 1);
    };
    let start = sel.anchor.min(sel.head);
    let end = sel.anchor.max(sel.head);
    let start_line = start.line + 1;
    let end_line = if end.line > start.line && end.column == 0 {
        end.line
    } else {
        end.line + 1
    };
    (start_line, end_line.max(start_line))
}

pub(super) fn format_path_with_line(rel_path: &str, doc: &Document) -> String {
    let (start_line, end_line) = selection_line_range(doc);
    if start_line == end_line {
        format!("{rel_path}:L{start_line}")
    } else {
        format!("{rel_path}:L{start_line}-L{end_line}")
    }
}

pub(super) fn quote_selection_to_chat(ui: Ui, key: &Key, doc: &Document) {
    let rel = key
        .path()
        .map(|p| relative_display_path(p, &doc.scope))
        .unwrap_or_else(|| key.display_name());
    let location = format_path_with_line(&rel, doc);
    let selected = doc
        .editor
        .api::<EditorApi>()
        .map(|api| api.selected_text())
        .unwrap_or_default();
    let lang = key.path().and_then(language).unwrap_or_default();

    let quote = if selected.trim().is_empty() {
        format!("`{location}`")
    } else {
        let trimmed = selected.trim_end_matches('\n');
        format!("`{location}`\n```{lang}\n{trimmed}\n```")
    };

    let pane = ui.focused_pane();
    let on_chat_page = pane.page.get_untracked() == "chats";
    let thread_id = pane.chats.selected_thread.get_untracked();
    if on_chat_page && !thread_id.is_empty() {
        let next = pane.chats.draft.with_untracked(|cur| {
            if cur.trim().is_empty() {
                quote.clone()
            } else {
                format!("{}\n\n{quote}", cur.trim_end())
            }
        });
        batch(move || {
            pane.chats.draft.set(next.clone());
            pane.chats.composer.drafts_by_thread.update(|map| {
                map.insert(thread_id, next);
            });
            pane.chats.composer_focus.update(|n| *n = n.wrapping_add(1));
            ui.files.sidebar_focused.set(false);
        });
        ui.notify("Quoted to chat");
    } else {
        copy_text(ui, &quote, "Copied quote");
    }
}

fn common_file_items(ui: Ui, key: &Key, doc: &Document) -> Vec<MenuItem> {
    let is_local = key.host == "local";
    let path_opt = key.path().map(str::to_owned);
    let saving = doc.saving.get_untracked();
    let uneditable = doc.uneditable.with_untracked(Option::is_some);
    let comment_disabled = uneditable || doc.preview.get_untracked();
    let save_disabled = uneditable || !can_save_untracked(key, doc);
    let revert_disabled = uneditable || !can_revert_untracked(key, doc);
    let reload_disabled = path_opt.is_none() || saving || uneditable;

    let save_key = key.clone();
    let save_doc = doc.clone();
    let download_key = key.clone();
    let download_doc = doc.clone();
    let revert_doc = doc.clone();
    let reload_key = key.clone();
    let reload_doc = doc.clone();

    let mut items = vec![
        MenuItem::new("Save")
            .shortcut("mod+s")
            .disabled(save_disabled)
            .on_select(move || save(ui, save_key.clone(), save_doc.clone())),
        MenuItem::new("Download…")
            .shortcut("mod+shift+s")
            .disabled(saving)
            .on_select(move || {
                download::download_document(ui, download_key.clone(), download_doc.clone())
            }),
        MenuItem::new("Save All")
            .disabled(!any_saveable_untracked(ui))
            .on_select(move || save_all(ui)),
        MenuItem::separator(),
        MenuItem::new("New File").on_select(move || new_file(ui)),
        MenuItem::new("Revert Changes")
            .disabled(revert_disabled)
            .on_select(move || revert(revert_doc.clone())),
        MenuItem::new("Reload from Disk")
            .disabled(reload_disabled)
            .on_select(move || reload_from_disk(ui, reload_key.clone(), reload_doc.clone())),
    ];

    let comment_key = key.clone();
    let comment_doc = doc.clone();

    if let Some(path) = path_opt {
        let rel = relative_display_path(&path, &doc.scope);
        let path_line = format_path_with_line(&rel, doc);
        let quote_key = key.clone();
        let quote_doc = doc.clone();
        let diff_rel = rel.clone();
        let copy_rel = rel;
        let copy_abs = path.clone();

        items.push(MenuItem::separator());
        items.push(
            MenuItem::new("Add Comment")
                .shortcut("mod+shift+m")
                .disabled(comment_disabled)
                .on_select(move || {
                    workbench_annotations::open_file_annotation_composer(
                        ui,
                        &comment_key,
                        &comment_doc,
                    )
                }),
        );
        items.push(
            MenuItem::new("Quote selection to Chat")
                .disabled(uneditable)
                .on_select(move || quote_selection_to_chat(ui, &quote_key, &quote_doc)),
        );
        items.push(
            MenuItem::new("Open in Diff")
                .on_select(move || sidebar::open_diff_file(ui, diff_rel.clone())),
        );
        items.push(MenuItem::separator());
        items.push(
            MenuItem::new("Copy Relative Path")
                .on_select(move || copy_text(ui, &copy_rel, "Copied relative path")),
        );
        items.push(
            MenuItem::new("Copy path:line")
                .disabled(uneditable)
                .on_select(move || copy_text(ui, &path_line, "Copied path and line")),
        );
        items.push(
            MenuItem::new("Copy Path").on_select(move || copy_text(ui, &copy_abs, "Copied path")),
        );
        if is_local {
            let reveal_target = path.clone();
            let open_target = path;
            items.push(MenuItem::separator());
            items.push(
                MenuItem::new(reveal_label())
                    .on_select(move || reveal_in_file_manager(ui, reveal_target.clone())),
            );
            items.push(
                MenuItem::new("Open in Default App")
                    .on_select(move || open_in_default_app(ui, open_target.clone())),
            );
        }
    } else {
        items.push(MenuItem::separator());
        items.push(
            MenuItem::new("Add Comment")
                .shortcut("mod+shift+m")
                .disabled(comment_disabled)
                .on_select(move || {
                    workbench_annotations::open_file_annotation_composer(
                        ui,
                        &comment_key,
                        &comment_doc,
                    )
                }),
        );
        items.push(MenuItem::new("Quote selection to Chat").disabled(true));
        items.push(MenuItem::new("Open in Diff").disabled(true));
        items.push(MenuItem::separator());
        items.push(MenuItem::new("Copy Relative Path").disabled(true));
        items.push(MenuItem::new("Copy path:line").disabled(true));
        items.push(MenuItem::new("Copy Path").disabled(true));
        if is_local {
            items.push(MenuItem::separator());
            items.push(MenuItem::new(reveal_label()).disabled(true));
            items.push(MenuItem::new("Open in Default App").disabled(true));
        }
    }

    items
}

fn tab_close_items(ui: Ui, key: &Key) -> Vec<MenuItem> {
    let tab_count = ui.files.tabs.with_untracked(Vec::len);
    let close_key = key.clone();
    let keep_key = key.clone();
    vec![
        MenuItem::new("Close Tab")
            .shortcut("mod+w")
            .on_select(move || request_close_tab(ui, close_key.clone())),
        MenuItem::new("Close Other Tabs")
            .disabled(tab_count <= 1)
            .on_select(move || close_other_tabs(ui, keep_key.clone())),
        MenuItem::new("Close All Tabs")
            .disabled(tab_count == 0)
            .on_select(move || close_all_tabs(ui)),
    ]
}

pub(super) fn open_document_menu(ui: Ui, key: Key, doc: Document, find: find::FindBar) {
    let mut items = common_file_items(ui, &key, &doc);
    let replace_shortcut = if apple_keys() { "alt+mod+f" } else { "ctrl+h" };
    let is_read_only = doc.read_only.get_untracked();
    let uneditable = doc.uneditable.with_untracked(Option::is_some);
    let can_replace = !uneditable && find.writable_untracked();
    let ro_doc = doc.clone();

    items.push(MenuItem::separator());
    items.push(
        MenuItem::new("Find & Replace")
            .shortcut(replace_shortcut)
            .disabled(!can_replace)
            .on_select(move || {
                ui.files.sidebar_focused.set(true);
                find.show(true);
            }),
    );
    items.push(
        MenuItem::new("Read-Only")
            .checked(is_read_only)
            .disabled(uneditable)
            .on_select(move || ro_doc.read_only.update(|ro| *ro = !*ro)),
    );
    items.push(MenuItem::separator());
    items.extend(tab_close_items(ui, &key));

    ui.spawn(async move {
        popup_menu(items).await;
    });
}

pub(super) fn open_editor_context_menu(ui: Ui, key: Key, doc: Document, position: Point<Points>) {
    let uneditable = doc.uneditable.with_untracked(Option::is_some);
    let comment_disabled = uneditable || doc.preview.get_untracked();
    let comment_key = key.clone();
    let comment_doc = doc.clone();
    let mut items = vec![
        MenuItem::new("Add Comment")
            .shortcut("mod+shift+m")
            .disabled(comment_disabled)
            .on_select(move || {
                workbench_annotations::open_file_annotation_composer(
                    ui,
                    &comment_key,
                    &comment_doc,
                );
            }),
    ];
    if let Some(path) = key.path().map(str::to_owned) {
        let rel = relative_display_path(&path, &doc.scope);
        let path_line = format_path_with_line(&rel, &doc);
        let quote_key = key.clone();
        let quote_doc = doc.clone();
        let diff_rel = rel.clone();
        items.push(
            MenuItem::new("Quote selection to Chat")
                .disabled(uneditable)
                .on_select(move || quote_selection_to_chat(ui, &quote_key, &quote_doc)),
        );
        items.push(MenuItem::separator());
        items.push(
            MenuItem::new("Open in Diff")
                .on_select(move || sidebar::open_diff_file(ui, diff_rel.clone())),
        );
        items.push(
            MenuItem::new("Copy path:line")
                .disabled(uneditable)
                .on_select(move || copy_text(ui, &path_line, "Copied path and line")),
        );
        items.push(
            MenuItem::new("Copy Relative Path")
                .on_select(move || copy_text(ui, &rel, "Copied relative path")),
        );
    }
    ui.spawn(async move {
        popup_menu_at(items, position).await;
    });
}

pub(super) fn open_tab_menu(ui: Ui, key: Key, position: Point<Points>) {
    let Some(doc) = ui.files.docs.with_untracked(|docs| docs.get(&key).cloned()) else {
        return;
    };
    let mut items = common_file_items(ui, &key, &doc);
    items.push(MenuItem::separator());
    items.extend(tab_close_items(ui, &key));

    ui.spawn(async move {
        popup_menu_at(items, position).await;
    });
}
