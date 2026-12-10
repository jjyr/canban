//! Document and tab menus plus host file actions for the source editor.
use super::*;
use nsh_core::element::desktop::{MenuItem, popup_menu, popup_menu_at};
use std::path::PathBuf;

fn copy_path(ui: Ui, path: String) {
    drop(set_clipboard_text(&path));
    ui.notify("Copied path");
}

fn reveal_label() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "Reveal in Finder"
    }
    #[cfg(not(target_os = "macos"))]
    {
        "Reveal in File Manager"
    }
}

fn reveal_in_file_manager(ui: Ui, path: String) {
    ui.spawn(async move {
        if let Err(error) = reveal_path(PathBuf::from(path)).await {
            let _ = ui.operation_error.try_set(error);
        }
    });
}

fn open_in_default_app(ui: Ui, path: String) {
    ui.spawn(async move {
        if let Err(error) = open_path(PathBuf::from(path)).await {
            let _ = ui.operation_error.try_set(error);
        }
    });
}

fn common_file_items(ui: Ui, key: &Key, doc: &Document) -> Vec<MenuItem> {
    let is_local = key.host == "local";
    let path_opt = key.path().map(str::to_owned);
    let saving = doc.saving.get_untracked();
    let save_disabled = !can_save_untracked(key, doc);
    let revert_disabled = !can_revert_untracked(key, doc);
    let reload_disabled = path_opt.is_none() || saving;

    let save_key = key.clone();
    let save_doc = doc.clone();
    let save_as_key = key.clone();
    let save_as_doc = doc.clone();
    let revert_doc = doc.clone();
    let reload_key = key.clone();
    let reload_doc = doc.clone();

    let mut items = vec![
        MenuItem::new("Save")
            .shortcut("mod+s")
            .disabled(save_disabled)
            .on_select(move || save(ui, save_key.clone(), save_doc.clone())),
        MenuItem::new("Save As…")
            .shortcut("mod+shift+s")
            .disabled(saving)
            .on_select(move || save_as(ui, save_as_key.clone(), save_as_doc.clone(), None)),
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

    if let Some(path) = path_opt {
        let copy_target = path.clone();
        items.push(MenuItem::separator());
        items
            .push(MenuItem::new("Copy Path").on_select(move || copy_path(ui, copy_target.clone())));
        if is_local {
            let reveal_target = path.clone();
            let open_target = path;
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
        items.push(MenuItem::new("Copy Path").disabled(true));
        if is_local {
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
    let can_replace = find.writable_untracked();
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
            .on_select(move || ro_doc.read_only.update(|ro| *ro = !*ro)),
    );
    items.push(MenuItem::separator());
    items.extend(tab_close_items(ui, &key));

    ui.spawn(async move {
        popup_menu(items).await;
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
